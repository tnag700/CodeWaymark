use super::*;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(super) struct Generation {
    pub(super) slot: u8,
    pub(super) md_sha256: String,
    pub(super) json_sha256: String,
}

struct Pair {
    md: PathBuf,
    json: PathBuf,
}

impl Pair {
    fn locate(root: &Path, key: &str, slot: Option<u8>) -> Result<Self> {
        if key.len() != 32 || !key.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err("Invalid scenario id".into());
        }
        let base = match slot {
            Some(n @ 0..=1) => format!("{DIR}/generations/{key}/{n}"),
            None => format!("{DIR}/{key}"),
            _ => return Err("Invalid scenario generation".into()),
        };
        Ok(Self {
            md: path(root, &format!("{base}.md"))?,
            json: path(root, &format!("{base}.json"))?,
        })
    }

    fn matches(&self, generation: &Generation) -> bool {
        fs::read(&self.md).is_ok_and(|bytes| digest(&bytes) == generation.md_sha256)
            && fs::read(&self.json).is_ok_and(|bytes| digest(&bytes) == generation.json_sha256)
    }

    fn install(&self, markdown: &[u8], json: &[u8], current: Option<&Generation>) -> Result<()> {
        if !owned_markdown(&self.md) {
            return Err("Unowned scenario document".into());
        }
        // A missing Markdown marker leaves an orphan. Recover only a known JSON mirror.
        if !self.md.exists() && self.json.exists() {
            let hash = digest(&fs::read(&self.json)?);
            if hash != digest(json) && current.is_none_or(|g| g.json_sha256 != hash) {
                return Err("Unowned scenario JSON".into());
            }
        }
        let previous = fs::read(&self.md).ok();
        publish(&self.md, markdown)?;
        if let Err(error) = publish(&self.json, json) {
            // Keep existing readers on the old Markdown when the companion
            // write fails. The registry still points at the verified pair.
            if let Some(old) = previous
                && fs::read(&self.md).is_ok_and(|bytes| bytes == markdown)
            {
                publish(&self.md, &old)?;
            }
            return Err(error);
        }
        if fs::read(&self.md)? != markdown || fs::read(&self.json)? != json {
            return Err("Scenario publication verification failed".into());
        }
        Ok(())
    }
}

pub(super) fn intact(root: &Path, key: &str, current: &Generation) -> bool {
    [Some(current.slot), None]
        .into_iter()
        .all(|slot| Pair::locate(root, key, slot).is_ok_and(|pair| pair.matches(current)))
}

// The registry writer holds the scenario lock and commits the returned pointer.
pub(super) fn write(
    root: &Path,
    key: &str,
    current: Option<&Generation>,
    markdown: &[u8],
    json: &[u8],
) -> Result<Generation> {
    let mut next = Generation {
        slot: 0,
        md_sha256: digest(markdown),
        json_sha256: digest(json),
    };
    if let Some(active) = current {
        let pair = Pair::locate(root, key, Some(active.slot))?;
        next.slot = active.slot;
        if active == &next && pair.matches(active) {
            Pair::locate(root, key, None)?.install(markdown, json, current)?;
            return Ok(next);
        }
        next.slot = 1 - active.slot;
    }
    Pair::locate(root, key, Some(next.slot))?.install(markdown, json, None)?;
    Pair::locate(root, key, None)?.install(markdown, json, current)?;
    Ok(next)
}

#[cfg(test)]
mod tests {
    use super::*;
    const KEY: &str = "0123456789abcdef0123456789abcdef";

    #[test]
    fn failed_second_file_preserves_published_pair_and_retry_repairs_mirrors() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let old = format!("{MARKER}\nold");
        let new = format!("{MARKER}\nnew");
        let first = write(root, KEY, None, old.as_bytes(), b"{}")?;
        assert!(intact(root, KEY, &first));
        let base = root.join(DIR).join("generations").join(KEY);
        let obstacle = base.join("1.json");
        fs::write(base.join("1.md"), MARKER)?;
        fs::create_dir(&obstacle)?;
        let update = || write(root, KEY, Some(&first), new.as_bytes(), b"[]");
        assert!(update().is_err());
        assert!(intact(root, KEY, &first));
        fs::remove_dir(obstacle)?;
        let second = update()?;
        assert_eq!(second.slot, 1);
        fs::remove_file(base.join("1.md"))?;
        assert_eq!(update()?, second);
        assert!(intact(root, KEY, &second));
        assert_eq!(fs::read_to_string(base.join("0.md"))?, old);
        assert_eq!(fs::read(base.join("0.json"))?, b"{}");
        fs::remove_file(root.join(DIR).join(format!("{KEY}.json")))?;
        assert!(!intact(root, KEY, &second));
        assert_eq!(
            write(root, KEY, Some(&second), new.as_bytes(), b"[]")?,
            second
        );
        assert!(intact(root, KEY, &second));
        fs::remove_file(root.join(DIR).join(format!("{KEY}.md")))?;
        assert_eq!(
            write(root, KEY, Some(&second), new.as_bytes(), b"[]")?,
            second
        );
        assert!(intact(root, KEY, &second));
        fs::write(base.join("1.json"), b"broken")?;
        assert!(!intact(root, KEY, &second));
        let repaired = write(root, KEY, Some(&second), new.as_bytes(), b"[]")?;
        assert_eq!(repaired.slot, 0);
        assert!(intact(root, KEY, &repaired));
        Ok(())
    }

    #[test]
    fn semantics31_deletion_does_not_rebind_or_touch_an_independent_pair() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let code = "def check(n):\n    if n: return False\n    return True\n";
        for file in ["a.py", "b.py"] {
            fs::write(root.join(file), code)?;
        }
        let mut engine = index::Engine::open(root)?;
        engine.refresh(root, &Paths::new())?;
        let request = |file: &str, version: u8| {
            build(serde_json::from_value(
                serde_json::json!({"project_path":root,"symbol":"check",
                "file":file,"include_outcomes":true,"behavior_version":version}),
            )?)
        };
        let a = request("a.py", 2)?;
        let b = request("b.py", 2)?;
        let v1 = request("a.py", 1)?;
        assert_ne!(a["document"], v1["document"]);
        let read = |page: &Value| -> Result<Value> {
            let path = root
                .join(page["document"].as_str().unwrap())
                .with_extension("json");
            Ok(serde_json::from_slice(&fs::read(path)?)?)
        };
        let original = read(&a)?;
        let stable = read(&b)?;
        let refresh = |engine: &mut index::Engine| -> Result<()> {
            engine.refresh(root, &Paths::from(["a.py".into()]))?;
            let state = registry(root)?.1;
            assert_eq!(state.documents.len(), 3);
            for (id, spec) in &state.documents {
                assert!(!spec.pending && intact(root, id, spec.active.as_ref().unwrap()));
            }
            assert_eq!(stable, read(&b)?);
            Ok(())
        };
        fs::write(root.join("a.py"), code.replace("check", "renamed"))?;
        refresh(&mut engine)?;
        let stale = read(&a)?;
        assert_eq!(stale["stale"], true);
        assert_eq!(stale["rows"], serde_json::json!([]));
        assert_eq!(
            stale["incomplete_reasons"]["analysis"],
            serde_json::json!(["stale_binding"])
        );
        assert_eq!(read(&v1)?["stale"], true);
        fs::write(root.join("a.py"), format!("{code}{code}"))?;
        refresh(&mut engine)?;
        assert_eq!(read(&a)?["candidates"], serde_json::json!([1, 4]));
        assert!(request("a.py", 2).is_err());
        fs::write(root.join("a.py"), code)?;
        refresh(&mut engine)?;
        assert_eq!(read(&a)?, original);
        let outline = fs::read_to_string(root.join(OUTLINE))?;
        assert_eq!(outline.matches("формат 2").count(), 2, "{outline}");
        Ok(())
    }

    #[test]
    fn rejects_manual_files_and_unsafe_keys() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let initial = write(root, KEY, None, MARKER.as_bytes(), b"{}")?;
        let md = root.join(DIR).join(format!("{KEY}.md"));
        fs::write(&md, "manual")?;
        assert!(write(root, KEY, Some(&initial), MARKER.as_bytes(), b"{}").is_err());
        assert_eq!(fs::read_to_string(md)?, "manual");
        assert!(write(root, "../bad", None, MARKER.as_bytes(), b"{}").is_err());
        Ok(())
    }
}
