//! A generator can expose a value without proving a call, delivery or execution order.
use super::*;
use crate::syntax;
use tree_sitter::Node;

pub(super) struct Site {
    name: String,
    line: u32,
    name_line: u32,
    owner: String,
    owner_line: u32,
    invoked: bool,
}

fn generator(node: Node<'_>) -> Option<Node<'_>> {
    for parent in std::iter::successors(node.parent(), |n| n.parent()) {
        match parent.kind() {
            "method_declaration" | "function_definition" | "generator_function_declaration" => {
                return Some(parent);
            }
            "method_definition" => {
                return parent
                    .children(&mut parent.walk())
                    .any(|n| n.kind() == "*")
                    .then_some(parent);
            }
            "lambda"
            | "lambda_expression"
            | "generator_function"
            | "function_expression"
            | "arrow_function" => return None,
            _ => {}
        }
    }
    None
}

fn value(node: Node<'_>) -> Option<(Node<'_>, bool)> {
    if node.has_error()
        || node.named_child_count() != 1
        || node
            .children(&mut node.walk())
            .any(|n| matches!(n.kind(), "from" | "*"))
    {
        return None;
    }
    let expr = node.named_child(0)?;
    let id = match expr.kind() {
        "identifier" => return Some((expr, false)),
        "object_creation_expression" => expr.child_by_field_name("type")?,
        "new_expression" => expr.child_by_field_name("constructor")?,
        _ => syntax::call_target(expr)?,
    };
    (id.kind() == "identifier").then_some((id, true))
}

pub(super) fn collect(
    file: &str,
    source: &str,
    methods: &[(std::ops::RangeInclusive<u64>, &str)],
) -> Vec<Site> {
    let mut sites = Vec::new();
    if methods.is_empty() || !source.contains("yield") || crate::flows::is_test(file) {
        return sites;
    }
    let Some(lang @ ("csharp" | "python" | "javascript" | "typescript" | "tsx")) =
        syntax::language(file)
    else {
        return sites;
    };
    syntax::inspect(lang, source, |def, node| {
        if !matches!(
            node.kind(),
            "yield_statement" | "yield_expression" | "yield"
        ) {
            return;
        }
        let Some((id, invoked)) = value(node) else {
            return;
        };
        let line = node.start_position().row as u32 + 1;
        let mut owners = methods
            .iter()
            .filter(|(range, _)| range.contains(&u64::from(line)));
        let Some((range, owner)) = owners.next() else {
            return;
        };
        let Some(method) = generator(node) else {
            return;
        };
        // Roslyn positions a method at its identifier, after attributes.
        let name_line = method
            .child_by_field_name("name")
            .map(|n| n.start_position().row as u64 + 1);
        if owners.next().is_some()
            || *owner != def.qualified
            || (*range.start() != u64::from(def.line) && Some(*range.start()) != name_line)
            || owner.len() > 160
            || !owner
                .chars()
                .all(|c| c.is_alphanumeric() || "_:.$".contains(c))
        {
            return;
        }
        sites.push(Site {
            name: source[id.byte_range()].into(),
            line,
            name_line: id.start_position().row as u32 + 1,
            owner: def.qualified.clone(),
            owner_line: def.line,
            invoked,
        });
    });
    sites
}

impl Step {
    fn unique_yield<'a>(
        &self,
        sites: &'a [Site],
        stages: &[&str],
        item: &Value,
    ) -> Option<&'a Site> {
        let name = item["operation"].as_str()?;
        let mut matching = stages.iter().filter(|s| chain::operation(s) == Some(name));
        let stage = matching.next()?;
        if matching.next().is_some()
            || item["status"] == "ambiguous"
            || stage
                .split_once('(')
                .is_some_and(|(head, _)| head.contains('<'))
        {
            return None;
        }
        let mut candidates = sites.iter().filter(|s| {
            self.first <= s.line
                && s.name_line <= self.last
                && s.name == name
                && (s.invoked || !stage.ends_with(')'))
                && (self.owner_in(&self.origin, Some(&s.owner))
                    || self.owner_in(&self.target, Some(&s.owner)))
        });
        let site = candidates.next()?;
        if candidates.next().is_some()
            || item["status"] == "found"
                && (item["line"] != site.name_line || item["owner"] != site.owner)
        {
            return None;
        }
        Some(site)
    }

    pub(super) fn record_yields(&mut self, sites: &[Site], operations: &mut [Value]) {
        let contract = self.normalized_contract();
        let Some(stages) = chain::stages(&contract, true) else {
            return;
        };
        let found: Vec<_> = operations
            .iter_mut()
            .filter_map(|item| {
                let site = self.unique_yield(sites, &stages, item)?;
                Some((item, site))
            })
            .collect();
        let Some(&(_, first)) = found.first() else {
            return;
        };
        if found
            .iter()
            .any(|(_, s)| s.owner != first.owner || s.owner_line != first.owner_line)
        {
            return;
        }
        let mut proof = format!("{} · Tree-sitter", first.owner);
        for (item, site) in found {
            let suffix = if site.invoked { "()" } else { "" };
            proof.push_str(&format!(
                " · L{} yield {}{suffix} L{}",
                site.line, site.name, site.name_line
            ));
            *item = json!({
                "status":"found", "operation":site.name, "line":site.name_line, "owner":site.owner
            });
        }
        self.check.evidence = "yield_detail";
        self.check.transfers.clear();
        self.check.line = Some(first.line);
        self.check.proof = Some(proof);
    }
}
