//! Control dependence within a method or a single iteration.
//! Only normal paths are modeled. Unsupported transfers are explicit gaps.
use crate::syntax::Offsets;
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

mod disposal;

type Span = [u32; 2];
type Id = u32;
type Check<T> = Result<T, &'static str>;

#[derive(Deserialize)]
struct Operation {
    kind: Option<String>,
    name: Option<String>,
    symbol: Option<String>,
    symbol_id: Option<String>,
    span: Span,
    name_span: Option<Span>,
    loop_span: Option<Span>,
    loop_kind: Option<String>,
    handler: Option<String>,
    source: Option<Value>,
    #[serde(default)]
    loop_header: bool,
    #[serde(default)]
    implicit: bool,
    #[serde(default)]
    invert: bool,
}

impl Operation {
    fn is_action(&self, name: &str) -> bool {
        let kind = match name {
            "return" => "Return",
            "throw" => "Throw",
            _ => "Invocation",
        };
        !self.implicit
            && self.name.as_deref() == Some(name)
            && self.kind.as_deref() == Some(kind)
            && self.name_span.is_some()
    }
}

#[derive(Deserialize)]
struct Edge {
    to: Option<Id>,
    kind: String,
    #[serde(default)]
    finally: Vec<u32>,
}

#[derive(Deserialize)]
struct Block {
    id: Id,
    region: Option<Id>,
    kind: String,
    reachable: Option<bool>,
    #[serde(default)]
    operations: Vec<Operation>,
    condition: Option<Operation>,
    condition_kind: Option<String>,
    conditional: Option<Edge>,
    fallthrough: Option<Edge>,
}

impl Block {
    fn edges(&self) -> impl Iterator<Item = &Edge> {
        self.conditional.iter().chain(&self.fallthrough)
    }

    fn header(&self, span: Span) -> bool {
        self.operations
            .iter()
            .chain(&self.condition)
            .any(|op| op.loop_span == Some(span) && op.loop_header)
    }

    fn polarity(&self) -> Check<bool> {
        match self.condition_kind.as_deref() {
            Some("WhenTrue") => Ok(true),
            Some("WhenFalse") => Ok(false),
            _ => Err("condition_kind"),
        }
    }

    fn check_transfers(&self) -> Check<()> {
        if self.fallthrough.is_none() || self.conditional.is_some() != self.condition.is_some() {
            return Err("missing_edge");
        }
        if self.condition.is_some() {
            self.polarity()?;
        }
        self.operations
            .iter()
            .chain(&self.condition)
            .try_for_each(safe_handler)
    }
}

struct Graph<'a> {
    blocks: BTreeMap<Id, &'a Block>,
    regions: Vec<disposal::Region>,
    action: Id,
    header: Option<Id>,
}

fn unique<T>(mut iter: impl Iterator<Item = T>, missing: &'static str) -> Check<T> {
    let item = iter.next().ok_or(missing)?;
    if iter.next().is_some() {
        return Err("ambiguous");
    }
    Ok(item)
}

fn text<'a>(source: &'a str, offsets: &Offsets, span: Span) -> Check<&'a str> {
    let [start, end] = span.map(|i| offsets.byte(i));
    source
        .get(start..end)
        .filter(|s| !s.is_empty())
        .ok_or("invalid_span")
}

fn safe_handler(op: &Operation) -> Check<()> {
    match op.handler.as_deref() {
        Some("finally") => Err("finally"),
        Some(_) => Err("exception"),
        None => Ok(()),
    }
}

pub(crate) fn explain(cfg: &Value, source: &str, action: &str, offset: usize) -> Value {
    analyze(cfg, source, action, offset).unwrap_or_else(|reason| {
        let status = match reason {
            "ambiguous" => "ambiguous",
            "block_limit" | "edge_limit" => "limit",
            _ => "semantic_gap",
        };
        json!({"status":status,"reason":reason})
    })
}

fn decode(cfg: &Value) -> Check<Vec<Block>> {
    let blocks = cfg["blocks"].as_array().ok_or("missing_blocks")?;
    if blocks.len() > super::LIMIT {
        return Err("block_limit");
    }
    let blocks = Vec::<Block>::deserialize(&cfg["blocks"]).map_err(|_| "invalid_cfg")?;
    if blocks
        .iter()
        .flat_map(Block::edges)
        .map(|edge| 1 + edge.finally.len())
        .sum::<usize>()
        > 512
    {
        return Err("edge_limit");
    }
    Ok(blocks)
}

fn select<'a>(
    blocks: &'a [Block],
    action: &str,
    offset: usize,
) -> Check<(&'a Block, &'a Operation)> {
    let pos = u32::try_from(offset).map_err(|_| "invalid_span")?;
    unique(
        blocks
            .iter()
            .flat_map(|b| b.operations.iter().map(move |op| (b, op)))
            .filter(|(_, op)| {
                op.is_action(action)
                    && op
                        .name_span
                        .is_some_and(|s| s[0] == pos && op.span[0] <= s[0] && s[1] <= op.span[1])
            }),
        "action_not_found",
    )
}

fn analyze(cfg: &Value, source: &str, action: &str, offset: usize) -> Check<Value> {
    let blocks = decode(cfg)?;
    let entry = unique(blocks.iter().filter(|b| b.kind == "Entry"), "missing_entry")?;
    let (site, op) = select(&blocks, action, offset)?;
    safe_handler(op)?;
    let offsets = Offsets::new(source);
    if text(source, &offsets, op.name_span.ok_or("invalid_span")?)? != action {
        return Err("invalid_span");
    }
    text(source, &offsets, op.span)?;
    let header = if let Some(span) = op.loop_span {
        if !matches!(
            op.loop_kind.as_deref(),
            Some("ForEachStatement" | "WhileStatement")
        ) {
            return Err("unsupported_loop");
        }
        text(source, &offsets, span)?;
        if op.span[0] < span[0] || op.span[1] > span[1] {
            return Err("invalid_span");
        }
        let head = unique(blocks.iter().filter(|b| b.header(span)), "loop_header")?;
        if head.id == site.id {
            return Err("loop_header");
        }
        Some(head.id)
    } else {
        None
    };
    let graph = Graph {
        blocks: blocks.iter().map(|b| (b.id, b)).collect(),
        regions: cfg
            .get("regions")
            .map(Vec::deserialize)
            .transpose()
            .map_err(|_| "invalid_cfg")?
            .unwrap_or_default(),
        action: site.id,
        header,
    };
    if graph.blocks.len() != blocks.len() {
        return Err("duplicate_block");
    }
    let start = graph.start(entry.id)?;
    let scope = if header.is_some() {
        json!({"kind":"iteration","span":op.loop_span,"header":header})
    } else {
        json!({"kind":"method","span":cfg["span"]})
    };
    let mut result = json!({
        "action":{"name":action,"kind":op.kind,"span":op.span,"symbol":op.symbol},
        "scope":scope,
        "assumptions":["operations_complete_normally"]
    });
    let mut previous = Vec::new();
    let Some((guard, conditional_hits)) = graph.dependency(start, &mut previous)? else {
        result["status"] = json!("independent");
        result["reason"] = json!("postdominates_entry");
        return Ok(result);
    };
    let mut required = Vec::new();
    for (id, taken) in previous.into_iter().rev() {
        let earlier = graph.block(id)?;
        let expr = earlier.condition.as_ref().ok_or("missing_condition")?;
        let value = earlier.polarity()? ^ expr.invert ^ !taken;
        required.push(json!({"text":predicate_text(expr, source, &offsets)?, "span":expr.span, "value":value}));
    }
    result["required_before"] = json!(required);
    let condition = guard.condition.as_ref().ok_or("missing_condition")?;
    safe_handler(condition)?;
    let predicate = predicate_text(condition, source, &offsets)?;
    let conditional_value = guard.polarity()? ^ condition.invert;
    result["status"] = json!("ok");
    result["condition"] = json!({"text":predicate,"span":condition.span,"symbol":condition.symbol,
        "condition_kind":guard.condition_kind,"inverted":condition.invert});
    result["source"] = condition
        .source
        .clone()
        .unwrap_or_else(|| json!({"status":"semantic_gap","reason":"unmodeled_source"}));
    let mut assumptions = vec!["condition_reached", "expressions_complete_normally"];
    if result["source"]["status"] == "ok" && result["source"]["comparer"] == "provided" {
        assumptions.extend(["provided_set_equality", "no_external_mutation"]);
    }
    result["assumptions"] = json!(assumptions);
    let branches = [false, true].map(|value| {
        let taken = value == conditional_value;
        let (edge, next) = if taken {
            ("conditional", &guard.conditional)
        } else {
            ("fallthrough", &guard.fallthrough)
        };
        json!({
            "value":value,"edge":edge,"to":next.as_ref().and_then(|e|e.to),
            "current_iteration":taken==conditional_hits
        })
    });
    result["branches"] = json!(branches);
    Ok(result)
}

fn predicate_text<'a>(condition: &Operation, source: &'a str, offsets: &Offsets) -> Check<&'a str> {
    let predicate = text(source, offsets, condition.span)?;
    if predicate.len() > 1024 || predicate.contains(['"', '\'']) {
        return Err("unsupported_condition");
    }
    Ok(predicate)
}

// The selected operation is an absorbing node just before its original
// continuation. Returning to the same loop header is a distinct exit.
// All is the postdominator predicate; Mixed is deliberately not enough.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Paths {
    All,
    None,
    Mixed,
}

#[derive(Default)]
struct Proof {
    active: BTreeSet<Id>,
    paths: BTreeMap<Id, Paths>,
    guards: Vec<(Id, bool)>,
    preceding: Vec<(Id, bool)>,
}

impl Graph<'_> {
    fn block(&self, id: Id) -> Check<&Block> {
        self.blocks
            .get(&id)
            .copied()
            .filter(|b| b.reachable != Some(false))
            .ok_or("unreachable")
    }

    fn reaches(&self, first: Id, last: Id, barriers: &[Id]) -> bool {
        let mut pending = vec![first];
        let mut seen = BTreeSet::new();
        while let Some(id) = pending.pop() {
            if barriers.contains(&id) || !seen.insert(id) {
                continue;
            }
            let Ok(block) = self.block(id) else {
                continue;
            };
            if id == last {
                return true;
            }
            pending.extend(block.edges().filter_map(|edge| edge.to));
        }
        false
    }

    fn start(&self, entry: Id) -> Check<Id> {
        let Some(header) = self.header else {
            return Ok(entry);
        };
        if !self.reaches(entry, header, &[]) {
            return Err("unreachable");
        }
        let head = self.block(header)?;
        if head.conditional.is_none() || head.fallthrough.is_none() || head.condition.is_none() {
            return Err("missing_edge");
        }
        head.polarity()?;
        // The exit of a nested foreach can eventually re-enter it through
        // the outer loop. Stop at this header when selecting the body.
        let edge = unique(
            head.edges().filter(|e| {
                e.to.is_some_and(|id| self.reaches(id, self.action, &[header]))
            }),
            "unreachable",
        )?;
        if !edge.finally.is_empty() {
            return Err("finally");
        }
        edge.to.ok_or("unreachable")
    }

    fn dependency(
        &self,
        start: Id,
        previous: &mut Vec<(Id, bool)>,
    ) -> Check<Option<(&Block, bool)>> {
        let mut proof = Proof::default();
        let paths = self.paths(start, &mut proof)?;
        match paths {
            Paths::All => return Ok(None),
            Paths::None => return Err("unreachable"),
            Paths::Mixed => {}
        }
        let (guard, hits) = unique(proof.guards.into_iter(), "unproved_path")?;
        // A split on just one incoming path cannot be a prerequisite.
        for (id, taken) in proof.preceding {
            if self.reaches(start, guard, &[id, self.header.unwrap_or(id)]) {
                return Err("alternative_path");
            }
            previous.push((id, taken));
        }
        // Both candidate arms may be sound in isolation but another
        // path to the same write would make the explanation conditional.
        if self.reaches(start, self.action, &[guard, self.header.unwrap_or(guard)]) {
            return Err("alternative_path");
        }
        Ok(Some((self.block(guard)?, hits)))
    }

    fn paths(&self, id: Id, proof: &mut Proof) -> Check<Paths> {
        let block = self.block(id)?;
        if id == self.action {
            return Ok(Paths::All);
        }
        if Some(id) == self.header || block.kind == "Exit" {
            return Ok(Paths::None);
        }
        if let Some(paths) = proof.paths.get(&id) {
            return Ok(*paths);
        }
        if block.condition.as_ref().is_some_and(|c| c.loop_header) {
            self.exclude_loop(id)?;
            proof.paths.insert(id, Paths::None);
            return Ok(Paths::None);
        }
        if !proof.active.insert(id) {
            return Err("unproved_termination");
        }
        block.check_transfers()?;
        let fallthrough = self.follow(
            block,
            block.fallthrough.as_ref().ok_or("missing_edge")?,
            proof,
        )?;
        let result = if let Some(edge) = &block.conditional {
            let conditional = self.follow(block, edge, proof)?;
            match (conditional, fallthrough) {
                (Paths::All, Paths::None) | (Paths::None, Paths::All) => {
                    proof.guards.push((id, conditional == Paths::All));
                    Paths::Mixed
                }
                (Paths::Mixed, Paths::None) | (Paths::None, Paths::Mixed) => {
                    proof.preceding.push((id, conditional == Paths::Mixed));
                    Paths::Mixed
                }
                (a, b) if a == b => a,
                _ => Paths::Mixed,
            }
        } else {
            fallthrough
        };
        proof.active.remove(&id);
        proof.paths.insert(id, result);
        Ok(result)
    }

    fn follow(&self, from: &Block, edge: &Edge, proof: &mut Proof) -> Check<Paths> {
        if !edge.finally.is_empty() {
            return Err("finally");
        }
        match Self::successor(from, edge)? {
            Some(id) => self.paths(id, proof),
            None => Ok(Paths::None),
        }
    }

    // A loop may run forever. It can only prove a miss, never a hit. Walk
    // every successor until the next iteration or exit, including back edges.
    fn exclude_loop(&self, first: Id) -> Check<()> {
        let mut pending = vec![first];
        let mut seen = BTreeSet::new();
        while let Some(id) = pending.pop() {
            if id == self.action {
                return Err("nested_loop");
            }
            if Some(id) == self.header || !seen.insert(id) {
                continue;
            }
            let block = self.block(id)?;
            match block.kind.as_str() {
                "Exit" if block.edges().next().is_none() => continue,
                "Block" => block.check_transfers()?,
                _ => return Err("invalid_cfg"),
            }
            for edge in block.edges() {
                for &cleanup in &edge.finally {
                    if !self.enumerator_disposal(cleanup, block.id) {
                        return Err("finally");
                    }
                }
                if let Some(next) = Self::successor(block, edge)? {
                    pending.push(next);
                }
            }
        }
        Ok(())
    }

    fn successor(from: &Block, edge: &Edge) -> Check<Option<Id>> {
        match edge.kind.as_str() {
            "Regular" | "Return" => edge.to.map(Some).ok_or("missing_edge"),
            // Handler and finally regions have already been excluded. A
            // bound throw statement exits the method, unlike an opaque edge.
            "Throw"
                if edge.to.is_none() && from.operations.iter().any(|op| op.is_action("throw")) =>
            {
                Ok(None)
            }
            _ => Err("exception"),
        }
    }
}

#[cfg(test)]
mod loop_tests;

#[cfg(test)]
mod tests {
    use super::*;

    const TEXT: &str = "if (set.Contains(x)) continue; q.Enqueue(x); q.Enqueue(y);";
    fn sample() -> Value {
        json!({"status":"ok","blocks":[
            {"id": 0,"kind":"Entry","fallthrough":{"kind":"Regular","to":41}},
            {"id":41,"kind":"Block","operations":[
                {"kind":"Invocation","name":"MoveNext","implicit":true,"span":[0,1],"loop_span":[0,58],"loop_kind":"ForEachStatement","loop_header":true}
            ],"condition_kind":"WhenFalse","condition":{"span":[0,1],"loop_header":true},
                "conditional":{"to":90,"kind":"Regular"},"fallthrough":{"to":46,"kind":"Regular"}},
            {"id":46,"kind":"Block","condition_kind":"WhenFalse",
             "condition":{"span":[4,19],"invert":false,"source":{"status":"ok","key":"x"}},
             "conditional":{"to":47,"kind":"Regular"},"fallthrough":{"to":41,"kind":"Regular"}},
            {"id":47,"kind":"Block","condition_kind":"WhenTrue","condition":{"span":[17,18]},
             "conditional":{"to":48,"kind":"Regular"},"fallthrough":{"to":49,"kind":"Regular"}},
            {"id":48,"kind":"Block","fallthrough":{"to":50,"kind":"Regular"}},
            {"id":49,"kind":"Block","fallthrough":{"to":50,"kind":"Regular"}},
            {"id":50,"kind":"Block","operations":[
                {"kind":"Invocation","name":"Enqueue","span":[31,43],"name_span":[33,40],"loop_span":[0,58],"loop_kind":"ForEachStatement"},
                {"kind":"Invocation","name":"Enqueue","span":[45,57],"name_span":[47,54],"loop_span":[0,58],"loop_kind":"ForEachStatement"}
            ],"fallthrough":{"to":41,"kind":"Regular"}},
            {"id":90,"kind":"Exit"}
        ]})
    }
    fn run(cfg: &Value) -> Value {
        explain(cfg, TEXT, "Enqueue", 33)
    }
    #[test]
    fn semantic32_previous_split_is_required_and_an_opaque_throw_is_a_gap() {
        let mut cfg = sample();
        cfg["blocks"][1]["fallthrough"]["to"] = json!(65);
        cfg["blocks"].as_array_mut().unwrap().push(json!({
            "id":65,"kind":"Block","condition_kind":"WhenTrue","condition":{"span":[4,7]},
            "conditional":{"to":46,"kind":"Regular"},"fallthrough":{"to":41,"kind":"Regular"}
        }));
        let answer = run(&cfg);
        assert_eq!(answer["required_before"][0]["text"], "set");
        assert_eq!(answer["required_before"][0]["value"], true);
        cfg["blocks"][8]["fallthrough"] = json!({"kind":"Throw"});
        assert_eq!(run(&cfg)["reason"], "exception");
    }

    #[test]
    fn polarity_and_postdominance_stop_at_the_next_item() {
        for (kind, invert, added) in [
            ("WhenTrue", false, true),
            ("WhenFalse", false, false),
            ("WhenTrue", true, false),
            ("WhenFalse", true, true),
        ] {
            let mut cfg = sample();
            cfg["blocks"][2]["condition_kind"] = json!(kind);
            cfg["blocks"][2]["condition"]["invert"] = json!(invert);
            let result = run(&cfg);
            assert_eq!(result["status"], "ok", "{result}");
            assert_eq!(result["scope"]["kind"], "iteration");
            assert_eq!(result["condition"]["text"], "set.Contains(x)");
            assert_eq!(result["source"]["key"], "x");
            let branches = result["branches"].as_array().unwrap();
            assert_eq!(branches.len(), 2);
            for b in branches {
                assert_eq!(b["current_iteration"], b["value"] == added);
            }
        }
    }

    #[test]
    fn same_line_binds_only_the_selected_operation() {
        assert_eq!(run(&sample())["action"]["span"], json!([31, 43]));
        assert_eq!(
            explain(&sample(), TEXT, "Enqueue", 47)["action"]["span"],
            json!([45, 57])
        );
        assert_eq!(
            explain(&sample(), TEXT, "Enqueue", 40)["status"],
            "semantic_gap"
        );
        let mut cfg = sample();
        cfg["blocks"][6]["operations"][1] = cfg["blocks"][6]["operations"][0].clone();
        assert_eq!(run(&cfg)["status"], "ambiguous");
    }

    #[test]
    fn merged_edges_cannot_be_a_reason_for_a_common_write() {
        let mut cfg = sample();
        cfg["blocks"][2]["fallthrough"]["to"] = json!(48);
        assert_eq!(run(&cfg)["status"], "independent");
        cfg["blocks"][2]["fallthrough"]["to"] = json!(41);
        cfg["blocks"][6]["operations"][0]["handler"] = json!("finally");
        assert_eq!(run(&cfg)["reason"], "finally");
    }

    #[test]
    fn method_exit_can_skip_but_an_unproved_early_path_cannot() {
        let mut cfg = sample();
        cfg["blocks"][0]["fallthrough"]["to"] = json!(46);
        cfg["blocks"][6]["operations"][0]["loop_span"] = Value::Null;
        cfg["blocks"][2]["fallthrough"]["to"] = json!(90);
        cfg["blocks"][2]["condition"]["source"] =
            json!({"status":"semantic_gap","reason":"mutation"});
        let result = run(&cfg);
        assert_eq!(result["scope"]["kind"], "method");
        assert_eq!(result["source"]["reason"], "mutation");
        cfg["blocks"][4]["fallthrough"]["to"] = json!(90);
        assert_ne!(run(&cfg)["condition"]["text"], "set.Contains(x)");
        cfg["blocks"][2]["fallthrough"]["to"] = json!(50);
        assert_ne!(run(&cfg)["status"], "ok");
    }

    #[test]
    fn a_keyword_is_an_action_at_its_bound_exit_not_an_invocation() {
        let source = "if (ok) throw new Failure(); return false;";
        let mut cfg = json!({"span":[0,42],"blocks":[
            {"id":0,"kind":"Entry","fallthrough":{"kind":"Regular","to":1}},
            {"id":1,"kind":"Block","condition_kind":"WhenFalse","condition":{"span":[4,6]},
              "conditional":{"kind":"Regular","to":3},"fallthrough":{"kind":"Regular","to":2}},
            {"id":2,"kind":"Block","operations":[
                {"kind":"Throw","name":"throw","name_span":[8,13],"span":[8,28]}],
              "fallthrough":{"kind":"Throw"}},
            {"id":3,"kind":"Block","operations":[
                {"kind":"Return","name":"return","name_span":[29,35],"span":[29,42]}],
              "fallthrough":{"kind":"Return","to":4}},
            {"id":4,"kind":"Exit"}
        ]});
        for (name, pos, end, expected) in [("throw", 8, 28, true), ("return", 29, 42, false)] {
            let result = explain(&cfg, source, name, pos);
            assert_eq!(result["status"], "ok", "{result}");
            assert_eq!(result["action"]["span"], json!([pos, end]));
            assert_eq!(result["condition"]["text"], "ok");
            let branches = result["branches"].as_array().unwrap();
            for b in branches {
                assert_eq!(b["current_iteration"], b["value"] == expected);
            }
        }
        cfg["blocks"][2]["operations"][0]["kind"] = json!("Invocation");
        assert_eq!(explain(&cfg, source, "throw", 8)["status"], "semantic_gap");
        assert_eq!(
            explain(&cfg, source, "return", 29)["status"],
            "semantic_gap"
        );
        cfg["blocks"][2]["operations"][0]["kind"] = json!("Throw");
        cfg["blocks"][2]["operations"][0]["handler"] = json!("exception");
        assert_eq!(explain(&cfg, source, "throw", 8)["reason"], "exception");
        assert_eq!(explain(&cfg, source, "return", 29)["reason"], "exception");
    }

    #[test]
    fn a_parameter_set_does_not_prove_builtin_equality_or_immutable_state() {
        let mut cfg = sample();
        let local = run(&cfg);
        let assumptions = local["assumptions"].as_array().unwrap();
        assert!(assumptions.contains(&json!("condition_reached")));
        assert!(!assumptions.contains(&json!("provided_set_equality")));
        cfg["blocks"][2]["condition"]["source"]["comparer"] = json!("provided");
        let supplied = run(&cfg);
        let assumptions = supplied["assumptions"].as_array().unwrap();
        assert!(assumptions.contains(&json!("provided_set_equality")));
        assert!(assumptions.contains(&json!("no_external_mutation")));
    }

    #[test]
    fn a_loop_must_have_a_body_and_an_exit_with_the_action_inside_its_span() {
        let mut cfg = sample();
        cfg["blocks"][1]["conditional"] = Value::Null;
        assert_eq!(run(&cfg)["status"], "semantic_gap");
        cfg = sample();
        cfg["blocks"][1]["operations"][0]["loop_span"] = json!([0, 31]);
        cfg["blocks"][6]["operations"][0]["loop_span"] = json!([0, 31]);
        assert_eq!(run(&cfg)["status"], "semantic_gap");
    }

    #[test]
    fn nested_and_hidden_transfers_are_not_normal_paths() {
        let mut cfg = sample();
        cfg["blocks"][3]["condition"]["loop_header"] = json!(true);
        assert_eq!(run(&cfg)["reason"], "nested_loop");
        cfg = sample();
        cfg["blocks"][3]["condition"]["handler"] = json!("finally");
        assert_eq!(run(&cfg)["reason"], "finally");
        cfg = sample();
        cfg["blocks"][3]["fallthrough"]["finally"] = json!(vec![1; 512]);
        assert_eq!(run(&cfg)["reason"], "edge_limit");
    }

    #[test]
    fn a_raw_literal_never_escapes_in_a_condition() {
        let src = TEXT.replace("set.Contains(x)", "set.Test(\"xxx\")");
        let result = explain(&sample(), &src, "Enqueue", 33);
        assert_eq!(result["reason"], "unsupported_condition");
        assert!(!result.to_string().contains("xxx"));
    }

    #[test]
    fn traversal_fails_closed_at_a_missing_or_unsafe_edge() {
        for (path, value) in [
            ("/blocks/4/fallthrough", json!({"to":47,"kind":"Regular"})),
            ("/blocks/4/fallthrough", json!({"kind":"Throw"})),
            (
                "/blocks/4/fallthrough",
                json!({"to":50,"kind":"Regular","finally":[1]}),
            ),
            ("/blocks/2/conditional", json!({"to":91,"kind":"Regular"})),
            ("/blocks/2/condition_kind", json!("Unknown")),
            ("/blocks/2/condition/span", json!([300, 100])),
            ("/blocks/2/fallthrough", json!(null)),
            ("/blocks/0/fallthrough/to", json!(90)),
            ("/blocks/1/operations/0/loop_span", json!([0, 2])),
        ] {
            let mut cfg = sample();
            *cfg.pointer_mut(path).unwrap() = value;
            let result = run(&cfg);
            assert_eq!(result["status"], "semantic_gap", "{path}: {result}");
            assert!(result.get("branches").is_none());
        }
        let mut cfg = sample();
        cfg["blocks"] = json!(vec![json!({"id":8,"kind":"Block"}); 129]);
        assert_eq!(run(&cfg)["status"], "limit");
    }
}
