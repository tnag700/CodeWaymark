use super::*;

// Search only when a directed OTLP pair has no direct static explanation.
// Work is shared across the request. A truncated search cannot prove uniqueness.
struct Search<'a> {
    root: &'a Path,
    graph: &'a Snapshot<'a>,
    clean: &'a Option<Paths>,
    cards: BTreeMap<String, Arc<Card>>,
    remaining: usize,
}

enum Issue {
    Stale,
    Limit,
    Ambiguous,
}

fn enclosing(card: &Card, line: u32) -> Option<routes::Method> {
    let symbol = &card.symbols[observed::owner(card, line)?];
    routes::method(card, &symbol.name, Some(symbol.line), false)
}

impl Search<'_> {
    fn card(&mut self, file: &str) -> std::result::Result<Arc<Card>, Issue> {
        if let Some(card) = self.cards.get(file) {
            return Ok(card.clone());
        }
        if self.cards.len() >= 512 {
            return Err(Issue::Limit);
        }
        let entry = self.graph.files.get(file).ok_or(Issue::Stale)?;
        if self.clean.as_ref().is_some_and(|s| !s.contains(file)) {
            return Err(Issue::Stale);
        }
        let card = view::current(self.root, file)
            .filter(|c| c.sha256 == entry.sha)
            .ok_or(Issue::Stale)?;
        self.cards.insert(file.to_owned(), card.clone());
        Ok(card)
    }

    fn shortest(&mut self, row: &Row) -> std::result::Result<Option<Value>, Issue> {
        let Some(to) = &row.to else { return Ok(None) };
        let from_card = self.card(&row.file)?;
        let to_card = self.card(&to.file)?;
        let (Some(first), Some(target)) = (
            enclosing(&from_card, row.line),
            enclosing(&to_card, to.line),
        ) else {
            return Ok(None);
        };
        if first == target {
            return Ok(None);
        }
        let mut layer = vec![(first.clone(), Vec::<&Link>::new())];
        for depth in 1..=3 {
            let mut next = Vec::new();
            let mut found = None;
            for (method, path) in layer {
                let card = self.card(&method.file)?;
                let links = &self.graph.files[method.file.as_str()].links;
                self.remaining = self
                    .remaining
                    .checked_sub(links.len())
                    .ok_or(Issue::Limit)?;
                for link in links {
                    if link.kind != "calls"
                        || !link.current(self.graph)
                        || !method.accepts(&link.from, link.line)
                        || !self.graph.files.contains_key(link.to.file.as_str())
                        || (depth == 3
                            && (link.to.file != target.file || link.to.line != target.line))
                        || !observed::owner(&card, link.line).is_some_and(|i| {
                            card.symbols[i].line == method.line
                                && card.symbols[i].name == method.name
                        })
                    {
                        continue;
                    }
                    let destination = self.card(&link.to.file)?;
                    let Some(callee) =
                        routes::method(&destination, &link.to.name, Some(link.to.line), false)
                    else {
                        continue;
                    };
                    if callee == method || callee == first {
                        continue;
                    }
                    let mut steps = path.clone();
                    steps.push(link);
                    if callee == target {
                        if depth == 1 {
                            return Ok(None);
                        }
                        if found.replace(steps).is_some() {
                            return Err(Issue::Ambiguous);
                        }
                    } else if depth < 3 {
                        if next.len() >= 512 {
                            return Err(Issue::Limit);
                        }
                        next.push((callee, steps));
                    }
                }
            }
            if let Some(path) = found {
                let mut file = &first.file;
                let steps: Vec<_> = path.iter().map(|link| {
                    let step = json!({"file":file,"line":link.line,"kind":"call","provenance":link.provenance,
                        "to":{"file":link.to.file,"line":link.to.line}});
                    file = &link.to.file;
                    step
                }).collect();
                return Ok(Some(json!({"level":"path","steps":steps,
                    "reason":"Найден единственный кратчайший путь вызовов. Промежуточные шаги выведены из кода."})));
            }
            layer = next;
        }
        Ok(None)
    }
}

pub(super) fn refine(
    root: &Path,
    graph: &Snapshot,
    clean: &Option<Paths>,
    trace: &mut Report,
    incomplete: bool,
) {
    if incomplete {
        return;
    }
    let mut search = Search {
        root,
        graph,
        clean,
        cards: BTreeMap::new(),
        remaining: 100_000,
    };
    for row in &mut trace.rows {
        if row.data["static_match"]["level"] != "none" {
            continue;
        }
        row.data["static_match"] = match search.shortest(row) {
            Ok(Some(result)) => result,
            Ok(None) => continue,
            Err(Issue::Ambiguous) => {
                json!({"level":"ambiguous","reason":"Несколько кратчайших путей вызовов одинаковой длины."})
            }
            Err(issue) => {
                trace.incomplete = true;
                let reason = if matches!(issue, Issue::Limit) {
                    "Исчерпан лимит поиска путей вызовов."
                } else {
                    "Один из файлов пути изменён, недоступен или не входит в ревизию."
                };
                json!({"level":"unavailable","reason":reason})
            }
        };
    }
    observed::summarize(trace);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn project(root: &Path) -> Result<Index> {
        let mut index = Index::default();
        for (name, children) in [
            ("start", &["middle", "other"][..]),
            ("other", &["middle"]),
            ("middle", &["last", "start"]),
            ("last", &["end"]),
            ("end", &[]),
        ] {
            let file = format!("{name}.py");
            let body = format!("def {name}():\n    a()\n    b()\n");
            fs::write(root.join(&file), &body)?;
            let edges: Vec<_> = children
                .iter()
                .enumerate()
                .map(|(i, dest)| {
                    json!({
                        "kind":"calls","line":i+2,"provenance":"indexed",
                        "from":{"name":name,"file":file,"line":1},
                        "to":{"name":dest,"file":format!("{dest}.py"),"line":1},
                        "arguments":"private","result":"private"
                    })
                })
                .collect();
            let raw = json!({"schema":SCHEMA,"sha256":digest(body.as_bytes()),"path":file,
                "language":"python","lines":3,"edges":edges,
                "symbols":[{"kind":"function","name":name,"line":1,"end":3}]});
            publish(&artifact(root, &file, "json"), raw.to_string().as_bytes())?;
            index.remember(root, &serde_json::from_value(raw)?);
        }
        Ok(index)
    }

    fn check(root: &Path, index: &Index, clean: Option<Paths>, dest: &str) -> Report {
        let graph = Snapshot {
            registrations_ready: true,
            files: index.files.iter().map(|(k, v)| (k.as_str(), v)).collect(),
            verified: BTreeMap::new(),
        };
        let mut trace = Report::default();
        trace.rows.push(
            Row::new("link", "start.py", 1, String::new(), "observed", 1)
                .to(dest, 3)
                .data(json!({"static_match":{"level":"none"}})),
        );
        refine(root, &graph, &clean, &mut trace, false);
        trace
    }

    #[test]
    fn resolves_only_the_unique_shortest_path_without_copying_payloads() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let mut index = project(root)?;
        for (dest, hops) in [("last.py", 2), ("end.py", 3)] {
            let trace = check(root, &index, None, dest);
            let result = &trace.rows[0].data["static_match"];
            assert_eq!(result["level"], "path");
            assert!(result["reason"].is_string());
            assert_eq!(result["steps"].as_array().unwrap().len(), hops);
            assert_eq!(
                result["steps"][0],
                json!({"kind":"call","file":"start.py","line":2,
                "provenance":"indexed","to":{"file":"middle.py","line":1}})
            );
            assert!(!result.to_string().contains("private"));
            assert!(trace.notes.iter().any(|s| s.contains("\"path\":1")));
        }
        // Both start→middle→last and start→other→last explain the same spans.
        index.files.get_mut("other.py").unwrap().links[0].to = Endpoint {
            file: "last.py".into(),
            name: "last".into(),
            line: 1,
        };
        let ambiguous = check(root, &index, None, "end.py");
        assert_eq!(ambiguous.rows[0].data["static_match"]["level"], "ambiguous");
        Ok(())
    }

    #[test]
    fn truncated_search_never_claims_uniqueness() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let mut index = project(root)?;
        let entry = index.files.get_mut("start.py").unwrap();
        let alternative = serde_json::to_value(&entry.links[1])?;
        for _ in 0..512 {
            entry
                .links
                .push(serde_json::from_value(alternative.clone())?);
        }
        let trace = check(root, &index, None, "last.py");
        let result = &trace.rows[0].data["static_match"];
        assert!(trace.incomplete);
        assert_eq!(result["level"], "unavailable");
        assert!(result["reason"].as_str().unwrap().contains("лимит"));
        assert!(result["steps"].is_null());
        Ok(())
    }

    #[test]
    fn rejects_dirty_or_outdated_intermediates() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let index = project(root)?;
        let clean = index
            .files
            .keys()
            .filter(|k| *k != "middle.py")
            .cloned()
            .collect();
        let dirty = check(root, &index, Some(clean), "last.py");
        fs::write(root.join("middle.py"), "changed")?;
        for trace in [dirty, check(root, &index, None, "last.py")] {
            assert_eq!(trace.rows[0].data["static_match"]["level"], "unavailable");
            assert!(trace.incomplete);
        }
        Ok(())
    }
}
