use super::identifier;
use crate::semantic::Derivation;

// For languages without semantic bindings accept only a straight-line prefix
// of single-name initializers. Reject the entire prefix on an unknown statement.
pub(super) fn locals(
    lang: &str,
    lines: &[&str],
    start: u32,
    site: u32,
    value: &str,
) -> Option<Vec<Derivation>> {
    let end = site.checked_sub(1)? as usize;
    let body = lines.get(start as usize..end)?;
    if lines.get(end)?.contains(';') && lines[end].trim_end().trim_end_matches(';').contains(';') {
        return None;
    }
    if body.len() > 6 || !identifier(value) {
        return None;
    }
    let mut path = Vec::new();
    let mut last = value;
    for (i, line) in body.iter().enumerate() {
        let line = line.trim();
        let assignment = match lang {
            "python" => line.split_once('='),
            "go" => line.split_once(":="),
            "rust" => line
                .strip_prefix("let ")
                .and_then(|s| s.strip_suffix(';'))
                .and_then(|s| s.split_once('=')),
            _ => None,
        };
        let (name, expression) = assignment?;
        let name = name.trim();
        if !identifier(name) || name == value || path.iter().any(|d: &Derivation| d.output == name)
        {
            return None;
        }
        let parts: Vec<_> = expression.split_whitespace().collect();
        let operation = match parts.as_slice() {
            [input] if *input == last => "copy",
            [input, op @ ("+" | "-" | "*" | "/" | "%"), number]
                if *input == last && number.bytes().all(|c| c.is_ascii_digit()) =>
            {
                *op
            }
            _ => return None,
        };
        path.push(Derivation {
            input: last.into(),
            output: name.into(),
            operation: operation.into(),
            line: start + 1 + i as u32,
            forwarded: false,
        });
        last = name;
    }
    Some(path)
}

fn parameter<'a>(lang: &str, part: &'a str, last: bool) -> Option<&'a str> {
    let name = if lang == "go" {
        // A grouped declaration such as "x, y int" must end with a type.
        match part.split_once(char::is_whitespace) {
            Some((name, ty)) if identifier(ty.trim()) => name,
            None if !last => part,
            _ => return None,
        }
    } else if let Some((name, ty)) = part.split_once(':') {
        let ty = ty.trim();
        let ty = if lang == "rust" {
            ty.strip_prefix('&').unwrap_or(ty)
        } else {
            ty
        };
        if !identifier(ty) {
            return None;
        }
        name.trim()
    } else if matches!(
        lang,
        "python" | "javascript" | "typescript" | "ruby" | "lua"
    ) {
        part
    } else {
        return None;
    };
    (name != "_" && identifier(name)).then_some(name)
}

pub(super) fn parameters(lang: &str, signature: &str, arguments: &str) -> Vec<(String, String)> {
    let Some((list, tail)) = signature
        .split_once('(')
        .and_then(|(_, s)| s.split_once(')'))
    else {
        return vec![];
    };
    if tail.contains('(') && !tail.trim_start().starts_with("->") {
        return vec![];
    }
    let list = list.trim_end();
    let names: Vec<_> = list
        .strip_suffix(',')
        .unwrap_or(list)
        .split(',')
        .map(str::trim)
        .collect();
    let args: Vec<_> = arguments.split(',').map(str::trim).collect();
    let mut names = names.as_slice();
    if let [receiver, tail @ ..] = names
        && tail.len() == args.len()
        && matches!(
            (lang, *receiver),
            ("python", "self" | "cls") | ("rust", "self" | "&self" | "&mut self")
        )
    {
        names = tail;
    }
    if names.len() != args.len() {
        return vec![];
    }
    let mut seen = std::collections::BTreeSet::new();
    let mut pairs = Vec::with_capacity(args.len());
    for (i, (arg, part)) in args.into_iter().zip(names).enumerate() {
        let Some(name) = parameter(lang, part, i + 1 == names.len()) else {
            return vec![];
        };
        if !seen.insert(name)
            || !arg.split('.').all(identifier)
            || matches!(
                arg,
                "true" | "false" | "null" | "nil" | "True" | "False" | "None" | "undefined"
            )
        {
            return vec![];
        }
        pairs.push((arg.to_owned(), name.to_owned()));
    }
    pairs
}

#[test]
fn positional_inputs_follow_simple_signatures() {
    for (lang, signature) in [
        ("javascript", "(first, second)"),
        ("python", "def price(self, first: int, second: str) -> int"),
        (
            "rust",
            "fn price(&mut self, first: u32, second: &str,) -> i32",
        ),
        ("go", "(first int, second string) int"),
        ("go", "(first, second string)"),
    ] {
        assert_eq!(
            parameters(lang, signature, "order.amount, unit"),
            [
                ("order.amount".into(), "first".into()),
                ("unit".into(), "second".into())
            ],
            "{signature}"
        );
    }
}

#[test]
fn rejects_partial_or_ambiguous_mappings() {
    for signature in [
        "(x)",
        "(x, y, z)",
        "(x, *args)",
        "(x, y=1)",
        "(x, ...rest)",
        "(x, (a, b))",
        "(x, y: Map<A, B>)",
        "(x, y: fn(u8))",
        "(x, x)",
        "(int x, int y)",
        "(x, y",
        "(x,,y)",
        "(x, _)",
    ] {
        assert!(
            parameters("python", signature, "a,b").is_empty(),
            "{signature}"
        );
    }
    for args in ["a,", "a, 42", "a, b()", "a, y=b", "a, True"] {
        assert!(parameters("python", "(x,y)", args).is_empty(), "{args}");
    }
    assert!(parameters("go", "(int, string)", "a,b").is_empty());
    assert!(parameters("go", "(x int, y ...string)", "a,b").is_empty());
    assert!(parameters("go", "func (r Row) price(x int)", "a").is_empty());
    assert!(parameters("rust", "(Foo, Bar)", "a,b").is_empty());
}
