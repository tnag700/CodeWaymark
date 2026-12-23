use super::*;
use crate::flows::digest;
use sha2::{Digest, Sha256};

const SCHEMA: u8 = 2;
const ANALYZER: &str = "ordered-guards/1.0.0";
const STRENGTH: &str = "syntax";

// Digest a preorder sequence of [depth, kind, token] records. The depth
// retains grouping and operand order. Neither whitespace between tokens
// nor physical coordinates are semantic. Even for a hidden return or
// exception argument only the digest escapes this traversal.
pub(super) fn syntax_key(root: Node<'_>, source: &str) -> [u8; 32] {
    let mut hash = Sha256::new();
    let mut cursor = root.walk();
    let mut depth = 0usize;
    hash.update(b"[");
    loop {
        let n = cursor.node();
        if !n.is_extra() {
            if depth > 0 {
                hash.update(b",");
            }
            let text = (n.child_count() == 0).then(|| &source[n.byte_range()]);
            hash.update(json!([depth, n.kind(), text]).to_string());
            if cursor.goto_first_child() {
                depth += 1;
                continue;
            }
        }
        while !cursor.goto_next_sibling() {
            if !cursor.goto_parent() {
                hash.update(b"]");
                return hash.finalize().into();
            }
            depth -= 1;
        }
    }
}

fn key(mut record: Value) -> String {
    record.sort_all_objects();
    digest(record.to_string().as_bytes())
}

pub(super) fn action_data(action: &Action) -> Value {
    let mut data = match &action.kind {
        ActionKind::Return(Some(expr)) => json!({
            "kind":"return", "value":expr.text,
            "value_status": if expr.literal { "constant" } else { "expression" }
        }),
        ActionKind::Return(None) => json!({"kind":"return","value_status":"unknown"}),
        ActionKind::Throw(ty) => json!({"kind":"throw","value":ty}),
        ActionKind::RaiseName(name) => json!({
            "kind":"throw","value":name,"value_status":"written_operand"
        }),
    };
    data["line"] = json!(action.site.line);
    data["range"] = json!(action.site.range);
    data["standalone"] = json!(action.site.standalone);
    data
}

struct Claims<'a> {
    decision: &'a Decision,
    dependencies: &'a BTreeMap<String, String>,
    previous: Vec<String>,
    gaps: BTreeSet<&'static str>,
}

impl Claims<'_> {
    fn annotate(&mut self, data: &mut Value, id: &str, range: Span, ambiguous: bool) {
        let mut gaps = Vec::new();
        if ambiguous {
            data["ambiguous"] = json!(true);
            gaps.push("ambiguous");
        }
        let action = &data["action"];
        if action["value_status"] == "unknown" {
            gaps.push("unknown_value");
        }
        let mut assumptions = vec!["tests_complete_normally"];
        if action["value_status"] == "written_operand" {
            assumptions.push("operand_resolves_to_exception");
            gaps.push("unknown_exception_type");
        } else if action["kind"] == "throw" {
            assumptions.push("arguments_and_exception_creation_succeed");
        } else if action["kind"] == "return" && action["value_status"] != "constant" {
            assumptions.push("expression_completes_normally");
        }
        self.gaps.extend(gaps.iter().copied());
        let mut scope = json!({"kind":"callable","language":self.decision.language});
        let version = key(json!({
            "claim_id":id, "schema":SCHEMA, "analyzer":ANALYZER, "previous":self.previous,
            "scope":scope, "dependencies":self.dependencies, "strength":STRENGTH,
            "assumptions":assumptions, "gaps":gaps,
        }));
        scope["range"] = json!(self.decision.body);
        data["claim_id"] = json!(id);
        data["claim_version"] = json!(version);
        data["scope"] = scope;
        data["basis"] = json!({"source":"Tree-sitter","range":range});
        data["strength"] = json!(STRENGTH);
        data["assumptions"] = json!(assumptions);
        data["gaps"] = json!(gaps);
        data["previous_false"] = json!(self.previous);
    }
}

pub(super) fn evidence(
    decision: &Decision,
    owner: &str,
    dependencies: &BTreeMap<String, String>,
) -> Value {
    let mut claims = Claims {
        decision,
        dependencies,
        previous: Vec::new(),
        gaps: BTreeSet::new(),
    };
    let ids: Vec<_> = decision
        .guards
        .iter()
        .map(|g| {
            key(json!({
                "owner":owner, "role":"guard", "test":g.test.syntax, "action":g.action.site.syntax
            }))
        })
        .collect();
    let mut branches = Vec::new();
    for (guard, id) in decision.guards.iter().zip(&ids) {
        let mut branch = json!({
            "condition":guard.condition.text, "line":guard.test.line,
            "range":guard.test.range, "action":action_data(&guard.action),
        });
        let range = Span {
            start_byte: guard.test.range.start_byte,
            end_byte: guard.action.site.range.end_byte,
        };
        let ambiguous = ids.iter().filter(|other| *other == id).count() > 1;
        claims.annotate(&mut branch, id, range, ambiguous);
        claims.previous.push(id.clone());
        branches.push(branch);
    }
    let tail = match &decision.tail {
        Continuation::Action(action) => {
            let id = key(json!({"owner":owner, "role":"tail", "action":action.site.syntax}));
            let mut value = json!({"kind":"action","action":action_data(action)});
            claims.annotate(&mut value, &id, action.site.range, false);
            value
        }
        Continuation::NormalEnd { line, range } => {
            let id = key(json!({"owner":owner, "role":"normal_end"}));
            let mut value = json!({"kind":"normal_end","line":line,"range":range});
            claims.annotate(&mut value, &id, *range, false);
            value
        }
        Continuation::Unknown(reason) => {
            claims.gaps.insert(*reason);
            json!({"kind":"unknown","reason":reason,"previous_false":claims.previous,"gaps":[reason]})
        }
    };
    json!({"schema":SCHEMA, "analyzer":ANALYZER, "branches":branches, "tail":tail, "gaps":claims.gaps})
}
