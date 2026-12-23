//! A conditional HTTP response hint for a visited route. No bindings or audit evidence.
use super::*;

fn endpoint_site(
    tokens: &[&str],
    lines: &[u32],
    name: &str,
    line: u32,
    channel: &str,
) -> Option<usize> {
    let mut hits = tokens.windows(3).enumerate().filter(|(i, w)| {
        lines[*i] == line
            && w[0] == name
            && w[1] == "("
            && literal(w[2]).is_some_and(|path| http_channel("GET", path) == channel)
    });
    let (i, _) = hits.next()?;
    hits.next().is_none().then_some(i)
}

fn block_end(tokens: &[&str], open: usize) -> Option<usize> {
    let mut depth = 0usize;
    for (i, t) in tokens.iter().enumerate().skip(open) {
        match *t {
            "{" => depth += 1,
            "}" if depth == 1 => return Some(i),
            "}" => depth = depth.checked_sub(1)?,
            _ => {}
        }
    }
    None
}

struct Projection {
    fields: BTreeMap<String, u32>,
    empty_line: Option<u32>,
}

fn projection(source: &str, line: u32, channel: &str) -> Option<Projection> {
    let (t, lines) = words(source, false);
    let site = endpoint_site(&t, &lines, "MapGet", line, channel)?;
    let syntax = OnceCell::new();
    let (lambda, _) = second_argument(&syntax, "csharp", source, t[site + 2])?;
    let body = lambda.child_by_field_name("body")?;
    let (tokens, offsets) = words(&source[body.byte_range()], false);
    let at = |i: usize| body.start_position().row as u32 + offsets[i];
    let mut fields = BTreeMap::new();
    let mut empty_line = None;
    for (i, _) in tokens
        .iter()
        .enumerate()
        .filter(|(_, token)| **token == "return")
    {
        let value = tokens[i..].strip_prefix(&["return", "Results", ".", "Json", "("])?;
        if value.starts_with(&[
            "Array", ".", "Empty", "<", "object", ">", "(", ")", ")", ";",
        ]) {
            empty_line = Some(at(i));
            continue;
        }
        let select = value.iter().position(|v| *v == "Select")?;
        let [".", "Select", "(", item, "=", ">", "new", "{", ..] =
            &value[select.checked_sub(1)?..]
        else {
            return None;
        };
        if !identifier(item)
            || !fields.is_empty()
            || !value[..select].iter().all(|v| *v == "." || identifier(v))
        {
            return None;
        }
        let open = i + 5 + select + 6;
        let close = block_end(&tokens, open)?;
        if !tokens[close + 1..].starts_with(&[")", ".", "ToArray", "(", ")", ")", ";"]) {
            return None;
        }
        // Nested anonymous objects and commas inside field expressions are opaque.
        let offset = |i: usize| tokens[i].as_ptr().addr() - source.as_ptr().addr();
        let object = body.descendant_for_byte_range(offset(open - 1), offset(close) + 1)?;
        if object.kind() != "anonymous_object_creation_expression" {
            return None;
        }
        for field in object.named_children(&mut object.walk()) {
            if field.kind() == "identifier" && field.next_sibling().is_some_and(|n| n.kind() == "=")
            {
                fields.insert(
                    source[field.byte_range()].into(),
                    field.start_position().row as u32 + 1,
                );
            }
        }
    }
    Some(Projection { fields, empty_line })
}

fn scope(node: Node<'_>, block: bool) -> Option<Node<'_>> {
    std::iter::successors(node.parent(), |n| n.parent()).find(|n| {
        (block && n.kind() == "statement_block")
            || matches!(
                n.kind(),
                "program"
                    | "function_declaration"
                    | "function_expression"
                    | "arrow_function"
                    | "generator_function"
                    | "generator_function_declaration"
                    | "method_definition"
            )
    })
}

fn reads(
    language: &str,
    source: &str,
    line: u32,
    channel: &str,
    projection: Projection,
) -> Option<Value> {
    let (t, lines) = words(source, false);
    let site = endpoint_site(&t, &lines, "fetch", line, channel)?;
    let [.., "const", response, "=", "await"] = &t[..site] else {
        return None;
    };
    let close = match &t[site + 3..] {
        [")", ..] => site + 3,
        [",", "{", ..] => block_end(&t, site + 4)? + 1,
        _ => return None,
    };
    if !t[close..].starts_with(&[")", ";"]) {
        return None;
    }
    let after = close + 2;
    let ["if", "(", guard, ".", "ok", ")", rest @ ..] = &t[after..] else {
        return None;
    };
    let assignment = rest.strip_prefix(&["{"]).unwrap_or(rest);
    let [rows, "=", "await", reader, ".", "json", "(", ")", ";", ..] = assignment else {
        return None;
    };
    if guard != response || reader != response || !identifier(rows) {
        return None;
    }
    let tree = source_tree(language, source)?;
    let offset = |i: usize| t[i].as_ptr().addr() - source.as_ptr().addr();
    let id = |i: usize| {
        let start = offset(i);
        let node = tree
            .root_node()
            .descendant_for_byte_range(start, start + t[i].len())?;
        (node.kind() == "identifier" && node.byte_range() == (start..start + t[i].len()))
            .then_some(node)
    };
    let write = t.len() - assignment.len();
    let writer = scope(id(write)?, false)?;
    let mut fields = BTreeMap::new();
    let mut declared = None;
    for (i, _) in t.iter().enumerate().filter(|(_, token)| *token == rows) {
        if t[..i].ends_with(&["let"])
            && t[i + 1..].starts_with(&["=", "[", "]", ";"])
            && declared.is_none()
        {
            let declaration = id(i)?.parent()?.parent()?;
            let owner = declaration.parent()?;
            if declaration.kind() != "lexical_declaration"
                || !matches!(owner.kind(), "program" | "statement_block")
            {
                return None;
            }
            declared = Some(owner.byte_range());
            continue;
        }
        // A single visible declaration, a single guarded assignment and only for-of reads.
        // A parameter or another declaration with the same spelling invalidates the hint.
        if !declared.as_ref()?.contains(&offset(i)) {
            return None;
        }
        if i == write {
            continue;
        }
        if let [.., "for", "(", "const", item, "of"] = &t[..i]
            && t[i + 1..].starts_with(&[")", "{"])
        {
            let reader = scope(id(i)?, false)?;
            if reader == writer && i < write {
                continue;
            }
            let end = block_end(&t, i + 2)?;
            // A declaration in the loop body may hide its header binding. Only
            // accept member access or copying the item as an assignment value.
            if (i + 3..end)
                .any(|j| t[j] == *item && t[j + 1] != "." && !(t[j - 1] == "=" && t[j + 1] == ";"))
            {
                return None;
            }
            for j in i + 3..end.saturating_sub(2) {
                if t[j] == *item
                    && t[j + 1] == "."
                    && t[j - 1] != "."
                    && let Some(projection_line) = projection.fields.get(t[j + 2])
                    && scope(id(j)?, true)?.start_byte() == offset(i + 2)
                {
                    let member = id(j)?.parent()?;
                    if let Some(parent) = member.parent()
                        && parent.kind() == "assignment_expression"
                        && parent.child_by_field_name("left") == Some(member)
                    {
                        // Later reads may now refer to a replacement value.
                        return None;
                    }
                    fields.entry(t[j + 2]).or_insert_with(|| {
                        json!({
                            "field":t[j+2],"projection_line":projection_line,"read_line":lines[j]
                        })
                    });
                }
            }
        } else {
            return None;
        }
    }
    (!fields.is_empty()).then(|| {
        json!({"status":"candidate","ok_json_line":lines[after],"order_verified":false,
            "empty_line":projection.empty_line,"fields":fields.into_values().take(16).collect::<Vec<_>>(),
            "gap":"Порядок вызовов, время жизни данных, политика сериализации и доставка не проверены."})
    })
}

pub(in super::super) fn response_candidate(
    root: &Path,
    graph: &Snapshot,
    edge: &Row,
) -> Option<Value> {
    let to = edge.to.as_ref()?;
    let client = graph.files.get(edge.file.as_str())?;
    let api = graph.files.get(to.file.as_str())?;
    if edge.data["alternatives"] != 1
        || edge.data["verb"] != "GET"
        || api.language != "csharp"
        || !matches!(
            client.language.as_str(),
            "javascript" | "typescript" | "tsx"
        )
    {
        return None;
    }
    let channel = edge.data["channel"].as_str()?;
    let current = |file: &str, entry: &Entry| {
        let path = root.join(file);
        if !plain(root, &path) {
            return None;
        }
        let src = fs::read_to_string(path).ok()?;
        (digest(src.as_bytes()) == entry.sha).then_some(src)
    };
    let projected = projection(&current(&to.file, api)?, to.line, channel)?;
    reads(
        &client.language,
        &current(&edge.file, client)?,
        edge.line,
        channel,
        projected,
    )
}
