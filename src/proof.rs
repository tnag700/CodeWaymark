//! A call site and the declaration it resolves to are different locations.
//! Use the other file's current card to check either end before joining them.
use super::coverage::{qualified, role};
use super::*;
use crate::flows::architecture::returns_value;
use std::rc::Rc;
#[path = "event_proof.rs"]
mod event_proof;
#[path = "route_site.rs"]
mod route_site;
#[path = "transitions.rs"]
mod transitions;

fn unique<T>(mut iter: impl Iterator<Item = T>) -> Option<T> {
    let first = iter.next()?;
    iter.next().is_none().then_some(first)
}

#[test]
fn audit23_links_use_the_same_qualified_participant_as_local_calls() {
    assert!(role("Billing.Shop", "a.cs", "Billing::Shop::Buy"));
    assert!(!role("Billing.Shop", "a.cs", "Other::Shop::Buy"));
}

// Preserve the absolute fingerprint for comparison with existing baselines.
fn relative_bindings(event: &Event) -> Option<String> {
    let mut transfers: Value = serde_json::from_str(&event.transfers).ok()?;
    let offset = |value: &mut Value| {
        if let Some(line) = value.as_u64().filter(|n| *n > 0) {
            *value = json!(line as i64 - i64::from(event.line));
        }
    };
    if let Some(bindings) = transfers[0].as_array_mut() {
        for binding in bindings {
            if let Some(n) = binding.get_mut("source_line") {
                offset(n);
            }
            if let Some(steps) = binding["derivations"].as_array_mut() {
                for step in steps {
                    if let Some(n) = step.get_mut("line") {
                        offset(n);
                    }
                }
            }
        }
    }
    Some(digest(transfers.to_string().as_bytes()))
}

fn result(event: &Event) -> Option<String> {
    let values: Value = serde_json::from_str(&event.transfers).ok()?;
    let name = values[3].as_str()?;
    (name != "return"
        && name != "_"
        && !name.is_empty()
        && name.chars().all(|c| c == '_' || c.is_alphanumeric()))
    .then(|| name.to_owned())
}

#[derive(Default)]
pub(super) struct Sources {
    cards: BTreeMap<String, Result<Rc<Evidence>, &'static str>>,
    reads: BTreeMap<String, String>,
    pub(super) profile: Option<Profile>,
}

#[derive(Default, Serialize)]
pub(super) struct Profile {
    external_loaded: usize,
    external_reused: usize,
    external_us: u128,
    reused_us: u128,
    revisited: usize,
    revisited_us: u128,
    #[serde(skip)]
    methods: BTreeSet<(String, String, u64)>,
}

impl Profile {
    pub(super) fn record(&mut self, step: &Step, evidence: &Evidence, elapsed: u128) {
        let Some(at) = step.check.line else { return };
        let mut owners = evidence
            .events
            .iter()
            .filter(|e| e.line == at)
            .filter_map(|e| Some((e.owner.as_ref()?, e.owner_line?)));
        let Some((name, line)) = owners.next() else {
            return;
        };
        if owners.all(|o| o == (name, line))
            && !self.methods.insert((step.file.clone(), name.clone(), line))
        {
            self.revisited += 1;
            self.revisited_us += elapsed;
        }
    }
}

#[test]
fn proof21_value_return_checks_the_keyword() {
    for (file, method, src, ok) in [
        (
            "price.ts",
            "returnAmount",
            "class Price { returnAmount() { return; } }",
            false,
        ),
        (
            "price.ts",
            "returnAmount",
            "class Price { returnAmount() { return 1; } }",
            true,
        ),
        (
            "price.ts",
            "f",
            "function f(){ return; /* return amount */ }",
            false,
        ),
        (
            "Price.cs",
            "Total",
            "class Price { int Total(){ try { return 1; } finally { throw new System.Exception(); } } }",
            false,
        ),
    ] {
        let exits = crate::flows::architecture::function_exits(file, src, 1, method);
        assert!(!exits.is_empty());
        assert_eq!(returns_value(&exits, 1), ok);
    }
}

impl Evidence {
    // Cards currently identify overloads by declaration line. Abstain if
    // the short type/member would fit two declarations, even on one line.
    fn declaration(&self, address: &Value) -> Option<Value> {
        let name = address["name"].as_str()?;
        let (scope, method) = name.rsplit_once("::")?;
        let short = format!("{}.{method}", scope.rsplit("::").next()?);
        let (symbol, line) = unique(
            self.declarations
                .iter()
                .filter(|(m, _)| qualified(m, &short)),
        )?;
        let signature = self.signatures.get(&(symbol.clone(), *line))?;
        (matches!(self.analyzer.as_str(),"Roslyn"|"TypeScript") && name == symbol && address["line"] == *line).then(
            || json!({"file":address["file"],"line":line,"symbol":symbol,"signature":signature}),
        )
    }

    fn resolved_call(&self, event: &Event) -> Option<&Value> {
        let precise = event.span.is_some() && !event.symbol_id.is_empty();
        unique(self.events.iter().filter(|e| {
            e.line == event.line
                && matches!(e.kind.as_str(), "call" | "unknown_call")
                && (!precise || e.span.is_none() || e.span == event.span)
        }))?;
        let (file, line) = event.destination.as_ref()?;
        let edge = unique(self.calls.iter().filter(|e| {
            e["line"] == event.line
                && (!precise
                    || (e["to"]["file"] == file.as_str()
                        && e["to"]["line"] == *line
                        && e["to"]["name"]
                            .as_str()
                            .is_some_and(|name| qualified(name, &event.name))))
        }))?;
        let transfers: Value = serde_json::from_str(&event.transfers).ok()?;
        let from = &edge["from"];
        let to = &edge["to"];
        (edge["provenance"] == self.analyzer
            && edge["test"] == false
            && from["name"] == event.owner.as_deref()?
            && from["line"] == event.owner_line?
            && to["file"] == file.as_str()
            && to["line"] == *line
            && qualified(to["name"].as_str()?, &event.name)
            && edge["arguments"].as_str()? == transfers[2].as_str().unwrap_or_default()
            && edge["result"].as_str()? == transfers[3].as_str().unwrap_or_default())
        .then_some(edge)
    }

    fn verified_site(&self, event: &Event, dest: &Evidence) -> Option<Value> {
        let call = self.resolved_call(event)?;
        if !dest.accepts_site(self, event) || event.span.is_none() {
            return None;
        }
        let owner = self.declaration(&call["from"])?;
        let definition = dest.declaration(&call["to"])?;
        unique(dest.incoming.iter().filter(|e| {
            e["compiler"] == self.analyzer
                && dest.analyzer == self.analyzer
                && e["from"] == call["from"]
                && e["to"] == call["to"]
                && e["line"] == event.line
        }))?;
        Some(json!({"definition":definition,
            "site":{"file":owner["file"],"line":event.line,"symbol":owner["symbol"],"span":event.span,
                "declaration":owner["line"],"signature":owner["signature"]},
            "provenance":self.analyzer}))
    }
}

impl Sources {
    pub(super) fn load(&mut self, root: &Path, file: &str) -> &Result<Rc<Evidence>, &'static str> {
        self.cards
            .entry(file.to_owned())
            .or_insert_with(|| Evidence::load(root, file).map(Rc::new))
    }

    fn get<'a>(
        &'a mut self,
        root: &Path,
        step: &Step,
        here: &'a Evidence,
        file: &str,
    ) -> Option<&'a Evidence> {
        if file == step.file {
            return Some(here);
        }
        if crate::flows::is_test(file) {
            return None;
        }
        let timing = self
            .profile
            .as_ref()
            .map(|_| (self.cards.contains_key(file), std::time::Instant::now()));
        let analyzer = self
            .load(root, file)
            .as_ref()
            .map(|e| e.analyzer.clone())
            .unwrap_or_default();
        if let (Some((cached, start)), Some(profile)) = (timing, &mut self.profile) {
            if cached {
                profile.external_reused += 1;
                profile.reused_us += start.elapsed().as_micros();
            } else {
                profile.external_loaded += 1;
                profile.external_us += start.elapsed().as_micros();
            }
        }
        self.reads.insert(file.to_owned(), analyzer);
        self.cards.get(file)?.as_deref().ok()
    }

    pub(super) fn prepare(
        &mut self,
        root: &Path,
        step: &mut Step,
        here: &Evidence,
        events: &[Row],
        tools: &[Row],
        http: Option<&(Vec<Row>, Vec<Row>)>,
    ) {
        step.tracking.relative_bindings = None;
        step.tracking.link = if step.edge.kind == "event" {
            step.event_route(events, here)
        } else {
            self.lookup(root, step, here)
        };
        if let Some(stages) = chain::operation_stages(step, &step.normalized_contract(), true) {
            for event in here.events.iter().filter(|e| {
                e.kind == "call"
                    && (step.first..=step.last).contains(&e.line)
                    && e.named_in(&stages)
            }) {
                if event.resolved()
                    && let Some((file, _)) = &event.destination
                {
                    self.get(root, step, here, file);
                }
            }
        }
        step.tracking.candidate = self.transition(root, step, here, tools, http);
        step.tracking.dependencies = std::mem::take(&mut self.reads);
    }

    fn implementation_call(
        &mut self,
        root: &Path,
        step: &Step,
        here: &Evidence,
        stage: &str,
    ) -> Option<Value> {
        let op = chain::operation(stage)?;
        if !stage.ends_with(')') || !op.contains('.') || here.implementations.is_empty() {
            return None;
        }
        let event = unique(here.events.iter().filter(|e| {
            e.kind == "call"
                && (step.first..=step.last).contains(&e.line)
                && e.named_in(&[stage])
                && step.targets(e)
        }))?;
        let call = here.resolved_call(event)?;
        let body = &call["from"];
        let target = &call["to"];
        let implementation = unique(here.implementations.iter().filter(|e| &e["from"] == body))?;
        let interface = &implementation["to"];
        if implementation["provenance"] != here.analyzer
            || implementation["test"] != false
            || !role(&step.origin, "", interface["name"].as_str()?)
            || !role(&step.target, "", target["name"].as_str()?)
            || !qualified(target["name"].as_str()?, op)
            || event.site.is_none()
        {
            return None;
        }
        let declared = self.get(root, step, here, interface["file"].as_str()?)?;
        if declared.analyzer != here.analyzer {
            return None;
        }
        let interface = declared.declaration(interface)?;
        let dest = self.get(root, step, here, target["file"].as_str()?)?;
        let mut link = here.verified_site(event, dest)?;
        link["interface"] = interface;
        link["dispatch"] = json!("unknown");
        Some(link)
    }

    // A wrapper must call a single method on this instance. Use the actual
    // compiler range: a missing site alone can also mean a complex receiver.
    fn delegation<'a>(
        dest: &'a Evidence,
        method: &str,
        line: u64,
        inputs: &[Value],
    ) -> Option<(&'a Event, Vec<Value>)> {
        let call = unique(dest.events.iter().filter(|e| {
            e.owner.as_deref() == Some(method)
                && e.owner_line == Some(line)
                && matches!(e.kind.as_str(), "call" | "unknown_call" | "write")
        }))?;
        if dest.analyzer != "Roslyn" || call.kind != "call" {
            return None;
        }
        let offsets = crate::syntax::Offsets::new(&dest.source);
        let [start, end] = call.span?.map(|n| offsets.byte(n));
        let (receiver, _) = dest.source.get(start..end)?.split_once('(')?;
        if !chain::identifier(
            receiver
                .trim()
                .strip_prefix("this.")
                .unwrap_or(receiver.trim()),
        ) {
            return None;
        }
        let transfers: Value = serde_json::from_str(&call.transfers).ok()?;
        let bindings = transfers[0].as_array()?;
        if bindings.is_empty()
            || !call
                .arguments
                .as_deref()?
                .split(',')
                .map(str::trim)
                .eq(bindings.iter().filter_map(|b| b["input"].as_str()))
        {
            return None;
        }
        let mut next = Vec::new();
        for b in bindings {
            let source = unique(inputs.iter().filter(|x| x["parameter"] == b["input"]))?;
            if source["forwarded"] != true || b["forwarded"] != true {
                return None;
            }
            next.push(json!({"input":source["input"],"parameter":b["parameter"]}));
        }
        Some((call, next))
    }

    // These are static assignments in a callee, not proof of persistence.
    // Only report inputs that can be named without exporting literal values.
    fn write_effect(
        &mut self,
        root: &Path,
        step: &Step,
        here: &Evidence,
        stages: &[&str],
    ) -> Option<Value> {
        let call = unique(here.events.iter().filter(|e| {
            e.kind == "call"
                && step.owns(e)
                && step.targets(e)
                && (step.first..=step.last).contains(&e.line)
                && e.named_in(stages)
        }))?;
        let stage = unique(
            stages
                .iter()
                .filter(|s| s.ends_with(')') && call.named_in(&[s])),
        )?;
        let (_, args) = stage.strip_suffix(')')?.split_once('(')?;
        let transfers: Value = serde_json::from_str(&call.transfers).ok()?;
        let inputs = transfers[0].as_array()?;
        let names = args.split(',').map(str::trim);
        if inputs.len() != names.clone().count()
            || inputs
                .iter()
                .zip(names)
                .any(|(b, n)| b["input"] != n && b["parameter"] != n)
            || !transfers[2]
                .as_str()?
                .split(',')
                .map(str::trim)
                .eq(inputs.iter().filter_map(|b| b["input"].as_str()))
        {
            return None;
        }
        let (file, line) = call.destination.as_ref()?;
        self.get(root, step, here, file)?;
        // Keep the wrapper available while loading and tracking the next file.
        let wrapper = self.cards.get(file).and_then(|r| r.as_ref().ok()).cloned();
        let dest = wrapper.as_deref().unwrap_or(here);
        let mut link = here.verified_site(call, dest)?;
        let method = link["definition"]["symbol"].as_str()?;
        let exits = || {
            crate::flows::architecture::function_exits(
                file,
                &dest.source,
                *line as u32,
                method.rsplit("::").next().unwrap_or(method),
            )
        };
        let next;
        let via;
        let (dest, file, line, method, inputs) =
            if let Some((inner, bindings)) = Self::delegation(dest, method, *line, inputs) {
                let (path, at) = inner.destination.as_ref()?;
                let leaf = self.get(root, step, here, path)?;
                via = Some(dest.verified_site(inner, leaf)?);
                let target = via.as_ref()?["definition"]["symbol"].as_str()?;
                if target.rsplit_once("::")?.0 != method.rsplit_once("::")?.0 {
                    return None;
                }
                unique(leaf.events.iter().filter(|e| {
                    e.owner.as_deref() == Some(target)
                        && e.owner_line == Some(*at)
                        && matches!(e.kind.as_str(), "call" | "unknown_call" | "write")
                }))?;
                next = bindings;
                (leaf, path, at, target, &next)
            } else {
                via = None;
                (dest, file, line, method, inputs)
            };
        let writes = || {
            dest.events.iter().filter(|e| {
                e.kind == "write"
                    && e.owner.as_deref() == Some(method)
                    && e.owner_line == Some(*line)
            })
        };
        let mut effects = vec![];
        for write in writes().filter(|e| e.resolved()) {
            let stored: Value = serde_json::from_str(&write.transfers).ok()?;
            let b = &stored[0][0];
            if b["parameter"] != "write" || b["forwarded"] != true || b["derivations"].is_array() {
                continue;
            }
            unique(stored[0].as_array()?.iter())?;
            unique(writes().filter(|e| e.name == write.name))?;
            let param = b["input"].as_str()?;
            let input =
                unique(inputs.iter().filter(|x| x["parameter"] == param))?["input"].as_str()?;
            if !input.split('.').all(chain::identifier) {
                continue;
            }
            let (storage, decl) = write.destination.as_ref()?;
            if via.is_some() {
                let mut lines = dest.source.lines();
                let preceding = lines
                    .by_ref()
                    .take(write.line as usize - 1)
                    .filter(|s| !s.trim().is_empty())
                    .last()?;
                let row = lines.next()?;
                let lhs = row.split_once('=')?.0.trim();
                let field = write.name.rsplit_once('.')?.1;
                if !(lhs.strip_prefix("this.") == Some(field)
                    || lhs == field && preceding.trim_end().ends_with(['{', ';']))
                    || !step.targets(write)
                {
                    return None;
                }
            }
            effects.push(json!({"file":file,"line":write.line,"symbol":write.name,
                "storage":storage,"declaration":decl,"parameter":param,"input":input}));
        }
        if !(1..=8).contains(&effects.len()) {
            return None;
        }
        let exits = exits();
        if exits.len() > 16 {
            return None;
        }
        for effect in &effects {
            let storage = self.get(root, step, here, effect["storage"].as_str()?)?;
            let name = effect["symbol"].as_str()?;
            let (_, n) = unique(storage.members.iter().filter(|(m, _)| qualified(m, name)))?;
            if storage.analyzer != "Roslyn" || effect["declaration"] != *n {
                return None;
            }
        }
        if let Some(via) = via {
            link["via"] = via;
        }
        link["writes"] = json!(effects);
        link["exits"] = json!(exits);
        Some(link)
    }

    fn file_effect(step: &Step, here: &Evidence, contract: &str) -> Option<Value> {
        let stages = chain::operation_stages(step, contract, true)?;
        let [stage] = stages.as_slice() else {
            return None;
        };
        let name = chain::operation(stage)?;
        let (_, args) = stage.strip_suffix(')')?.split_once('(')?;
        let write = unique(here.events.iter().filter(|e| {
            e.replacement.is_some()
                && e.kind == "call"
                && (step.first..=step.last).contains(&e.line)
                && step.owns(e)
        }))?;
        let pair = write.replacement.as_ref()?;
        let owner = write.owner.as_ref()?;
        let line = u32::try_from(write.owner_line?).ok()?;
        if here.analyzer != "Roslyn"
            || !qualified(owner, name)
            || !role(&step.target, &step.file, owner)
            || line < step.first
            || write.line.checked_add(pair.move_delta)? > step.last
        {
            return None;
        }
        let signature = here.signatures.get(&(owner.clone(), line))?;
        let params = signature
            .strip_prefix('(')?
            .strip_suffix(')')?
            .split(',')
            .map(str::trim);
        let names = args
            .split(',')
            .filter_map(|s| s.split_whitespace().next_back());
        if !params.eq(names) {
            return None;
        }
        let transfers: Value = serde_json::from_str(&write.transfers).ok()?;
        unique(
            transfers[1]
                .as_array()?
                .iter()
                .filter(|s| s["input"] == pair.input && s["forwarded"] == true),
        )?;
        Some(
            json!({"site":{"file":step.file,"line":write.line,"symbol":write.name},
            "definition":{"file":step.file,"line":line,"symbol":owner},
            "storage":pair.evidence(write.line)}),
        )
    }

    fn lookup(&mut self, root: &Path, step: &mut Step, here: &Evidence) -> Option<Value> {
        if step.first == 0 || step.last > here.lines || crate::flows::is_test(&step.file) {
            return None;
        }
        let contract = step.normalized_contract();
        let stages = chain::stages(&contract, true)?;
        match step.edge.kind.as_str() {
            "write" => {
                if let Some(link) = Self::file_effect(step, here, &contract) {
                    return Some(link);
                }
                // Only a named, direct parameter transfer into a resolved field.
                let [via, field] = stages.as_slice() else {
                    return self.write_effect(root, step, here, &stages);
                };
                if !contract.contains('→') || !field.contains('.') {
                    return self.write_effect(root, step, here, &stages);
                }
                let (_, args) = via.strip_suffix(')')?.split_once('(')?;
                let call = unique(here.events.iter().filter(|e| {
                    e.kind == "call"
                        && e.resolved()
                        && (step.first..=step.last).contains(&e.line)
                        && step.owns(e)
                        && e.named_in(&[*via])
                }))?;
                let received: Value = serde_json::from_str(&call.transfers).ok()?;
                if !received[2]
                    .as_str()?
                    .split(',')
                    .map(str::trim)
                    .eq(args.split(',').map(str::trim))
                {
                    return None;
                }
                let (file, line) = call.destination.as_ref()?;
                let dest = self.get(root, step, here, file)?;
                if !dest.accepts_site(here, call) {
                    return None;
                }
                let (method, _) = unique(dest.declarations.iter().filter(|(m, n)| {
                    u64::from(*n) == *line && qualified(m, &call.name.replace("::", "."))
                }))?;
                let write = unique(dest.events.iter().filter(|e| {
                    e.kind == "write"
                        && e.owner.as_ref() == Some(method)
                        && e.owner_line == Some(*line)
                        && e.resolved()
                        && step.targets(e)
                        && qualified(&e.name, field)
                }))?;
                let (storage, decl) = write.destination.as_ref()?;
                if storage != file || *decl > u64::from(dest.lines) {
                    return None;
                }
                let stored: Value = serde_json::from_str(&write.transfers).ok()?;
                let b = unique(stored[0].as_array()?.iter())?;
                if b["parameter"] != "write"
                    || b["forwarded"] != true
                    || b["derivations"].is_array()
                {
                    return None;
                }
                let parameter = b["input"].as_str()?;
                // A C# receiver can be passed by ref to an extension method.
                // A direct binding alone does not exclude that mutation.
                if file.ends_with(".cs")
                    && dest.events.iter().any(|e| {
                        e.owner_line == Some(*line)
                            && e.owner.as_ref() == Some(method)
                            && e.line <= write.line
                            && matches!(e.kind.as_str(), "call" | "unknown_call")
                            && e.site
                                .as_deref()
                                .is_none_or(|site| site.split('.').next() == Some(parameter))
                    })
                {
                    return None;
                }
                let source = unique(
                    received[0]
                        .as_array()?
                        .iter()
                        .filter(|x| x["parameter"] == parameter),
                )?;
                let input = source["input"].as_str()?;
                if !args.split(',').any(|arg| arg.trim() == input) {
                    return None;
                }
                Some(
                    json!({"site":{"file":step.file,"line":call.line,"symbol":call.owner.as_ref()?},
                    "definition":{"file":file,"line":line,"symbol":method},"input":input,"parameter":parameter,
                    "write":{"file":file,"line":write.line,"symbol":write.name,"declaration":decl}}),
                )
            }
            "return" => {
                let mut links = vec![];
                let mut verified = true;
                let mut results = BTreeSet::new();
                for event in here.events.iter().filter(|e| {
                    step.received_result(e)
                        && (step.first..=step.last).contains(&e.line)
                        && e.named_in(&stages)
                }) {
                    let (file, line) = event.destination.as_ref()?;
                    let target = self.get(root, step, here, file)?;
                    if !target.accepts_site(here, event) {
                        return None;
                    }
                    let (method, _) = unique(target.declarations.iter().filter(|(method, n)| {
                        u64::from(*n) == *line
                            && qualified(method, &event.name.replace("::", "."))
                            && role(&step.origin, file, method)
                    }))?;
                    let mut returned = target.events.iter().filter(|e| {
                        e.kind == "return"
                            && e.owner.as_ref() == Some(method)
                            && e.owner_line == Some(*line)
                    });
                    let returned_lines = returned.clone().map(|e| e.line).collect::<BTreeSet<_>>();
                    let first = returned.next()?;
                    let mut link = json!({"definition":{"file":file,"line":line,"symbol":method},
                        "result":result(event)?,"site":{"file":step.file,"line":event.line,"span":event.span,"symbol":event.owner.as_ref()?}});
                    let exits = crate::flows::architecture::function_exits(
                        file,
                        &target.source,
                        *line as u32,
                        method.rsplit("::").next()?,
                    );
                    let error = target.events.iter().any(|e| {
                        e.kind == "error"
                            && e.owner.as_ref() == Some(method)
                            && e.owner_line == Some(*line)
                    });
                    verified &= !error
                        && here.verified_site(event, target).is_some()
                        && results.insert(result(event)?)
                        && verified_exits(&returned_lines, &exits);
                    if exits.len() > 1 || returned.next().is_some() || error {
                        if !(2..=16).contains(&exits.len()) {
                            return None;
                        }
                        link["exits"] = json!(exits);
                    } else {
                        if !returns_value(&exits, first.line) {
                            return None;
                        }
                        link["return_line"] = json!(first.line);
                    }
                    links.push(link);
                }
                let mut first = links.first()?.clone();
                if verified
                    && links.iter().any(|l| l["exits"].is_array())
                    && stages
                        .iter()
                        .filter(|s| s.ends_with(')') && chain::operation(s).is_some())
                        .count()
                        == links.len()
                {
                    first["all_value_exits"] = json!(true);
                }
                if links.len() > 1 {
                    first["additional"] = Value::Array(links.split_off(1));
                }
                Some(first)
            }
            "call" => {
                if let Some(link) = self.implementation_call(root, step, here, stages.first()?) {
                    return Some(link);
                }
                let name = chain::operation(stages.first()?)?;
                let edge = unique(here.incoming.iter().filter(|edge| {
                    let from = &edge["from"];
                    let to = &edge["to"];
                    to["line"].as_u64().is_some_and(|n| {
                        (u64::from(step.first)..=u64::from(step.last)).contains(&n)
                    }) && to["name"]
                        .as_str()
                        .is_some_and(|s| qualified(s, name) && role(&step.target, &step.file, s))
                        && from["file"]
                            .as_str()
                            .zip(from["name"].as_str())
                            .is_some_and(|(file, method)| {
                                role(&step.origin, file, method) && !crate::flows::is_test(file)
                            })
                }))?;
                let from = &edge["from"];
                let to = &edge["to"];
                let file = from["file"].as_str()?;
                let def = to["line"].as_u64()?;
                unique(
                    here.declarations
                        .iter()
                        .filter(|(m, n)| to["name"] == m.as_str() && u64::from(*n) == def),
                )?;
                let caller = self.get(root, step, here, file)?;
                let at = edge["line"].as_u64()?;
                let event = unique(caller.events.iter().filter(|e| {
                    e.kind == "call"
                        && e.owner.as_deref() == from["name"].as_str()
                        && e.owner_line == from["line"].as_u64()
                        && u64::from(e.line) == at
                        && e.accepts_types(stages[0])
                        && qualified(&e.name, name)
                        && e.destination
                            .as_ref()
                            .is_some_and(|(path, line)| path == &step.file && *line == def)
                }))?;
                if !here.accepts_site(caller, event) {
                    return None;
                }
                step.tracking.relative_bindings = relative_bindings(event);
                Some(
                    json!({"binding_hash":digest(event.transfers.as_bytes()),"definition":{"file":step.file,"line":def,"symbol":to["name"]},
                    "site":{"file":file,"line":event.line,"span":event.span,"symbol":event.owner.as_ref()?}}),
                )
            }
            _ => None,
        }
    }
}

fn verified_exits(returns: &BTreeSet<u32>, exits: &[Value]) -> bool {
    let mut matched = BTreeSet::new();
    for exit in exits {
        if !matches!(exit["kind"].as_str(), Some("value" | "boolean" | "null")) {
            return false;
        }
        // The two arms of a conditional expression share a single return.
        let Some(line) = [&exit["line"], &exit["branch_line"]]
            .into_iter()
            .filter_map(|n| n.as_u64().map(|n| n as u32))
            .find(|at| returns.contains(at))
        else {
            return false;
        };
        matched.insert(line);
    }
    &matched == returns
}

fn names_route(stages: &[&str], channel: &str, method: &str) -> bool {
    let Some((publication, rest)) = stages.split_first() else {
        return false;
    };
    let Some(name) = chain::operation(publication) else {
        return false;
    };
    let published = if let Some((bus, key)) = channel.split_once('#') {
        if let Some((_, args)) = publication.split_once('(') {
            name.rsplit_once('.').is_some_and(|(receiver, api)| {
                qualified(bus, receiver)
                    && matches!(api, "emit" | "publish" | "Publish")
                    && crate::flows::topic(api, args).is_some_and(|(hash, _)| hash == key)
            })
        } else {
            ["emit", "publish"]
                .into_iter()
                .any(|api| &digest(format!("{api}:{name}").as_bytes())[..24] == key)
        }
    } else {
        let event = channel.rsplit('.').next().unwrap();
        qualified(channel, name)
            || name.strip_suffix(".Invoke").is_some_and(|receiver| {
                qualified(channel, receiver)
                    || publication.split_once('(').is_some_and(|(_, args)| {
                        args.split([',', ')']).next().map(str::trim) == Some(event)
                    })
            })
    };
    published
        && rest
            .first()
            .is_none_or(|next| chain::operation(next).is_some_and(|op| qualified(method, op)))
}

#[test]
fn audit24_multiple_publishers_and_detach_are_only_hints() {
    let (mut step, here) = chain::tests::fixture("Changed → Store.handle()", vec![]);
    step.edge.kind = "event".into();
    step.check = Check::status("review");
    let row = Row::new("event", "source.ts", 2, "send".into(), "inferred", 1).data(
        json!({"channel":"Service.Changed","from":"Service::send","alternatives":1,
            "handler":{"file":"service.ts","line":4,"symbol":"Store::handle"},
            "subscription":{"file":"service.ts","line":1,"symbol":"Store::init"},
            "publisher_sites":2,"possible_unsubscribe_line":8}),
    );
    let mut second = row.clone();
    second.line = 10;
    assert!(step.event_route(&[row.clone(), second], &here).is_none());
    let link = step.event_route(&[row], &here).unwrap();
    step.apply_link(link);
    assert_eq!(step.check.coverage(), "partial");
    assert_eq!(step.assessment()["event"]["publisher_sites"], 2);
    assert_eq!(step.assessment()["event"]["possible_unsubscribe_line"], 8);
}

#[test]
fn wiring27_in_a_third_file_uses_its_own_range_and_keeps_lifetime_hints() {
    let (mut step, here) = chain::tests::fixture("Changed → Store.handle()", vec![]);
    step.edge.kind = "event".into();
    step.check = Check::status("review");
    let mut row = Row::new("event", "source.ts", 2, "send".into(), "inferred", 1).data(
        json!({"channel":"Service.Changed","from":"Service::send","alternatives":1,
            "handler":{"file":"store.ts","line":4,"symbol":"Store::handle"},
            "subscription":{"file":"service.ts","line":3,"symbol":"Wire::init"},
            "handler_id":"callback","subscription_state":"unknown"}),
    );
    let link = step.event_route(&[row.clone()], &here).unwrap();
    step.apply_link(link);
    assert_eq!(step.check.line, Some(3));
    assert_eq!(step.assessment()["event"]["handler_id"], "callback");
    assert_eq!(step.assessment()["event"]["subscription_state"], "unknown");
    row.data["subscription"]["file"] = json!("elsewhere.ts");
    assert!(step.event_route(&[row], &here).is_none());
}

#[test]
fn event22_matches_only_the_published_topic_and_named_handler() {
    let channel = format!("bus#{}", &digest(b"emit:order.ready")[..24]);
    for (contract, expected) in [
        ("order.ready → View.receive()", true),
        ("bus.emit('order.ready', data) → receive()", true),
        ("other.emit('order.ready', data) → receive()", false),
        ("bus.publish('order.ready', data) → receive()", false),
        ("bus.emit('other', data) → receive()", false),
        ("order.ready → Other.receive()", false),
        ("other → order.ready()", false),
    ] {
        assert_eq!(
            names_route(
                &chain::stages(contract, true).unwrap(),
                &channel,
                "View::receive"
            ),
            expected,
            "{contract}"
        );
    }
}

impl Step {
    // An implemented method identifies the declaration, never the runtime
    // receiver. Require the exact declaration line as well as its symbol.
    fn local_declaration<'a>(&self, evidence: &'a Evidence, op: &str) -> Option<&'a (String, u32)> {
        unique(evidence.declarations.iter().filter(|(method, line)| {
            if !(self.first..=self.last).contains(line) {
                return false;
            }
            let participants = [&self.origin, &self.target];
            op.contains('.')
                && qualified(method, op)
                && participants.iter().any(|p| self.owner_in(p, Some(method)))
                || evidence.implementations.iter().any(|edge| {
                    edge["from"]["name"] == method.as_str()
                        && edge["from"]["line"] == *line
                        && edge["to"]["name"].as_str().is_some_and(|interface| {
                            qualified(interface, op)
                                && participants.iter().any(|p| role(p, "", interface))
                        })
                })
        }))
    }

    fn event_route(&self, events: &[Row], here: &Evidence) -> Option<Value> {
        if self.first == 0 || self.last > here.lines {
            return None;
        }
        let contract = self.normalized_contract();
        let stages = chain::stages(&contract, true)?;
        let inside =
            |file: &str, line: u32| file == self.file && (self.first..=self.last).contains(&line);
        unique(events.iter().filter_map(|row| {
            let data = &row.data;
            let channel = data["channel"].as_str()?;
            let dest = &data["handler"];
            let subscriber = &data["subscription"];
            let file = dest["file"].as_str()?;
            let method = dest["symbol"].as_str()?;
            let from = data["from"].as_str()?;
            if row.kind != "event"
                || data["alternatives"].as_u64()? > 8
                || !role(&self.origin, &row.file, from)
                || !role(&self.target, file, method)
                || !names_route(&stages, channel, method)
                || !(inside(&row.file, row.line)
                    || inside(file, dest["line"].as_u64()? as u32)
                    || inside(
                        subscriber["file"].as_str()?,
                        subscriber["line"].as_u64()? as u32,
                    ))
            {
                return None;
            }
            let mut context = json!({"publisher_sites":data["publisher_sites"],
                "subscriptions":data["alternatives"],"delivery":"unknown"});
            for key in ["handler_id", "subscription_state"] {
                if let Some(value) = data.get(key) {
                    context[key] = value.clone();
                }
            }
            if let Some(line) = data["possible_unsubscribe_line"].as_u64() {
                context["possible_unsubscribe_line"] = json!(line);
            }
            Some(
                json!({"site":{"file":row.file,"line":row.line,"symbol":from},"channel":channel,
                "definition":dest,"subscription":subscriber,"inferred":true,"event":context}),
            )
        }))
    }

    pub(super) fn apply_link(&mut self, mut link: Value) {
        if self.check.status != "review" {
            return;
        }
        self.tracking.compare_local(&self.check);
        // Counts and removal hints describe possible lifetimes. Keep the
        // fingerprint of the original publication/subscription pair stable.
        self.tracking.event_context = link.as_object_mut().and_then(|o| o.remove("event"));
        let site = &link["site"];
        let def = &link["definition"];
        if self.edge.kind == "event" {
            let local = if site["file"] == self.file
                && site["line"]
                    .as_u64()
                    .is_some_and(|n| (self.first..=self.last).contains(&(n as u32)))
            {
                site
            } else if def["file"] == self.file
                && def["line"]
                    .as_u64()
                    .is_some_and(|n| (self.first..=self.last).contains(&(n as u32)))
            {
                def
            } else {
                &link["subscription"]
            };
            self.check.evidence = "event_route";
            self.check.proof = Some(format!(
                "{} → {} → {}",
                site["symbol"].as_str().unwrap(),
                link["channel"].as_str().unwrap(),
                def["symbol"].as_str().unwrap()
            ));
            self.check.line = local["line"].as_u64().map(|n| n as u32);
        } else if self.edge.kind == "write" && link["storage"].is_object() {
            self.check.evidence = "file_replace";
            self.check.line = site["line"].as_u64().map(|n| n as u32);
            self.check.proof = Some(format!(
                "{} → {} → {}",
                link["storage"]["input"],
                link["storage"]["temporary"],
                link["storage"]["destination"]
            ));
        } else if self.check.evidence == "effect_call" && link["writes"].is_array() {
            self.check.evidence = "write_effect";
        } else if self.edge.kind == "write" && link["write"].is_object() {
            self.check.evidence = "write_route";
            self.check.line = site["line"].as_u64().map(|n| n as u32);
            self.check.proof = Some(format!(
                "{} → {} → {}",
                link["input"].as_str().unwrap(),
                link["parameter"].as_str().unwrap(),
                link["write"]["symbol"].as_str().unwrap()
            ));
        } else if self.edge.kind == "return" && self.check.evidence == "result_site" {
            let alternatives = link["exits"].is_array()
                || link["additional"]
                    .as_array()
                    .is_some_and(|links| links.iter().any(|l| l["exits"].is_array()));
            self.check.evidence = if alternatives && link["all_value_exits"] == true {
                "result_branches"
            } else if alternatives {
                "result_alternatives"
            } else {
                "result_binding"
            };
        } else if link["interface"].is_object() {
            if self.check.evidence != "target"
                || self.check.line.map(u64::from) != site["line"].as_u64()
            {
                return;
            }
            self.check.evidence = "implementation_call";
            self.check.proof = Some(format!(
                "{} · {}",
                link["interface"]["symbol"].as_str().unwrap(),
                self.check.proof.as_deref().unwrap_or_default()
            ));
        } else if self.edge.kind == "call" && self.check.evidence != "tool_handler" {
            self.check.evidence = "incoming_call";
            self.check.line = def["line"].as_u64().map(|n| n as u32);
            self.check.proof = Some(format!(
                "{} L{} → {} L{}",
                site["symbol"].as_str().unwrap(),
                site["line"],
                def["symbol"].as_str().unwrap(),
                def["line"]
            ));
        } else {
            return;
        }
        self.check.transfers.push_str(&link.to_string());
        if matches!(
            self.check.evidence,
            "result_binding"
                | "incoming_call"
                | "implementation_call"
                | "result_branches"
                | "file_replace"
        ) {
            self.check.status = "matched";
        }
        self.tracking.link = Some(link);
    }
}

fn call_at<'a>(evidence: &'a Evidence, op: &Value) -> Option<&'a Event> {
    let name = op["operation"].as_str()?;
    unique(evidence.events.iter().filter(|e| {
        e.kind == "call"
            && e.resolved()
            && op["line"] == e.line
            && op
                .get("span")
                .is_none_or(|s| e.span.is_some_and(|p| s[0] == p[0] && s[1] == p[1]))
            && op["owner"].as_str() == e.owner.as_deref()
            && e.owner_line.is_some()
            && (qualified(&e.name, name) || e.site.as_deref() == Some(name))
    }))
}

fn confirmed<'a>(
    step: &Step,
    evidence: &'a Evidence,
    op: &Value,
    sources: &Sources,
) -> Option<&'a Event> {
    let event = call_at(evidence, op)?;
    let (file, line) = event.destination.as_ref()?;
    let target = if *file == step.file {
        evidence
    } else {
        sources.cards.get(file)?.as_deref().ok()?
    };
    if !target.accepts_site(evidence, event) {
        return None;
    }
    unique(target.declarations.iter().filter(|(name, n)| {
        u64::from(*n) == *line && qualified(name, &event.name.replace("::", "."))
    }))?;
    Some(event)
}

fn connected(
    step: &Step,
    evidence: &Evidence,
    sources: &Sources,
    left: &Value,
    right: &Value,
) -> Option<()> {
    if left["kind"] == "caller" && right["kind"] == "declaration" {
        return (left["target_line"] == right["line"]).then_some(());
    }
    if right["kind"] == "result" {
        let event = confirmed(step, evidence, left, sources)?;
        return (right["line"] == event.line && right["operation"] == result(event)?).then_some(());
    }
    let next = confirmed(step, evidence, right, sources)?;
    if left["kind"] == "declaration" {
        return (left["owner"] == right["owner"] && left["line"].as_u64() == next.owner_line)
            .then_some(());
    }
    let first = confirmed(step, evidence, left, sources)?;
    if first.owner != next.owner || first.owner_line != next.owner_line || first.line >= next.line {
        return None;
    }
    let id = result(first)?;
    if next
        .site
        .as_deref()
        .is_some_and(|s| s.split_once('.').is_some_and(|(r, _)| r == id))
        && crate::flows::receiver::linked(
            &step.file,
            &evidence.source,
            first.owner_line? as u32,
            first.owner.as_deref()?.rsplit("::").next()?,
            (first.line, &first.name),
            (next.line, &next.name),
            &id,
        )
    {
        return Some(());
    }
    let args: Value = serde_json::from_str(&next.transfers).ok()?;
    unique(args[0].as_array()?.iter().filter(|b| {
        b["input"] == id
            && b["source_line"] == first.line
            && b["parameter"].as_str().is_some_and(|p| !p.is_empty())
    }))?;
    let mut lines = evidence.source.lines().skip((first.line - 1) as usize);
    let producer = lines.next()?.trim_start();
    let use_site = lines
        .nth((next.line - first.line - 1) as usize)?
        .trim_start();
    let (lhs, rhs) = producer.split_once('=')?;
    if lhs.split_whitespace().next_back() != Some(&id)
        || lhs.contains(['(', ')', ';'])
        || rhs.trim_end_matches(';').contains([';', '='])
        || use_site.trim_end_matches(';').contains([';', '='])
        || !use_site
            .strip_prefix(next.site.as_deref().unwrap_or(&next.name))?
            .trim_start()
            .starts_with('(')
    {
        return None;
    }
    let method = first.owner.as_deref()?.rsplit("::").next()?;
    let flow = crate::control::analyze(
        &step.file,
        &evidence.source,
        first.owner_line? as u32,
        method,
    )?;
    (flow.unique_source(&id, next.line) == Some(first.line)).then_some(())
}

impl Step {
    // A name in a contract is only a local witness. Keep the existing scope
    // and ambiguity checks from details, and never turn it into delivery.
    pub(super) fn local_fact(&self, evidence: &Evidence, items: &mut [Value]) -> Option<Check> {
        if crate::flows::is_test(&self.file) || self.last > evidence.lines {
            return None;
        }
        let contract = self.normalized_contract();
        let stages = chain::stages(&contract, true)?;
        let mut witness = None;
        for i in 0..items.len() {
            // A bare field, a method and a constructor can share the same
            // displayed name. Never fill gaps across such stages.
            if items[i]["status"] == "ambiguous"
                || items[i]["status"] == "missing"
                    && items
                        .iter()
                        .enumerate()
                        .any(|(j, v)| i != j && v["operation"] == items[i]["operation"])
            {
                continue;
            }
            let item = &mut items[i];
            let Some(name) = item["operation"].as_str() else {
                continue;
            };
            let bare = stages.contains(&name);
            if item["status"] == "missing"
                && (bare && name.contains('.')
                    || stages
                        .iter()
                        .any(|s| s.ends_with(')') && chain::operation(s) == Some(name)))
                && let Some((method, line)) = self.local_declaration(evidence, name)
            {
                *item = json!({"operation":name,"status":"found","line":line,"owner":method,"kind":"declaration"});
            }
            if item["kind"] == "declaration"
                && item["outside_range"] != true
                && (!bare || item["operation"].as_str()?.contains('.'))
            {
                witness.get_or_insert_with(|| Check {
                    status: "review",
                    evidence: "declaration_detail",
                    line: item["line"].as_u64().map(|n| n as u32),
                    proof: item["owner"]
                        .as_str()
                        .map(|m| format!("indexed declaration · {m}")),
                    transfers: String::new(),
                });
                continue;
            }
            let publication = item["status"] == "found" && self.edge.kind == "event";
            if !bare && !publication {
                continue;
            }
            let name = item["operation"].as_str()?;
            if let Some(event) = unique(evidence.events.iter().filter(|e| {
                (self.first..=self.last).contains(&e.line)
                    && e.owner_line.is_some()
                    && (self.owns(e) || self.owner_in(&self.target, e.owner.as_deref()))
                    && e.resolved()
                    && e.named_in(&[name])
                    && (bare || e.kind == "event")
                    && match e.kind.as_str() {
                        "call" => true,
                        "read" => {
                            self.owns(e) && matches!(self.edge.kind.as_str(), "write" | "event")
                        }
                        "write" => name.contains('.') && contract.contains('→'),
                        "event" => self.edge.kind == "event",
                        _ => false,
                    }
            })) {
                if item["status"] == "missing" {
                    *item = json!({"operation":name,"status":"found","line":event.line,"owner":event.owner});
                }
                if item["line"] == event.line && item["owner"].as_str() == event.owner.as_deref() {
                    witness.get_or_insert_with(|| self.observation(event, "review", "local_fact"));
                }
            }
        }
        witness
    }

    pub(super) fn complete_operations(&self, evidence: &Evidence, items: &mut [Value]) {
        if let Some(link) = &self.tracking.link {
            let def = &link["definition"];
            if self.check.evidence == "incoming_call"
                && items[0]["status"] == "missing"
                && items[0]["operation"]
                    .as_str()
                    .is_some_and(|name| qualified(def["symbol"].as_str().unwrap(), name))
            {
                items[0] = json!({"kind":"declaration","status":"found","operation":items[0]["operation"],"line":def["line"],"owner":def["symbol"]});
            }
            if self.check.evidence == "result_binding"
                && items.len() == 2
                && items[1]["status"] == "missing"
                && items[1]["operation"] == link["result"]
                && items[0]["line"] == link["site"]["line"]
                && chain::stages(&self.normalized_contract(), false)
                    .is_some_and(|s| s.len() == 2 && link["result"] == s[1])
            {
                items[1] = json!({"kind":"result","status":"found","operation":link["result"],"line":link["site"]["line"],"owner":link["site"]["symbol"]});
            }
        }
        if let Some((call, method, line)) = self.caller_before(evidence, items) {
            items[0] = json!({"operation":items[0]["operation"],"kind":"caller","status":"found","line":call.line,"owner":call.owner,"target_line":line,"outside_range":true});
            items[1] = json!({"operation":items[1]["operation"],"kind":"declaration","status":"found","line":line,"owner":method,"outside_range":true});
        }
    }

    fn caller_before<'a>(
        &self,
        evidence: &'a Evidence,
        items: &[Value],
    ) -> Option<(&'a Event, &'a str, u32)> {
        let [first, second, rest @ ..] = items else {
            return None;
        };
        if first["status"] != "missing" || second["status"] != "missing" {
            return None;
        }
        let contract = self.normalized_contract();
        let stages = chain::stages(&contract, false)?;
        if stages.len() != items.len()
            || chain::operation(stages[0]) != first["operation"].as_str()
            || chain::operation(stages[1]) != second["operation"].as_str()
        {
            return None;
        }
        let from = first["operation"].as_str()?;
        let to = second["operation"].as_str()?;
        let (method, line) = unique(evidence.declarations.iter().filter(|(m, n)| {
            *n < self.first
                && qualified(m, to)
                && rest.iter().any(|op| {
                    op["status"] == "found"
                        && op["owner"] == m.as_str()
                        && evidence.events.iter().any(|e| {
                            op["line"] == e.line
                                && e.owner.as_ref() == Some(m)
                                && e.owner_line == Some(u64::from(*n))
                        })
                })
        }))?;
        let event = unique(evidence.events.iter().filter(|e| {
            e.kind == "call"
                && e.line < self.first
                && e.accepts_types(stages[1])
                && e.owner
                    .as_deref()
                    .is_some_and(|owner| qualified(owner, from))
                && e.owner_line.is_some()
                && self.owns(e)
                && qualified(&e.name, to)
                && qualified(method, &e.name.replace("::", "."))
                && e.destination
                    .as_ref()
                    .is_some_and(|(file, n)| file == &self.file && *n == u64::from(*line))
        }))?;
        unique(
            evidence
                .declarations
                .iter()
                .filter(|(m, n)| n == line && qualified(m, &event.name.replace("::", "."))),
        )?;
        Some((event, method, *line))
    }

    pub(super) fn classify_target(&mut self, evidence: Option<&Evidence>, sources: &Sources) {
        self.tracking.target = None;
        self.tracking.arguments = None;
        let Some(here) = evidence else { return };
        let direct = self.check.evidence == "participants";
        if self.check.evidence == "modeled_write" {
            self.tracking.target = Some("modeled_effect");
            return;
        }
        if self.edge.kind != "call" || !matches!(self.check.status, "matched" | "review") {
            return;
        }
        let contract = self.normalized_contract();
        let Some(parts) = chain::operation_stages(self, &contract, true) else {
            return;
        };
        // Incoming evidence was checked against the caller's card. Local
        // operations in the destination are not that call site.
        if self.check.evidence == "incoming_call" {
            self.tracking.target = Some("local_declaration");
            return;
        }
        let mut candidates = here.events.iter().filter(|e| {
            matches!(e.kind.as_str(), "call" | "unknown_call")
                && (self.first..=self.last).contains(&e.line)
                && (direct || self.check.line.is_none_or(|line| e.line == line))
                && (e.named_in(&parts)
                    || !direct
                        && e.kind == "unknown_call"
                        && parts
                            .iter()
                            .filter_map(|s| chain::operation(s))
                            .any(|op| qualified(&e.name, op)))
                && (!direct || self.targets(e) && self.owns(e))
        });
        let Some(event) = candidates.next() else {
            return;
        };
        let local = |e: &Event| {
            let Some((file, _)) = &e.destination else {
                return false;
            };
            let dest = if file == &self.file {
                Some(here)
            } else {
                sources.cards.get(file).and_then(|r| r.as_deref().ok())
            };
            dest.is_some_and(|d| d.accepts_site(here, e))
        };
        let repeated = candidates.clone().next().is_some();
        let typed = matches!(here.analyzer.as_str(), "Roslyn" | "TypeScript")
            || !event.symbol_id.is_empty();
        // Resolve repeated sites only inside the same verified method and
        // receiver. Literal or derived data never counts as an exact identifier.
        if direct && repeated && !event.symbol_id.is_empty() {
            let sites = std::iter::once(event).chain(candidates.clone());
            if sites.clone().all(|e| {
                e.symbol_id == event.symbol_id
                    && e.destination == event.destination
                    && e.owner == event.owner
                    && e.owner_line == event.owner_line
                    && e.site == event.site
                    && local(e)
            }) && let Some(chosen) =
                unique(sites.filter(|e| e.argument_comparison(&parts) == Some("same_identifiers")))
            {
                self.check = self.observation(chosen, "matched", "participants");
                self.tracking.target = Some("local_declaration");
                self.tracking.arguments = Some("same_identifiers");
                if let Some(items) = self.operations.as_mut().and_then(Value::as_array_mut)
                    && let Some(item) = unique(items.iter_mut().filter(|op| {
                        op["status"] == "ambiguous"
                            && op["operation"]
                                .as_str()
                                .is_some_and(|n| chosen.named_in(&[n]))
                    }))
                {
                    item["status"] = json!("found");
                    item["line"] = json!(chosen.line);
                    item["owner"] = json!(chosen.owner);
                    item["span"] = json!(chosen.span);
                }
                return;
            }
        }
        let class = if repeated && (!direct || typed) {
            // Distinct nested operations can each have a verified declaration.
            // Never select the first of several sites for one requested operation.
            let mut names = BTreeSet::new();
            if direct
                && std::iter::once(event)
                    .chain(candidates)
                    .all(|e| names.insert(&e.name) && !e.symbol_id.is_empty() && local(e))
            {
                "local_declaration"
            } else {
                "ambiguous"
            }
        } else if event.kind == "unknown_call" {
            "unresolved"
        } else if !event.resolved() {
            if event.symbol_id.is_empty() {
                "name_only"
            } else {
                "external_declaration"
            }
        } else if event.symbol_id.is_empty() {
            "indexed_location"
        } else if local(event) {
            "local_declaration"
        } else {
            "stale_or_missing"
        };
        self.tracking.target = Some(class);
        if !repeated && event.kind == "call" {
            self.tracking.arguments = Some(event.argument_comparison(&parts).unwrap_or("unknown"));
        }
        if direct && !(class == "local_declaration" || class == "indexed_location" && !typed) {
            self.check.status = "review";
            if class == "ambiguous" || class == "stale_or_missing" {
                self.check.proof = None;
                self.check.transfers.clear();
            }
            self.check.evidence = if class == "external_declaration" {
                "external_call"
            } else {
                "unverified_target"
            };
        }
    }

    pub(super) fn path_status(&mut self, evidence: &Evidence, sources: &Sources) -> &'static str {
        if !matches!(self.check.status, "matched" | "review") {
            return "unverified";
        }
        let Some(items) = self.operations.as_ref().and_then(Value::as_array) else {
            return "unsupported";
        };
        let contract = self.normalized_contract();
        let Some(parts) = chain::operation_stages(self, &contract, true) else {
            return "unsupported";
        };
        if parts.len() != items.len()
            || parts
                .iter()
                .zip(items)
                .any(|(stage, op)| chain::operation(stage) != op["operation"].as_str())
        {
            return "unsupported";
        }
        if chain::operation_stages(self, &contract, false).is_some_and(|stages| stages == parts) {
            self.tracking.linked_pairs = items
                .windows(2)
                .enumerate()
                .filter(|(_, pair)| {
                    pair.iter().all(|op| op["status"] == "found")
                        && connected(self, evidence, sources, &pair[0], &pair[1]).is_some()
                })
                .map(|(i, _)| [i, i + 1])
                .collect();
        }
        if items.iter().any(|op| op["status"] == "ambiguous") {
            return "ambiguous";
        }
        if items.iter().any(|op| op["status"] != "found") {
            return "partial";
        }
        if items.len() == 1 {
            return "single";
        }
        if self.tracking.linked_pairs.len() + 1 == items.len() {
            return "linked";
        }
        "unlinked"
    }
}

impl Event {
    fn argument_comparison(&self, parts: &[&str]) -> Option<&'static str> {
        let stage = unique(
            parts
                .iter()
                .filter(|s| self.named_in(&[s]) && s.ends_with(')')),
        )?;
        let (_, expected) = stage.strip_suffix(')')?.split_once('(')?;
        let actual = self.arguments.as_deref()?;
        let simple = |s: &str| {
            s.split(',')
                .all(|arg| arg.trim().split('.').all(chain::identifier))
        };
        if !simple(expected) || !simple(actual) {
            return None;
        }
        Some(
            if expected
                .split(',')
                .map(str::trim)
                .eq(actual.split(',').map(str::trim))
            {
                "same_identifiers"
            } else {
                "different_identifiers"
            },
        )
    }
}

impl Evidence {
    fn accepts_site(&self, caller: &Evidence, event: &Event) -> bool {
        if event.symbol_id.is_empty()
            && !matches!(caller.analyzer.as_str(), "Roslyn" | "TypeScript")
        {
            return true;
        }
        let (Some(span), Some((file, line))) = (event.span, &event.destination) else {
            return false;
        };
        self.analyzer == caller.analyzer
            && self.identifies(event)
            && unique(caller.events.iter().filter(|e| {
                e.span == Some(span) && matches!(e.kind.as_str(), "call" | "unknown_call")
            }))
            .is_some()
            && !caller.calls.iter().any(|edge| {
                edge["line"] == event.line
                    && edge["to"]["file"] == file.as_str()
                    && edge["to"]["line"] == *line
                    && edge["to"]["name"]
                        .as_str()
                        .is_some_and(|n| qualified(n, &event.name))
                    && edge
                        .get("span")
                        .is_some_and(|s| s[0] != span[0] || s[1] != span[1])
            })
    }

    fn identifies(&self, event: &Event) -> bool {
        self.identities
            .get(&event.symbol_id)
            .is_some_and(|(name, line)| {
                *line > 0
                    && event
                        .destination
                        .as_ref()
                        .is_some_and(|(_, n)| u64::from(*line) == *n)
                    && qualified(name, &event.name.replace("::", "."))
            })
    }
}
