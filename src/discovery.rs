//! Discover candidate entry-to-effect paths in the published snapshot.
use super::*;
#[path = "catalog.rs"]
pub(in crate::flows) mod catalog;

#[derive(Deserialize, schemars::JsonSchema)]
pub(crate) struct DiscoveryQuery {
    /// Trusted absolute project root.
    pub project_path: PathBuf,
    /// Restrict entry points to this project-relative file or directory.
    pub path: Option<String>,
    /// Match a symbol along the path or a terminal effect.
    pub query: Option<String>,
    /// Maximum transitions, 1 to 6. Defaults to 3.
    pub max_hops: Option<u8>,
    /// Also follow inferred dispatch, event, queue and transport links.
    pub include_inferred: Option<bool>,
    /// Include test files and their links.
    pub include_tests: Option<bool>,
    #[serde(flatten)]
    pub page: Page,
}

// Use the canonical declaration as the key. A spelling alone is not enough
// to cross a file boundary or distinguish two overloads.
type Method<'a> = (&'a str, &'a str, u32);
type Writers<'a> = BTreeSet<(&'a str, &'a str, &'a str, bool)>;

#[derive(Default)]
struct Point<'a> {
    incoming: bool,
    entry: Option<(&'a str, u32)>,
    read_from: u32,
    next: Vec<Hop<'a>>,
    ends: Vec<Effect<'a>>,
}

#[derive(Clone, Copy)]
struct Effect<'a> {
    line: u32,
    kind: &'a str,
    state: Option<(&'a str, &'a str)>,
}

impl Effect<'_> {
    fn matches(self, query: &str) -> bool {
        matches(self.kind, query)
            || self
                .state
                .is_some_and(|(key, action)| matches(key, query) || matches(action, query))
    }
}

struct Hop<'a> {
    from: Method<'a>,
    to: Method<'a>,
    source: Source<'a>,
}

enum Source<'a> {
    Call(&'a Link),
    Transfer(&'a Row),
}

impl Hop<'_> {
    fn line(&self) -> u32 {
        match self.source {
            Source::Call(call) => call.line,
            Source::Transfer(row) => row.line,
        }
    }

    fn step(&self) -> Value {
        let mut row = match self.source {
            Source::Call(call) => call.row("call", self.from.0),
            Source::Transfer(row) => row.clone(),
        };
        row.data["from"] = json!(self.from.1);
        row.data["declaration"] = json!(self.from.2);
        row.data["to_declaration"] = json!(self.to.2);
        routes::step(&row, self.to.1)
    }
}

#[derive(Default)]
struct Network<'a> {
    points: BTreeMap<Method<'a>, Point<'a>>,
    aliases: BTreeMap<Method<'a>, Option<Method<'a>>>,
}

impl<'a> Network<'a> {
    fn resolve(&self, file: &str, name: &str, line: u32) -> Option<Method<'a>> {
        self.aliases.get(&(file, name, line)).copied().flatten()
    }

    fn declare(&mut self, file: &'a str, method: &'a outcomes::Method) {
        let id = (file, method.name.as_str(), method.line);
        for name in [id.1, view::short(id.1)] {
            for at in [0, id.2] {
                let found = self.aliases.entry((file, name, at)).or_insert(Some(id));
                if *found != Some(id) {
                    *found = None;
                }
            }
        }
        let point = self.points.entry(id).or_default();
        for (kind, sites) in [("return", &method.returns), ("throw", &method.throws)] {
            point.ends.extend(sites.iter().map(|&(line, _)| Effect {
                kind,
                line,
                state: None,
            }));
        }
    }

    fn connect(&mut self, from: Option<Method<'a>>, to: Method<'a>, source: Source<'a>) {
        if from == Some(to) {
            return;
        }
        if let Some(from) = from {
            self.points.get_mut(&to).unwrap().incoming = true;
            self.points
                .get_mut(&from)
                .unwrap()
                .next
                .push(Hop { from, to, source });
        }
    }

    fn signals(
        &mut self,
        file: &'a str,
        entry: &'a Entry,
        graph: &Snapshot,
        files: &Paths,
        writers: &Writers<'_>,
    ) {
        // Enqueue/dequeue are also classified as collection writes. Do not
        // mistake consuming the message for the effect of processing it.
        let queues: BTreeSet<_> = entry
            .ports
            .iter()
            .filter(|p| p.kind() == "queue")
            .map(|p| (p.line, p.channel.as_str()))
            .collect();
        for s in &entry.states {
            if s.operation != "read"
                && s.current(graph)
                && !queues.contains(&(s.line, s.state.as_str()))
                && let Some(id) = self.resolve(file, &s.owner, 0)
            {
                self.points.get_mut(&id).unwrap().ends.push(Effect {
                    kind: "state",
                    line: s.line,
                    state: Some((&s.state, &s.operation)),
                });
            }
        }
        for p in &entry.ports {
            // Iterating an ordinary collection does not make it a queue.
            if !p.current(files) || (p.iteration && !writers.contains(&p.key())) {
                continue;
            }
            let kind = p.kind();
            if kind == "event" && !p.send || p.consumer {
                if let Some((name, line)) = &p.handler
                    && let Some(id) = self.resolve(file, name, *line)
                {
                    self.points.get_mut(&id).unwrap().entry = Some((kind, p.line));
                }
            } else if let Some(id) = self.resolve(file, &p.owner, 0) {
                let point = self.points.get_mut(&id).unwrap();
                if p.send {
                    point.ends.push(Effect {
                        kind,
                        line: p.line,
                        state: None,
                    });
                } else if point.entry.is_none() {
                    point.entry = Some((kind, p.line));
                    point.read_from = p.line;
                }
            }
        }
        for p in &entry.transports {
            if !p.terminal
                && p.current(graph)
                && let Some(id) = self.resolve(file, &p.owner, if p.send { 0 } else { p.line })
            {
                let point = self.points.get_mut(&id).unwrap();
                if p.send {
                    point.ends.push(Effect {
                        kind: &p.kind,
                        line: p.line,
                        state: None,
                    });
                } else {
                    point.entry = Some((&p.kind, p.registration.unwrap_or(p.line)));
                }
            }
        }
    }

    fn build(graph: &Snapshot<'a>, transfers: &'a [Row]) -> Self {
        let mut net = Self::default();
        for (&file, entry) in &graph.files {
            for method in &entry.outcomes.0 {
                net.declare(file, method);
            }
        }
        let files = graph.files.keys().map(|f| (*f).to_owned()).collect();
        let writers: Writers = graph
            .files
            .values()
            .flat_map(|entry| &entry.ports)
            .filter(|p| p.send && p.current(&files))
            .map(|p| p.key())
            .collect();
        for (&file, entry) in &graph.files {
            net.signals(file, entry, graph, &files, &writers);
            for call in &entry.links {
                if call.kind == "calls"
                    && call.current(graph)
                    && let Some(to) = net.resolve(&call.to.file, &call.to.name, call.to.line)
                {
                    let from = net.resolve(file, &call.from, call.declaration.unwrap_or(0));
                    if call.from == "<module>" && to.0 == file {
                        net.points
                            .get_mut(&to)
                            .unwrap()
                            .entry
                            .get_or_insert(("module", call.line));
                    }
                    net.connect(from, to, Source::Call(call));
                }
            }
        }
        for row in transfers {
            if row.data["terminal"] == true
                || (row.kind == "event" && !row.data["handler"].is_object())
            {
                continue;
            }
            let Some(dest) = &row.to else { continue };
            let line = if row.kind == "queue" { 0 } else { dest.line };
            if let Some(to) = row.data["to"]
                .as_str()
                .and_then(|name| net.resolve(&dest.file, name, line))
            {
                if row.data["registration"] == true {
                    if row.data["alternatives"] == 1 {
                        net.points.get_mut(&to).unwrap().entry = Some(("tool", row.line));
                    }
                    continue;
                }
                let from = row.data["from"]
                    .as_str()
                    .and_then(|name| net.resolve(&row.file, name, 0));
                net.connect(from, to, Source::Transfer(row));
            }
        }
        net
    }
}

struct Candidate<'a> {
    start: Method<'a>,
    entry: (&'a str, u32),
    steps: Vec<&'a Hop<'a>>,
    effect: Effect<'a>,
}

impl Candidate<'_> {
    fn rank(&self) -> (u8, bool, bool, bool, usize) {
        let presumed = self.entry.0 == "root";
        let tier = match (self.effect.kind, presumed) {
            ("return", true) => 4,
            ("state" | "throw", true) | ("return", false) => 3,
            ("state" | "throw", false) | (_, true) => 2,
            _ => 1,
        };
        let crosses_file = self.steps.iter().any(|hop| hop.to.0 != self.start.0);
        (
            tier,
            presumed,
            !crosses_file,
            self.steps.is_empty(),
            self.steps.len(),
        )
    }

    fn row(self) -> Row {
        let priority = match self.rank().0 {
            1 => "high",
            2 => "medium",
            _ => "low",
        };
        let (file, name, line) = self.start;
        let (end, symbol, definition) = self.steps.last().map_or(self.start, |s| s.to);
        let mut effect = json!({"kind":self.effect.kind,"file":end,"line":self.effect.line,
                              "symbol":symbol,"declaration":definition});
        let action = if let Some((state, operation)) = self.effect.state {
            effect["state"] = json!(state);
            effect["operation"] = json!(operation);
            format!("{operation} {state}")
        } else {
            self.effect.kind.to_owned()
        };
        let path = std::iter::once(view::short(name))
            .chain(self.steps.iter().map(|s| view::short(s.to.1)))
            .collect::<Vec<_>>()
            .join(" → ");
        let steps: Vec<_> = self.steps.iter().map(|s| s.step()).collect();
        let reason = match self.entry.0 {
            "root" => "В проекте не найден вызывающий метод. Точка входа предположительная.",
            "module" => "Метод вызывается на уровне модуля.",
            "event" => "Метод зарегистрирован как обработчик события.",
            "queue" => "Обход начат с операции чтения очереди.",
            _ => "Метод связан с регистрацией внешнего обработчика.",
        };
        Row::new(
            "scenario",
            file,
            line,
            format!("{path} → {action}"),
            "inferred",
            steps.len() as u8,
        )
        .to(end, self.effect.line)
        .data(
            json!({"from":name,"declaration":line,"entry_kind":self.entry.0,"priority":priority,
                         "entry_line":self.entry.1,"reason":reason,"steps":steps,"effect":effect}),
        )
    }
}

fn matches(text: &str, query: &str) -> bool {
    query.is_empty() || text.to_lowercase().contains(query)
}

impl<'a> Network<'a> {
    // One representative path per entry and kind of effect. Ordinary returns
    // are a fallback when a stronger effect could not be reached.
    fn paths(&'a self, prefix: &str, query: &str, depth: u8, report: &mut Report) {
        let mut budget = 100_000usize;
        let mut ranked = Vec::new();
        let mut truncated = false;
        for (&start, origin) in &self.points {
            if !scoped(start.0, prefix) || (origin.incoming && origin.entry.is_none()) {
                continue;
            }
            let entry = origin.entry.unwrap_or(("root", start.2));
            let after = if entry.0 == "queue" {
                origin.read_from
            } else {
                0
            };
            let mut queue = VecDeque::from([(
                start,
                after,
                matches(start.1, query) || matches(entry.0, query),
                Vec::<&Hop>::new(),
            )]);
            let mut seen = BTreeMap::new();
            let mut best = BTreeMap::<_, Candidate>::new();
            let mut fallback = None;
            while let Some((id, after, matched, steps)) = queue.pop_front() {
                let current = &self.points[&id];
                let cost = 1 + current.ends.len() + current.next.len();
                if cost >= budget {
                    budget = 0;
                    break;
                }
                budget -= cost;
                for &effect in &current.ends {
                    if effect.line < after || (!matched && !effect.matches(query)) {
                        continue;
                    }
                    if best
                        .get(effect.kind)
                        .is_some_and(|p| !p.steps.is_empty() || steps.is_empty())
                    {
                        continue;
                    }
                    let candidate = || Candidate {
                        start,
                        entry,
                        steps: steps.clone(),
                        effect,
                    };
                    if effect.kind == "return" && !current.next.is_empty() {
                        fallback.get_or_insert_with(candidate);
                        continue;
                    }
                    best.insert(effect.kind, candidate());
                }
                if steps.len() >= depth as usize {
                    continue;
                }
                for hop in &current.next {
                    if hop.line() < after || hop.to == start || steps.iter().any(|s| s.to == hop.to)
                    {
                        continue;
                    }
                    let line = match hop.source {
                        Source::Transfer(r) if r.kind == "queue" => r.to.as_ref().unwrap().line,
                        _ => 0,
                    };
                    let matched = matched || matches(hop.to.1, query);
                    let key = (hop.to, matched);
                    if seen.get(&key).is_some_and(|&n| n <= line) {
                        continue;
                    }
                    if queue.len() >= 512 {
                        truncated = true;
                        break;
                    }
                    seen.insert(key, line);
                    let mut path = steps.clone();
                    path.push(hop);
                    queue.push_back((hop.to, line, matched, path));
                }
            }
            if best.is_empty() {
                ranked.extend(fallback);
            } else if best.len() > 1 {
                best.remove("return");
            }
            ranked.extend(best.into_values());
            if budget == 0 {
                break;
            }
        }
        ranked.sort_by_cached_key(Candidate::rank);
        if ranked.len() > 2048 || budget == 0 || truncated {
            report.incomplete = true;
            report.notes.push("Достигнут предел поиска сценариев. Уточните каталог входа path или уменьшите max_hops.".into());
        }
        report
            .rows
            .extend(ranked.into_iter().take(2048).map(Candidate::row));
    }
}

pub(crate) fn discover(q: DiscoveryQuery) -> std::result::Result<Value, String> {
    let root = &q.project_path;
    let path = q.path.as_deref().unwrap_or("").replace('\\', "/");
    let prefix = path.trim_end_matches('/');
    let query = q.query.as_deref().unwrap_or("").trim().to_lowercase();
    let tests = q.include_tests.unwrap_or(false);
    let inferred = q.include_inferred.unwrap_or(false);
    let depth = q.max_hops.unwrap_or(3);
    if !(1..=6).contains(&depth)
        || !Path::new(&path)
            .components()
            .all(|c| matches!(c, Component::Normal(_)))
    {
        return Err("Укажите относительный path и max_hops от 1 до 6.".into());
    }
    let index = Index::load(root).map_err(|e| e.to_string())?;
    let mut report = Report::default();
    let graph = Snapshot::new(&index, root, tests, &mut report)?;
    graph.check_version(&mut report);
    let transfers = if inferred {
        graph.transfers("", "all")
    } else {
        Report::default()
    };
    report.incomplete |= transfers.incomplete;
    report.notes.extend(transfers.notes);
    report.notes.push(
        "Кандидаты из кода. Показан один путь на вид эффекта от каждого входа в пределах max_hops."
            .into(),
    );
    Network::build(&graph, &transfers.rows).paths(prefix, &query, depth, &mut report);
    if !report.incomplete
        && let Some(generation) = &index.generation
    {
        report.document = documents::current_outline(root, generation);
    }
    let key = json!([
        "discover_flows",
        prefix,
        query,
        depth,
        inferred,
        tests,
        graph.fingerprint()
    ])
    .to_string();
    let revision = crate::maps::revision(root, None).0;
    report.page_verified(root, &key, &q.page, revision.as_deref(), &graph.verified)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn limits_breadth_and_refuses_a_cursor_after_an_edit() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let mut src = String::from("def run():\n");
        for i in 0..530 {
            src.push_str(&format!("    save{i}()\n"));
        }
        for i in 0..530 {
            src.push_str(&format!("def save{i}():\n    return {i}\n"));
        }
        src.push_str("def other():\n    return 3\n");
        fs::write(root.join("wide.py"), &src)?;
        let mut engine = index::Engine::open(root)?;
        engine.refresh(root, &Paths::new())?;
        let page = ask(root, json!({"page_size":1}))?;
        assert_eq!(page["incomplete"], true, "{page}");
        let cursor = &page["next_cursor"];
        assert!(cursor.is_string());
        assert_eq!(page, ask(root, json!({"page_size":1}))?);
        fs::write(root.join("wide.py"), format!("\n{src}"))?;
        engine.refresh(root, &Paths::from(["wide.py".into()]))?;
        assert!(ask(root, json!({"page_size":1,"cursor":cursor})).is_err());
        Ok(())
    }

    #[test]
    fn prefers_a_traceable_state_change_and_keeps_filtered_local_effects() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        fs::write(
            root.join("order.py"),
            "def checkout():\n    cache.set(2)\n    persist()\ndef persist():\n    db.save(4)\ndef helper(): pass\ndef price():\n    helper()\n    return 5\n",
        )?;
        index::Engine::open(root)?.refresh(root, &Paths::new())?;
        let page = ask(root, json!({"query":"checkout"}))?;
        assert_eq!(page["total"], 1);
        assert_eq!(page["rows"][0]["data"]["effect"]["state"], "db", "{page}");
        assert_eq!(
            ask(root, json!({"query":"cache"}))?["rows"][0]["data"]["effect"]["line"],
            2
        );
        assert_eq!(
            ask(root, json!({"query":"price"}))?["rows"][0]["data"]["effect"]["line"],
            9
        );
        Ok(())
    }

    #[test]
    fn a_script_can_start_at_module_level() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        fs::write(
            root.join("start.py"),
            "def persist():\n    return 42\ndef main():\n    persist()\nif __name__ == '__main__':\n    main()\n",
        )?;
        index::Engine::open(root)?.refresh(root, &Paths::new())?;
        let report = ask(root, json!({}))?;
        assert_eq!(report["rows"][0]["data"]["from"], "main", "{report}");
        assert_eq!(report["rows"][0]["data"]["entry_line"], 6);
        assert_eq!(report["rows"][0]["data"]["effect"]["line"], 2);
        Ok(())
    }

    #[test]
    fn iteration_requires_a_writer_and_external_effects_come_first() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let path = root.join("Jobs.cs");
        let src = r#"using System.Collections.Generic;
class Jobs {
  Queue<int> items = new();
  int total;
  void Count() {
    foreach (var item in items) {
      total = item;
    }
  }
  void Work() {
    items.Dequeue();
    items.Enqueue(1);
  }
}"#;
        fs::write(&path, src.replace("items.Enqueue(1);", "total = 1;"))?;
        let mut engine = index::Engine::open(root)?;
        engine.refresh(root, &Paths::new())?;
        let first = ask(root, json!({}))?;
        let count = first["rows"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["label"].as_str().unwrap().starts_with("Count"))
            .unwrap();
        assert_eq!(count["data"]["entry_kind"], "root", "{first}");
        fs::write(&path, src)?;
        engine.refresh(root, &Paths::from(["Jobs.cs".into()]))?;
        let page = ask(root, json!({}))?;
        assert_eq!(page["rows"][0]["data"]["effect"]["kind"], "queue", "{page}");
        assert_eq!(page["rows"][0]["data"]["priority"], "high");
        let count = ask(root, json!({"query":"Count"}))?;
        assert_eq!(count["rows"][0]["data"]["entry_kind"], "queue", "{count}");
        Ok(())
    }

    #[test]
    fn endpoint_effects_precede_simple_getters_and_bind_the_cursor() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        fs::write(
            root.join("store.py"),
            "def simple():\n    return 1\n@app.post('/orders')\ndef submit():\n    persist()\ndef persist():\n    db.save(4)\n",
        )?;
        index::Engine::open(root)?.refresh(root, &Paths::new())?;
        let page = ask(root, json!({"page_size":1}))?;
        let row = &page["rows"][0];
        assert_eq!(row["data"]["entry_kind"], "http", "{page}");
        assert_eq!(row["data"]["entry_line"], 3);
        assert_eq!(row["data"]["effect"]["kind"], "state");
        assert_eq!(row["data"]["effect"]["declaration"], 6);
        assert_eq!(row["data"]["effect"]["line"], 7);
        let cursor = &page["next_cursor"];
        assert!(cursor.is_string());
        assert_eq!(
            ask(root, json!({"cursor":cursor}))?["rows"][0]["data"]["from"],
            "simple"
        );
        assert!(ask(root, json!({"cursor":cursor,"query":"simple"})).is_err());
        assert!(!page.to_string().contains("/orders"));
        Ok(())
    }

    #[test]
    fn queue_starts_at_the_read_and_cycles_do_not_expand_indefinitely() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let source = "class Demo {\n send(item) {\n this.bus.enqueue(item);\n }\n read() {\n this.before = true;\n this.bus.dequeue();\n this.after = true;\n this.read();\n }\n}\n";
        fs::write(root.join("queue.js"), source)?;
        index::Engine::open(root)?.refresh(root, &Paths::new())?;
        let page = ask(root, json!({"include_inferred":true,"max_hops":6}))?;
        let rows = page["rows"].as_array().unwrap();
        assert!(
            rows.iter()
                .any(|r| r["data"]["entry_kind"] == "queue" && r["data"]["effect"]["line"] == 8),
            "{page}"
        );
        assert!(
            rows.iter()
                .any(|r| r["data"]["steps"][0]["kind"] == "queue"
                    && r["data"]["effect"]["line"] == 8),
            "{page}"
        );
        assert!(!rows.iter().any(|r| r["data"]["effect"]["line"] == 6
            || r["data"]["effect"]["line"] == 7
            || r["depth"].as_u64().unwrap() > 1));
        Ok(())
    }

    fn ask(root: &Path, mut args: Value) -> Result<Value> {
        args["project_path"] = json!(root);
        Ok(discover(serde_json::from_value(args)?)?)
    }

    #[test]
    fn discovers_the_complete_path_without_a_manifest() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        for (file, src) in [
            (
                "ui/cart.py",
                "from server.api import pay\ndef checkout():\n    return pay()\n",
            ),
            (
                "server/api.py",
                "from storage.disk import save\ndef pay():\n    return save()\n",
            ),
            ("storage/disk.py", "def save():\n    return 42\n"),
            (
                "tests/test_cart.py",
                "from ui.cart import checkout\ndef test_order():\n    checkout()\n",
            ),
        ] {
            fs::create_dir_all(root.join(file).parent().unwrap())?;
            fs::write(root.join(file), src)?;
        }
        let mut engine = index::Engine::open(root)?;
        engine.refresh(root, &Paths::new())?;
        let args = json!({"path":"ui","query":"SaVe","max_hops":2});
        let page = ask(root, args.clone())?;
        assert_eq!(page["total"], 1, "{page}");
        let row = &page["rows"][0];
        assert_eq!(row["kind"], "scenario");
        assert_eq!(row["provenance"], "inferred");
        assert_eq!(row["file"], "ui/cart.py");
        assert_eq!(row["data"]["from"], "checkout");
        assert_eq!(row["data"]["declaration"], 2);
        assert_eq!(row["data"]["steps"][0]["to"]["symbol"], "pay");
        assert_eq!(row["data"]["steps"][1]["to"]["file"], "storage/disk.py");
        assert_eq!(row["data"]["effect"]["kind"], "return");
        assert_eq!(row["data"]["effect"]["line"], 2);
        assert_eq!(page, ask(root, args.clone())?);
        assert_eq!(ask(root, json!({"query":"save","max_hops":1}))?["total"], 0);
        assert_eq!(
            ask(
                root,
                json!({"path":"tests","include_tests":true,"query":"save"})
            )?["total"],
            1
        );
        assert!(ask(root, json!({"path":"../ui"})).is_err());
        assert!(ask(root, json!({"max_hops":7})).is_err());
        assert!(!root.join(".codewaymark/scenarios").exists());
        fs::write(root.join("storage/disk.py"), "def save(): pass\n")?;
        let stale = ask(root, args.clone())?;
        assert_eq!(stale["incomplete"], true);
        assert_eq!(stale["total"], 0);
        engine.refresh(root, &Paths::from(["storage/disk.py".into()]))?;
        assert_eq!(ask(root, args)?["total"], 0);
        Ok(())
    }

    #[test]
    fn callback_is_an_entry_and_publication_can_reach_its_effect() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let source = "class Demo {\n send(data) {\n this.bus.emit('key', data);\n }\n bind() {\n this.bus.on('key', this.handle);\n }\n handle(data) {\n this.value = data;\n }\n}\n";
        fs::write(root.join("events.js"), source)?;
        index::Engine::open(root)?.refresh(root, &Paths::new())?;
        let result = ask(root, json!({"query":"handle","include_inferred":true}))?;
        let rows = result["rows"].as_array().unwrap();
        assert!(
            rows.iter()
                .any(|r| r["data"]["entry_kind"] == "event" && r["data"]["effect"]["line"] == 9),
            "{result}"
        );
        assert!(
            rows.iter().any(|r| r["data"]["steps"][0]["kind"] == "event"
                && r["data"]["steps"][0]["handler"]["line"] == 8
                && r["data"]["effect"]["line"] == 9),
            "{result}"
        );
        let direct = ask(root, json!({"query":"handle"}))?;
        assert_eq!(direct["total"], 1, "{direct}");
        Ok(())
    }
}
