//! Verify lexical ownership only. Roslyn supplies both method identities.
use crate::syntax;
use tree_sitter::Node;

fn line(n: Node) -> u32 {
    n.start_position().row as u32 + 1
}

fn children(n: Node<'_>) -> impl Iterator<Item = Node<'_>> {
    (0..n.named_child_count() as u32)
        .filter_map(move |i| n.named_child(i))
        .filter(|n| !n.is_extra())
}

fn owner(mut n: Node<'_>) -> Option<usize> {
    while let Some(parent) = n.parent() {
        match parent.kind() {
            "lambda_expression" => {
                return (parent.child_by_field_name("body") == Some(n))
                    .then_some(parent.start_byte());
            }
            "anonymous_method_expression" | "local_function_statement" | "method_declaration" => {
                return None;
            }
            _ => n = parent,
        }
    }
    None
}

pub(super) fn contains(
    file: &str,
    source: &str,
    route: (&str, &str),
    registration: u32,
    closure: (u32, u32),
    call: u32,
) -> bool {
    if syntax::language(file) != Some("csharp") {
        return false;
    }
    let method = match route.0 {
        "POST" => "MapPost",
        "GET" => "MapGet",
        "PUT" => "MapPut",
        "DELETE" => "MapDelete",
        "PATCH" => "MapPatch",
        _ => return false,
    };
    let literal = format!("\"{}\"", route.1);
    let mut registrations = 0;
    let mut handler = None;
    let mut calls = Vec::new();
    syntax::inspect("csharp", source, |_, n| {
        if n.kind() != "invocation_expression" {
            return;
        }
        if line(n) == call
            && let Some(start) = owner(n)
        {
            calls.push(start);
        }
        let Some(target) = syntax::call_target(n) else {
            return;
        };
        if syntax::identifier(target).is_none_or(|id| &source[id.byte_range()] != method) {
            return;
        }
        let Some(args) = n.child_by_field_name("arguments") else {
            return;
        };
        let mut args = children(args);
        let Some(path) = args.next().and_then(|a| children(a).next()) else {
            return;
        };
        if path.kind() != "string_literal" || source[path.byte_range()] != literal {
            return;
        }
        registrations += 1;
        if n.has_error()
            || line(n) != registration
            || target
                .child_by_field_name("expression")
                .is_none_or(|r| r.kind() != "identifier")
        {
            return;
        }
        let Some(lambda) = args.next().and_then(|a| children(a).next()) else {
            return;
        };
        if lambda.kind() != "lambda_expression" || args.next().is_some() {
            return;
        }
        // Roslyn uses 1-based UTF-16 columns. Tree-sitter reports UTF-8 bytes.
        let start = lambda.start_byte();
        let prefix = &source[start - lambda.start_position().column..start];
        if (line(lambda), prefix.encode_utf16().count() as u32 + 1) == closure {
            handler = Some(start);
        }
    });
    registrations == 1
        && handler.is_some_and(|start| calls.iter().filter(|&&c| c == start).count() == 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn route25_exact_roslyn_site() {
        let cs =
            "/* 🦀 */ app.MapPost(\"/x\", async (Request r) => {\r\n  await queue.Run(r);\r\n});";
        let col = cs[..cs.find("async").unwrap()].encode_utf16().count() as u32 + 1;
        let check = |route, registration, closure, call| {
            contains("a.cs", cs, route, registration, closure, call)
        };
        assert!(check(("POST", "/x"), 1, (1, col), 2));
        assert!(!check(("GET", "/x"), 1, (1, col), 2));
        assert!(!check(("POST", "/y"), 1, (1, col), 2));
        assert!(!check(("POST", "/x"), 2, (1, col), 2));
        assert!(!check(("POST", "/x"), 1, (1, col + 1), 2));
        assert!(!check(("POST", "/x"), 1, (1, col), 3));
    }

    #[test]
    fn route25_rejects_indirect_or_competing_handlers() {
        let route = r#"app.MapPost("/x", () => {
    Run();
});"#;
        let check = |s: &str| contains("a.cs", s, ("POST", "/x"), 1, (1, 19), 2);
        assert!(check(route));
        assert!(check(&route.replace("app.", "api.")));
        for other in [
            route.replace("Run();", "Action f = () => Run();"),
            route.replace("Run();", "void Nested() { Run(); }"),
            route.replace("Run();", "/* Run(); */"),
            route.replace("Run();", "string text = \"Run();\";"),
            route.replace("Run();", "Run(); Other();"),
            format!("{route}\napp.MapPost(\"/x\", Handler);"),
            route
                .replace("() => {", "Wrap(() => {")
                .replace("});", "}));"),
        ] {
            assert!(!check(&other), "{other}");
        }
    }
}
