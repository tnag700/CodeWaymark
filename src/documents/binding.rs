use super::*;

/// A query line selects the initial declaration but is never part of its identity.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(super) struct Binding {
    file: String,
    qualified: String,
    kind: String,
    signature: Option<String>,
}

impl Binding {
    /// Use the same overload identity for the root and every visited callee.
    pub(crate) fn claim_owner(card: &Card, name: &str, line: u32) -> Option<String> {
        let mut candidates = card.symbols.iter().filter(|s| {
            s.name == name && matches!(s.kind.as_str(), "function" | "method" | "constructor")
        });
        let mut selected = candidates.clone().filter(|s| s.line == line);
        let binding = Self::from_symbol(card, selected.next()?);
        if selected.next().is_some()
            || candidates.any(|s| s.line != line && Self::from_symbol(card, s) == binding)
        {
            return None;
        }
        Some(digest(
            &serde_json::to_vec(&serde_json::json!(binding)).ok()?,
        ))
    }

    fn from_symbol(card: &Card, symbol: &Symbol) -> Self {
        // Roslyn's parameter list contains names only. Its documentation ID
        // distinguishes overloads without including the machine-specific prefix.
        // TypeScript includes a volatile ordinal before the signature digest.
        // Only use the digest to separate otherwise indistinguishable overloads.
        let signature = if card.analyzer == "Roslyn"
            && let Some((_, id)) = symbol.symbol_id.split_once(":M:")
        {
            Some(id)
        } else if card.analyzer == "TypeScript"
            && card
                .symbols
                .iter()
                .filter(|s| {
                    s.kind == symbol.kind
                        && s.name == symbol.name
                        && s.signature == symbol.signature
                })
                .nth(1)
                .is_some()
            && let Some((_, id)) = symbol.symbol_id.rsplit_once('#')
            && id.len() == 64
            && id.bytes().all(|b| b.is_ascii_hexdigit())
        {
            Some(id)
        } else {
            symbol.signature.as_deref()
        };
        Self {
            file: card.path.clone(),
            qualified: symbol.name.clone(),
            kind: symbol.kind.clone(),
            signature: signature.map(|s| digest(s.as_bytes())),
        }
    }

    pub(super) fn select(q: &ScenarioQuery) -> Option<Self> {
        let card = current(q)?;
        let mut selected =
            matches_name(&card, q).filter(|s| q.line.is_none_or(|line| s.line == line));
        let symbol = selected.next()?;
        if selected.next().is_some() {
            return None;
        }
        let binding = Self::from_symbol(&card, symbol);
        binding.unique_line(&card, q)?;
        Some(binding)
    }

    pub(super) fn resolve(&self, q: &ScenarioQuery) -> Option<u32> {
        let card = current(q)?;
        self.unique_line(&card, q)
    }

    fn unique_line(&self, card: &Card, q: &ScenarioQuery) -> Option<u32> {
        let mut matches = matches_name(card, q)
            .filter(|s| s.name == self.qualified && Self::from_symbol(card, s) == *self);
        let line = matches.next()?.line;
        // The downstream route can address only a name and a line.
        (matches.next().is_none() && matches_name(card, q).filter(|s| s.line == line).count() == 1)
            .then_some(line)
    }
}

fn current(q: &ScenarioQuery) -> Option<std::sync::Arc<Card>> {
    q.validate().ok()?;
    view::current(&q.project_path, &q.file)
}

fn matches_name<'a>(card: &'a Card, q: &'a ScenarioQuery) -> impl Iterator<Item = &'a Symbol> {
    card.symbols.iter().filter(|s| {
        matches!(s.kind.as_str(), "function" | "method" | "constructor")
            && (s.name == q.symbol || view::short(&s.name) == q.symbol)
    })
}

pub(super) fn candidates(q: &ScenarioQuery) -> Vec<u32> {
    let Some(card) = current(q) else {
        return vec![];
    };
    matches_name(&card, q).map(|s| s.line).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn query(root: &Path, file: &str, line: u32) -> ScenarioQuery {
        serde_json::from_value(
            json!({"project_path":root,"file":file,"symbol":"check","line":line}),
        )
        .unwrap()
    }

    #[test]
    fn moves_with_a_unique_declaration_and_stops_at_duplicates() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let file = "rules.py";
        let q = query(root, file, 1);
        let mut engine = index::Engine::open(root)?;
        let mut edit = |source: &str| -> Result<()> {
            fs::write(root.join(file), source)?;
            engine.refresh(root, &Paths::from([file.into()]))?;
            Ok(())
        };
        edit("def check(n='private'): return False\n")?;
        let binding = Binding::select(&q).unwrap();
        assert!(!serde_json::to_string(&binding)?.contains("private"));
        edit("\n\ndef check(n='private'): return True\n")?;
        assert_eq!(binding.resolve(&q), Some(3));
        assert_eq!(
            Binding::select(&query(root, file, 3)),
            Some(binding.clone())
        );
        edit("def check(n='private'): return True\n\ndef check(n='private'): return False\n")?;
        assert_eq!(binding.resolve(&q), None);
        assert_eq!(Binding::select(&q), None);
        assert_eq!(candidates(&q), vec![1, 3]);
        Ok(())
    }

    #[test]
    fn preserves_overload_identity_even_when_the_old_line_is_occupied() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let file = "Rules.cs";
        let publish_card = |lines: [u32; 2]| -> Result<()> {
            let src = format!("// {lines:?}{}", "\n".repeat(13));
            fs::write(root.join(file), &src)?;
            let symbols = ["Int32", "String"]
                .into_iter()
                .zip(lines)
                .map(|(ty, line)| {
                    json!({
                        "name":"Rules::check","kind":"method","line":line,"signature":"(n)",
                        "symbol_id":format!("Rules.cs:M:Rules.check(System.{ty})")
                    })
                })
                .collect::<Vec<_>>();
            let card = json!({"schema":SCHEMA,"analyzer":"Roslyn","path":file,"sha256":digest(src.as_bytes()),"language":"csharp","lines":13,"symbols":symbols,"edges":[]});
            publish(&artifact(root, file, "json"), card.to_string().as_bytes())
        };
        let q = query(root, file, 1);
        publish_card([1, 2])?;
        let binding = Binding::select(&q).unwrap();
        publish_card([13, 1])?;
        assert_eq!(binding.resolve(&q), Some(13));
        assert_ne!(Binding::select(&q), Some(binding.clone()));
        publish_card([2, 2])?;
        assert_eq!(binding.resolve(&q), None);
        Ok(())
    }
}
