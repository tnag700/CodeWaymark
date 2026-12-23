use super::*;
#[derive(Deserialize, schemars::JsonSchema)]
pub(crate) struct Route {
    /// Trusted absolute project root.
    pub project_path: PathBuf,
    /// Project-relative starting file.
    pub(super) file: String,
    /// Starting function or method. Use its qualified name to disambiguate.
    pub(super) symbol: String,
    /// One-based definition line to select an overload.
    pub(super) line: Option<u32>,
    /// Maximum transitions from 1 to 6. Defaults to 3.
    pub(super) max_hops: Option<u8>,
    /// Only show paths ending in this project-relative file.
    pub(super) target_file: Option<String>,
    /// Only show paths to this exact identifier or qualified name.
    pub(super) target_symbol: Option<String>,
    /// Include inferred dispatch, queues, subscriptions and transport links.
    pub(super) include_inferred: Option<bool>,
    /// Include inferred return receivers and exception handlers as terminal steps.
    pub(super) include_outcomes: Option<bool>,
    /// Include paths crossing test files.
    pub(super) include_tests: Option<bool>,
    #[serde(flatten)]
    pub(super) page: Page,
}
impl Route {
    pub(crate) fn validate(&self) -> std::result::Result<(), String> {
        for file in std::iter::once(&self.file).chain(self.target_file.as_ref()) {
            if file.trim().is_empty()
                || file.contains(':')
                || !Path::new(file)
                    .components()
                    .all(|c| matches!(c, Component::Normal(_)))
            {
                return Err("Укажите файл относительно корня проекта.".into());
            }
        }
        if self.symbol.trim().is_empty()
            || self
                .target_symbol
                .as_ref()
                .is_some_and(|s| s.trim().is_empty())
            || !(1..=6).contains(&self.max_hops.unwrap_or(3))
        {
            return Err("Укажите символ и max_hops от 1 до 6.".into());
        }
        Ok(())
    }
}
// A vertex is identified by its containing source and declaration, not just
// a spelling. A queue consumer starts at the read, not at method entry.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct Method {
    pub(super) file: String,
    pub(super) name: String,
    pub(super) line: u32,
    end: u32,
}

impl Method {
    pub(super) fn accepts(&self, name: &str, line: u32) -> bool {
        (self.line..=self.end).contains(&line)
            && (self.name == name || view::short(&self.name) == name)
    }

    fn matches(&self, q: &Route) -> bool {
        q.target_file
            .as_ref()
            .is_none_or(|file| file.replace('\\', "/") == self.file)
            && q.target_symbol
                .as_ref()
                .is_none_or(|name| name == &self.name || name == view::short(&self.name))
    }
}

pub(super) fn method(card: &Card, name: &str, at: Option<u32>, inside: bool) -> Option<Method> {
    let mut candidates = card.symbols.iter().filter(|s| {
        matches!(s.kind.as_str(), "function" | "method" | "constructor")
            && (s.name == name || view::short(&s.name) == name)
            && at.is_none_or(|n| s.line == n || (inside && (s.line..=s.end).contains(&n)))
    });
    let s = candidates.next()?;
    candidates.next().is_none().then(|| Method {
        file: card.path.clone(),
        name: s.name.clone(),
        line: s.line,
        end: s.end.max(s.line),
    })
}

fn implementation(caller: &Card, target: &Card, edge: &Row) -> Option<Method> {
    let span: [u32; 2] = serde_json::from_value(edge.data["span"].clone()).ok()?;
    let mut matching = caller.facts.iter().filter(|f| {
        f.kind == "call"
            && f.span == Some(span)
            && f.target_file == target.path
            && !f.implementation_id.is_empty()
    });
    let site = matching.next()?;
    if matching.next().is_some() {
        return None;
    }
    let body = target
        .symbols
        .iter()
        .find(|s| s.symbol_id == site.implementation_id)?;
    method(target, &body.name, Some(body.line), false)
}

pub(super) fn step(edge: &Row, dest: &str) -> Value {
    let target = edge.to.as_ref().unwrap();
    let mut item = json!({"kind":edge.kind,"file":edge.file,"line":edge.line,
        "from":edge.data["from"],"provenance":edge.provenance,
        "to":{"file":target.file,"line":target.line,"symbol":dest}});
    for field in [
        "declaration",
        "to_declaration",
        "subscription",
        "handler",
        "constant",
        "result",
        "returned",
        "exception",
        "via",
        "interface_file",
        "interface_line",
        "alternatives",
        "channel",
        "verb",
        "response_candidate",
        "terminal",
        "value",
        "bindings",
        "callback",
    ] {
        let v = &edge.data[field];
        if !v.is_null() && !v.as_array().is_some_and(Vec::is_empty) {
            item[field] = v.clone();
        }
    }
    item
}

pub(crate) fn trace(q: Route) -> std::result::Result<Value, String> {
    q.validate()?;
    let root = &q.project_path;
    let file = q.file.replace('\\', "/");
    let depth = q.max_hops.unwrap_or(3);
    let inferred = q.include_inferred.unwrap_or(false);
    let tests = q.include_tests.unwrap_or(false);
    let index = Index::load(root).map_err(|e| e.to_string())?;
    let mut report = Report::default();
    let graph = Snapshot::new(&index, root, tests, &mut report)?;
    walk(&q, &graph, &mut report, None)?;
    let key = json!([
        "trace_flow",
        file,
        q.symbol,
        q.line,
        q.target_file,
        q.target_symbol,
        depth,
        tests,
        inferred,
        q.include_outcomes.unwrap_or(false),
        graph.fingerprint()
    ])
    .to_string();
    let revision = crate::maps::revision(root, None).0;
    report.page_verified(root, &key, &q.page, revision.as_deref(), &graph.verified)
}

// Both queries use the same overload resolution, queue boundaries and limits.
pub(super) fn walk(
    q: &Route,
    graph: &Snapshot<'_>,
    report: &mut Report,
    mut flow: Option<&mut scenarios::Flow>,
) -> std::result::Result<(), String> {
    let root = &q.project_path;
    let file = q.file.replace('\\', "/");
    let depth = q.max_hops.unwrap_or(3);
    let inferred = q.include_inferred.unwrap_or(false);
    let tests = q.include_tests.unwrap_or(false);
    let mut cards = BTreeMap::new();
    let mut source = |name: &str| {
        let entry = graph.files.get(name)?;
        if let Some(card) = cards.get(name) {
            return Some(Arc::clone(card));
        }
        let card = view::current(root, name)?;
        if card.sha256 != entry.sha {
            return None;
        }
        cards.insert(name.to_owned(), card.clone());
        Some(card)
    };
    let start =
        source(&file).ok_or("Нет актуальной карточки. Для тестов включите include_tests.")?;
    let first = method(&start, &q.symbol, q.line, false).ok_or(
        "Укажите единственное объявление функции или метода, при необходимости уточните line.",
    )?;
    let mut extra = BTreeMap::<_, Vec<_>>::new();
    let outcomes = q.include_outcomes.unwrap_or(false);
    if inferred || outcomes {
        let mut transfers = if inferred {
            graph.transfers("", "all")
        } else {
            Report::default()
        };
        if outcomes {
            outcomes::connect(graph, "", "all", &mut transfers);
        }
        report.incomplete |= transfers.incomplete;
        report.notes.extend(transfers.notes);
        for row in transfers.rows {
            if row.data["registration"] == true {
                continue;
            }
            extra.entry(row.file.clone()).or_default().push(row);
        }
    }
    // At a nested call, only return through sites reached from this entry.
    let mut sites = BTreeSet::new();
    let mut pending = Vec::new();
    let mut reached = BTreeSet::from([first.clone()]);
    let mut expanded = BTreeMap::from([(first.clone(), 0)]);
    let mut queue = VecDeque::from([(first, 0, 0, Vec::<Value>::new(), false)]);
    'search: while let Some((origin, after, distance, path, uncertain)) = queue.pop_front() {
        callbacks::diagnose(
            report,
            &origin.file,
            graph.files[origin.file.as_str()],
            Some(&origin),
            if flow.is_some() { "all" } else { "call" },
        );
        let links = graph.files[origin.file.as_str()]
            .links
            .iter()
            .filter(|l| {
                l.kind == "calls"
                    && l.line >= after
                    && origin.accepts(&l.from, l.line)
                    && l.current(graph)
            })
            .map(|l| l.row("call", &origin.file));
        let inferred_edges = extra
            .get(&origin.file)
            .into_iter()
            .flatten()
            .filter(|row| {
                row.line >= after
                    && row.data["from"]
                        .as_str()
                        .is_some_and(|name| origin.accepts(name, row.line))
            })
            .cloned();
        let mut edges = links.chain(inferred_edges).peekable();
        if let Some(flow) = &mut flow {
            let visit = scenarios::Visit {
                method: &origin,
                after,
                depth: distance,
                uncertain,
                outgoing: edges.peek().is_some(),
            };
            let card = source(&origin.file).unwrap();
            flow.effects(&visit, &card, graph, report);
            if outcomes {
                flow.rule(&visit, &card, graph, report, &mut source);
            }
            if flow.full(report) {
                break;
            }
            if distance == depth {
                continue;
            }
        }
        for mut edge in edges {
            let Some(to) = &edge.to else { continue };
            if !tests && is_test(&to.file) {
                continue;
            }
            let Some(name) = edge.data["to"].as_str() else {
                continue;
            };
            let channel = matches!(edge.kind.as_str(), "queue" | "event");
            let outcome = matches!(edge.kind.as_str(), "return" | "exception");
            if outcome && distance > 0 {
                // A nested outcome only goes back to a visited caller, so it
                // cannot add a shortest path. A wrapper may still be queued.
                if flow.is_some() {
                    edge.depth = distance + 1;
                    pending.push(edge);
                }
                continue;
            }
            let terminal = edge.data["terminal"] == true;
            let Some(mut next) = source(&to.file).and_then(|card| {
                if terminal && !outcome && edge.kind != "event" {
                    // This location records a callback, not its enclosing function.
                    Some(Method {
                        file: card.path.clone(),
                        name: name.into(),
                        line: to.line,
                        end: to.line,
                    })
                } else {
                    // A subscription without a resolved handler still refers to
                    // its owner. A direct path may later expand that same method.
                    method(&card, name, Some(to.line), channel || outcome)
                }
            }) else {
                report.incomplete = true;
                continue;
            };
            if outcomes && flow.is_some() && edge.kind == "call" {
                sites.insert((origin.file.clone(), origin.line, edge.line));
                // Keep the selected signature on the edge but walk the unique body.
                if edge.provenance == "TypeScript"
                    && let Some(caller) = source(&origin.file)
                    && let Some(target) = source(&to.file)
                    && let Some(body) = implementation(&caller, &target, &edge)
                {
                    next = body;
                    edge.data["implementation_line"] = json!(next.line);
                }
            }
            edge.data["declaration"] = json!(origin.line);
            if edge.kind == "http"
                && terminal
                && graph.registrations_ready
                && let Some(candidate) = transports::response_candidate(root, graph, &edge)
            {
                edge.data["response_candidate"] = candidate;
            }
            if !terminal || outcome {
                edge.data["to_declaration"] = json!(next.line);
            }
            let first_visit = reached.insert(next.clone());
            let start = if channel { to.line } else { 0 };
            let expand = !terminal
                && (edge.kind != "event" || edge.data["handler"].is_object())
                && expanded.get(&next).is_none_or(|&line| start < line);
            if reached.len() > 513 {
                report.incomplete = true;
                report
                    .notes
                    .push("Показано до 512 достижимых методов. Уменьшите max_hops.".into());
                break 'search;
            }
            let uncertain = uncertain || edge.provenance == "inferred";
            let hops = distance + 1;
            if let Some(flow) = &mut flow {
                edge.depth = hops;
                edge.data["from"] = json!(origin.name);
                edge.data["to"] = json!(next.name);
                if uncertain {
                    edge.provenance = "inferred".into();
                }
                report.rows.push(edge);
                if flow.full(report) {
                    break 'search;
                }
                if expand {
                    expanded.insert(next.clone(), start);
                    queue.push_back((next, start, hops, Vec::new(), uncertain));
                }
                continue;
            }
            if !first_visit && !expand {
                continue;
            }
            let mut steps = path.clone();
            steps.push(step(&edge, &next.name));
            if first_visit && next.matches(q) {
                let label = std::iter::once(q.symbol.as_str())
                    .chain(
                        steps
                            .iter()
                            .filter_map(|s| s["to"]["symbol"].as_str())
                            .map(view::short),
                    )
                    .collect::<Vec<_>>()
                    .join(" → ");
                report.rows.push(
                    Row::new(
                        "path",
                        &file,
                        steps[0]["line"].as_u64().unwrap() as u32,
                        label,
                        if uncertain { "inferred" } else { "indexed" },
                        hops,
                    )
                    .to(&next.file, to.line)
                    .data(json!({"steps":steps})),
                );
            }
            // Registration is evidence of a subscription, not a call into
            // the rest of the method that created the subscription.
            if hops < depth && expand {
                expanded.insert(next.clone(), start);
                queue.push_back((next, start, hops, steps, uncertain));
            }
        }
    }
    if let Some(flow) = flow {
        for edge in pending {
            let to = edge.to.as_ref().unwrap();
            let reached_caller = if let Some(via) = edge.data["via"].as_array() {
                via.iter().all(|v| {
                    sites.contains(&(
                        v["file"].as_str().unwrap().to_owned(),
                        v["declaration"].as_u64().unwrap() as u32,
                        v["line"].as_u64().unwrap() as u32,
                    ))
                })
            } else {
                sites.contains(&(
                    to.file.clone(),
                    edge.data["to_declaration"].as_u64().unwrap() as u32,
                    to.line,
                ))
            };
            if reached_caller {
                report.rows.push(edge);
                if flow.full(report) {
                    break;
                }
            }
        }
    }
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn event_routes_through_the_callback_and_keeps_registration_evidence() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let src = "class S {\n start(data) {\n this.bus.emit('key', data);\n }\n bind() {\n this.bus.on('key', this.handle);\n this.other();\n }\n handle(data) {\n this.finish();\n }\n finish() {}\n other() {}\n}\n";
        fs::write(root.join("service.js"), src)?;
        index::Engine::open(root)?.refresh(root, &Paths::new())?;
        let page = query(
            root,
            json!({"file":"service.js","symbol":"start","include_inferred":true}),
        )?;
        let paths = page["rows"].as_array().unwrap();
        let end = paths
            .iter()
            .find(|r| r["label"].as_str().unwrap().ends_with("finish"));
        let steps = &end.unwrap_or_else(|| panic!("{page}"))["data"]["steps"];
        assert_eq!(steps[0]["subscription"]["line"], 6);
        assert_eq!(steps[0]["handler"]["line"], 9);
        assert_eq!(steps[0]["to_declaration"], 9);
        assert_eq!(steps[1]["declaration"], 9);
        assert!(
            !paths
                .iter()
                .any(|r| r["label"].as_str().unwrap().contains("other"))
        );
        assert_eq!(
            query(root, json!({"file":"service.js","symbol":"start"}))?["total"],
            0
        );
        Ok(())
    }

    #[test]
    fn forwarded_result_keeps_reached_sites_and_stops_after_three_calls() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let file = "shop.py";
        fs::write(
            root.join(file),
            "def price():\n    return 3\ndef quote():\n    return price()\ndef wrap():\n    return quote()\ndef deeper():\n    return wrap()\ndef pay():\n    total = wrap()\ndef other():\n    amount = quote()\ndef far():\n    excess = deeper()\n",
        )?;
        index::Engine::open(root)?.refresh(root, &Paths::new())?;
        let page = query(
            root,
            json!({"file":file,"symbol":"price","include_outcomes":true}),
        )?;
        assert_eq!(page["total"], 2, "{page}");
        let mut steps = page["rows"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| &r["data"]["steps"][0]);
        let step = steps.clone().find(|s| s["result"] == "total").unwrap();
        assert_eq!(step["via"][2]["line"], 10);
        assert_eq!(step["terminal"], true);
        assert!(steps.any(|s| s["result"] == "amount"));
        let q = serde_json::from_value(json!({"project_path":root,"file":file,"symbol":"pay",
            "max_hops":4,"include_outcomes":true}))?;
        let rows = scenarios::document(&q)?.rows;
        let mut results = rows
            .iter()
            .filter(|r| r["kind"] == "return" && r["line"] == 2 && r["to"].is_object());
        assert_eq!(results.next().unwrap()["data"]["result"], "total");
        assert!(results.next().is_none(), "{rows:?}");
        Ok(())
    }

    #[test]
    fn forwarded_result_is_independent_of_call_order() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let file = "shop.py";
        fs::write(
            root.join(file),
            "def price():\n    return 3\ndef quote():\n    return price()\ndef first():\n    price()\n    total = quote()\ndef last():\n    total = quote()\n    price()\n",
        )?;
        index::Engine::open(root)?.refresh(root, &Paths::new())?;
        for (symbol, line) in [("first", 7), ("last", 9)] {
            let q =
                serde_json::from_value(json!({"project_path":root,"file":file,"symbol":symbol,
                "max_hops":3,"include_outcomes":true}))?;
            let rows = scenarios::document(&q)?.rows;
            let results = rows
                .iter()
                .filter(|r| r["kind"] == "return" && r["line"] == 2 && r["to"].is_object())
                .collect::<Vec<_>>();
            assert_eq!(results.len(), 1, "{symbol} {rows:?}");
            assert_eq!(results[0]["to"]["line"], line);
            assert_eq!(results[0]["data"]["result"], "total");
        }
        Ok(())
    }

    #[test]
    fn outcome_edges_cannot_jump_to_an_unrelated_caller() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        fs::write(
            root.join("testcase.py"),
            "def price():\n    return 3\ndef pay():\n    total = price()\ndef show():\n    amount = price()\n",
        )?;
        index::Engine::open(root)?.refresh(root, &Paths::new())?;
        let build = |enabled: bool| -> Result<_> {
            let q = serde_json::from_value(
                json!({"project_path":root,"file":"testcase.py","symbol":"pay","include_outcomes":enabled}),
            )?;
            Ok(scenarios::document(&q)?
                .rows
                .into_iter()
                .filter(|r| r["kind"] == "return" && r["to"].is_object())
                .collect::<Vec<_>>())
        };
        assert!(build(false)?.is_empty());
        let results = build(true)?;
        assert_eq!(results.len(), 1, "{results:?}");
        assert_eq!(results[0]["data"]["result"], "total");
        let paths = query(
            root,
            json!({"file":"testcase.py","symbol":"price","include_outcomes":true}),
        )?;
        assert_eq!(paths["total"], 2);
        Ok(())
    }

    #[test]
    fn subscription_or_queue_does_not_hide_a_second_direct_path() -> Result<()> {
        for (send, receive) in [
            ("this.bus.emit('key', data)", "this.bus.on('key', cb)"),
            ("this.bus.enqueue(data)", "this.bus.dequeue()"),
        ] {
            let dir = tempfile::tempdir()?;
            let root = dir.path();
            let src =
                format!("start()\n{send}\nvia()\nload()\nbind()\ndone()\n{receive}\nfinish()");
            fs::write(root.join("service.ts"), &src)?;
            let symbols:Vec<_>=[("start",1,3),("via",4,4),("bind",5,7),("done",8,8)].iter()
                .map(|(name,line,end)|json!({"kind":"method","name":format!("S::{name}"),"line":line,"end":end})).collect();
            let edges:Vec<_>=[("start",1,3,"via",4),("via",4,4,"bind",5),("bind",5,6,"done",8)].iter()
                .map(|(from,def,line,to,dest)|json!({"kind":"calls","line":line,"provenance":"indexed",
                 "arguments":"","result":"","from":{"file":"service.ts","name":format!("S::{from}"),"line":def},
                 "to":{"file":"service.ts","name":format!("S::{to}"),"line":dest}})).collect();
            let raw = json!({"schema":SCHEMA,"sha256":digest(src.as_bytes()),"path":"service.ts","lines":8,
              "analyzer":"Tree-sitter","language":"typescript","symbols":symbols,"edges":edges});
            publish(
                &artifact(root, "service.ts", "json"),
                raw.to_string().as_bytes(),
            )?;
            let mut index = Index::default();
            index.remember(root, &serde_json::from_value(raw)?);
            index.save(root)?;
            let page = query(
                root,
                json!({"file":"service.ts","symbol":"start","include_inferred":true}),
            )?;
            let rows = page["rows"].as_array().unwrap();
            assert!(
                rows.iter()
                    .any(|r| r["provenance"] == "inferred" && r["depth"] == 1),
                "{page}"
            );
            assert!(
                rows.iter()
                    .any(|r| r["provenance"] == "indexed" && r["depth"] == 3),
                "{page}"
            );
            assert_eq!(rows.len(), 3, "{page}");
            if receive.contains("dequeue") {
                let q = serde_json::from_value(
                    json!({"project_path":root,"file":"service.ts","symbol":"start","include_inferred":true,"include_outcomes":true}),
                )?;
                let scenarios::Document {
                    rows: steps,
                    incomplete,
                    ..
                } = scenarios::document(&q)?;
                assert!(
                    incomplete
                        && steps
                            .iter()
                            .any(|r| r["kind"] == "rule_gap" && r["line"] == 7),
                    "{steps:?}"
                );
            }
        }
        Ok(())
    }

    fn project(root: &Path) -> Result<()> {
        let mut index = Index::default();
        for (file, owner, target, name) in [
            ("ui/run.py", "run", "db/api.py", "load"),
            ("db/api.py", "load", "db/disk.py", "read"),
            ("db/disk.py", "read", "ui/run.py", "run"),
        ] {
            let src = format!("def {owner}():\n    return {name}()\n");
            fs::create_dir_all(root.join(file).parent().unwrap())?;
            fs::write(root.join(file), &src)?;
            let raw = json!({"schema":SCHEMA,"sha256":digest(src.as_bytes()),"path":file,
                "language":"python","analyzer":"Tree-sitter","lines":2,
                "symbols":[{"kind":"function","name":owner,"line":1,"end":2}],
                "edges":[{"kind":"calls","from":{"file":file,"name":owner,"line":1},
                   "to":{"file":target,"name":name,"line":1},"line":2,"arguments":"","result":"","provenance":"indexed"}]});
            publish(&artifact(root, file, "json"), raw.to_string().as_bytes())?;
            index.remember(root, &serde_json::from_value(raw)?);
        }
        index.save(root)
    }
    fn query(root: &Path, extra: Value) -> Result<Value> {
        let mut args = json!({"project_path":root,"file":"ui/run.py","symbol":"run"});
        args.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        Ok(trace(serde_json::from_value(args)?)?)
    }
    #[test]
    fn paths_cross_modules_with_evidence_and_stop_at_cycles() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        project(root)?;
        crate::report::FINGERPRINT_READS.set(0);
        let paths = query(root, json!({"max_hops":6}))?;
        assert_eq!(paths["total"], 2, "{paths}");
        assert_eq!(crate::report::FINGERPRINT_READS.get(), 0);
        let target = query(
            root,
            json!({"target_symbol":"read","target_file":"db/disk.py"}),
        )?;
        let row = &target["rows"][0];
        assert_eq!(row["depth"], 2);
        assert_eq!(row["data"]["steps"][0]["to"]["file"], "db/api.py");
        assert_eq!(row["data"]["steps"][1]["line"], 2);
        assert_eq!(row["to"]["file"], "db/disk.py");
        assert_eq!(
            query(root, json!({"target_symbol":"read","max_hops":1}))?["total"],
            0
        );
        let cursor = query(root, json!({"page_size":1}))?["next_cursor"].clone();
        assert!(cursor.is_string());
        assert!(
            query(
                root,
                json!({"target_symbol":"read","cursor":cursor.clone()})
            )
            .is_err()
        );
        fs::write(root.join("db/api.py"), "changed")?;
        assert!(query(root, json!({"cursor":cursor})).is_err());
        let stale = query(root, json!({}))?;
        assert_eq!(stale["total"], 0);
        assert_eq!(stale["incomplete"], true);
        Ok(())
    }
}
