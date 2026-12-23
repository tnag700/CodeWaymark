//! Resolve an unnamed action against the same indexed sources as a task
//! search. The optional control proof is read-only and never registers a flow.
use super::*;
use crate::report::Page;

struct Target {
    file: String,
    symbol: String,
    line: u32,
    action: Selector,
}

fn exit(root: &Path, candidate: &Value) -> std::result::Result<Target, &'static str> {
    let file = candidate["file"].as_str().ok_or("unsupported_exit")?;
    let path = root.join(file);
    if !file.ends_with(".cs") || !plain(root, &path) {
        return Err("unsupported_exit");
    }
    let source = fs::read_to_string(path).map_err(|_| "stale_action")?;
    let hash = candidate["sha256"].as_str().ok_or("stale_action")?;
    if digest(source.as_bytes()) != hash {
        return Err("stale_action");
    }
    exit_target(candidate, file, hash, &source).ok_or("unsupported_exit")
}

fn exit_target(candidate: &Value, file: &str, hash: &str, source: &str) -> Option<Target> {
    let branch = &candidate["branches"][0];
    let action = &branch["action"];
    let kind = action["kind"].as_str()?;
    if branch["ambiguous"] == true || !matches!(kind, "return" | "throw") {
        return None;
    }
    let start = usize::try_from(action["range"]["start_byte"].as_u64()?).ok()?;
    let prefix = source.get(..start)?.rsplit('\n').next()?;
    Some(Target {
        file: file.into(),
        symbol: candidate["from"].as_str()?.into(),
        line: candidate["declaration"].as_u64()?.try_into().ok()?,
        action: Selector {
            name: kind.into(),
            line: Some(action["line"].as_u64()?.try_into().ok()?),
            column: Some(prefix.encode_utf16().count() as u32 + 1),
            sha256: Some(hash.into()),
            enabled: None,
        },
    })
}

fn invocation(root: &Path, query: &str, name: &str) -> Result<Option<Target>> {
    let action = Selector {
        name: name.into(),
        line: None,
        column: None,
        sha256: None,
        enabled: None,
    };
    action.validate()?;
    let Some((_, expression)) = crate::search::words(name) else {
        return Ok(None);
    };
    let Some(db) = architecture::Index::reader(root)? else {
        return Ok(None);
    };
    let mut lookup = db.prepare(
        "SELECT p.path,f.content_hash FROM search_terms
         JOIN search_paths p ON p.id=search_terms.rowid JOIN files f ON f.path=p.path
         WHERE search_terms MATCH ?1 AND f.generated=0 AND f.language IN ('csharp','python')
         ORDER BY p.path LIMIT 33",
    )?;
    let files = lookup
        .query_map([expression], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    // A truncated posting list cannot establish that the site is unique.
    if files.len() > 32 {
        return Ok(None);
    }
    let query = query.replace("::", ".");
    let mut found = None;
    let mut best = 0;
    let mut tied = false;
    for (file, hash) in files {
        if is_test(&file) {
            continue;
        }
        let Some(card) = view::current(root, &file) else {
            return Ok(None);
        };
        let source = fs::read_to_string(root.join(&file))?;
        if card.sha256 != hash || digest(source.as_bytes()) != hash {
            return Ok(None);
        }
        let result = visit_sites(&card, &action, &source, |method, _| {
            let mut owners = card.symbols.iter().filter(|s| {
                matches!(s.kind.as_str(), "method" | "function") && belongs_to(method, s, &source)
            });
            let decl = owners
                .next()
                .filter(|_| owners.next().is_none())
                .ok_or("ambiguous")?;
            let Some(score) = crate::search::owner_score(&query, &decl.name) else {
                return Ok(());
            };
            if found.is_none() || score > best {
                best = score;
                tied = false;
                found = Some(Target {
                    file: file.clone(),
                    symbol: decl.name.clone(),
                    line: decl.line,
                    action: Selector {
                        sha256: Some(hash.clone()),
                        ..action.clone()
                    },
                });
            } else if score == best {
                tied = true;
            }
            Ok(())
        });
        if result.is_err() {
            return Ok(None);
        }
    }
    Ok(found.filter(|_| !tied))
}

pub(crate) fn search_control(
    root: &Path,
    generation: &str,
    query: &str,
    action: Option<&str>,
    candidate: Option<&Value>,
) -> Result<Value> {
    let target = match action {
        Some(name) => invocation(root, query, name)?.ok_or("unresolved_invocation"),
        None => candidate
            .ok_or("unsupported_exit")
            .and_then(|item| exit(root, item)),
    };
    let target = match target {
        Ok(target) => target,
        Err(reason) => return Ok(gap(reason)),
    };
    let q = ScenarioQuery {
        project_path: root.to_owned(),
        file: target.file,
        symbol: target.symbol,
        line: Some(target.line),
        action: Some(target.action),
        max_hops: Some(1),
        include_outcomes: Some(true),
        behavior_version: Some(2),
        include_inferred: None,
        observations: None,
        prepared: None,
        include_tests: None,
        page: Page::default(),
    };
    let Ok(Some(prepared)) = prepare(&q, &mut |method| request(root, method)) else {
        return Ok(gap("stale_action"));
    };
    let (pending, current) = architecture::publication(root)?;
    if pending || current.as_deref() != Some(generation) || prepared.generation != generation {
        return Ok(gap("changed_generation"));
    }
    let mut data = prepared.row.data;
    data["file"] = json!(q.file);
    Ok(data)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SOURCE: &str = "def restore(history, items):\n    queue = []\n    for item in items:\n        if item in history: continue\n        queue.append(item)\n    return queue\n";

    #[test]
    fn search33_exit_matches_utf16_after_unicode() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        let source = "class C {\nint F(bool b){ /* 💬 */ if (b) return 1; return 0; }}";
        fs::write(root.join("x.cs"), source)?;
        let item = json!({"file":"x.cs","from":"C::F","declaration":2,"sha256":digest(source.as_bytes()),
            "branches":[{"action":{"kind":"return","line":2,"range":{"start_byte":source.find("return").unwrap()}}}]});
        let target = exit(root, &item).unwrap();
        assert_eq!(
            target.action.column,
            Some("int F(bool b){ /* 💬 */ if (b) ".encode_utf16().count() as u32 + 1)
        );
        fs::write(root.join("x.cs"), source.replace("if (b)", "if (!b)"))?;
        let changed = search_control(root, "first", "F", None, Some(&item))?;
        assert_eq!(changed["reason"], "stale_action");
        assert!(changed.get("control_dependency_id").is_none());
        Ok(())
    }

    #[test]
    fn search33_qualified_action_requires_the_named_owner() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        let file = root.join("queues.py");
        let source = |owner: &str| {
            format!(
                "class {owner}:\n    {}",
                SOURCE.replace('\n', "\n    ").trim_end()
            )
        };
        fs::write(&file, source("Alpha"))?;
        let mut engine = index::Engine::open(root)?;
        engine.refresh(root, &Paths::new())?;
        let find = |query| invocation(root, query, "append");
        assert!(find("Other.restore queue")?.is_none());
        assert!(find("Other.flush queue")?.is_some());
        fs::write(&file, format!("{}\n{}\n", source("Alpha"), source("Beta")))?;
        engine.refresh(root, &Paths::from(["queues.py".into()]))?;
        assert!(find("restore")?.is_none());
        assert_eq!(find("Beta.restore and Other.flush")?.unwrap().line, 9);
        assert_eq!(find("Alpha::restore")?.unwrap().line, 2);
        Ok(())
    }

    #[test]
    fn search33_action_needs_one_current_invocation() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        let file = root.join("restore.py");
        fs::write(&file, SOURCE)?;
        fs::write(root.join("noise.py"), "# queue.append(item)\n")?;
        let mut engine = index::Engine::open(root)?;
        engine.refresh(root, &Paths::new())?;
        let generation = architecture::publication(root)?.1.unwrap();
        let ask = |key| search_control(root, key, "queue history", Some("append"), None);
        let answer = ask(&generation)?;
        assert_eq!(answer["status"], "ok", "{answer}");
        assert_eq!(answer["file"], "restore.py");
        assert_eq!(answer["condition"]["text"], "item in history");
        assert!(answer["control_dependency_id"].is_string());
        assert_eq!(ask("old")?["status"], "semantic_gap");
        fs::write(&file, SOURCE.replace("in history:", "not in history:"))?;
        assert_eq!(ask(&generation)?["status"], "semantic_gap");
        fs::write(&file, SOURCE)?;
        fs::write(root.join("other.py"), SOURCE)?;
        engine.refresh(root, &Paths::from(["other.py".into()]))?;
        let current = architecture::publication(root)?.1.unwrap();
        let conflict = ask(&current)?;
        assert_eq!(conflict["status"], "semantic_gap");
        assert!(conflict.get("control_dependency_id").is_none());
        Ok(())
    }
}
