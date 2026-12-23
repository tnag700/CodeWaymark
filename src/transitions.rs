//! Strengthen a local observation only with a directed, compiler-bound site.
//! The query must read all participating cards before the generation check.
use super::*;

impl Sources {
    pub(super) fn transition(
        &mut self,
        root: &Path,
        step: &Step,
        here: &Evidence,
        tools: &[Row],
        http: Option<&(Vec<Row>, Vec<Row>)>,
    ) -> Option<(&'static str, Value)> {
        if step.first == 0
            || step.last > here.lines
            || crate::flows::is_test(&step.file)
            || !matches!(here.analyzer.as_str(), "Roslyn" | "TypeScript")
        {
            return None;
        }
        let kind = step.edge.kind.as_str();
        let contract = step.normalized_contract();
        let stages = chain::stages(&contract, true)?;
        let range = step.first..=step.last;
        let local = |e: &&Event| range.contains(&e.line) && step.targets(e) && e.resolved();
        match kind {
            "event" => {
                let link = step.tracking.link.as_ref()?;
                Some(("event_binding", self.event_proof(root, step, here, link)?))
            }
            "call" if step.route().is_some() => {
                let route = step.route()?;
                let row = step.http_evidence(http)?;
                let registration = row.line?;
                let method = unique(here.events.iter().filter(|e| {
                    e.kind == "call"
                        && e.line == registration
                        && !e.resolved()
                        && e.name
                            .strip_prefix("EndpointRouteBuilderExtensions.Map")
                            .is_some_and(|verb| verb.eq_ignore_ascii_case(route.0))
                        && step.owns(e)
                }))?;
                let event = unique(here.events.iter().filter(local).filter(|e| {
                    e.kind == "call"
                        && e.owner
                            .as_deref()
                            .and_then(|n| n.split_once('@'))
                            .is_some_and(|(owner, _)| Some(owner) == method.owner.as_deref())
                }))?;
                let (_, pos) = event.owner.as_deref()?.split_once('@')?;
                let (l, c) = pos.split_once('.')?;
                let address = (l.parse().ok()?, c.parse().ok()?);
                if row.evidence != "http_route"
                    || !route_site::contains(
                        &step.file,
                        &here.source,
                        route,
                        registration,
                        address,
                        event.line,
                    )
                {
                    return None;
                }
                // Roslyn records the enclosing named method on the reverse edge.
                // Match that address only after validating the exact closure span.
                let mut site = event.clone();
                site.owner.clone_from(&method.owner);
                site.owner_line = method.owner_line;
                let mut proof = self.call_target(root, step, here, &site)?;
                proof["registration"] =
                    json!({"line":registration,"closure":address,"verb":route.0});
                Some(("endpoint_call", proof))
            }
            "call" if step.tool_name().is_some() => {
                let check = step.tool_handler(here, tools)?;
                let channel = crate::flows::tool_channel(step.tool_name()?);
                let row = unique(tools.iter().filter(|r| {
                    r.file == step.file
                        && Some(r.line) == check.line
                        && r.data["channel"] == channel
                }))?;
                let handler = row.to.as_ref()?;
                let event = unique(here.events.iter().filter(local).filter(|e| {
                    e.kind == "call"
                        && e.owner.as_deref() == row.data["to"].as_str()
                        && e.owner_line == Some(handler.line.into())
                }))?;
                let mut proof = self.call_target(root, step, here, event)?;
                proof["registration"] =
                    json!({"line":row.line,"handler":handler.line,"dispatch":"unknown"});
                Some(("registered_call", proof))
            }
            "error" => {
                let names: Vec<_> = chain::independent(&stages)
                    .into_iter()
                    .map(|(s, _)| s)
                    .filter(|s| s.ends_with(')'))
                    .collect();
                let mut handlers = BTreeMap::new();
                let mut sites = Vec::new();
                for e in here
                    .events
                    .iter()
                    .filter(local)
                    .filter(|e| e.kind == "call" && step.owns(e) && e.named_in(&names))
                {
                    let owner = e.owner.as_deref()?;
                    let declaration = e.owner_line? as u32;
                    let calls = handlers.entry((owner, declaration)).or_insert_with(|| {
                        crate::flows::error_paths::handlers(
                            &step.file,
                            &here.source,
                            declaration,
                            owner.rsplit("::").next().unwrap(),
                        )
                    });
                    let Some(handler) = unique(calls.iter().filter(|c| {
                        c["line"] == e.line
                            && c["name"].as_str().is_some_and(|n| qualified(&e.name, n))
                    })) else {
                        continue;
                    };
                    let mut proof = self.call_target(root, step, here, e)?;
                    proof["handler"] = handler.clone();
                    sites.push(proof);
                    if sites.len() > 16 {
                        return None;
                    }
                }
                let mut proof = sites.first()?.clone();
                if sites.len() > 1 {
                    proof["additional"] = Value::Array(sites.split_off(1));
                }
                Some(("handler_call", proof))
            }
            "write" => {
                let event = unique(
                    here.events
                        .iter()
                        .filter(local)
                        .filter(|e| e.kind == "write" && step.owns(e)),
                )?;
                let owner = event.owner.as_deref()?;
                let (name, args) = stages.first()?.strip_suffix(')')?.split_once('(')?;
                if !name.contains('.') || !qualified(owner, name) {
                    return None;
                }
                let edge = unique(here.writes.iter().filter(|w| w["line"] == event.line))?;
                let decl = here.declaration(&edge["from"])?;
                let (file, line) = event.destination.as_ref()?;
                let target = &edge["to"];
                if edge["from"]["name"] != owner
                    || edge["from"]["line"] != event.owner_line?
                    || target["file"] != file.as_str()
                    || target["line"] != *line
                    || !qualified(target["name"].as_str()?, &event.name)
                {
                    return None;
                }
                let facts: Value = serde_json::from_str(&event.transfers).ok()?;
                let binding = unique(facts[0].as_array()?.iter())?;
                let param = binding["input"].as_str()?;
                if binding["forwarded"] != true
                    || binding["derivations"].is_array()
                    || (step.file.ends_with(".cs")
                        && here.events.iter().any(|e| {
                            e.owner_line == event.owner_line
                                && e.owner == event.owner
                                && e.line <= event.line
                                && matches!(e.kind.as_str(), "call" | "unknown_call")
                                && e.site
                                    .as_deref()
                                    .is_none_or(|site| site.split('.').next() == Some(param))
                        }))
                    || binding["parameter"] != "write"
                    || !chain::identifier(param)
                    || !args.split(',').any(|a| a.trim() == param)
                    || !words(decl["signature"].as_str()?).any(|p| p == param)
                {
                    return None;
                }
                let target_card = self.get(root, step, here, file)?;
                let (symbol, at) = unique(
                    target_card
                        .members
                        .iter()
                        .filter(|(m, _)| qualified(m, &event.name)),
                )?;
                if target_card.analyzer != here.analyzer
                    || target["name"] != symbol.as_str()
                    || target["line"] != *at
                {
                    return None;
                }
                if stages
                    .iter()
                    .skip(1)
                    .any(|s| s.contains('.') && !qualified(symbol, s))
                {
                    return None;
                }
                Some((
                    "parameter_write",
                    json!({"site":{"file":step.file,"line":event.line,"symbol":owner,
                    "declaration":event.owner_line},"definition":{"file":file,"symbol":symbol,"line":at},
                    "parameter":param,"provenance":here.analyzer}),
                ))
            }
            _ => None,
        }
    }

    fn call_target(
        &mut self,
        root: &Path,
        step: &Step,
        here: &Evidence,
        event: &Event,
    ) -> Option<Value> {
        let (file, _) = event.destination.as_ref()?;
        let dest = self.get(root, step, here, file)?;
        let proof = here.verified_site(event, dest)?;
        let symbol = proof["definition"]["symbol"].as_str()?;
        role(&step.target, file, symbol).then_some(proof)
    }
}

impl Step {
    pub(in crate::maps) fn apply_transition(&mut self) {
        let Some((kind, proof)) = self.tracking.candidate.take() else {
            return;
        };
        if self.check.coverage() != "partial" {
            return;
        }
        match kind {
            "event_binding" if self.check.evidence == "event_route" => {
                let Some(link) = self.tracking.link.as_mut() else {
                    return;
                };
                link["binding"] = proof;
            }
            "registered_call" if self.check.evidence != "tool_handler" => return,
            "endpoint_call" if self.check.evidence != "http_route" => return,
            "event_binding" => return,
            _ => {
                let site = &proof["site"];
                let target = &proof["definition"];
                self.check.line = site["line"].as_u64().map(|l| l as u32);
                self.check.proof = Some(format!(
                    "{} L{} → {} L{}",
                    site["symbol"].as_str().unwrap(),
                    site["line"],
                    target["symbol"].as_str().unwrap(),
                    target["line"]
                ));
                self.tracking.link = Some(proof);
            }
        }
        self.check.evidence = kind;
        self.check.status = "matched";
        self.check
            .transfers
            .push_str(&self.tracking.link.as_ref().unwrap().to_string());
    }
}
