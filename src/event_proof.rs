use super::*;
use crate::control::possible;

// A reference is checked against its semantic fact as well as the reverse
// edge on the event card. Neither a matching filename nor a topic suffices.
fn reference<'a>(card: &'a Evidence, site: &Value, channel: &str) -> Option<(&'a Value, &'a str)> {
    let owner = site["symbol"].as_str()?;
    let fact = unique(
        card.events
            .iter()
            .filter(|e| e.kind == "event" && site["line"] == e.line),
    )?;
    let (file, line) = fact.destination.as_ref()?;
    if card.analyzer != "Roslyn" || fact.name != channel || fact.owner.as_deref() != Some(owner) {
        return None;
    }
    let edge = unique(card.event_refs.iter().filter(|r| {
        r["from"]["file"] == site["file"]
            && r["line"] == fact.line
            && r["to"]["file"] == file.as_str()
            && r["to"]["line"] == *line
    }))?;
    // Constructor references can have a module source in the index.
    let (scope, method) = owner.rsplit_once("::")?;
    let constructor =
        scope.rsplit("::").next() == Some(method) && edge["from"]["name"] == "<module>";
    if !constructor && (edge["from"]["name"] != owner || edge["from"]["line"] != fact.owner_line?) {
        return None;
    }
    Some((
        edge,
        card.source
            .lines()
            .nth(fact.line.checked_sub(1)? as usize)?
            .trim(),
    ))
}

#[derive(Debug, PartialEq)]
enum Publication {
    Direct,
    Wrapper {
        file: String,
        line: u64,
        method: String,
        parameter: String,
    },
}

fn reachable_statement(card: &Evidence, site: &Value, expression: &str) -> Option<()> {
    let mut parser = tree_sitter::Parser::new();
    parser
        .set_language(&tree_sitter_c_sharp::LANGUAGE.into())
        .ok()?;
    let tree = parser.parse(&card.source, None)?;
    let row = usize::try_from(site["line"].as_u64()?)
        .ok()?
        .checked_sub(1)?;
    let raw = card.source.lines().nth(row)?;
    let point = tree_sitter::Point::new(row, raw.len() - raw.trim_start().len());
    let mut node = tree
        .root_node()
        .named_descendant_for_point_range(point, point)?;
    // The line is a semantic address without a column. Never attribute a
    // guard's reachability to a nested action on the same line.
    while node.kind() != expression {
        node = node.parent()?;
    }
    if node.start_position() != point || node.parent()?.kind() != "expression_statement" {
        return None;
    }
    possible(node, &card.source).then_some(())
}

fn publication(card: &Evidence, site: &Value, name: &str, code: &str) -> Option<Publication> {
    reachable_statement(card, site, "invocation_expression")?;
    let expr = code.strip_prefix("this.").unwrap_or(code);
    if expr.strip_prefix(name).is_some_and(|tail| {
        tail.starts_with('(') || tail.starts_with("?.Invoke(") || tail.starts_with(".Invoke(")
    }) {
        return Some(Publication::Direct);
    }
    let call = unique(card.events.iter().filter(|e| {
        e.kind == "call"
            && e.resolved()
            && site["line"] == e.line
            && e.name.ends_with(".Invoke")
            && e.owner.as_deref() == site["symbol"].as_str()
    }))?;
    let transfers: Value = serde_json::from_str(&call.transfers).ok()?;
    let binding = &transfers[0][0];
    let (file, line) = call.destination.as_ref()?;
    if binding["input"] != name {
        return None;
    }
    Some(Publication::Wrapper {
        file: file.clone(),
        line: *line,
        method: call.name.clone(),
        parameter: binding["parameter"].as_str()?.into(),
    })
}

// Require the iteration variable itself to be called inside this loop.
// A method named Invoke can just log the delegate, or do nothing.
fn loop_call(node: tree_sitter::Node<'_>, source: &str, parameter: &str) -> Option<(u32, String)> {
    let text = |n: tree_sitter::Node<'_>| &source[n.byte_range()];
    let function = node.child_by_field_name("function")?;
    let mut parent = node.parent()?;
    while matches!(
        parent.kind(),
        "expression_statement" | "block" | "try_statement"
    ) {
        parent = parent.parent()?;
    }
    // The grammar can parse Action<T> f as (Action < T) > f.
    let left = parent.child_by_field_name("left")?;
    let variable = if left.kind() == "binary_expression" && text(left).contains('<') {
        text(left).rsplit_once('>')?.1.trim()
    } else {
        text(left)
    };
    if parent.kind() != "foreach_statement"
        || variable != text(function)
        || text(parent.child_by_field_name("right")?) != format!("{parameter}.GetInvocationList()")
    {
        return None;
    }
    Some((
        parent.start_position().row as u32 + 1,
        text(function).into(),
    ))
}

fn invocation_list(
    card: &Evidence,
    method: &str,
    line: u64,
    parameter: &str,
) -> Option<(String, u32)> {
    if card.analyzer != "Roslyn" {
        return None;
    }
    let ((symbol, _), signature) =
        unique(card.signatures.iter().filter(|((symbol, start), _)| {
            u64::from(*start) == line && qualified(symbol, method)
        }))?;
    if signature.trim_matches(['(', ')']).split(',').next()? != parameter {
        return None;
    }
    let mut sites = Vec::new();
    let mut reassigned = false;
    crate::syntax::inspect("csharp", &card.source, |scope, node| {
        if u64::from(scope.line) == line
            && node.kind() == "identifier"
            && &card.source[node.byte_range()] == parameter
            && let Some(parent) = node.parent()
            && (parent.kind() == "assignment_expression"
                && parent.child_by_field_name("left") == Some(node)
                || parent.kind() == "argument"
                    && matches!(
                        card.source[parent.byte_range()].split_whitespace().next(),
                        Some("ref" | "out")
                    ))
        {
            reassigned = true;
        }
        if node.kind() == "invocation_expression"
            && let Some((list, variable)) = loop_call(node, &card.source, parameter)
            && possible(node, &card.source)
        {
            let call = node.start_position().row as u32 + 1;
            let fact = |at, kind: &str, name: &str| {
                card.events.iter().any(|e| {
                    e.owner_line == Some(line)
                        && e.owner.as_ref() == Some(symbol)
                        && e.line == at
                        && e.kind == kind
                        && e.name == name
                })
            };
            if fact(list, "call", "MulticastDelegate.GetInvocationList")
                && fact(call, "unknown_call", &variable)
            {
                sites.push(call);
            }
        }
    });
    if reassigned {
        return None;
    }
    Some((symbol.clone(), unique(sites.into_iter())?))
}

impl Sources {
    pub(super) fn event_proof(
        &mut self,
        root: &Path,
        step: &Step,
        here: &Evidence,
        link: &Value,
    ) -> Option<Value> {
        let site = &link["site"];
        let sub = &link["subscription"];
        let handler = &link["definition"];
        let channel = link["channel"].as_str()?;
        let publisher = site["file"].as_str()?;
        let subscriber = sub["file"].as_str()?;
        let destination = handler["file"].as_str()?;
        let method = handler["symbol"].as_str()?;
        let (scope, short) = method.rsplit_once("::")?;
        // role() normally also accepts a filename. Here require the type.
        if !role(&step.origin, "", site["symbol"].as_str()?)
            || !role(&step.target, "", method)
            || matches!(
                link["event"]["subscription_state"].as_str(),
                Some("removal_follows" | "order_unknown")
            )
        {
            return None;
        }
        let card = self.get(root, step, here, subscriber)?;
        let (edge, code) = reference(card, sub, channel)?;
        reachable_statement(card, sub, "assignment_expression")?;
        let (receiver, callback) = code.split_once("+=")?;
        let callback = callback.trim().strip_suffix(';')?.trim();
        if receiver.trim().rsplit('.').next() != channel.rsplit('.').next()
            || callback.rsplit('.').next()? != short
        {
            return None;
        }
        let registration = edge.clone();
        let definition = if let Some(id) = link["event"]["handler_id"].as_str() {
            let fact = unique(
                card.events
                    .iter()
                    .filter(|e| e.kind == "event" && sub["line"] == e.line),
            )?;
            if fact.detail.as_deref() != Some(id) || !callback.split('.').all(chain::identifier) {
                return None;
            }
            // The event and the method-group reference must originate at the
            // same registration and survive on both sides of their edges.
            let bound = unique(card.event_refs.iter().filter(|r| {
                r["from"] == registration["from"]
                    && r["line"] == sub["line"]
                    && r["to"]["file"] == destination
                    && r["to"]["name"] == method
                    && r["to"]["line"] == handler["line"]
            }))?
            .clone();
            let dest = self.get(root, step, here, destination)?;
            let identity = dest.identities.get(id)?;
            if dest.analyzer != "Roslyn"
                || identity.0 != method
                || identity.1 == 0
                || handler["line"] != identity.1
            {
                return None;
            }
            unique(dest.event_refs.iter().filter(|r| **r == bound))?;
            json!({"file":destination,"symbol":method,"line":identity.1,
                "signature":dest.signatures.get(identity)?,"symbol_id":id})
        } else {
            if destination != subscriber
                || sub["symbol"].as_str()?.rsplit_once("::")?.0 != scope
                || callback.strip_prefix("this.").unwrap_or(callback) != short
            {
                return None;
            }
            card.declaration(&json!({"file":subscriber,"name":method,"line":handler["line"]}))?
        };
        let card = self.get(root, step, here, publisher)?;
        let (edge, code) = reference(card, site, channel)?;
        let declaration = &edge["to"];
        let symbol = declaration["name"].as_str()?;
        let (owner, name) = symbol.rsplit_once("::")?;
        if declaration["file"] != publisher
            || owner != site["symbol"].as_str()?.rsplit_once("::")?.0
            || channel != format!("{}.{name}", owner.rsplit("::").next()?)
            || registration["to"] != *declaration
        {
            return None;
        }
        unique(
            card.event_declarations
                .iter()
                .filter(|(s, line)| s == symbol && declaration["line"] == *line),
        )?;
        unique(card.event_refs.iter().filter(|r| **r == registration))?;
        let mut proof = json!({"declaration":declaration,"publication":"invoke","handler":definition,
            "provenance":"Roslyn","delivery":"unknown","lifetime":"unknown","instance":"unknown"});
        if let Publication::Wrapper {
            file,
            line,
            method,
            parameter,
        } = publication(card, site, name, code)?
        {
            let wrapper = self.get(root, step, here, &file)?;
            let (symbol, at) = invocation_list(wrapper, &method, line, &parameter)?;
            proof["publication"] = json!("invocation_list");
            proof["wrapper"] = json!({"file":file,"line":line,"symbol":symbol,"parameter":parameter,"invocation_line":at});
        }
        Some(proof)
    }
}

#[test]
fn event27_external_handler_requires_the_registration_and_matching_identity() {
    use chain::tests::{event, fixture};
    let mut publish = event("event", "Service.Changed", 2);
    publish.destination = Some(("Service.cs".into(), 9));
    let (mut step, mut service) = fixture("Changed → Store.handle()", vec![publish]);
    step.file = "Service.cs".into();
    step.edge.kind = "event".into();
    service.analyzer = "Roslyn".into();
    service.source = "class Service { void submit() {\nChanged?.Invoke();\n} }".into();
    let mut add = event("event", "Service.Changed", 2);
    add.owner = Some("Wire::init".into());
    add.destination = Some(("Service.cs".into(), 9));
    add.detail = Some("bound".into());
    let (_, mut wire) = fixture("", vec![add]);
    wire.analyzer = "Roslyn".into();
    wire.source = "class Wire { void init() {\ns.Changed += store.handle;\n} }".into();
    let (_, mut store) = fixture("", vec![]);
    store.analyzer = "Roslyn".into();
    let handler = ("Store::handle".to_string(), 4);
    store.declarations.push(handler.clone());
    store.identities.insert("bound".into(), handler.clone());
    store.signatures.insert(handler, "()".into());
    let declaration = json!({"file":"Service.cs","line":9,"name":"Service::Changed"});
    let edge = |file: &str, name: &str, to: &Value| json!({"from":{"file":file,"name":name,"line":1},"to":to,"line":2,"kind":"references","test":false,"provenance":"Roslyn"});
    service
        .event_declarations
        .push(("Service::Changed".into(), 9));
    service
        .event_refs
        .push(edge("Service.cs", "Service::submit", &declaration));
    let sub = edge("Wire.cs", "Wire::init", &declaration);
    let bound = edge(
        "Wire.cs",
        "Wire::init",
        &json!({"file":"Store.cs","line":4,"name":"Store::handle"}),
    );
    service.event_refs.push(sub.clone());
    wire.event_refs.extend([sub, bound.clone()]);
    store.event_refs.push(bound);
    let mut sources = Sources::default();
    sources.cards.insert("Wire.cs".into(), Ok(Rc::new(wire)));
    sources.cards.insert("Store.cs".into(), Ok(Rc::new(store)));
    let mut link = json!({"site":{"file":"Service.cs","line":2,"symbol":"Service::submit"},
        "channel":"Service.Changed","definition":{"file":"Store.cs","line":4,"symbol":"Store::handle"},
        "subscription":{"file":"Wire.cs","line":2,"symbol":"Wire::init"},
        "event":{"handler_id":"bound","subscription_state":"subscription_only"}});
    let verify = |sources: &mut Sources, link: &Value| {
        sources.event_proof(Path::new("."), &step, &service, link)
    };
    assert!(verify(&mut sources, &link).is_some());
    link["event"]["handler_id"] = json!("wrong");
    assert!(verify(&mut sources, &link).is_none());
    link["event"]["handler_id"] = json!("bound");
    link["event"]["subscription_state"] = json!("removal_follows");
    assert!(verify(&mut sources, &link).is_none());
    link["event"]["subscription_state"] = json!("order_unknown");
    assert!(verify(&mut sources, &link).is_none());
    link["event"]["subscription_state"] = json!("subscription_only");
    Rc::get_mut(sources.cards.get_mut("Store.cs").unwrap().as_mut().unwrap())
        .unwrap()
        .event_refs
        .clear();
    assert!(verify(&mut sources, &link).is_none());
}

#[test]
fn event25_both_sites_must_resolve_to_one_declared_event_and_exact_local_handler() {
    use chain::tests::{event, fixture};
    let mut publish = event("event", "Service.Changed", 2);
    publish.destination = Some(("Service.cs".into(), 9));
    let (mut step, mut here) = fixture("Changed → Store.handle()", vec![publish]);
    step.file = "Service.cs".into();
    step.edge.kind = "event".into();
    here.analyzer = "Roslyn".into();
    here.source = "class Service { void submit() {\nChanged?.Invoke();\n} }".into();
    let mut add = event("event", "Service.Changed", 3);
    add.owner = Some("Store::init".into());
    add.destination = Some(("Service.cs".into(), 9));
    let (_, mut store) = fixture("", vec![add]);
    store.analyzer = "Roslyn".into();
    store.source = "class Store { void init() {\n\ns.Changed += handle;\n} }".into();
    store.declarations.push(("Store::handle".into(), 4));
    store
        .signatures
        .insert(("Store::handle".into(), 4), "()".into());
    let declaration = json!({"file":"Service.cs","line":9,"name":"Service::Changed"});
    let reference = |file: &str, name: &str, line: u32| json!({"from":{"file":file,"name":name,"line":1},"to":declaration,"line":line,"kind":"references","test":false,"provenance":"Roslyn"});
    here.event_declarations.push(("Service::Changed".into(), 9));
    here.event_refs
        .push(reference("Service.cs", "Service::submit", 2));
    let sub = reference("Store.cs", "Store::init", 3);
    store.event_refs.push(sub.clone());
    here.event_refs.push(sub);
    let mut sources = Sources::default();
    let mut link = json!({"site":{"file":"Service.cs","line":2,"symbol":"Service::submit"},
        "channel":"Service.Changed","definition":{"file":"Store.cs","line":4,"symbol":"Store::handle"},
        "subscription":{"file":"Store.cs","line":3,"symbol":"Store::init"}});
    sources.cards.insert("Store.cs".into(), Ok(Rc::new(store)));
    let verify = |sources: &mut Sources, step: &Step, link: &Value| {
        sources.event_proof(Path::new("."), step, &here, link)
    };
    let proof = verify(&mut sources, &step, &link).unwrap();
    assert_eq!(proof["declaration"], declaration);
    assert_eq!(proof["publication"], "invoke");
    for key in ["delivery", "instance", "lifetime"] {
        assert_eq!(proof[key], "unknown");
    }
    assert!(sources.reads.contains_key("Store.cs"));
    step.target = "Other".into();
    assert!(verify(&mut sources, &step, &link).is_none());
    step.target = "Store".into();
    step.origin = "Service.cs".into();
    assert!(verify(&mut sources, &step, &link).is_none());
    step.origin = "Service".into();
    link["definition"]["symbol"] = json!("Other::handle");
    assert!(verify(&mut sources, &step, &link).is_none());
    link["definition"]["symbol"] = json!("Store::handle");
    let edit = |sources: &mut Sources, code: &str, line: u64| {
        let store =
            Rc::get_mut(sources.cards.get_mut("Store.cs").unwrap().as_mut().unwrap()).unwrap();
        store.source = format!("class Store {{ void init() {{\n\n{code}\n}} }}");
        store.events[0].destination.as_mut().unwrap().1 = line;
    };
    for (code, line) in [
        ("s.Changed += handle;", 10),
        ("s.Changed -= handle;", 9),
        ("s.Changed += other.handle;", 9),
        ("", 9),
    ] {
        edit(&mut sources, code, line);
        assert!(verify(&mut sources, &step, &link).is_none());
    }
    {
        let store =
            Rc::get_mut(sources.cards.get_mut("Store.cs").unwrap().as_mut().unwrap()).unwrap();
        store.source =
            "class Store { void init() {\nif (true) return;\ns.Changed += handle;\n} }".into();
    }
    assert!(verify(&mut sources, &step, &link).is_none());
    edit(&mut sources, "s.Changed += handle;", 9);
    here.source = "class Service { void submit() {\nBus.Invoke(Changed);\n} }".into();
    let mut call = event("call", "Bus.Invoke", 2);
    call.destination = Some(("Bus.cs".into(), 2));
    call.transfers = json!([[{"input":"Changed","parameter":"handler"}]]).to_string();
    here.events.push(call);
    for (body, expected) in [
        ("", false),
        (
            "Replace(ref handler); foreach(Action f in handler.GetInvocationList()) {\n f(); }",
            false,
        ),
        (
            "handler = other; foreach(Action f in handler.GetInvocationList()) {\n f(); }",
            false,
        ),
        (
            "if (false) { foreach(Action f in handler.GetInvocationList()) {\n f(); } }",
            false,
        ),
        (
            "foreach(Action f in handler.GetInvocationList()) { return;\n f(); }",
            false,
        ),
        (
            "foreach(Action f in other.GetInvocationList()) {\n f(); }",
            false,
        ),
        (
            "foreach(Action f in handler.GetInvocationList()) {\n other(); }",
            false,
        ),
        (
            "if (handler is null) { return; } foreach(Action<T> f in handler.GetInvocationList()) {\n try { f(); } catch {} }",
            true,
        ),
    ] {
        let mut list = event("call", "MulticastDelegate.GetInvocationList", 3);
        let mut invoke = event("unknown_call", "f", 4);
        for e in [&mut list, &mut invoke] {
            e.owner = Some("Bus::Invoke".into());
            e.owner_line = Some(2);
        }
        let (_, mut wrapper) = fixture("", vec![]);
        wrapper.analyzer = "Roslyn".into();
        wrapper.source =
            format!("class Bus {{\n static void Invoke(Action handler) {{\n {body}\n }} }}");
        wrapper
            .signatures
            .insert(("Bus::Invoke".into(), 2), "(handler)".into());
        if !body.is_empty() {
            wrapper.events = vec![list, invoke];
        }
        sources.cards.insert("Bus.cs".into(), Ok(Rc::new(wrapper)));
        let result = sources.event_proof(Path::new("."), &step, &here, &link);
        assert_eq!(result.is_some(), expected);
        if expected {
            assert_eq!(result.unwrap()["wrapper"]["invocation_line"], 4);
            break;
        }
    }
}

#[test]
fn event25_wrapper_only_proves_a_bound_argument() {
    use chain::tests::{event, fixture};
    let mut call = event("call", "Bus.Invoke", 2);
    call.destination = Some(("Bus.cs".into(), 5));
    call.transfers = json!([[{"input":"Changed","parameter":"handler"}]]).to_string();
    let (_, mut card) = fixture("", vec![call]);
    let site = json!({"line":2,"symbol":"Service::submit"});
    let code = "Bus.Invoke(Changed, data);";
    card.source = format!("class Service {{ void submit() {{\n{code}\n}} }}");
    assert!(matches!(
        publication(&card, &site, "Changed", code),
        Some(Publication::Wrapper { .. })
    ));
    assert_eq!(publication(&card, &site, "Other", code), None);
    card.source = format!("class Service {{ void submit() {{\nif (false) {code}\n}} }}");
    assert_eq!(publication(&card, &site, "Changed", code), None);
    card.source = format!("class Service {{ void submit() {{\n{code}\n}} }}");
    card.events[0].destination = None;
    assert_eq!(publication(&card, &site, "Changed", code), None);
}

#[test]
fn event25_excludes_dead_publication_statements() {
    let (_, mut card) = chain::tests::fixture("", vec![]);
    let site = json!({"line":3,"symbol":"Service::submit"});
    let code = "Changed?.Invoke();";
    for (before, after, possible) in [
        ("if (false) {", "}", false),
        ("if (true) return;", "", false),
        ("if (ready) return; else throw new Exception();", "", false),
        ("while (false) {", "}", false),
        ("while (true) { return; }", "", false),
        ("while (true) { break; }", "", true),
        ("do { return; } while(false);", "", false),
        ("do { continue; } while(false);", "", true),
        ("Action cb = () => {", "};", false),
        ("for (; false;) {", "}", false),
        ("do {", "} while (false);", true),
        ("while (ready) {", "}", true),
        ("return;", "", false),
        ("if (true) { } else {", "}", false),
        ("if (ready) return;", "", true),
        ("if (ready) {", "}", true),
        ("if (false) { return; }", "", true),
    ] {
        card.source = format!("class Service {{ void submit() {{\n{before}\n{code}\n{after} }} }}");
        assert_eq!(
            publication(&card, &site, "Changed", code).is_some(),
            possible,
            "{before}"
        );
    }
}
