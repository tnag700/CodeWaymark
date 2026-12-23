use crate::Failure;
use std::{
    path::{Path, PathBuf},
    process::Child,
    sync::{Mutex, Once, mpsc},
    thread,
    time::{Duration, Instant},
};

struct Session<T> {
    root: PathBuf,
    child: Child,
    // While the client is checked out, only the supervisor retains the kill handle.
    idle: Option<(T, Instant)>,
}

impl<T> Drop for Session<T> {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

// Each provider owns a separate pool and supplies its trusted process factory.
pub(super) struct Pool<T> {
    sessions: Mutex<Vec<Session<T>>>,
    reaper: Once,
    idle: Duration,
}

impl<T: Send + 'static> Pool<T> {
    pub(super) const fn new(idle: Duration) -> Self {
        Self {
            sessions: Mutex::new(Vec::new()),
            reaper: Once::new(),
            idle,
        }
    }

    pub(super) fn shutdown(&self) {
        self.sessions.lock().unwrap().clear();
    }

    #[cfg(test)]
    pub(super) fn child_id(&self, root: &Path) -> Option<u32> {
        let root = root.canonicalize().unwrap();
        self.sessions
            .lock()
            .unwrap()
            .iter_mut()
            .find(|s| s.root == root && s.idle.is_some())
            .map(|s| {
                assert!(s.child.try_wait().unwrap().is_none());
                s.child.id()
            })
    }

    fn checkout(
        &'static self,
        root: &Path,
        valid: impl FnOnce(&T) -> bool,
        start: impl FnOnce() -> Result<(Child, T), Failure>,
    ) -> Result<(u32, T), Failure> {
        self.reaper.call_once(|| {
            thread::spawn(move || {
                loop {
                    thread::sleep(self.idle.min(Duration::from_secs(2)));
                    self.sessions.lock().unwrap().retain(|s| {
                        s.idle
                            .as_ref()
                            .is_none_or(|(_, at)| at.elapsed() < self.idle)
                    });
                }
            });
        });
        let mut sessions = self.sessions.lock().unwrap();
        if let Some(i) = sessions.iter().position(|s| s.root == root) {
            let session = &mut sessions[i];
            let (client, at) = session.idle.take().ok_or("LSP busy for this project")?;
            if at.elapsed() < self.idle
                && matches!(session.child.try_wait(), Ok(None))
                && valid(&client)
            {
                return Ok((session.child.id(), client));
            }
            sessions.remove(i);
        }
        if sessions.len() == 2 {
            let (i, _) = sessions
                .iter()
                .enumerate()
                .filter_map(|(i, s)| s.idle.as_ref().map(|(_, at)| (i, *at)))
                .min_by_key(|(_, at)| *at)
                .ok_or("LSP pool busy")?;
            sessions.remove(i);
        }
        let (child, client) = start()?;
        let id = child.id();
        sessions.push(Session {
            root: root.into(),
            child,
            idle: None,
        });
        Ok((id, client))
    }

    pub(super) fn run<R: Send + 'static>(
        &'static self,
        root: &Path,
        valid: impl FnOnce(&T) -> bool,
        start: impl FnOnce() -> Result<(Child, T), Failure>,
        timeout: Duration,
        query: impl FnOnce(&mut T) -> Result<R, Failure> + Send + 'static,
    ) -> Result<R, Failure> {
        let (id, mut client) = self.checkout(root, valid, start)?;
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let _ = tx.send(query(&mut client).map(|result| (result, client)));
        });
        let reply = rx.recv_timeout(timeout).unwrap_or_else(|error| {
            Err(match error {
                mpsc::RecvTimeoutError::Disconnected => "LSP worker exited",
                mpsc::RecvTimeoutError::Timeout => "LSP timeout",
            }
            .into())
        });
        let mut sessions = self.sessions.lock().unwrap();
        let i = sessions
            .iter()
            .position(|s| s.child.id() == id)
            .ok_or("LSP stopped")?;
        match reply {
            Ok((result, client)) => {
                sessions[i].idle = Some((client, Instant::now()));
                Ok(result)
            }
            Err(error) => {
                sessions.remove(i);
                Err(error)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rust_lsp::{Client, start};

    #[test]
    #[ignore = "requires installed rust-analyzer"]
    fn replacement_after_crash_and_lru_eviction() -> Result<(), Failure> {
        static POOL: Pool<Client> = Pool::new(Duration::from_secs(60));
        let dirs = [
            tempfile::tempdir()?,
            tempfile::tempdir()?,
            tempfile::tempdir()?,
        ];
        let initialize = |project: &Path| -> Result<u32, Failure> {
            let root = project.canonicalize()?;
            let path = root.clone();
            POOL.run(
                &root,
                |_| true,
                start,
                Duration::from_secs(10),
                move |client| {
                    if client.request_id == 0 {
                        client.initialize(&path)?;
                    }
                    Ok(())
                },
            )?;
            Ok(POOL.child_id(&root).unwrap())
        };
        let [a, b, c] = dirs.each_ref().map(|dir| dir.path());
        let old = initialize(a)?;
        {
            let mut sessions = POOL.sessions.lock().unwrap();
            sessions[0].child.kill()?;
            sessions[0].child.wait()?;
        }
        let new = initialize(a)?;
        assert_ne!(new, old);
        initialize(b)?;
        assert_eq!(initialize(a)?, new);
        initialize(c)?;
        assert!(POOL.child_id(b).is_none());
        assert_eq!(POOL.child_id(a), Some(new));
        POOL.shutdown();
        Ok(())
    }
}
