//! Fetch one pinned commit into a private bare repository. Never check it out.
use super::{Result, Source, Stop, available, checkpoint};
use std::fs::File;
use std::io::{BufReader, Read, Seek, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

pub(super) fn oid(value: &str) -> bool {
    matches!(value.len(), 40 | 64) && value.bytes().all(|b| b.is_ascii_hexdigit())
}

fn command(dir: &Path) -> Command {
    let mut git = Command::new("git");
    for (name, _) in std::env::vars_os() {
        if name
            .to_string_lossy()
            .to_ascii_uppercase()
            .starts_with("GIT_")
        {
            git.env_remove(name);
        }
    }
    git.current_dir(dir)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env(
            "GIT_CONFIG_GLOBAL",
            if cfg!(windows) { "NUL" } else { "/dev/null" },
        )
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_ALLOW_PROTOCOL", "https")
        // Never discover an unrelated worktree above the cache.
        .env("GIT_DIR", ".")
        .args([
            "--no-replace-objects",
            "--no-lazy-fetch",
            "-c",
            "core.longpaths=true",
            "-c",
            "credential.helper=",
            "-c",
            "core.hooksPath=",
            "-c",
            "http.followRedirects=false",
            "-c",
            "fetch.fsckObjects=true",
            "-c",
            "maintenance.auto=false",
        ])
        .stdin(Stdio::null())
        .stderr(Stdio::null());
    git
}

// Bound memory for metadata. A short read must never become a valid subset.
fn output(git: &mut Command, limit: u64) -> Result<Vec<u8>> {
    let mut child = git.stdout(Stdio::piped()).spawn()?;
    let mut bytes = Vec::new();
    let read = child
        .stdout
        .take()
        .ok_or("Нет вывода Git")?
        .take(limit + 1)
        .read_to_end(&mut bytes);
    let status = child.wait()?;
    read?;
    check_length(bytes.len() as u64, limit)?;
    if !status.success() {
        return Err("Не удалось прочитать все объекты Git.".into());
    }
    Ok(bytes)
}

fn check_length(size: u64, limit: u64) -> Result<()> {
    if size > limit {
        return Err(
            format!("Ответ Git превышает лимит {limit} байт. Снимок не опубликован.").into(),
        );
    }
    Ok(())
}

#[cfg(windows)]
fn child_job(child: &std::process::Child) -> std::io::Result<std::os::windows::io::OwnedHandle> {
    use std::{
        os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
        ptr::null,
    };
    use windows_sys::Win32::System::JobObjects::{AssignProcessToJobObject, CreateJobObjectW};
    // SAFETY: no custom security attributes or name. Take sole ownership of a valid handle.
    let handle = unsafe { CreateJobObjectW(null(), null()) };
    if handle.is_null() {
        return Err(std::io::Error::last_os_error());
    }
    let job = unsafe { OwnedHandle::from_raw_handle(handle) };
    // SAFETY: both owned handles remain live during the call.
    if unsafe { AssignProcessToJobObject(handle, child.as_raw_handle()) } == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(job)
}

fn network(dir: &Path, args: &[&str], stop: &Stop) -> Result<String> {
    checkpoint(stop)?;
    let mut response = tempfile::tempfile_in(dir)?;
    let mut cmd = command(dir);
    cmd.args(args).stdout(response.try_clone()?);
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
    let mut child = cmd.spawn()?;
    #[cfg(windows)]
    let job = match child_job(&child) {
        Ok(job) => job,
        Err(error) => {
            let _ = child.kill();
            let _ = child.wait();
            return Err(error.into());
        }
    };
    let started = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        let check = || -> Result<()> {
            checkpoint(stop)?;
            check_length(response.metadata()?.len(), 1024 * 1024)?;
            if started.elapsed() > Duration::from_secs(300) {
                return Err("Истекло время ожидания Git. Повторите импорт.".into());
            }
            if available(dir)? < 16 * 1024 * 1024 {
                return Err("Недостаточно места для загрузки.".into());
            }
            Ok(())
        };
        if let Err(error) = check() {
            // The git launcher delegates HTTPS and unpacking to child processes.
            #[cfg(windows)]
            {
                use std::os::windows::io::AsRawHandle;
                // SAFETY: job is owned here and contains only this request's Git process tree.
                unsafe {
                    windows_sys::Win32::System::JobObjects::TerminateJobObject(
                        job.as_raw_handle(),
                        1,
                    );
                }
            }
            #[cfg(unix)]
            if let Some(pid) = rustix::process::Pid::from_raw(child.id() as i32) {
                let _ = rustix::process::kill_process_group(pid, rustix::process::Signal::KILL);
            }
            let _ = child.kill();
            let _ = child.wait();
            return Err(error);
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    if !status.success() {
        return Err("Git не получил ревизию. Проверьте публичный URL, ревизию, сеть и свободное место. Можно повторить запрос.".into());
    }
    check_length(response.metadata()?.len(), 1024 * 1024)?;
    response.rewind()?;
    let mut text = String::new();
    response.read_to_string(&mut text)?;
    Ok(text)
}

fn refs(revision: &str) -> Vec<String> {
    if revision == "HEAD" || revision.starts_with("refs/heads/") {
        return vec![revision.into()];
    }
    let mut names = Vec::new();
    let tag = if revision.starts_with("refs/tags/") {
        revision.to_owned()
    } else {
        names.push(format!("refs/heads/{revision}"));
        format!("refs/tags/{revision}")
    };
    names.push(format!("{tag}^{{}}"));
    names.push(tag);
    names
}

pub(super) fn select(response: &str, revision: &str) -> Result<String> {
    let names = refs(revision);
    let mut branch = None;
    let mut tag = None;
    let mut peeled = None;
    for line in response.lines() {
        let (sha, name) = line.split_once('\t').ok_or("Неполный ответ Git")?;
        if !names.iter().any(|n| n == name) {
            continue;
        }
        let slot = if name.ends_with("^{}") {
            &mut peeled
        } else if name.starts_with("refs/tags/") {
            &mut tag
        } else {
            &mut branch
        };
        if !oid(sha) || slot.replace(sha).is_some() {
            return Err("Некорректный ответ Git.".into());
        }
    }
    if branch.is_some() && (tag.is_some() || peeled.is_some()) {
        return Err("Уточните ссылку через refs/heads/ или refs/tags/.".into());
    }
    Ok(branch
        .or(peeled)
        .or(tag)
        .ok_or("Ветка или тег не найдены.")?
        .to_ascii_lowercase())
}

pub(super) fn resolve(cache: &Path, source: &Source, stop: &Stop) -> Result<String> {
    if oid(&source.revision) {
        return Ok(source.revision.to_ascii_lowercase());
    }
    let names = refs(&source.revision);
    let mut args = vec!["ls-remote", "--", &source.url];
    args.extend(names.iter().map(String::as_str));
    let lookup = tempfile::tempdir_in(cache)?;
    select(&network(lookup.path(), &args, stop)?, &source.revision)
}

pub(super) fn fetch(repo: &Path, url: &str, sha: &str, stop: &Stop) -> Result<()> {
    std::fs::create_dir(repo)?;
    let format = if sha.len() == 40 { "sha1" } else { "sha256" };
    output(
        command(repo).args([
            "init",
            "--quiet",
            "--bare",
            "--template=",
            &format!("--object-format={format}"),
        ]),
        1024,
    )?;
    network(
        repo,
        &[
            "fetch",
            "--quiet",
            "--depth=1",
            "--no-tags",
            "--no-recurse-submodules",
            "--no-write-fetch-head",
            "--",
            url,
            &format!("{sha}:refs/heads/snapshot"),
        ],
        stop,
    )?;
    Ok(())
}

pub(super) fn listing(repo: &Path, sha: &str) -> Result<Vec<u8>> {
    if output(command(repo).args(["cat-file", "-t", sha]), 64)? != b"commit\n" {
        return Err("Требуется SHA коммита.".into());
    }
    output(
        command(repo).args(["ls-tree", "-rzl", "--full-tree", sha]),
        64 * 1024 * 1024,
    )
}

// Use a file for stdin so a full stdout pipe can never block the input producer.
pub(super) fn batch(
    dir: &Path,
    args: &[&str],
    lines: impl Iterator<Item = String>,
    consume: impl FnOnce(&mut BufReader<std::process::ChildStdout>) -> Result<()>,
) -> Result<()> {
    let mut input = std::io::BufWriter::new(tempfile::tempfile()?);
    for line in lines {
        writeln!(input, "{line}")?;
    }
    let mut input: File = input.into_inner()?;
    input.rewind()?;
    let mut child = command(dir)
        .args(args)
        .stdin(input)
        .stdout(Stdio::piped())
        .spawn()?;
    let mut stream = BufReader::new(child.stdout.take().ok_or("Нет вывода Git")?);
    let result = consume(&mut stream);
    if result.is_err() {
        let _ = child.kill();
    }
    drop(stream);
    let status = child.wait()?;
    result?;
    if !status.success() {
        return Err("Git не завершил чтение объектов.".into());
    }
    Ok(())
}

#[test]
fn oversized_metadata_is_rejected_even_at_a_record_boundary() -> Result<()> {
    assert!(check_length(1025, 1024).is_err());
    assert!(check_length(1024, 1024).is_ok());
    let dir = tempfile::tempdir()?;
    let error = output(command(dir.path()).arg("--version"), 1).unwrap_err();
    assert!(error.to_string().contains("лимит"), "{error}");
    Ok(())
}
