//! Project outline derived from the same declarations, starts and effects as discovery.
use super::*;
use crate::search::RuleHit;
use scenarios::rules;
use std::fmt::Write as _;

// Writer-only facts. The architecture projection has already verified the
// source hash and owns the declaration coordinates for this generation.
#[derive(Default)]
pub(in crate::flows::architecture) struct Local {
    rules: Vec<Rule>,
    stops: BTreeMap<u32, u32>,
}

struct Rule {
    name: String,
    declaration: u32,
    body: rules::Decision,
    inputs: Option<scenarios::ClaimInputs>,
    constants: Vec<(String, String, u32)>,
}

pub(in crate::flows::architecture) fn extract(card: &Card, source: &str) -> Local {
    let mut result = Local::default();
    if is_test(&card.path) || card.symbols.is_empty() {
        return result;
    }
    for (declaration, body) in rules::decisions(&card.language, source, &mut result.stops) {
        let mut owners = card
            .symbols
            .iter()
            .filter(|s| s.line == declaration && matches!(s.kind.as_str(), "method" | "function"));
        let Some(owner) = owners.next().filter(|_| owners.next().is_none()) else {
            continue;
        };
        let constants = card
            .facts
            .iter()
            .filter(|f| {
                f.kind == "read"
                    && !f.constant.is_empty()
                    && f.span.is_some()
                    && f.target_line > 0
                    && !f.target_file.is_empty()
                    && f.closure.is_none()
                    && (f.owner == owner.name || f.owner == view::short(&owner.name))
                    && (owner.line..=owner.end).contains(&f.line)
                    && body.reads(f.line, &f.name)
            })
            .take(8)
            .map(|f| {
                (
                    format!("{} = {}", f.name, f.constant),
                    f.target_file.clone(),
                    f.target_line,
                )
            })
            .collect();
        result.rules.push(Rule {
            name: owner.name.clone(),
            declaration,
            inputs: routes::method(card, &owner.name, Some(declaration), false)
                .and_then(|method| scenarios::ClaimInputs::new(card, &method, &body)),
            body,
            constants,
        });
    }
    result
}

fn clean(value: &str) -> String {
    value.replace(['\n', '\r', '`', '[', ']'], " ")
}

fn stem(file: &str) -> &str {
    Path::new(file)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or_default()
}

fn link(file: &str, line: u32) -> String {
    use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
    const SET: &percent_encoding::AsciiSet = &NON_ALPHANUMERIC
        .remove(b'/')
        .remove(b'.')
        .remove(b'_')
        .remove(b'-');
    format!(
        "[`{}:{line}`](../{}#L{line})",
        clean(file),
        utf8_percent_encode(file, SET)
    )
}

type PathTo<'a> = Vec<&'a Hop<'a>>;

// One shortest path per destination, even if a large fan-in shares a tail.
// Only registered entries, module calls and queue reads start these paths.
fn reachable<'a>(net: &'a Network<'a>) -> BTreeMap<Method<'a>, PathTo<'a>> {
    let mut paths = BTreeMap::new();
    let mut pending = VecDeque::new();
    for (&id, point) in &net.points {
        if point.entry.is_some() {
            paths.insert(id, vec![]);
            pending.push_back(id);
        }
    }
    while let Some(id) = pending.pop_front() {
        let prefix: PathTo = paths[&id].clone();
        if prefix.len() == 3 {
            continue;
        }
        let point = &net.points[&id];
        for hop in &point.next {
            if hop.line() < point.read_from || !matches!(hop.source, Source::Call(_)) {
                continue;
            }
            paths.entry(hop.to).or_insert_with(|| {
                pending.push_back(hop.to);
                let mut path = prefix.clone();
                path.push(hop);
                path
            });
        }
    }
    paths
}

#[derive(Default)]
struct Section {
    rules: Vec<String>,
    effects: Vec<String>,
}

// Work backwards once per layer. Two starts converging on the same writer
// both get a path, without enumerating every entry/exit combination.
fn effect_paths<'a>(
    net: &'a Network<'a>,
    selected: &Selection<'a>,
) -> BTreeMap<Method<'a>, (PathTo<'a>, Effect<'a>)> {
    let mut routes = BTreeMap::new();
    for &id in selected.paths.keys() {
        let point = &net.points[&id];
        if let Some(&end) = point
            .ends
            .iter()
            .filter(|e| e.line >= point.read_from)
            .min_by_key(|e| (e.kind == "return", e.line))
        {
            routes.insert(id, (PathTo::new(), end));
        }
    }
    for _ in 0..3 {
        let mut next = Vec::new();
        for &id in selected.paths.keys() {
            let point = &net.points[&id];
            let best = point
                .next
                .iter()
                .filter(|hop| {
                    hop.line() >= point.read_from && matches!(hop.source, Source::Call(_))
                })
                .filter_map(|hop| {
                    let (tail, end) = routes.get(&hop.to)?;
                    Some((hop, tail, *end))
                })
                .min_by_key(|(_, tail, end)| (end.kind == "return", tail.len()));
            let Some((hop, tail, end)) = best else {
                continue;
            };
            if routes.get(&id).is_some_and(|(path, prior)| {
                (prior.kind == "return", path.len()) <= (end.kind == "return", tail.len() + 1)
            }) {
                continue;
            }
            let path = std::iter::once(hop).chain(tail.iter().copied()).collect();
            next.push((id, (path, end)));
        }
        if next.is_empty() {
            break;
        }
        routes.extend(next);
    }
    routes
}

fn site(id: Method, line: u32) -> String {
    format!("`{}` {}", clean(id.1), link(id.0, line))
}

fn describe_path(id: Method, path: &[&Hop]) -> String {
    path.iter()
        .map(|hop| site(hop.from, hop.line()))
        .chain([site(id, id.2)])
        .collect::<Vec<_>>()
        .join(" → ")
}

struct Selection<'a> {
    graph: &'a Snapshot<'a>,
    paths: BTreeMap<Method<'a>, PathTo<'a>>,
    callers: BTreeMap<Method<'a>, Vec<Method<'a>>>,
    tests: BTreeMap<Method<'a>, Method<'a>>,
}

impl<'a> Selection<'a> {
    fn new(index: &'a Index, graph: &'a Snapshot<'a>, net: &'a Network<'a>) -> Self {
        let mut selection = Self {
            graph,
            paths: reachable(net),
            callers: BTreeMap::new(),
            tests: BTreeMap::new(),
        };
        for (&id, point) in &net.points {
            for hop in &point.next {
                if matches!(hop.source, Source::Call(_)) && hop.line() >= point.read_from {
                    let callers = selection.callers.entry(hop.to).or_default();
                    if callers.len() < 4 {
                        callers.push((id.0, id.1, hop.line()));
                    }
                }
            }
        }
        for (file, entry) in index.files.iter().filter(|(f, _)| is_test(f)) {
            for call in &entry.links {
                if call.kind == "calls"
                    && let Some(id) = net.resolve(&call.to.file, &call.to.name, call.to.line)
                {
                    selection
                        .tests
                        .entry(id)
                        .or_insert((file, &call.from, call.line));
                }
            }
        }
        selection
    }

    fn explain(&self, id: Method, rule: &Rule) -> (RuleHit, String) {
        let (file, owner, _) = id;
        let mut dependencies =
            BTreeMap::from([(file.to_owned(), self.graph.files[file].sha.clone())]);
        let lines = rule.body.lines();
        let line = lines.first().copied().unwrap_or(id.2);
        let mut summary = rules::catalog_summary(&rule.body);
        let mut terms = rule.body.terms();
        let fallback = rule.body.fallback();
        if let Some(value) = &fallback {
            let _ = write!(terms, " {value} {owner} {}", stem(file));
        }
        let mut detail = format!("- {} · `{}`", site(id, id.2), clean(&summary));
        for (text, target, at) in &rule.constants {
            if let Some(entry) = self.graph.files.get(target.as_str()) {
                dependencies.insert(target.clone(), entry.sha.clone());
                let _ = write!(terms, " {text}");
                let _ = write!(summary, " · {text} ({target}:{at})");
                let _ = write!(detail, " · `{}` {}", clean(text), link(target, *at));
            }
        }
        let links = lines.iter().map(|n| link(file, *n)).collect::<Vec<_>>();
        let _ = write!(detail, "\n  - Условия и исходы — {}", links.join(" · "));
        if let Some(path) = self.paths.get(&id) {
            let _ = write!(detail, "\n  - От входа — {}", describe_path(id, path));
        } else {
            detail.push_str("\n  - Вход до правила не установлен");
        }
        for &(from, name, at) in self.callers.get(&id).into_iter().flatten() {
            dependencies.insert(from.to_owned(), self.graph.files[from].sha.clone());
            // An early exit alone cannot explain the caller's other work.
            // Keep the link visible, but only index callers of complete rules.
            if fallback.is_some() {
                let _ = write!(terms, " {} {name}", stem(from));
            }
            let _ = write!(summary, " · вызов? {name} ({from}:{at})");
            let _ = write!(
                detail,
                "\n  - Вызов по индексу — {}",
                site((from, name, at), at)
            );
        }
        if let Some(&test) = self.tests.get(&id) {
            let _ = write!(detail, "\n  - Ссылка из теста — {}", site(test, test.2));
        }
        (
            RuleHit {
                file: file.into(),
                line,
                owner: owner.into(),
                summary,
                terms,
                dependencies,
            },
            detail,
        )
    }
}

pub(in crate::flows::architecture) fn prepare(index: &Index, tx: &Connection) -> Result<String> {
    // Work on the writer's coherent projection, never load the previous
    // generation or re-open all source files for each task query.
    let graph = Snapshot {
        registrations_ready: true,
        files: index
            .files
            .iter()
            .filter(|(f, _)| !is_test(f))
            .map(|(f, e)| (f.as_str(), e))
            .collect(),
        verified: BTreeMap::new(),
    };
    let groups = subsystems::groups(&graph);
    let tools = graph.transfers("", "tool");
    let mut net = Network::build(&graph, &tools.rows);
    for (&(file, _, declaration), point) in &mut net.points {
        if let Some(&stop) = graph.files[file].rules.stops.get(&declaration) {
            point.next.retain(|hop| hop.line() < stop);
            point.ends.retain(|effect| effect.line < stop);
            if point.read_from >= stop {
                point.entry = None;
            }
        }
    }
    let selected = Selection::new(index, &graph, &net);
    let mut sections = BTreeMap::<&str, Section>::new();
    let mut hits = vec![];
    let mut answers = vec![];
    let mut explained = BTreeSet::new();
    for (&file, entry) in &graph.files {
        for rule in &entry.rules.rules {
            let Some(id) = net.resolve(file, &rule.name, rule.declaration) else {
                continue;
            };
            explained.insert(id);
            let (hit, detail) = selected.explain(id, rule);
            if let Some(inputs) = &rule.inputs {
                let mut data = inputs.evidence(&rule.body, &graph);
                data["file"] = json!(file);
                let location = |&(file, name, line): &Method| json!({"file":file,"name":name,"line":line,"strength":"index_hint"});
                data["callers"] = Value::Array(
                    selected
                        .callers
                        .get(&id)
                        .into_iter()
                        .flatten()
                        .map(location)
                        .collect(),
                );
                let mut dependencies = hit.dependencies.clone();
                if let Some(test) = selected.tests.get(&id) {
                    data["test"] = location(test);
                    dependencies.insert(test.0.to_owned(), index.files[test.0].sha.clone());
                }
                data["constants"] = json!(
                    rule.constants
                        .iter()
                        .filter(|(_, file, _)| dependencies.contains_key(file))
                        .collect::<Vec<_>>()
                );
                answers.push(crate::search::Answer {
                    terms: format!(
                        "{} {} {} {}",
                        rule.name,
                        stem(file),
                        rule.body.terms(),
                        rule.body.fallback().unwrap_or_default()
                    ),
                    data,
                    dependencies,
                });
            }
            sections
                .entry(&groups[file])
                .or_default()
                .rules
                .push(detail);
            hits.push(hit);
        }
    }
    crate::search::publish_rules(tx, &hits)?;
    crate::search::publish_answers(tx, &answers)?;
    let mut gaps = vec![];
    let mut outside = vec![];
    let effects = effect_paths(&net, &selected);
    for (&id, point) in &net.points {
        if let Some((kind, _)) = point.entry
            && let Some((path, end)) = effects.get(&id)
        {
            let target = path.last().map_or(id, |hop| hop.to);
            let label = end
                .state
                .map_or_else(|| end.kind.to_owned(), |(name, op)| format!("{op} {name}"));
            let text = format!(
                "- `{kind}` {} → `{}` {}",
                describe_path(target, path),
                clean(&label),
                link(target.0, end.line)
            );
            sections
                .entry(&groups[id.0])
                .or_default()
                .effects
                .push(text);
        } else if let Some((kind, _)) = point.entry {
            gaps.push(format!(
                "- `{kind}` {} · продолжение неизвестно",
                site(id, id.2)
            ));
        }
        if !selected.paths.contains_key(&id)
            && let Some(end) = point.ends.iter().find(|e| e.kind != "return")
        {
            outside.push(format!(
                "- {} → `{}` {}",
                site(id, id.2),
                clean(end.kind),
                link(id.0, end.line)
            ));
        }
    }
    let generation: String = tx.query_row(
        "SELECT generation FROM architecture_state WHERE id=1",
        [],
        |r| r.get(0),
    )?;
    let mut body = format!(
        "Снимок `{generation}` · файлов без тестов {} · правил {}.\n\nСтатический анализ. Действует первая подходящая ветка. Для каждого входа показан один возможный путь до результата в пределах трёх вызовов. Ссылка из теста не подтверждает запуск.\n\n## Подсистемы\n\n",
        graph.files.len(),
        hits.len()
    );
    for (i, (name, s)) in sections.iter().enumerate() {
        let _ = writeln!(
            body,
            "- [`{}`](#group-{i}) · правил {} · путей {}",
            clean(name),
            s.rules.len(),
            s.effects.len()
        );
    }
    for (i, (name, s)) in sections.into_iter().enumerate() {
        let _ = writeln!(body, "\n<a id=\"group-{i}\"></a>\n\n## `{}`", clean(name));
        list(&mut body, "Правила", s.rules, usize::MAX);
        list(&mut body, "Входы и эффекты", s.effects, 32);
    }
    list(&mut body, "Входы без найденного результата", gaps, 64);
    list(&mut body, "Вне найденных входов", outside, 64);
    let missing: Vec<_> = net
        .points
        .keys()
        .filter(|id| !explained.contains(*id))
        .collect();
    if !missing.is_empty() {
        let _ = writeln!(
            body,
            "\n## Без распознанного правила · {}\n\nРазбор ограничен начальными проверками `if`. Здесь также учтены функции без ветвления. Первые примеры по пути и имени функции.\n",
            missing.len()
        );
        for &id in missing.into_iter().take(16) {
            let _ = writeln!(body, "- {}", site(id, id.2));
        }
    }
    Ok(body)
}

fn list(body: &mut String, heading: &str, rows: Vec<String>, limit: usize) {
    if !rows.is_empty() {
        let n = rows.len().min(limit);
        let _ = writeln!(
            body,
            "\n### {heading} · {n} из {}\n\n{}",
            rows.len(),
            rows[..n].join("\n")
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn search33_qualified_python_calls_are_navigation_only() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        fs::write(
            root.join("policy.py"),
            "class Policy:\n    @classmethod\n    def parse_header(cls, header):\n        if header is None: return False\n        return compute(header)\n",
        )?;
        fs::write(
            root.join("service.py"),
            "from policy import Policy\ndef handle_request(header):\n    return Policy.parse_header(header)\n",
        )?;
        index::Engine::open(root)?.refresh(root, &Paths::new())?;
        let ask = |q| crate::search::answer(root, q, crate::search::Mode::Bilingual, None);
        let rule = ask("When does handle_request reject an authorization header with False?")?;
        assert_eq!(rule["status"], "supported", "{rule}");
        assert_eq!(rule["candidates"][0]["callers"][0]["line"], 3);
        for q in [
            "When does Other.parse_header return False?",
            "Where does handle_request save invoices?",
            "From save_order, what happens when the header is None or False?",
            "What was the actual input to Policy.parse_header last night?",
            "Кто автор Policy.parse_header?",
            "Какая версия в логе вызвала Policy.parse_header?",
        ] {
            let result = ask(q)?;
            assert_eq!(result["status"], "insufficient_evidence", "{q} {result}");
        }
        fs::write(root.join("service.py"), "# previous caller is gone")?;
        assert!(
            ask("When does handle_request return False?")?["candidates"]
                .as_array()
                .unwrap()
                .is_empty()
        );
        Ok(())
    }

    #[test]
    fn search33_ambiguous_second_guard_and_external_observations_are_not_answers() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        fs::write(
            root.join("f.py"),
            "def parse_header(x):\n    if x < 0: return False\n    if x == 0: return True\n    if x == 0: return True\n    return False\n",
        )?;
        index::Engine::open(root)?.refresh(root, &Paths::new())?;
        let ask = |q| crate::search::answer(root, q, crate::search::Mode::Links, None);
        assert_eq!(
            ask("When does parse_header return False?")?["reason"],
            "ambiguous_guard"
        );
        assert_eq!(
            ask("What did parse_header receive on the last run?")?["reason"],
            "requires_external_evidence"
        );
        Ok(())
    }

    #[test]
    fn search33_uses_extended_terminology_without_duplicate_votes() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        fs::write(
            root.join("router.py"),
            "def check_redirect(host, domain):\n    if host != domain: return False\n    return True\n",
        )?;
        index::Engine::open(root)?.refresh(root, &Paths::new())?;
        let ask = |q| crate::search::answer(root, q, crate::search::Mode::Bilingual, None);
        assert_eq!(
            ask("Когда запрещено перенаправление на другой домен?")?["status"],
            "supported"
        );
        assert_eq!(
            ask("Редирект или перенаправление?")?["status"],
            "insufficient_evidence"
        );
        Ok(())
    }

    #[test]
    fn search33_opaque_calls_require_the_requested_name_and_independent_evidence() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        fs::write(
            root.join("retry_job.py"),
            "def b8(x, y):\n    if x == y: return True\n    return False\n",
        )?;
        fs::write(
            root.join("p.py"),
            "def a7(crashes, limit):\n    if crashes >= limit: return False\n    return True\n",
        )?;
        index::Engine::open(root)?.refresh(root, &Paths::new())?;
        let ask = |q| crate::search::answer(root, q, crate::search::Mode::Bilingual, None);
        for text in [
            "retried jobs",
            "x9() crashes limit",
            "In missing, what is the crashes limit?",
        ] {
            assert_eq!(ask(text)?["status"], "insufficient_evidence", "{text}");
        }
        for text in ["b8()", "b8() crashes limit", "what does b8() return?"] {
            let result = ask(text)?;
            assert_eq!(result["status"], "supported", "{text}");
            assert_eq!(result["candidates"][0]["from"], "b8");
        }
        assert_eq!(ask("crashes limit")?["candidates"][0]["from"], "a7");
        assert_eq!(ask("In general, crashes limit")?["status"], "supported");
        assert_eq!(ask("В целом, crashes limit")?["status"], "supported");
        assert_eq!(
            ask("In missing, crashes limit")?["candidates"][0]["from"],
            "a7"
        );
        Ok(())
    }

    #[test]
    fn search33_frequent_expansion_keeps_a_rare_literal() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        let mut code = "def retry(x):\n    if x: return True\n    return False\n".to_string();
        for n in 0..128 {
            code.push_str(&format!(
                "\ndef op{n}(retries):\n    if retries > 0: return True\n    return False\n"
            ));
        }
        fs::write(root.join("p.py"), code)?;
        index::Engine::open(root)?.refresh(root, &Paths::new())?;
        let answer = crate::search::answer(root, "retry()", crate::search::Mode::Bilingual, None)?;
        assert_eq!(answer["status"], "supported");
        assert_eq!(answer["candidates"][0]["from"], "retry");
        Ok(())
    }

    #[test]
    fn search33_ordinary_words_and_unresolved_exceptions_require_more_evidence() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        fs::write(
            root.join("f.py"),
            "def stream(x):\n    if x is None: return False\n    return True\ndef reject_request(flag):\n    if flag: raise BadInput\n    return False\n",
        )?;
        index::Engine::open(root)?.refresh(root, &Paths::new())?;
        let ask = |q| crate::search::answer(root, q, crate::search::Mode::Links, None);
        assert_eq!(
            ask("Where is the stream created?")?["status"],
            "insufficient_evidence"
        );
        assert_eq!(ask("What does `stream` return?")?["status"], "supported");
        assert_eq!(
            ask("When does reject_request raise?")?["reason"],
            "incomplete_guard"
        );
        assert_eq!(
            crate::search::owner_score("A.B.C.Run", "A.B::C::Run"),
            Some(2)
        );
        Ok(())
    }

    #[test]
    fn search33_uses_restart_symptoms_without_a_method_name() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        fs::write(
            root.join("policy.py"),
            "def decide(crashes, limit):\n    if crashes >= limit: return Stop\n    return Restart\n",
        )?;
        index::Engine::open(root)?.refresh(root, &Paths::new())?;
        let text =
            crate::search::explore(root, "Почему после падений процесс перезапускается?", true)?;
        assert!(text.contains("crashes >= limit → Stop"), "{text}");
        Ok(())
    }

    #[test]
    fn catalog30_partial_rule_needs_more_than_a_caller_or_class() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        fs::write(
            root.join("OrderDispatch.py"),
            "def checkCount(count):\n    if count == 0: return BadCount\n    return compute(count)\ndef sendOrders(count):\n    return checkCount(count)\nsendOrders(2)\n",
        )?;
        index::Engine::open(root)?.refresh(root, &Paths::new())?;
        let ask = |task| crate::search::explore(root, task, true);
        for task in [
            "Where does sendOrders load recipients?",
            "Trace OrderDispatch through LoadAddresses and WriteItems",
        ] {
            let answer = ask(task)?;
            assert!(!answer.contains("[rule]"), "{answer}");
        }
        for task in ["When can checkCount fail?", "When is BadCount returned?"] {
            let answer = ask(task)?;
            assert!(
                answer.contains("[rule]") && answer.contains("sendOrders"),
                "{answer}"
            );
        }
        Ok(())
    }

    #[test]
    fn catalog30_shared_effect_is_not_a_gap_for_the_second_entry() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        fs::write(
            root.join("orders.py"),
            "def persist():\n    db.save(4)\ndef add():\n    persist()\ndef edit():\n    persist()\nadd()\nedit()\n",
        )?;
        index::Engine::open(root)?.refresh(root, &Paths::new())?;
        let doc = fs::read_to_string(root.join(".codewaymark/index.md"))?;
        assert!(
            doc.contains("orders.py#L4")
                && doc.contains("orders.py#L6")
                && !doc.contains("продолжение неизвестно"),
            "{doc}"
        );
        Ok(())
    }

    #[test]
    fn catalog30_skips_obsolete_card_when_the_mirror_is_manually_owned() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        let source = root.join("fee.py");
        fs::write(
            &source,
            "def get_fee(n):\n    if n < 0: return 0\n    return 3\n",
        )?;
        let mut engine = index::Engine::open(root)?;
        engine.refresh(root, &Paths::new())?;
        let card = root.join(".codewaymark/cards/fee.py.md");
        fs::write(&card, "manual")?;
        fs::write(source, "def get_fee(n):\n    return n\n")?;
        engine.refresh(root, &Paths::from(["fee.py".into()]))?;
        assert_eq!(fs::read_to_string(card)?, "manual");
        let doc = fs::read_to_string(root.join(".codewaymark/index.md"))?;
        assert!(!doc.contains("n < 0 → 0"), "{doc}");
        Ok(())
    }

    #[test]
    fn catalog30_restores_deleted_outline_with_pinned_scenario() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        let page = root.join(".codewaymark/index.md");
        fs::write(
            root.join("price.py"),
            "def calc_fee(n):\n    if n < 0: return 0\n    return n\n",
        )?;
        let mut engine = index::Engine::open(root)?;
        engine.refresh(root, &Paths::new())?;
        let q = json!({"project_path":root,"file":"price.py","symbol":"calc_fee"});
        let saved = documents::build(serde_json::from_value(q)?)?;
        let before = fs::read_to_string(&page)?;
        assert!(
            before.contains(
                saved["document"]
                    .as_str()
                    .unwrap()
                    .trim_start_matches(".codewaymark/")
            )
        );
        fs::remove_file(&page)?;
        engine.refresh_documents(root, &Paths::new(), false);
        assert_eq!(fs::read_to_string(page)?, before);
        Ok(())
    }

    #[test]
    fn catalog30_does_not_follow_dead_calls_or_writes() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        fs::write(
            root.join("shop.py"),
            "def quote(amount):\n    if amount < 0: return 0\n    return amount\ndef submit():\n    return\n    quote(10)\n    db.save(4)\nsubmit()\n",
        )?;
        index::Engine::open(root)?.refresh(root, &Paths::new())?;
        let doc = fs::read_to_string(root.join(".codewaymark/index.md"))?;
        assert!(
            !doc.contains("shop.py#L6") && !doc.contains("shop.py#L7"),
            "{doc}"
        );
        assert!(doc.contains("продолжение неизвестно"), "{doc}");
        Ok(())
    }

    #[test]
    fn catalog30_recognizes_async_functions_and_marks_limits() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        fs::write(
            root.join("deposit.py"),
            "async def approve(amount):\n    if amount < 0: return False\n    return True\n",
        )?;
        fs::write(
            root.join("quota.rs"),
            "fn quota(n:i32)->i32 { match n { 1 => 2, _ => 3 } }",
        )?;
        index::Engine::open(root)?.refresh(root, &Paths::new())?;
        let doc = fs::read_to_string(root.join(".codewaymark/index.md"))?;
        assert!(doc.contains("amount < 0 → False"), "{doc}");
        assert!(
            doc.contains("Без распознанного правила") && doc.contains("quota"),
            "{doc}"
        );
        Ok(())
    }

    #[test]
    fn catalog30_keeps_manual_text_and_retries_publication() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        let path = root.join(".codewaymark/index.md");
        fs::create_dir(root.join(".codewaymark"))?;
        fs::write(&path, "My notes")?;
        fs::write(
            root.join("price.py"),
            "def compute_fee(price):\n    if price == 0: return 0\n    return 7\n",
        )?;
        let mut engine = index::Engine::open(root)?;
        engine.refresh(root, &Paths::new())?;
        assert_eq!(fs::read_to_string(&path)?, "My notes");
        let query = || crate::search::explore(root, "compute fee price", true);
        let before = query()?;
        assert!(
            before.contains("[rule]") && !before.contains(".codewaymark/index.md"),
            "{before}"
        );
        fs::remove_file(&path)?;
        engine.refresh_documents(root, &Paths::new(), false);
        assert!(fs::read_to_string(&path)?.contains("price == 0 → 0"));
        assert!(query()?.contains(".codewaymark/index.md"));
        let discover_page = || -> Result<Value> {
            Ok(discover(serde_json::from_value(
                json!({"project_path":root}),
            )?)?)
        };
        assert_eq!(discover_page()?["document"], ".codewaymark/index.md");
        let previous = fs::read(&path)?;
        fs::write(
            root.join("price.py"),
            "def compute_fee(price):\n    if price == 1: return 0\n    return 7\n",
        )?;
        engine.refresh(root, &Paths::from(["price.py".into()]))?;
        fs::write(&path, previous)?;
        assert!(!query()?.contains(".codewaymark/index.md"));
        assert!(discover_page()?.get("document").is_none());
        Ok(())
    }

    #[test]
    fn catalog30_does_not_invent_effects_or_leak_strings() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        let file = "src/a (b)#1.py";
        fs::create_dir(root.join("src"))?;
        fs::write(
            root.join(file),
            "def start():\n    unavailable()\nstart()\ndef reject(n):\n    if n < 0: raise ValueError('PRIVATE_STRING')\n    return n\n",
        )?;
        index::Engine::open(root)?.refresh(root, &Paths::new())?;
        let doc = fs::read_to_string(root.join(".codewaymark/index.md"))?;
        assert!(
            doc.contains("продолжение неизвестно") && doc.contains("start"),
            "{doc}"
        );
        assert!(
            doc.contains("n < 0 → throw ValueError") && !doc.contains("PRIVATE_STRING"),
            "{doc}"
        );
        assert!(doc.contains("%23") && doc.contains("%20"));
        assert!(doc.contains("Вне найденных входов"), "{doc}");
        Ok(())
    }
}
