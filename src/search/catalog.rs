//! Task explanations published atomically with the architecture generation.
use super::{Connection, Failure, Hit, OptionalExtension, Sources, behavior, code_words};
use std::collections::BTreeMap;

pub struct RuleHit {
    pub file: String,
    pub line: u32,
    pub owner: String,
    pub summary: String,
    pub terms: String,
    pub dependencies: BTreeMap<String, String>,
}

/// Replace the catalogue inside the caller's architecture transaction.
pub(crate) fn publish_rules(db: &Connection, rules: &[RuleHit]) -> Result<(), Failure> {
    db.execute_batch(
        "CREATE VIRTUAL TABLE IF NOT EXISTS search_rules USING fts5(
             body, generation UNINDEXED, file UNINDEXED, line UNINDEXED,
             owner UNINDEXED, summary UNINDEXED, dependencies UNINDEXED,
             content='', contentless_unindexed=1, detail=none
         );
         INSERT INTO search_rules(search_rules) VALUES('delete-all');",
    )?;
    let generation: String = db.query_row(
        "SELECT generation FROM architecture_state WHERE id=1",
        [],
        |r| r.get(0),
    )?;
    let mut put = db.prepare(
        "INSERT INTO search_rules(body,generation,file,line,owner,summary,dependencies)
         VALUES(?,?,?,?,?,?,?)",
    )?;
    for rule in rules {
        let method = rule.owner.rsplit([':', '.']).next().unwrap_or_default();
        put.execute((
            code_words(&format!("{method} {}", rule.terms)),
            &generation,
            &rule.file,
            rule.line,
            &rule.owner,
            &rule.summary,
            serde_json::to_vec(&rule.dependencies)?,
        ))?;
    }
    Ok(())
}

#[derive(Default, Eq, Ord, PartialEq, PartialOrd)]
struct Score {
    qualified: bool,
    identifiers: usize,
    owns_identifier: bool,
    concepts: usize,
    rarity: usize,
}

// "Rates.Price" and "Rates::Price" identify an owner even though neither
// word contains an internal capital. Retain the last two components.
fn owner_parts(name: &str) -> Option<(&str, &str)> {
    let mut parts = name.rsplit([':', '.']).filter(|p| !p.is_empty());
    let method = parts.next()?;
    Some((parts.next()?, method))
}

fn groups(query: &str) -> Vec<(Vec<String>, bool)> {
    let mut groups = behavior::concepts(query, false);
    // Keep aliases for prose, but don't equate PlaceOrders and PlaceOrder.
    if groups.iter().any(|(_, code)| *code) {
        groups.retain(|(_, code)| !code);
        groups.extend(
            behavior::concepts(query, true)
                .into_iter()
                .filter(|(_, code)| *code),
        );
    }
    groups
}

fn candidates(db: &Connection, query: &str) -> Result<Vec<(i64, Score)>, Failure> {
    // One vote per concept, even when both a literal and an alias occur.
    // Bound the postings read per concept and ignore overly broad matches.
    const LIMIT: usize = 128;
    let mut posting =
        db.prepare("SELECT rowid, owner FROM search_rules WHERE search_rules MATCH ? LIMIT ?")?;
    let mut scores = BTreeMap::<i64, Score>::new();
    let groups = groups(query);
    let lower = query.to_lowercase();
    let qualified_names: Vec<_> = lower
        .split(|c: char| !c.is_alphanumeric() && !matches!(c, '_' | ':' | '.'))
        .filter_map(owner_parts)
        .take(24)
        .collect();
    // FTS splits on underscores. Use those parts for retrieval, but compare
    // the original name before promoting a rule above a page of call sites.
    let snake_names: Vec<_> = lower
        .split(|c: char| !c.is_alphanumeric() && c != '_')
        .filter(|word| word.contains('_'))
        .take(24)
        .collect();
    let mut named = 0;
    for (names, code) in &groups {
        let identifier = *code && names.iter().any(|name| name.contains(char::is_alphabetic));
        named += usize::from(identifier);
        let expression = names
            .iter()
            .map(|name| {
                let suffix = if name.is_ascii() { "" } else { "*" };
                format!("\"{name}\"{suffix}")
            })
            .collect::<Vec<_>>()
            .join(" OR ");
        let ids = posting
            .query_map((expression, LIMIT as i64 + 1), |r| {
                let owner = r.get::<_, String>(1)?.to_lowercase();
                let leaf = owner.rsplit([':', '.']).next().unwrap_or_default();
                let owns = snake_names.contains(&leaf)
                    || (identifier && names.iter().any(|word| word == leaf));
                let pair = owner_parts(&owner);
                let qualified = pair.is_some_and(|p| qualified_names.contains(&p));
                let conflict = !qualified
                    && pair.is_some_and(|(_, method)| {
                        qualified_names
                            .iter()
                            .any(|&(_, requested)| method == requested)
                    });
                Ok((r.get::<_, i64>(0)?, owns, qualified, conflict))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        if ids.len() > LIMIT {
            continue;
        }
        let rarity = LIMIT / ids.len().max(1);
        for (id, owns, qualified, conflict) in ids {
            if conflict {
                continue;
            }
            let score = scores.entry(id).or_default();
            score.identifiers += usize::from(identifier);
            score.concepts += 1;
            score.owns_identifier |= owns;
            score.qualified |= qualified;
            score.rarity += rarity;
        }
    }
    let mut ordered: Vec<_> = scores
        .into_iter()
        // A single shared name in a longer chain is weak evidence unless
        // the question actually names the method that owns the rule.
        .filter(|(_, s)| {
            if s.qualified || s.owns_identifier {
                true
            } else if named == 0 {
                s.concepts >= 2
            } else {
                s.identifiers == named
            }
        })
        .collect();
    ordered.sort_by(|(_, a), (_, b)| b.cmp(a));
    // Postings are bounded above. A prefix can hide the only current rule
    // or a second current rule with the same score as the first.
    Ok(ordered)
}

pub(super) fn current(
    db: &Connection,
    sources: &mut Sources,
    file: &str,
    data: &[u8],
) -> Result<bool, Failure> {
    let dependencies: BTreeMap<String, String> = serde_json::from_slice(data)?;
    if !dependencies.contains_key(file) {
        return Ok(false);
    }
    let mut indexed = db.prepare_cached(
        "SELECT EXISTS(SELECT 1 FROM files WHERE path=? AND content_hash=? AND generated=0)",
    )?;
    for (path, hash) in dependencies {
        // Sources memoizes by path. Only pass it the hash in this read snapshot,
        // even when a caller was reindexed before the rule was replaced.
        if !indexed.query_row((&path, &hash), |r| r.get::<_, bool>(0))?
            || sources.get(&path, &hash).is_none()
        {
            return Ok(false);
        }
    }
    Ok(true)
}

pub(super) fn best(
    db: &Connection,
    sources: &mut Sources,
    query: &str,
    hits: &[Hit],
) -> Result<Option<Hit>, Failure> {
    if !db.table_exists(None, "search_rules")?
        || !db.table_exists(None, "architecture_state")?
        || !db.table_exists(None, "publishing")?
    {
        return Ok(None);
    }
    let Some(generation) = db.query_row(
        "SELECT generation FROM architecture_state WHERE id=1 AND NOT EXISTS(SELECT 1 FROM publishing)",
        [], |r| r.get::<_, String>(0)
    ).optional()? else {
        return Ok(None);
    };
    let mut load = db.prepare(
        "SELECT file,line,owner,summary,dependencies FROM search_rules WHERE rowid=? AND generation=?",
    )?;
    let mut best = None;
    for (id, score) in candidates(db, query)? {
        if best.as_ref().is_some_and(|(prior, _)| prior > &score) {
            break;
        }
        let mut rows = load.query((id, &generation))?;
        let Some(row) = rows.next()? else { continue };
        let file: String = row.get(0)?;
        let line: u32 = row.get(1)?;
        // On a full page a broad match may explain an existing snippet,
        // but another method in the same file is insufficient evidence.
        if !score.qualified
            && !score.owns_identifier
            && score.identifiers == 0
            && hits.len() >= 5
            && !hits
                .iter()
                .any(|h| h.file == file && h.line == line as usize && h.declaration.is_none())
        {
            continue;
        }
        if !current(db, sources, &file, &row.get::<_, Vec<u8>>(4)?)? {
            continue;
        }
        // Two current explanations tie. Keep the source results instead of
        // picking a branch by insertion order.
        if best.is_some() {
            return Ok(None);
        }
        let owner: String = row.get(2)?;
        let summary: String = row.get(3)?;
        best = Some((
            score,
            Hit {
                text: format!("{file}:{line} [rule] {owner} · {summary}"),
                file,
                line: line as usize,
                declaration: None,
            },
        ));
    }
    Ok(best.map(|(_, mut hit)| {
        if let Some(page) = crate::flows::documents::current_outline(sources.root, &generation) {
            hit.text.push_str(" · ");
            hit.text.push_str(&page);
        }
        hit
    }))
}
