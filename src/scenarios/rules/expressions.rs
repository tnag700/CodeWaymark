use super::{MAX_ATOM_BYTES, Node};

pub(super) struct Expression {
    pub(super) text: String,
    pub(super) literal: bool,
    pub(super) legacy_test: bool,
    pub(super) legacy_atom: bool,
}

impl Expression {
    pub(super) fn atom(text: impl Into<String>, literal: bool, legacy: bool) -> Self {
        Self {
            text: text.into(),
            literal,
            legacy_test: legacy,
            legacy_atom: legacy,
        }
    }

    fn binary(left: Self, op: &str, right: Self) -> Self {
        Self {
            text: format!("{} {op} {}", left.text, right.text),
            literal: false,
            legacy_test: op != "is" && left.legacy_test && right.legacy_test,
            legacy_atom: false,
        }
    }
}

// These are syntactic tests, not facts about the binding of Python builtins.
// In particular, keep calls in return expressions opaque.
pub(super) fn python_test(node: Node<'_>, source: &str) -> Option<Expression> {
    if let Some(expr) = condition(node, source, 0) {
        return Some(expr);
    }
    if node.byte_range().len() > 4 * MAX_ATOM_BYTES {
        return None;
    }
    Some(Expression::atom(
        python_predicate(node, source, 0)?,
        false,
        false,
    ))
}

fn python_predicate(node: Node<'_>, source: &str, depth: u8) -> Option<String> {
    if depth > 6 {
        return None;
    }
    let child = |i| python_predicate(node.child(i)?, source, depth + 1);
    match node.kind() {
        "parenthesized_expression" if node.child_count() == 3 => Some(format!("({})", child(1)?)),
        "not_operator" if node.child_count() == 2 => Some(format!("not {}", child(1)?)),
        "comparison_operator" | "boolean_operator" if node.child_count() == 3 => {
            let op = node.child(1)?.kind();
            match op {
                "is" | "is not" if node.child(2)?.kind() == "none" => {}
                "and" | "or" | "in" | "not in" | "<" | "<=" | "==" | "!=" | ">" | ">=" => {}
                _ => return None,
            }
            Some(format!("{} {op} {}", child(0)?, child(2)?))
        }
        "call" => python_builtin(node, source),
        _ => Some(atom(node, source)?.text),
    }
}

fn python_name(node: Node<'_>, source: &str) -> Option<String> {
    match node.kind() {
        "identifier" => Some(source[node.byte_range()].to_owned()),
        "attribute" => member(node, source, 2),
        _ => None,
    }
}

fn python_types(node: Node<'_>, source: &str) -> Option<String> {
    if node.kind() != "tuple" {
        return python_name(node, source);
    }
    let mut cursor = node.walk();
    let names = node
        .named_children(&mut cursor)
        .map(|n| python_name(n, source))
        .collect::<Option<Vec<_>>>()?;
    match names.as_slice() {
        [] => None,
        [name] => Some(format!("({name},)")),
        _ => Some(format!("({})", names.join(", "))),
    }
}

fn python_builtin(node: Node<'_>, source: &str) -> Option<String> {
    if node.byte_range().len() > MAX_ATOM_BYTES || node.named_child_count() != 2 {
        return None;
    }
    let args = node.child_by_field_name("arguments")?;
    let name = &source[node.child_by_field_name("function")?.byte_range()];
    let value = python_name(args.named_child(0)?, source)?;
    match (name, args.named_child_count()) {
        ("len", 1) => Some(format!("len({value})")),
        ("isinstance", 2) => {
            let types = python_types(args.named_child(1)?, source)?;
            Some(format!("isinstance({value}, {types})"))
        }
        _ => None,
    }
}

pub(super) fn condition(node: Node<'_>, source: &str, depth: u8) -> Option<Expression> {
    if depth > 4 {
        return None;
    }
    if !matches!(
        node.kind(),
        "binary_expression" | "comparison_operator" | "boolean_operator" | "is_pattern_expression"
    ) {
        return atom(node, source);
    }
    if node.child_count() != 3 {
        return None;
    }
    let op = node.child(1)?.kind();
    let (left, right) = (node.child(0)?, node.child(2)?);
    let (left, right) = match op {
        "&&" | "and" => (
            condition(left, source, depth + 1)?,
            condition(right, source, depth + 1)?,
        ),
        "<" | "<=" | "==" | "!=" | ">" | ">=" | "===" | "!==" => {
            (atom(left, source)?, atom(right, source)?)
        }
        "is" => {
            let right = if right.kind() == "constant_pattern" && right.child_count() == 1 {
                let pattern = right.child(0)?;
                // C# parses "ex is Name" as a constant_pattern, including
                // type names. Keep the written test without resolving Name.
                if node.kind() == "is_pattern_expression" && pattern.kind() == "identifier" {
                    return Some(Expression::binary(
                        atom(left, source)?,
                        "is",
                        atom(pattern, source)?,
                    ));
                }
                // C# may attach the conjunction inside the constant pattern.
                if pattern.kind() == "binary_expression"
                    && pattern.child_count() == 3
                    && pattern.child(0)?.kind() == "null_literal"
                    && pattern.child(1)?.kind() == "&&"
                {
                    let first = Expression::binary(
                        atom(left, source)?,
                        "is",
                        atom(pattern.child(0)?, source)?,
                    );
                    return Some(Expression::binary(
                        first,
                        "&&",
                        condition(pattern.child(2)?, source, depth + 1)?,
                    ));
                }
                pattern
            } else {
                right
            };
            if !matches!(right.kind(), "null_literal" | "none") {
                return None;
            }
            (atom(left, source)?, atom(right, source)?)
        }
        _ => return None,
    };
    Some(Expression::binary(left, op, right))
}

fn atom(node: Node<'_>, source: &str) -> Option<Expression> {
    let raw = &source[node.byte_range()];
    if raw.len() > MAX_ATOM_BYTES {
        return None;
    }
    let expr = match node.kind() {
        "identifier" => Expression::atom(raw, false, true),
        "true" | "false" | "boolean_literal" | "integer" | "integer_literal" | "number" => {
            Expression::atom(raw, true, true)
        }
        "null" | "null_literal" | "none" | "decimal_integer_literal" => {
            Expression::atom(raw, true, false)
        }
        "unary_operator" | "unary_expression" | "prefix_unary_expression"
            if node.child_count() == 2
                && node.child(0)?.kind() == "-"
                && matches!(
                    node.child(1)?.kind(),
                    "integer" | "integer_literal" | "number"
                ) =>
        {
            Expression::atom(
                format!("-{}", &source[node.child(1)?.byte_range()]),
                true,
                true,
            )
        }
        "member_access_expression" | "member_expression" | "attribute" => Expression::atom(
            member(node, source, 2)?,
            false,
            node.child(0)?.kind() == "identifier",
        ),
        "field_expression" | "field_access" => {
            Expression::atom(member(node, source, 2)?, false, false)
        }
        _ => return None,
    };
    Some(expr)
}

fn member(node: Node<'_>, source: &str, remaining: u8) -> Option<String> {
    if remaining == 0 || node.child_count() != 3 || node.child(1)?.kind() != "." {
        return None;
    }
    let base = node.child(0)?;
    let field = node.child(2)?;
    match (node.kind(), field.kind()) {
        ("field_expression", "field_identifier") | (_, "identifier" | "property_identifier") => {}
        _ => return None,
    }
    let owner = match base.kind() {
        "identifier" => source[base.byte_range()].to_owned(),
        kind if kind == node.kind() => member(base, source, remaining - 1)?,
        _ => return None,
    };
    Some(format!("{owner}.{}", &source[field.byte_range()]))
}
