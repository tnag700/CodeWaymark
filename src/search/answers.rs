//! A ranked result is a static decision in the callee. Callers and tests
//! help find it, but neither establishes that a particular execution took it.
use super::{
    Connection, Failure, OpenFlags, OptionalExtension, Sources, behavior, catalog, code_words,
    flows,
};
use rmcp::schemars;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};
use std::path::Path;

#[derive(
    Clone, Copy, PartialEq, Eq, serde::Deserialize, serde::Serialize, schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Mode {
    Fts,
    Links,
    Core,
    Bilingual,
    Deep,
}

pub(crate) struct Answer {
    pub terms: String,
    pub data: Value,
    pub dependencies: BTreeMap<String, String>,
}

pub(crate) fn publish_answers(db: &Connection, answers: &[Answer]) -> Result<(), Failure> {
    db.execute_batch(
        "CREATE VIRTUAL TABLE IF NOT EXISTS search_answers USING fts5(
            local, callers, tests, generation UNINDEXED, file UNINDEXED,
            data UNINDEXED, dependencies UNINDEXED, content='', contentless_unindexed=1,
            detail=column
        );
        INSERT INTO search_answers(search_answers) VALUES('delete-all');",
    )?;
    let mut put = db.prepare(
        "INSERT INTO search_answers(local,callers,tests,generation,file,data,dependencies)
         SELECT ?,?,?,generation,?,?,? FROM architecture_state WHERE id=1",
    )?;
    for Answer {
        terms,
        data,
        dependencies,
    } in answers
    {
        let callers = data["callers"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|site| site["name"].as_str())
            .collect::<Vec<_>>()
            .join(" ");
        let constants = data["constants"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|c| c[0].as_str())
            .collect::<Vec<_>>()
            .join(" ");
        put.execute((
            code_words(&format!("{terms} {constants}")),
            code_words(&callers),
            code_words(data["test"]["name"].as_str().unwrap_or_default()),
            data["file"].as_str(),
            serde_json::to_vec(data)?,
            serde_json::to_vec(dependencies)?,
        ))?;
    }
    Ok(())
}

#[derive(Default, Eq, Ord, PartialEq, PartialOrd)]
struct Score {
    callee: bool,
    owner: u8,
    caller: bool,
    guard: usize,
    local: usize,
    rarity: usize,
    links: usize,
    tests: usize,
}

fn outside_static_scope(query: &str) -> bool {
    let words = query
        .split(|c: char| !c.is_alphanumeric() && !matches!(c, '_' | ':' | '.'))
        .map(|w| w.trim_matches([':', '.']))
        .collect::<Vec<_>>();
    if words.iter().any(|w| {
        matches!(
            *w,
            "author"
                | "authors"
                | "developer"
                | "designer"
                | "intent"
                | "production"
                | "yesterday"
                | "latency"
                | "milliseconds"
                | "benchmark"
                | "percent"
                | "observed"
                | "measured"
                | "maintainers"
                | "historical"
                | "guarantee"
                | "always"
                | "actually"
                | "actual"
                | "previously"
                | "автор"
                | "авторы"
                | "автора"
                | "получил"
                | "получила"
                | "вызвал"
                | "вызвала"
                | "логе"
                | "логах"
                | "журнале"
                | "logs"
                | "выполнил"
                | "пришёл"
                | "пришел"
                | "сработал"
                | "сработала"
                | "запустил"
                | "открыл"
                | "последнем"
                | "прошлом"
        )
    }) {
        return true;
    }
    [
        "how many times",
        "how often",
        "last run",
        "my last ",
        "our last ",
        "last request",
        "last execution",
        "last session",
        "at runtime",
        "during execution",
        "last night",
        "this run",
        "in practice",
        "at run",
        "на самом деле",
        "при запуске",
        "во время выполнения",
        "вызове вчера",
        "разработчик",
        "почему выб",
        "почему реш",
        "изначаль",
        "реально",
        "фактич",
        "вчера",
        "в прод",
        "на прод",
        "за сутки",
        "в секунду",
        "как часто",
        "сколько раз",
        "сколько времени",
        "миллисек",
        "процент",
        "гарант",
        "всегда",
    ]
    .iter()
    .any(|term| query.contains(term))
}

// A single lower-case English word in prose is often a noun. Require
// qualification, code punctuation or an identifier shape to treat it as a name.
fn reference(query: &str, symbol: &str) -> Option<u8> {
    let score = super::owner_score(query, symbol)?;
    let leaf = symbol.rsplit([':', '.']).next()?;
    if score == 1
        && leaf.chars().all(|c| c.is_ascii_lowercase())
        && query.trim() != leaf
        && !query.contains(&format!("`{leaf}`"))
        && !query.contains(&format!("{leaf}("))
    {
        return Some(0);
    }
    Some(score)
}

fn asks_for_callee(query: &str) -> bool {
    let lower = query.to_lowercase();
    ["helper", "callee", "вспомогательн", "вызываем"]
        .iter()
        .any(|term| lower.contains(term))
}

// Preserve a specifically requested call even if the name is just "a" or "b8".
fn requested_operation(query: &str) -> Option<&str> {
    let identifier = |c: char| c.is_alphanumeric() || matches!(c, '_' | '.' | ':');
    query.match_indices('(').find_map(|(i, _)| {
        let name = query[..i].rsplit(|c| !identifier(c)).next()?;
        (!name.is_empty() && !name.chars().all(char::is_numeric)).then_some(name)
    })
}

// Plain introductory words are ambiguous. Keep the candidate for navigation,
// but do not confirm an unverified relationship using a condition alone.
fn possible_source(query: &str) -> Option<&str> {
    let (intro, _) = query.trim().split_once(',')?;
    let (prefix, name) = intro.split_once(' ')?;
    (matches!(prefix.to_lowercase().as_str(), "in" | "from" | "в" | "из")
        && !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_alphanumeric() || matches!(c, '_' | '.' | ':'))
        && !matches!(
            name.to_lowercase().as_str(),
            "general" | "short" | "целом" | "общем"
        ))
    .then_some(name)
}

fn ranked(
    db: &Connection,
    sources: &mut Sources,
    generation: &str,
    query: &str,
    mode: Mode,
) -> Result<Vec<(Score, Value)>, Failure> {
    let literal = matches!(mode, Mode::Fts | Mode::Links);
    let extended = matches!(mode, Mode::Bilingual | Mode::Deep);
    let mut groups = behavior::query_groups(query, literal, extended);
    let requested = extended.then(|| requested_operation(query)).flatten();
    if let Some(name) = requested {
        for token in name
            .rsplit([':', '.'])
            .next()
            .unwrap_or_default()
            .split('_')
            .take(behavior::MAX_TERMS)
        {
            let token = token.to_lowercase();
            if !token.is_empty()
                && token.len() <= 96
                && !groups.iter().any(|(names, _)| names.contains(&token))
            {
                groups.insert(0, (vec![token], true));
                groups.truncate(behavior::MAX_TERMS);
            }
        }
    }
    let original = query
        .split(|c: char| !c.is_alphanumeric())
        .filter(|s| !s.is_empty())
        .map(str::to_lowercase)
        .collect::<std::collections::BTreeSet<_>>();
    let mut scores = BTreeMap::<i64, Score>::new();
    let mut posting = db.prepare(
        "SELECT rowid FROM search_answers WHERE search_answers MATCH ? AND generation=? LIMIT 129",
    )?;
    for (names, _) in &groups {
        let expr = names
            .iter()
            .map(|name| {
                let suffix = if name.is_ascii() { "" } else { "*" };
                format!("\"{name}\"{suffix}")
            })
            .collect::<Vec<_>>()
            .join(" OR ");
        for field in ["local", "callers", "tests"] {
            if field != "local" && mode == Mode::Fts {
                break;
            }
            let mut lookup = |expression: &str| {
                posting
                    .query_map((format!("{field} : ({expression})"), generation), |r| {
                        r.get::<_, i64>(0)
                    })?
                    .collect::<Result<Vec<_>, _>>()
            };
            let mut ids = lookup(&expr)?;
            // A common plural must not crowd a rare literal out of the posting budget.
            if ids.len() > 128 && extended && names.len() > 1 {
                let exact = names
                    .iter()
                    .filter(|n| n.is_ascii() && original.contains(*n))
                    .map(|n| format!("\"{n}\""))
                    .collect::<Vec<_>>()
                    .join(" OR ");
                if !exact.is_empty() && exact != expr {
                    ids = lookup(&exact)?;
                }
            }
            if ids.len() > 128 {
                continue;
            }
            let rarity = 128 / ids.len().max(1);
            for id in ids {
                let score = scores.entry(id).or_default();
                match field {
                    "local" => {
                        score.local += 1;
                        score.rarity += rarity;
                    }
                    "callers" => score.links += 1,
                    _ => score.tests += 1,
                }
            }
        }
    }
    let identifiers = query.replace("::", ".");
    let seek_callee = asks_for_callee(query);
    let mut load = db.prepare(
        "SELECT file,data,dependencies FROM search_answers WHERE rowid=? AND generation=?",
    )?;
    let mut ordered = vec![];
    for (id, mut score) in scores {
        let mut rows = load.query((id, generation))?;
        let Some(row) = rows.next()? else { continue };
        let data: Value = serde_json::from_slice(&row.get::<_, Vec<u8>>(1)?)?;
        let Some(owner) = reference(&identifiers, data["from"].as_str().unwrap_or_default()) else {
            continue;
        };
        score.owner = owner;
        score.caller = score.links > 0
            && data["callers"]
                .as_array()
                .into_iter()
                .flatten()
                .any(|site| {
                    reference(&identifiers, site["name"].as_str().unwrap_or_default())
                        .is_some_and(|s| s > 0)
                });
        if extended && let Some(name) = requested.or_else(|| possible_source(query)) {
            let name = name.replace("::", ".");
            let matches = |s: &str| super::owner_score(&name, s).is_some_and(|v| v > 0);
            let named_caller = score.links > 0
                && data["callers"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .any(|site| matches(site["name"].as_str().unwrap_or_default()));
            if requested.is_some()
                && !matches(data["from"].as_str().unwrap_or_default())
                && !named_caller
            {
                continue;
            }
            score.caller |= named_caller;
        }
        score.callee = seek_callee && score.caller;
        if seek_callee && !score.callee && score.owner == 1 {
            score.owner = 0;
        }
        let guard = code_words(
            data["branches"][0]["condition"]
                .as_str()
                .unwrap_or_default(),
        )
        .to_lowercase();
        let words = guard.split(|c: char| !c.is_alphanumeric()).filter(|s| {
            !matches!(
                *s,
                "self" | "not" | "none" | "null" | "false" | "true" | "this"
            )
        });
        score.guard = groups
            .iter()
            .filter(|(names, _)| {
                words
                    .clone()
                    .any(|word| names.iter().any(|name| name == word))
            })
            .count();
        // A caller alone cannot transfer its effects to an early exit.
        if score.owner == 0 && score.local == 0 {
            continue;
        }
        ordered.push((
            score,
            data,
            row.get::<_, String>(0)?,
            row.get::<_, Vec<u8>>(2)?,
        ));
    }
    ordered.sort_by(|a, b| b.0.cmp(&a.0));
    let mut current = vec![];
    for (score, data, file, deps) in ordered {
        if catalog::current(db, sources, &file, &deps)? {
            current.push((score, data));
            if current.len() == 5 {
                break;
            }
        }
    }
    Ok(current)
}

fn verdict(query: &str, items: &[(Score, Value)], mode: Mode) -> Option<&'static str> {
    let Some((score, data)) = items.first() else {
        return Some("no_verified_rule");
    };
    if items.get(1).is_some_and(|(next, _)| next == score) {
        return Some("ambiguous");
    }
    if data["branches"].as_array().is_none_or(|branches| {
        branches.is_empty() || branches.iter().any(|branch| branch["ambiguous"] == true)
    }) {
        return Some("ambiguous_guard");
    }
    if data["branches"][0]["gaps"]
        .as_array()
        .is_some_and(|g| !g.is_empty())
    {
        return Some("incomplete_guard");
    }
    // A reference to a specific operation cannot be satisfied by a variable
    // with the same spelling or by an unrelated rule sharing a few tokens.
    let named = query
        .split(|c: char| !c.is_alphanumeric() && c != '_')
        .any(|s| {
            s.contains('_')
                || s.chars().skip(1).any(char::is_uppercase) && s.contains(char::is_lowercase)
        });
    let extended = matches!(mode, Mode::Bilingual | Mode::Deep);
    let symptom = !named
        && !asks_for_callee(query)
        && (!extended || (possible_source(query).is_none() && score.guard > 0))
        && score.local >= 2
        && (score.rarity >= 128 || score.links > 0)
        && (items.len() == 1
            || score.guard > 0 && items[1].0.guard < score.guard && items[1].0.local < score.local);
    if score.owner == 0 && !score.caller && !symptom {
        return Some("weak_match");
    }
    None
}

pub(crate) fn answer(
    root: &Path,
    query: &str,
    mode: Mode,
    action: Option<&str>,
) -> Result<Value, Failure> {
    let path = root.join(crate::DB);
    if !flows::plain(root, &path) {
        return Err("Unsafe search index path".into());
    }
    let mut db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let tx = db.transaction()?;
    let refused = |reason: &str| {
        json!({"mode":mode, "status":"insufficient_evidence",
                                  "reason":reason, "candidates":[]})
    };
    if !tx.table_exists(None, "search_answers")?
        || !tx.table_exists(None, "architecture_state")?
        || !tx.table_exists(None, "publishing")?
    {
        return Ok(refused("index_unavailable"));
    }
    let Some(generation) = tx.query_row(
        "SELECT generation FROM architecture_state WHERE id=1 AND NOT EXISTS(SELECT 1 FROM publishing)",
        [], |r| r.get::<_,String>(0)).optional()? else {
        return Ok(refused("publishing"));
    };
    if outside_static_scope(&query.to_lowercase()) {
        return Ok(refused("requires_external_evidence"));
    }
    let mut sources = Sources {
        root,
        checked: HashMap::new(),
    };
    let items = if action.is_none() {
        ranked(&tx, &mut sources, &generation, query, mode)?
    } else {
        vec![]
    };
    tx.commit()?;
    let mut reason = verdict(query, &items, mode);
    let candidates: Vec<_> = items.into_iter().map(|(_, data)| data).collect();
    let mut result = json!({"mode":mode,"generation":generation,"scope":"static",
        "status_basis": if action.is_some() {"control"} else {"ordered_rule"},
        "candidates":candidates});
    if mode == Mode::Deep && (action.is_some() || reason.is_none()) {
        let control = flows::search_control(root, &generation, query, action, candidates.first())?;
        if control["reason"] == "stale_action" || control["reason"] == "changed_generation" {
            return Ok(refused("stale_action"));
        }
        if action.is_some() {
            reason = if control["status"] == "ok" && control["control_dependency_id"].is_string() {
                None
            } else {
                Some("unverified_action")
            };
        }
        if action.is_some() && reason.is_none() {
            result["candidates"] = json!([{"file":control["file"],"from":control["from"],
                "declaration":control["declaration"],"action":control["action"],"sha256":control["sha256"]}]);
        }
        result["control"] = control;
        // The adapter runs without a read transaction. Re-read all files
        // seen in the shortlist, even before the watcher observes a save.
        for (file, source) in sources.checked {
            let path = root.join(file);
            if let Some(source) = source
                && (!flows::plain(root, &path)
                    || std::fs::read_to_string(path).ok().as_deref() != Some(&source.body))
            {
                return Ok(refused("stale_action"));
            }
        }
        let (pending, current) = flows::architecture::publication(root)?;
        if pending || current.as_deref() != Some(&generation) {
            return Ok(refused("changed_generation"));
        }
    }
    if let Some(reason) = reason {
        result["status"] = json!("insufficient_evidence");
        result["reason"] = json!(reason);
    } else {
        result["status"] = json!("supported");
    }
    Ok(result)
}
