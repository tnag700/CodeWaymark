//! The single index owner serializes method queries and normal batches on
//! the same pipe. A failed exchange invalidates the process, never just a line.
use super::*;
use serde_json::{Value, json};

#[derive(Default, Deserialize)]
pub(super) struct Capabilities {
    method_cfg: Option<u32>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct Method {
    pub generation: String,
    pub file: String,
    pub sha256: String,
    pub symbol_id: String,
    pub span: [usize; 2],
}

#[derive(Default)]
pub(super) struct Session {
    enabled: bool,
    serial: u64,
    // One method, scoped to this project, compiler configuration and worker.
    last: Option<(Method, Value)>,
}

impl Session {
    pub(super) fn invalidate(&mut self) {
        self.enabled = false;
        self.last = None;
    }

    pub(super) fn enable(&mut self, capabilities: Capabilities) {
        self.enabled = capabilities.method_cfg == Some(1);
    }
}

fn request(method: &Method, id: u64) -> Value {
    let mut msg = json!(method);
    msg["op"] = json!("method_cfg");
    msg["version"] = json!(1);
    msg["id"] = json!(id);
    msg
}

fn valid_topology(reply: &Value) -> Option<()> {
    let blocks = reply["blocks"].as_array()?;
    let regions = reply["regions"].as_array()?;
    let ids = |items: &[Value]| -> Option<BTreeSet<u64>> {
        let set = items
            .iter()
            .map(|b| b["id"].as_u64())
            .collect::<Option<BTreeSet<_>>>()?;
        (!set.is_empty() && set.len() == items.len()).then_some(set)
    };
    let nodes = ids(blocks)?;
    let scopes = ids(regions)?;
    for kind in ["Entry", "Exit"] {
        if blocks.iter().filter(|b| b["kind"] == kind).count() != 1 {
            return None;
        }
    }
    for b in blocks {
        if !scopes.contains(&b["region"].as_u64()?) {
            return None;
        }
        for edge in [b.get("conditional"), b.get("fallthrough")]
            .into_iter()
            .flatten()
        {
            if let Some(to) = edge.get("to")
                && !nodes.contains(&to.as_u64()?)
            {
                return None;
            }
            if let Some(cleanups) = edge.get("finally") {
                for id in cleanups.as_array()? {
                    if !scopes.contains(&id.as_u64()?) {
                        return None;
                    }
                }
            }
        }
    }
    Some(())
}

fn verified(key: &Value, bytes: &[u8]) -> Result<Value, Failure> {
    let reply: Value = serde_json::from_slice(bytes)?;
    if !key
        .as_object()
        .unwrap()
        .iter()
        .all(|(k, v)| reply.get(k) == Some(v))
        || reply.get("typed_version").is_some()
        || reply["status"].as_str().is_none()
    {
        return Err("unsynchronized method_cfg response".into());
    }
    if reply["status"] == "ok"
        && (valid_topology(&reply).is_none()
            || !reply["roslyn"].is_string()
            || reply["diagnostics"]["other_errors"].as_u64().is_none()
            || reply["diagnostics"]["method_errors"].as_u64().is_none())
    {
        return Err("invalid method_cfg evidence".into());
    }
    Ok(reply)
}

impl Worker {
    fn method(&mut self, key: &Value) -> Result<Value, Failure> {
        let pipe = self.child.stdin.as_mut().ok_or("missing adapter input")?;
        let mut bytes = serde_json::to_vec(key)?;
        bytes.push(b'\n');
        pipe.write_all(&bytes)?;
        pipe.flush()?;
        verified(key, &self.replies.recv_timeout(Duration::from_secs(30))?)
    }
}

impl Analyzers {
    pub(crate) fn method_cfg(
        &mut self,
        root: &Path,
        inputs: &BTreeMap<String, String>,
        method: &Method,
    ) -> Value {
        // An unchanged SQLite snapshot can reopen without a running worker.
        // Establish the exact same snapshot via the normal batch protocol.
        if !self.workers.contains_key("Roslyn") {
            let one = BTreeSet::from([method.file.clone()]);
            if self.analyze(root, inputs, &one, &one).is_err() {
                return gap("snapshot_changed");
            }
        }
        let Some(worker) = self.workers.get_mut("Roslyn") else {
            return gap("adapter_unavailable");
        };
        if !self.cfg.enabled {
            return gap("method_cfg_unavailable");
        }
        if let Some((previous, reply)) = &self.cfg.last
            && previous == method
            && matches!(worker.child.try_wait(), Ok(None))
        {
            return reply.clone();
        }
        self.cfg.serial += 1;
        match worker.method(&request(method, self.cfg.serial)) {
            Ok(reply) => {
                if reply["status"] == "ok" {
                    self.cfg.last = Some((method.clone(), reply.clone()));
                }
                reply
            }
            Err(_) => {
                self.cfg.invalidate();
                self.workers.remove("Roslyn");
                gap("adapter_out_of_sync")
            }
        }
    }
}

fn gap(reason: &str) -> Value {
    json!({"status":"semantic_gap","reason":reason})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn semantic32_every_key_field_is_required() {
        let method = Method {
            generation: "g".into(),
            file: "src/a.cs".into(),
            sha256: "s".into(),
            symbol_id: "M:T.F".into(),
            span: [1, 24],
        };
        let key = request(&method, 4);
        let mut response = key.clone();
        response["status"] = json!("ambiguous");
        assert!(verified(&key, &serde_json::to_vec(&response).unwrap()).is_ok());
        for field in key.as_object().unwrap().keys() {
            let mut mixed = response.clone();
            mixed[field] = json!("incorrect");
            assert!(
                verified(&key, &serde_json::to_vec(&mixed).unwrap()).is_err(),
                "{field}"
            );
        }
        response["status"] = json!("ok");
        assert!(verified(&key, &serde_json::to_vec(&response).unwrap()).is_err());
    }

    #[test]
    fn semantic32_rejects_bad_graph_even_if_key_matches() {
        let key = json!({"op":"method_cfg","version":1,"id":1});
        let mut reply = key.clone();
        reply["status"] = json!("ok");
        reply["diagnostics"] = json!({"method_errors":0,"other_errors":0});
        reply["roslyn"] = json!("5.9");
        reply["regions"] = json!([{"id":0}]);
        let entry =
            json!({"id":4,"region":0,"kind":"Entry","fallthrough":{"kind":"Regular","to":7}});
        let exit = json!({"id":7,"region":0,"kind":"Exit"});
        for blocks in [
            json!([]),
            json!([entry]),
            json!([entry, entry, exit]),
            json!([entry,exit,{"id":3,"region":7}]),
        ] {
            reply["blocks"] = blocks;
            assert!(verified(&key, &serde_json::to_vec(&reply).unwrap()).is_err());
        }
        reply["blocks"] = json!([entry, exit]);
        assert!(verified(&key, &serde_json::to_vec(&reply).unwrap()).is_ok());
    }

    #[test]
    fn semantic32_legacy_worker_is_silent_and_old_reply_retires_it() -> Result<(), Failure> {
        let project = tempfile::tempdir()?;
        let child = Command::new(crate::node())
            .args(["-e", "process.stdin.resume()"])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()?;
        let (sender, replies) = mpsc::channel();
        let mut analyzers = Analyzers::default();
        analyzers
            .workers
            .insert("Roslyn", Worker { child, replies });
        let method = Method {
            generation: "active".into(),
            file: "src.cs".into(),
            sha256: "s".into(),
            symbol_id: "M:T.F".into(),
            span: [0, 25],
        };
        let inputs = BTreeMap::new();
        let legacy = Batch::decode(br#"{"typed_version":6,"facts":{},"symbols":{},"links":{}}"#)?;
        analyzers.cfg.enable(legacy.capabilities);
        assert_eq!(
            analyzers.method_cfg(project.path(), &inputs, &method)["reason"],
            "method_cfg_unavailable"
        );
        assert_eq!(analyzers.cfg.serial, 0);
        analyzers.cfg.enable(Capabilities {
            method_cfg: Some(1),
        });
        let mut stale = request(&method, 0);
        stale["status"] = json!("ambiguous");
        sender.send(serde_json::to_vec(&stale)?)?;
        assert_eq!(
            analyzers.method_cfg(project.path(), &inputs, &method)["reason"],
            "adapter_out_of_sync"
        );
        assert!(!analyzers.running("Roslyn"));
        assert!(analyzers.cfg.last.is_none());
        Ok(())
    }

    #[test]
    fn semantic32_legacy_or_future_capability_sends_no_cfg() {
        for version in [None, Some(0), Some(1), Some(2)] {
            let mut session = Session::default();
            session.enable(Capabilities {
                method_cfg: version,
            });
            assert_eq!(session.enabled, version == Some(1));
            session.invalidate();
            assert!(!session.enabled);
        }
    }
}
