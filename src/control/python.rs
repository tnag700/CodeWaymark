//! An exact Python subset. The input contract excludes overloaded membership,
//! iteration and append. No project code is run to discover runtime types.
use super::{children, unwrapped};
use crate::syntax::{self, Offsets};
use serde_json::{Value, json};
use tree_sitter::Node;

pub(crate) fn explain(source: &str, action: &str, offset: usize) -> Value {
    analyze(source, action, offset)
        .unwrap_or_else(|| json!({"status":"semantic_gap","reason":"unsupported_python"}))
}

fn analyze(source: &str, action: &str, offset: usize) -> Option<Value> {
    let offsets = Offsets::new(source);
    let pos = offsets.byte(u32::try_from(offset).ok()?);
    let tree = syntax::tree("python", source)?;
    let name = tree
        .root_node()
        .named_descendant_for_byte_range(pos, pos.checked_add(1)?)?;
    if action != "append"
        || identifier(name, source)? != action
        || offsets.span(name)[0] as usize != offset
    {
        return None;
    }
    let member = name.parent()?;
    let call = member.parent()?;
    if member.kind() != "attribute"
        || member.child_by_field_name("attribute")? != name
        || call.kind() != "call"
        || call.child_by_field_name("function")? != member
    {
        return None;
    }
    let mut node = call;
    while node.kind() != "function_definition" {
        if node.kind() == "try_statement" && children(node).any(|n| n.kind() == "finally_clause") {
            return Some(json!({"status":"semantic_gap","reason":"finally"}));
        }
        node = node.parent()?;
    }
    if node.has_error() || node.child(0)?.kind() != "def" {
        return None;
    }
    let [init, cycle, end] = parts(node.child_by_field_name("body")?)?;
    let queue = identifier(member.child_by_field_name("object")?, source)?;
    if !local_list(init, queue, source)? || end.kind() != "return_statement" {
        return None;
    }
    let [returned] = parts(end)?;
    if identifier(returned, source)? != queue
        || cycle.kind() != "for_statement"
        || cycle.child(0)?.kind() != "for"
        || cycle.child_by_field_name("alternative").is_some()
    {
        return None;
    }
    let key = identifier(cycle.child_by_field_name("left")?, source)?;
    let items = identifier(cycle.child_by_field_name("right")?, source)?;
    let [guard, write] = parts(cycle.child_by_field_name("body")?)?;
    let [write_call] = parts(write)?;
    let [arg] = parts(call.child_by_field_name("arguments")?)?;
    if write.kind() != "expression_statement"
        || write_call != call
        || identifier(arg, source)? != key
    {
        return None;
    }
    let (condition, set, invert) = membership(guard, key, source)?;
    let history = identifier(set, source)?;
    let names = [queue, key, history, items];
    if names
        .iter()
        .enumerate()
        .any(|(i, name)| names[..i].contains(name))
    {
        return None;
    }
    let [a, b] = parts(node.child_by_field_name("parameters")?)?;
    let (a, b) = (parameter_name(a)?, parameter_name(b)?);
    let origin = match (identifier(a, source)?, identifier(b, source)?) {
        pair if pair == (history, items) => a,
        pair if pair == (items, history) => b,
        _ => return None,
    };

    Some(json!({
        "status":"ok",
        "scope":{"kind":"iteration","span":offsets.span(cycle)},
        "action":{"name":action,"span":offsets.span(call),"receiver":queue},
        "condition":{"text":format!("{key} in {history}"),"span":offsets.span(condition),"inverted":invert},
        "branches":([false,true].map(|value| json!({"value":value,"current_iteration":value==invert}))),
        "source":{"status":"ok","receiver":history,"source":history,"source_span":offsets.span(origin),
            "key":key,"items":items,"steps":["in"],"comparer":"built_in_int"},
        "assumptions":["builtin_set_of_int","builtin_sequence_of_int","inputs_unchanged","operations_complete_normally"]
    }))
}

fn parts<const N: usize>(node: Node<'_>) -> Option<[Node<'_>; N]> {
    children(node)
        .take(N + 1)
        .collect::<Vec<_>>()
        .try_into()
        .ok()
}

fn identifier<'a>(node: Node<'_>, source: &'a str) -> Option<&'a str> {
    // This subset has no NFKC resolver. Raw non-ASCII names may alias an
    // apparently unrelated binding after Python normalizes the source.
    let name = &source[node.byte_range()];
    (node.kind() == "identifier" && name.is_ascii()).then_some(name)
}

fn parameter_name(node: Node<'_>) -> Option<Node<'_>> {
    if node.kind() == "typed_parameter" {
        node.named_child(0)
    } else {
        Some(node)
    }
}

fn local_list(init: Node<'_>, queue: &str, source: &str) -> Option<bool> {
    let [assign] = parts(init)?;
    let list = assign.child_by_field_name("right")?;
    Some(
        init.kind() == "expression_statement"
            && assign.kind() == "assignment"
            && identifier(assign.child_by_field_name("left")?, source)? == queue
            && list.kind() == "list"
            && children(list).next().is_none(),
    )
}

fn membership<'a>(guard: Node<'a>, key: &str, source: &str) -> Option<(Node<'a>, Node<'a>, bool)> {
    if guard.kind() != "if_statement" || guard.child_by_field_name("alternative").is_some() {
        return None;
    }
    let [skip] = parts(guard.child_by_field_name("consequence")?)?;
    if skip.kind() != "continue_statement" {
        return None;
    }
    let condition = unwrapped(guard.child_by_field_name("condition")?)?;
    let negated = condition.kind() == "not_operator";
    let expr = if negated {
        unwrapped(condition.named_child(0)?)?
    } else {
        condition
    };
    if expr.kind() != "comparison_operator"
        || expr.child_count() != 3
        || identifier(expr.child(0)?, source)? != key
    {
        return None;
    }
    let not_in = match expr.child(1)?.kind() {
        "in" => false,
        "not in" => true,
        _ => return None,
    };
    Some((condition, expr.child(2)?, negated ^ not_in))
}

#[cfg(test)]
mod tests {
    use super::*;

    const PROGRAM: &str = "# 📨\ndef restore(history, items):\n    queue = []\n    for key in items:\n        if key in history: continue\n        queue.append(key)\n    return queue\n";

    fn run(src: &str) -> Value {
        let start = src.find("append").unwrap();
        explain(src, "append", src[..start].encode_utf16().count())
    }

    #[test]
    fn membership_is_about_the_current_item_not_the_whole_queue() {
        for (predicate, added) in [
            ("key in history", false),
            ("key not in history", true),
            ("not (key in history)", true),
        ] {
            let code = PROGRAM.replace("key in history", predicate);
            let result = run(&code);
            assert_eq!(result["status"], "ok", "{result}");
            assert_eq!(result["condition"]["text"], "key in history");
            assert_eq!(result["scope"]["kind"], "iteration");
            assert_eq!(result["source"]["key"], "key");
            assert_eq!(result["source"]["receiver"], "history");
            let branches = result["branches"].as_array().unwrap();
            assert_eq!(branches.len(), 2);
            for b in branches {
                assert_eq!(b["current_iteration"], b["value"] == added);
            }
            let start = code
                .split("queue.append")
                .next()
                .unwrap()
                .encode_utf16()
                .count();
            assert_eq!(result["action"]["span"], json!([start, start + 17]));
        }
    }

    #[test]
    fn history_points_back_to_the_input_even_if_its_position_changes() {
        for signature in ["items, history", "history: set[int], items: list[int]"] {
            let code = PROGRAM.replace("history, items", signature);
            let result = run(&code);
            let start = code.split("history").next().unwrap().encode_utf16().count();
            assert_eq!(
                result["source"]["source_span"],
                json!([start, start + 7]),
                "{result}"
            );
        }
    }

    #[test]
    fn python_identifier_normalization_cannot_turn_a_queue_into_the_history_set() {
        // Python resolves the Kelvin sign and ASCII K to the same binding.
        let code = PROGRAM.replace("queue", "K").replace("history", "K");
        assert_eq!(run(&code)["status"], "semantic_gap");
    }

    #[test]
    fn finally_and_unsupported_writes_cannot_claim_a_skip() {
        let cases = [
            PROGRAM.replace("if key in history: continue\n        queue.append(key)",
                "try:\n            if key in history: continue\n        finally:\n            queue.append(key)"),
            PROGRAM.replace("queue.append(key)", "queue.append(other)"),
            PROGRAM.replace("for key", "for history"),
            PROGRAM.replace("for key", "for queue"),
            PROGRAM.replace("for key", "for other in items:\n        pass\n    for key"),
            PROGRAM.replace("queue = []", "queue = items"),
            PROGRAM.replace("if key", "history.add(1)\n        if key"),
            PROGRAM.replace("if key", "if fake() and key"),
            PROGRAM.replace("if key in history", "if key in history or flag"),
            PROGRAM.replace("if key", "if key in history: pass\n        if key"),
            PROGRAM.replace("if key", "if other"),
            PROGRAM.replace("if key", "if key+1"),
            PROGRAM.replace("continue", "break"),
            PROGRAM.replace("for key in items:", "for key in items:\n        for item in items: pass"),
            PROGRAM.replace("queue = []", "queue = []\n    history = {}"),
            PROGRAM.replace("queue = []", "queue = [0]"),
            PROGRAM.replace("for key", "async for key"),
            PROGRAM.replace("return queue", "return queue + [1]"),
        ];
        for (idx, source) in cases.iter().enumerate() {
            let result = run(source);
            assert_eq!(result["status"], "semantic_gap", "{source} {result}");
            assert!(result.get("branches").is_none());
            if idx == 0 {
                assert_eq!(result["reason"], "finally");
            }
        }
        assert_eq!(explain(PROGRAM, "append", 0)["status"], "semantic_gap");
    }
}
