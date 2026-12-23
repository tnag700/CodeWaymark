//! A local initialized by a direct call and used as the next receiver.
//! Restrict the intervening syntax to a pure null guard. No other statement,
//! assignment target with side effects, nested scope or callback can intervene.
use crate::syntax;
use tree_sitter::Node;

fn line(n: Node<'_>) -> u32 {
    n.start_position().row as u32 + 1
}

fn short(name: &str) -> &str {
    name.rsplit(['.', ':']).next().unwrap_or("")
}

pub(crate) fn producer<'a>(source: &'a str, call: Node<'_>, id: &str) -> Option<(u32, &'a str)> {
    let member = syntax::call_target(call)?;
    let object = member
        .child_by_field_name("expression")
        .or_else(|| member.child_by_field_name("object"))?;
    if object.kind() != "identifier" || &source[object.byte_range()] != id {
        return None;
    }
    let mut statement = call.parent()?;
    if statement.kind() == "assignment_expression" {
        if statement.child_by_field_name("left")?.kind() != "identifier"
            || statement.child_by_field_name("right")? != call
            || statement.child(1)?.kind() != "="
        {
            return None;
        }
        statement = statement.parent()?;
    }
    if !matches!(
        statement.kind(),
        "expression_statement" | "return_statement"
    ) {
        return None;
    }
    if let Some(guard) = statement.parent().filter(|n| n.kind() == "if_statement") {
        let condition = guard.child_by_field_name("condition")?;
        if guard.child_by_field_name("consequence")? != statement
            || !source[condition.byte_range()]
                .split_whitespace()
                .eq([id, "is", "not", "null"])
        {
            return None;
        }
        statement = guard;
    }
    if !matches!(statement.parent()?.kind(), "block" | "statement_block")
        || statement
            .next_named_sibling()
            .is_some_and(|n| line(n) == line(call))
    {
        return None;
    }
    let previous = statement.prev_named_sibling()?;
    let decl = match previous.kind() {
        "local_declaration_statement" => previous.named_child(0)?,
        "lexical_declaration" => previous,
        _ => return None,
    };
    let mut cursor = decl.walk();
    let mut vars = decl
        .named_children(&mut cursor)
        .filter(|n| n.kind() == "variable_declarator");
    let var = vars.next()?;
    if vars.next().is_some() {
        return None;
    }
    let name = var.child_by_field_name("name")?;
    let init = name.next_named_sibling()?;
    if name.kind() != "identifier"
        || &source[name.byte_range()] != id
        || line(init) != line(name)
        || line(init) >= line(call)
        || previous.has_error()
        || statement.has_error()
    {
        return None;
    }
    Some((
        line(init),
        &source[syntax::identifier(syntax::call_target(init)?)?.byte_range()],
    ))
}

pub(crate) fn linked(
    file: &str,
    source: &str,
    definition: u32,
    method: &str,
    first: (u32, &str),
    next: (u32, &str),
    id: &str,
) -> bool {
    let Some(lang) = syntax::language(file) else {
        return false;
    };
    if !matches!(lang, "csharp" | "typescript" | "javascript" | "tsx") || first.0 >= next.0 {
        return false;
    }
    let mut matched = false;
    let mut sites = [0, 0];
    syntax::inspect(lang, source, |d, n| {
        if d.line != definition || d.name != method || (line(n) != first.0 && line(n) != next.0) {
            return;
        }
        let Some(name) = syntax::call_target(n).and_then(syntax::identifier) else {
            return;
        };
        let name = &source[name.byte_range()];
        if line(n) == first.0 && short(first.1) == name {
            sites[0] += 1;
        }
        if line(n) == next.0 && short(next.1) == name {
            sites[1] += 1;
            matched = producer(source, n, id) == Some((first.0, short(first.1)));
        }
    });
    matched && sites == [1, 1]
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn receiver25_unique_adjacent_result() {
        for (file, head, decl, find) in [
            ("a.cs", "void Run()", "var", "Find"),
            ("a.ts", "Run()", "const", "this.Find"),
        ] {
            for (use_site, expected) in [
                ("p.Apply();", true),
                ("other.Apply();", false),
                ("p = other; p.Apply();", false),
                ("p = other;\np.Apply();", false),
                ("{ p.Apply(); }", false),
                ("p.Apply(); p.Apply();", false),
                ("if (Replace(p)) p.Apply();", false),
                ("save(p.Apply());", false),
            ] {
                let source =
                    format!("class C {{\n{head} {{\n{decl} p = {find}();\n{use_site}\n}}\n}}");
                assert_eq!(
                    linked(
                        file,
                        &source,
                        2,
                        "Run",
                        (3, "C.Find"),
                        (3 + use_site.lines().count() as u32, "C.Apply"),
                        "p"
                    ),
                    expected,
                    "{source}"
                );
            }
        }
    }

    #[test]
    fn receiver25_guarded_use() {
        let src = "class C {\nvoid Run() {\nvar p = Find();\nif (p is not null) request = p.Apply(request);\n}}";
        assert!(linked(
            "a.cs",
            src,
            2,
            "Run",
            (3, "Find"),
            (4, "Apply"),
            "p"
        ));
        assert!(!linked(
            "a.cs",
            src,
            2,
            "Other",
            (3, "Find"),
            (4, "Apply"),
            "p"
        ));
        assert!(!linked(
            "a.cs",
            src,
            2,
            "Run",
            (3, "Find"),
            (4, "Apply"),
            "q"
        ));
    }
}
