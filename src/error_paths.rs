//! Syntactic handler candidates. Only the semantic index can establish a destination.
use crate::{
    control::{constant, possible},
    syntax,
};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use tree_sitter::Node;

fn line(n: Node) -> u32 {
    n.start_position().row as u32 + 1
}

fn children(n: Node<'_>) -> impl Iterator<Item = Node<'_>> {
    (0..n.named_child_count() as u32)
        .filter_map(move |i| n.named_child(i))
        .filter(|n| !n.is_extra())
}

fn candidate(mut node: Node, source: &str, mut item: Value) -> Option<Value> {
    if !possible(node, source) {
        return None;
    }
    let mut handler = false;
    loop {
        let parent = node.parent()?;
        match parent.kind() {
            "expression_statement" | "await_expression" | "await" | "else_clause" => (),
            "lock_statement" if node.kind() == "block" => item["lock_line"] = json!(line(parent)),
            "block" | "statement_block" => (),
            "while_statement" | "do_statement" | "for_statement" | "foreach_statement"
                if parent.child_by_field_name("body") == Some(node) =>
            {
                item["loop_line"] = json!(line(parent));
            }
            "if_statement" => {
                let condition = parent.child_by_field_name("condition")?;
                if condition == node {
                    return None;
                }
                item["branch_line"] = json!(line(parent));
            }
            "catch_clause" | "except_clause"
                if !handler && matches!(node.kind(), "block" | "statement_block") =>
            {
                handler = true;
                item["handler_line"] = json!(line(parent));
                if let Some(filter) = children(parent).find(|n| n.kind() == "catch_filter_clause") {
                    if constant(filter, source) == Some(false) {
                        return None;
                    }
                    item["filter_line"] = json!(line(filter));
                    item["filter"] = json!("unevaluated");
                }
            }
            "try_statement" => (),
            "method_declaration"
            | "method_definition"
            | "function_definition"
            | "function_declaration"
            | "constructor_declaration" => return (handler && !parent.has_error()).then_some(item),
            _ => return None,
        }
        node = parent;
    }
}

pub(crate) fn handlers(file: &str, source: &str, declaration: u32, method: &str) -> Vec<Value> {
    let Some(lang) = syntax::language(file) else {
        return vec![];
    };
    let selected = |d: &syntax::Def| {
        d.name == method
            && d.line == declaration
            && matches!(d.kind.as_str(), "function" | "method" | "constructor")
    };
    let mut sites = BTreeMap::new();
    let parsed = syntax::inspect(lang, source, |d, n| {
        if !selected(d) {
            return;
        }
        let Some(id) = syntax::call_target(n).and_then(syntax::identifier) else {
            return;
        };
        let name = &source[id.byte_range()];
        let key = (line(id), name);
        sites
            .entry(key)
            .and_modify(|v| *v = None)
            .or_insert_with(|| {
                candidate(
                    n,
                    source,
                    json!({"name":name,"line":line(id),"conditional":true}),
                )
            });
    });
    if parsed.defs.iter().filter(|d| selected(d)).count() != 1 {
        return vec![];
    }
    sites.into_values().flatten().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn error25_constant_guard_exits() {
        for cs in [
            "try { Work(); } catch when (\n false\n) { Fail(); }",
            "try { Work(); } catch { if (true) return; Fail(); }",
            "try { Work(); } catch { if (false) { Fail(); } }",
            "try { Fail(); } catch { Fail(); }",
        ] {
            assert!(
                handlers(
                    "a.cs",
                    &format!("class C {{ void Run() {{ {cs} }} }}"),
                    1,
                    "Run"
                )
                .is_empty(),
                "{cs}"
            );
        }
    }

    #[test]
    fn error26_only_reachable_loop_bodies_are_candidates() {
        let paths = handlers(
            "a.cs",
            "class C { void Run() {
            try { Work(); } catch {
                while(false) { Dead(); }
                do { Once(); } while(false);
                while(ready) { Maybe(); }
            }
        }}",
            1,
            "Run",
        );
        assert_eq!(
            paths.iter().map(|p| &p["name"]).collect::<Vec<_>>(),
            ["Once", "Maybe"]
        );
    }

    #[test]
    fn error25_preserves_nested_lock_but_excludes_calls_before_the_handler() {
        let paths = handlers(
            "a.cs",
            "class C { void Run() {
            try { Work(); }
            catch { lock (gate) {
                if (stopped) return;
                queue.Fail();
            } }
        }}",
            1,
            "Run",
        );
        assert_eq!(paths.len(), 1);
        assert_eq!(paths[0]["lock_line"], 3);
    }

    #[test]
    fn error25_jobs_filtered_and_branch_candidates() {
        let cs = "class Runner { void Run() {
            queue.Fail();
            try { Work(); }
            catch (Exception ex) when (ex is Unknown || job.DispatchingStep is not null) {
                queue.MarkUnknown(job.Id);
            } catch (Exception ex) {
                if (attempts >= limit) { queue.Fail(); }
                else { queue.Requeue(); }
            }
        }}";
        let paths = handlers("runner.cs", cs, 1, "Run");
        assert_eq!(paths.len(), 3, "{paths:?}");
        assert_eq!(paths[0]["handler_line"], 4);
        assert_eq!(paths[0]["filter_line"], 4);
        assert_eq!(paths[0]["line"], 5);
        assert_eq!(paths[0]["name"], "MarkUnknown");
        assert_eq!(paths[1]["name"], "Fail");
        assert_eq!(paths[2]["name"], "Requeue");
    }

    #[test]
    fn error25_only_direct_reachable_handler_calls() {
        let js = "function run() { try { work(); } catch(e) {
            const cb = () => other();
            if (false) { dead(); }
            queue.fail(e);
            return;
            skipped();
        } finally { cleanup(); } }";
        for file in ["a.ts", "a.js"] {
            let paths = handlers(file, js, 1, "run");
            assert_eq!(paths.len(), 1, "{paths:?}");
            assert_eq!(paths[0]["name"], "fail");
        }
        let py = "def run():\n    try: work()\n    except Error: queue.fail()";
        assert_eq!(handlers("a.py", py, 1, "run")[0]["name"], "fail");
    }

    #[test]
    fn error25_rejects_ambiguous_and_unreachable_sites() {
        for cs in [
            "try { Work(); } catch when (false) { Fail(); }",
            "return; try { Work(); } catch { Fail(); }",
            "try { Work(); } catch { Fail(); Fail(); }",
            "try { Work(); } catch { void Local() { Fail(); } }",
            "try { Work(); } catch { if (x) return; else throw; Fail(); }",
            "try { Work(); } catch { while(true) { break; Fail(); } }",
            "try { Work(); } catch { while(true) { continue; Fail(); } }",
        ] {
            assert!(
                handlers(
                    "a.cs",
                    &format!("class C {{ void Run() {{ {cs} }} }}"),
                    1,
                    "Run"
                )
                .is_empty(),
                "{cs}"
            );
        }
    }
}
