mod answers;
mod behavior;
mod catalog;
mod decision;
mod terminology;

use crate::{Failure, flows};
pub(crate) use answers::{Answer, Mode, answer, publish_answers};
pub(crate) use catalog::{RuleHit, publish_rules};
use rusqlite::{Connection, OpenFlags, OptionalExtension};
use std::{collections::HashMap, fs, path::Path};

// A qualified reference constrains its own leaf name only. An unrelated
// reference elsewhere in the question is not evidence against this method.
pub(crate) fn owner_score(query: &str, symbol: &str) -> Option<u8> {
    let mut score = 0;
    let leaf = symbol.rsplit([':', '.']).next().unwrap_or_default();
    for word in query.split(|c: char| !c.is_alphanumeric() && !matches!(c, '_' | '.')) {
        let word = word.trim_matches('.');
        if word == leaf {
            score = score.max(1);
        } else if word.rsplit_once('.').is_some_and(|(_, name)| name == leaf) {
            let qualified = symbol.replace("::", ".");
            if qualified != word && !qualified.ends_with(&format!(".{word}")) {
                return None;
            }
            score = 2;
        }
    }
    Some(score)
}

pub(crate) fn create(db: &Connection) -> Result<(), Failure> {
    // Keep token postings, not a second copy of the source or its word order.
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS search_paths(id INTEGER PRIMARY KEY, path TEXT UNIQUE);
         CREATE VIRTUAL TABLE IF NOT EXISTS search_terms USING fts5(
             body,content='',contentless_delete=1,detail=none
         );",
    )?;
    Ok(())
}

// The unicode61 tokenizer already splits snake_case. Also index the parts
// of camelCase and PascalCase without losing the complete identifier.
fn code_words(source: &str) -> String {
    let mut text = source.to_owned();
    for word in source.split(|c: char| !c.is_alphanumeric()) {
        let mut start = 0;
        for (i, c) in word.char_indices().skip(1) {
            if c.is_uppercase() && word[..i].ends_with(char::is_lowercase) {
                text.push(' ');
                text.push_str(&word[start..i]);
                start = i;
            }
        }
        if start > 0 {
            text.push(' ');
            text.push_str(&word[start..]);
        }
    }
    text
}

// The caller commits this with the file hash, declarations and edges.
pub(crate) fn update(db: &Connection, path: &str, source: Option<&str>) -> Result<(), Failure> {
    if let Some(id) = db
        .prepare_cached("DELETE FROM search_paths WHERE path=?1 RETURNING id")?
        .query_row([path], |row| row.get::<_, i64>(0))
        .optional()?
    {
        db.prepare_cached("DELETE FROM search_terms WHERE rowid=?1")?
            .execute([id])?;
    }
    if let Some(body) = source {
        db.prepare_cached("INSERT INTO search_paths(path) VALUES(?1)")?
            .execute([path])?;
        db.prepare_cached("INSERT INTO search_terms(rowid,body) VALUES(?1,?2)")?
            .execute((db.last_insert_rowid(), code_words(body)))?;
    }
    Ok(())
}

struct Sources<'a> {
    root: &'a Path,
    checked: HashMap<String, Option<Source>>,
}

struct Source {
    body: String,
    folded: std::cell::OnceCell<String>,
}

impl Sources<'_> {
    fn get(&mut self, file: &str, hash: &str) -> Option<&str> {
        self.source(file, hash).map(|src| src.body.as_str())
    }

    fn source(&mut self, file: &str, hash: &str) -> Option<&Source> {
        self.checked
            .entry(file.to_owned())
            .or_insert_with(|| {
                let path = self.root.join(file);
                if !flows::plain(self.root, &path) {
                    return None;
                }
                let source = fs::read_to_string(path).ok()?;
                (flows::digest(source.as_bytes()) == hash).then(|| Source {
                    body: source,
                    folded: Default::default(),
                })
            })
            .as_ref()
    }
}

// Keep source coordinates until the last ranking step. Snippets can contain
// colons, newlines and even strings that look like another search result.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct Hit {
    text: String,
    file: String,
    line: usize,
    declaration: Option<i64>,
}

fn definitions(
    db: &Connection,
    sources: &mut Sources,
    query: &str,
    embedded: bool,
) -> Result<Vec<Hit>, Failure> {
    let mut defs = db.prepare(
        "SELECT n.id,n.qualified_name,n.file_path,n.start_line,coalesce(n.end_line,n.start_line),f.content_hash
         FROM nodes n JOIN files f ON f.path=n.file_path
         WHERE n.name=?1 AND (?1=?2 OR n.qualified_name=?2 OR
             (?3!='' AND substr('.'||replace(n.qualified_name,'::','.'),-length(?3))=?3))
           AND f.generated=0 AND n.kind NOT IN ('file','import')
         ORDER BY n.file_path,n.start_line,n.id LIMIT 8",
    )?;
    let mut calls = db.prepare(
        "SELECT e.source=?1,e.line,n.file_path,n.start_line,n.qualified_name,f.content_hash
         FROM edges e JOIN nodes n ON n.id=CASE e.source WHEN ?1 THEN e.target ELSE e.source END
         JOIN files f ON f.path=n.file_path
         WHERE (e.source=?1 OR e.target=?1) AND e.kind='calls' AND f.generated=0
         ORDER BY row_number() OVER (PARTITION BY e.source=?1 ORDER BY n.file_path,e.line,n.id),1 LIMIT 12",
    )?;
    let (leaf, suffix) = if !query.contains("::")
        && let Some((_, name)) = query.rsplit_once('.')
    {
        (name, format!(".{query}"))
    } else {
        (query.rsplit("::").next().unwrap_or(query), String::new())
    };
    let mut rows = defs.query([leaf, query, &suffix])?;
    let mut answers = Vec::new();
    while let Some(row) = rows.next()? {
        let name: String = row.get(1)?;
        let file: String = row.get(2)?;
        let start = row.get::<_, u32>(3)? as usize;
        let end = row.get::<_, u32>(4)? as usize;
        let Some(source) = sources.get(&file, &row.get::<_, String>(5)?) else {
            continue;
        };
        let snippet = source
            .lines()
            .take(end)
            .skip(start.saturating_sub(1))
            .take(if embedded { 1 } else { 12 })
            .map(|s| &s[..s.floor_char_boundary(240)])
            .collect::<Vec<_>>()
            .join("\n");
        let mut lines = vec![format!("{file}:{start} {name}\n{snippet}")];
        if embedded {
            answers.push(Hit {
                text: lines.remove(0),
                file,
                line: start,
                declaration: Some(row.get(0)?),
            });
            if answers.len() == 2 {
                break;
            }
            continue;
        }
        let mut edges = calls.query([row.get::<_, i64>(0)?])?;
        while let Some(e) = edges.next()? {
            let other: String = e.get(2)?;
            if sources.get(&other, &e.get::<_, String>(5)?).is_none() {
                continue;
            }
            let line: u32 = e.get(1)?;
            let target: u32 = e.get(3)?;
            let peer: String = e.get(4)?;
            lines.push(if e.get(0)? {
                format!("{file}:{line} {name} → {other}:{target} {peer}")
            } else {
                format!("{other}:{line} {peer} → {file}:{start} {name}")
            });
        }
        answers.push(Hit {
            text: lines.join("\n"),
            file,
            line: start,
            declaration: Some(row.get(0)?),
        });
        if answers.len() == 4 {
            break;
        }
    }
    Ok(answers)
}

pub(crate) fn words(query: &str) -> Option<(Vec<String>, String)> {
    let terms = query
        .split(|c: char| !c.is_alphanumeric())
        .filter(|s| !s.is_empty())
        .take(12)
        .map(str::to_lowercase)
        .collect::<Vec<_>>();
    if terms.is_empty() {
        return None;
    }
    // Never pass user syntax to MATCH. SQLite operators are ordinary search words.
    let expression = terms
        .iter()
        .map(|s| format!("\"{s}\""))
        .collect::<Vec<_>>()
        .join(" AND ");
    Some((terms, expression))
}

fn tasks(
    db: &Connection,
    sources: &mut Sources,
    terms: &[String],
    expression: &str,
) -> Result<Vec<Hit>, Failure> {
    let mut stmt = db.prepare(
        "SELECT p.path,f.content_hash FROM search_terms
         JOIN search_paths p ON p.id=search_terms.rowid JOIN files f ON f.path=p.path
         WHERE search_terms MATCH ?1 AND f.generated=0 ORDER BY rank,p.path LIMIT 8",
    )?;
    let mut rows = stmt.query([expression])?;
    let mut answers = Vec::new();
    while let Some(row) = rows.next()? {
        let file: String = row.get(0)?;
        let Some(body) = sources.get(&file, &row.get::<_, String>(1)?) else {
            continue;
        };
        let best = body.lines().enumerate().max_by_key(|(i, line)| {
            let folded = line.to_lowercase();
            (
                terms.iter().filter(|s| folded.contains(s.as_str())).count(),
                std::cmp::Reverse(*i),
            )
        });
        if let Some((i, line)) = best {
            let folded = line.to_lowercase();
            let at = terms
                .iter()
                .filter_map(|term| folded.find(term))
                .min()
                .unwrap_or(0);
            let start = line.floor_char_boundary(at.saturating_sub(100));
            answers.push(Hit {
                text: format!(
                    "{file}:{}: {}",
                    i + 1,
                    &line[start..line.floor_char_boundary(start + 360)]
                ),
                file,
                line: i + 1,
                declaration: None,
            });
        }
        if answers.len() == 4 {
            break;
        }
    }
    Ok(answers)
}

// The index stores document membership without positions. Open a bounded
// shortlist and compare distinct concepts within small regions of current code.
fn ranked(
    db: &Connection,
    sources: &mut Sources,
    query: &str,
    literal: bool,
) -> Result<(Vec<Hit>, Option<behavior::Matcher>), Failure> {
    let mut posting =
        db.prepare("SELECT rowid FROM search_terms WHERE search_terms MATCH ?1 LIMIT 4097")?;
    let mut scores = HashMap::<i64, (u32, u32)>::new();
    let mut patterns = Vec::new();
    let mut weights = Vec::new();
    let concepts = behavior::concepts(query, literal);
    for (group, (names, code)) in concepts.into_iter().enumerate() {
        let translated = names.iter().any(|name| !name.is_ascii());
        let mut matches = HashMap::<i64, u32>::new();
        for name in names {
            let suffix = if name.is_ascii() || (literal && name.chars().count() < 5) {
                ""
            } else {
                "*"
            };
            let ids = posting
                .query_map([format!("\"{name}\"{suffix}")], |row| row.get::<_, i64>(0))?
                .collect::<Result<Vec<_>, _>>()?;
            if ids.is_empty() || ids.len() > 4096 {
                continue;
            }
            // Weigh the actual spelling. A common translation should not
            // drown out a rare literal or inherit its rarity.
            let weight = 4 + 84 / (ids.len() as u32 + 3).isqrt();
            let weight = if literal {
                (1000 / (ids.len() as u32 + 3) + 1) * if code { 4 } else { 1 }
            } else if code {
                weight * 2
            } else if translated && name.is_ascii() {
                weight * 2 / 3
            } else {
                weight
            };
            for id in ids {
                let current = matches.entry(id).or_default();
                *current = (*current).max(weight);
            }
            weights.push((group, weight));
            patterns.push(name);
        }
        for (id, value) in matches {
            let item = scores.entry(id).or_default();
            item.0 += value;
            item.1 += 1;
        }
    }
    let mut ordered: Vec<_> = scores
        .into_iter()
        .filter(|(_, (_, count))| *count >= 2)
        .collect();
    if patterns.is_empty() || (literal && ordered.is_empty()) {
        return Ok((vec![], None));
    }
    ordered.sort_by_key(|(id, score)| (std::cmp::Reverse(*score), *id));
    let matcher = behavior::Matcher::new(&patterns, weights)?;
    let include_tests = query
        .to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .any(|w| w.starts_with("test") || w.starts_with("тест") || w == "spec");
    let mut lookup = db.prepare("SELECT p.path,f.content_hash FROM search_paths p JOIN files f ON f.path=p.path WHERE p.id=?1 AND f.generated=0")?;
    // Consider indexed paths before opening sources, so a feature's owner
    // survives a long list of unrelated clients mentioning common terms.
    let mut files = Vec::new();
    for (id, (score, _)) in ordered.into_iter().take(if literal { 8 } else { 64 }) {
        let Some((file, hash)) = lookup
            .query_row([id], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })
            .optional()?
        else {
            continue;
        };
        let name = if literal { 0 } else { matcher.filename(&file) };
        let discount = !include_tests && flows::is_test(&file);
        let priority = score + name * 3;
        files.push((
            std::cmp::Reverse(if discount { priority * 2 / 3 } else { priority }),
            file,
            hash,
            score,
            name,
            discount,
        ));
    }
    files.sort();
    let mut hits = vec![];
    for (_, file, hash, score, name, discount) in files.into_iter().take(10) {
        let Some(src) = sources.source(&file, &hash) else {
            continue;
        };
        let folded = src.folded.get_or_init(|| src.body.to_lowercase());
        if let Some((strength, i, line)) = matcher.best(&src.body, folded, literal) {
            let total = score + strength + name * 4;
            let relevance = if discount { total * 2 / 3 } else { total };
            hits.push((
                std::cmp::Reverse(relevance),
                name,
                Hit {
                    text: format!(
                        "{file}:{}: {}",
                        i + 1,
                        &line[..line.floor_char_boundary(320)]
                    ),
                    file,
                    line: i + 1,
                    declaration: None,
                },
            ));
        }
    }
    hits.sort();
    // Keep the most specific filename among the first three before interleaving.
    if let Some((i, _)) = hits
        .iter()
        .enumerate()
        .filter(|(_, (_, name, _))| *name > 0)
        .max_by_key(|(i, (_, name, _))| (*name, std::cmp::Reverse(*i)))
        && i >= 3
    {
        hits.swap(2, i);
    }
    Ok((
        hits.into_iter().take(5).map(|(_, _, hit)| hit).collect(),
        Some(matcher),
    ))
}

// Exact symbols in a question keep priority. A dotted name points at
// its final member, even when a class has several partial declarations.
fn question(
    db: &Connection,
    sources: &mut Sources,
    query: &str,
    task: bool,
) -> Result<Vec<Hit>, Failure> {
    let Some((terms, expression)) = words(query) else {
        return Ok(vec![]);
    };
    if !query.contains(char::is_whitespace) {
        return tasks(db, sources, &terms, &expression);
    }
    let mut hits = Vec::new();
    let mut alternatives = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    for path in query
        .split(|c: char| !c.is_alphanumeric() && c != '_' && c != '.')
        .map(|s| s.trim_matches('.'))
        .filter(|s| {
            s.len() > 1
                && (s.contains(['_', '.'])
                    || s.chars().skip(1).any(char::is_uppercase)
                    || query.contains(&format!("`{s}`")))
        })
        .filter(|s| seen.insert(*s))
        .take(8)
    {
        let mut found = definitions(db, sources, path, true)?;
        if found.is_empty()
            && !path.chars().all(char::is_uppercase)
            && let Some((parts, expr)) = words(path)
        {
            found = tasks(db, sources, &parts, &expr)?;
        }
        for (i, row) in found.into_iter().take(2).enumerate() {
            if i == 0 {
                hits.push(row);
            } else {
                alternatives.push(row);
            }
        }
    }
    hits.extend(alternatives);
    let named = hits.len();
    if hits.is_empty() && terms.len() == 2 {
        hits = tasks(db, sources, &terms, &expression)?;
    }
    if task && terms.len() == 2 && !hits.is_empty() && hits.len() < 5 {
        // A short literal query already found its files. Avoid a second FTS pass.
        let matcher = behavior::Matcher::new(&terms, vec![(0, 1), (1, 1)])?;
        decision::expand(db, sources, &matcher, &mut hits, named)?;
    }
    if hits.len() < 5 && (terms.len() >= 3 || (terms.len() == 2 && hits.is_empty())) {
        let (mut results, matcher) = ranked(db, sources, query, false)?;
        if !query.is_ascii() {
            let (literals, _) = ranked(db, sources, query, true)?;
            for (i, hit) in literals.into_iter().enumerate() {
                results.insert((2 * i + 1).min(results.len()), hit);
            }
        }
        // All-token search retains short words such as "id" that ranking omits.
        if hits.is_empty()
            && terms.iter().any(|t| t.chars().count() < 3)
            && let Some(full) = tasks(db, sources, &terms, &expression)?.into_iter().next()
        {
            results.insert(1.min(results.len()), full);
        }
        for item in results {
            if hits.len() >= 5 {
                break;
            }
            if !hits.contains(&item) {
                hits.push(item);
            }
        }
        if task
            && !hits.is_empty()
            && let Some(matcher) = matcher
        {
            decision::expand(db, sources, &matcher, &mut hits, named)?;
        }
    }
    if hits.is_empty() {
        return tasks(db, sources, &terms, &expression);
    }
    hits.truncate(5);
    Ok(hits)
}

pub(crate) fn explore(root: &Path, query: &str, task: bool) -> Result<String, Failure> {
    let path = root.join(crate::DB);
    if !flows::plain(root, &path) {
        return Err("Unsafe search index path".into());
    }
    let mut db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let tx = db.transaction()?;
    let mut sources = Sources {
        root,
        checked: HashMap::new(),
    };
    let mut results = definitions(&tx, &mut sources, query.trim(), false)?;
    if results.is_empty() {
        results = question(&tx, &mut sources, query, task)?;
    }
    if task && let Some(rule) = catalog::best(&tx, &mut sources, query, &results)? {
        results.retain(|hit| {
            hit.declaration.is_some() || hit.file != rule.file || hit.line != rule.line
        });
        results.insert(0, rule);
        results.truncate(5);
    }
    Ok(results
        .into_iter()
        .map(|hit| hit.text)
        .collect::<Vec<_>>()
        .join("\n\n"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn explore(root: &Path, query: &str) -> Result<String, Failure> {
        super::explore(root, query, true)
    }

    fn project(root: &Path) -> Result<Connection, crate::Failure> {
        let path = root.join(crate::DB);
        fs::create_dir_all(path.parent().unwrap())?;
        let db = Connection::open(path)?;
        db.execute_batch(
            "CREATE TABLE files(path TEXT PRIMARY KEY,content_hash TEXT,generated INTEGER DEFAULT 0);
             CREATE TABLE nodes(id INTEGER PRIMARY KEY,name,qualified_name,kind,file_path,start_line,end_line);
             CREATE TABLE edges(source,target,line,kind);
             INSERT INTO nodes VALUES (1,'run','Bill::run','method','shop.ts',1,3),
                                      (2,'cost','cost','function','fee.ts',2,4),
                                      (3,'double','double','function','math.ts',1,1);
             INSERT INTO edges VALUES (1,2,2,'calls'),(2,3,3,'calls');",
        )?;
        create(&db)?;
        Ok(db)
    }

    fn put(db: &Connection, root: &Path, file: &str, body: &str) -> Result<(), crate::Failure> {
        fs::write(root.join(file), body)?;
        db.execute(
            "INSERT OR REPLACE INTO files(path,content_hash) VALUES(?1,?2)",
            [file, &crate::flows::digest(body.as_bytes())],
        )?;
        update(db, file, Some(body))
    }

    fn catalog_db(root: &Path) -> Result<Connection, Failure> {
        let db = project(root)?;
        db.execute_batch(
            "CREATE TABLE architecture_state(id INTEGER PRIMARY KEY, generation TEXT);
             INSERT INTO architecture_state VALUES(1,'first');
             CREATE TABLE publishing(pending INTEGER);",
        )?;
        Ok(db)
    }

    fn fee_rules(root: &Path) -> Result<Connection, Failure> {
        let db = catalog_db(root)?;
        put(
            &db,
            root,
            "shop.ts",
            "function PlaceOrder(n) { return cost(n); }",
        )?;
        put(
            &db,
            root,
            "fee.ts",
            "// price\nfunction cost(n) {\n if (n <= 0) return RejectOrder;\n return n; }",
        )?;
        let dependencies = db
            .prepare("SELECT path,content_hash FROM files")?
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<Result<_, _>>()?;
        let tx = db.unchecked_transaction()?;
        publish_rules(
            &tx,
            &[RuleHit {
                file: "fee.ts".into(),
                line: 3,
                owner: "cost".into(),
                summary: "shop.ts:1 PlaceOrder → n <= 0 → RejectOrder · .codewaymark/index.md"
                    .into(),
                terms: "PlaceOrder RejectOrder".into(),
                dependencies,
            }],
        )?;
        tx.commit()?;
        Ok(db)
    }

    #[test]
    fn rule_connects_a_named_caller_to_the_condition_and_outcome() -> Result<(), Failure> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        let _db = fee_rules(root)?;
        for query in [
            "Когда PlaceOrder вернёт RejectOrder?",
            "When can PlaceOrder fail?",
            "where is RejectOrder returned?",
            "cost reject",
            "где отказ order?",
        ] {
            let answer = explore(root, query)?;
            assert!(
                answer.starts_with(
                    "fee.ts:3 [rule] cost · shop.ts:1 PlaceOrder → n <= 0 → RejectOrder"
                ),
                "{query} -> {answer}"
            );
        }
        Ok(())
    }

    #[test]
    fn rule_keeps_symbol_search_and_weak_or_unrelated_questions_unchanged() -> Result<(), Failure> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        let _db = fee_rules(root)?;
        assert!(super::explore(root, "where is RejectOrder?", false)?.starts_with("fee.ts:3:"));
        assert!(super::explore(root, "cost", false)?.starts_with("fee.ts:2 cost"));
        for query in [
            "where is cost?",
            "order orders",
            "codewaymark index",
            "when does PlaceOrders fail?",
            "why does MissingRoute reject order?",
        ] {
            assert!(!explore(root, query)?.contains("[rule]"), "{query}");
        }
        Ok(())
    }

    #[test]
    fn rule_keeps_a_full_page_of_better_source_matches() -> Result<(), Failure> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        let db = fee_rules(root)?;
        for i in 0..6 {
            put(
                &db,
                root,
                &format!("client{i}.ts"),
                "if (invoice.refund) reject(order); else PlaceOrder(order);",
            )?;
        }
        let ordinary = explore(root, "where can invoice refund reject order?")?;
        assert_eq!(ordinary.split("\n\n").count(), 5);
        assert!(!ordinary.contains("[rule]"), "{ordinary}");
        let named = explore(root, "why does PlaceOrder reject order?")?;
        assert!(named.starts_with("fee.ts:3 [rule]"), "{named}");
        assert_eq!(named.split("\n\n").count(), 5);
        Ok(())
    }

    fn local_rules(
        root: &Path,
        file: &str,
        body: &str,
        rules: &[(u32, &str, &str, &str)],
    ) -> Result<Connection, Failure> {
        let mut db = catalog_db(root)?;
        put(&db, root, file, body)?;
        let rules: Vec<_> = rules
            .iter()
            .map(|&(line, owner, terms, summary)| RuleHit {
                file: file.into(),
                line,
                owner: owner.into(),
                summary: summary.into(),
                terms: terms.into(),
                dependencies: [(file.into(), flows::digest(body.as_bytes()))].into(),
            })
            .collect();
        let tx = db.transaction()?;
        publish_rules(&tx, &rules)?;
        tx.commit()?;
        Ok(db)
    }

    #[test]
    fn rule_needs_the_same_line_to_replace_a_full_page_of_same_file_matches() -> Result<(), Failure>
    {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        let names = ["invoice", "refund", "send", "reject", "order"];
        let mut body = String::from("function validate(n) {\n if (!n) return reject(n); }\n");
        for name in names {
            body.push_str(&format!("function {name}(n) {{ return validate(n); }}\n"));
        }
        let db = local_rules(
            root,
            "shop.ts",
            &body,
            &[(2, "validate", "reject order", "!n → reject(n)")],
        )?;
        for (i, name) in names.into_iter().enumerate() {
            db.execute(
                "INSERT INTO nodes VALUES(?1,?2,?2,'function','shop.ts',?3,?3)",
                (10 + i as u32, name, 3 + i as u32),
            )?;
        }
        let query = "where are `invoice` `refund` `send` `reject` `order`?";
        let direct = super::explore(root, query, false)?;
        assert_eq!(direct.split("\n\n").count(), 5);
        assert_eq!(explore(root, query)?, direct);
        Ok(())
    }

    #[test]
    fn rule_prefers_the_requested_outcome_among_a_callers_branches() -> Result<(), Failure> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        let body = "function PlaceOrder(n) {\n if (!n) return RejectOrder;\n if (n > 10) return SplitOrder;\n return cost(n); }";
        let _db = local_rules(
            root,
            "shop.ts",
            body,
            &[
                (2, "PlaceOrder", "RejectOrder", "RejectOrder"),
                (3, "PlaceOrder", "SplitOrder", "SplitOrder"),
            ],
        )?;
        let answer = explore(root, "when does PlaceOrder return SplitOrder?")?;
        assert!(
            answer.starts_with("shop.ts:3 [rule] PlaceOrder · SplitOrder"),
            "{answer}"
        );
        assert_eq!(answer.matches("[rule]").count(), 1);
        let ambiguous = explore(root, "when does PlaceOrder fail?")?;
        assert!(!ambiguous.contains("[rule]"), "{ambiguous}");
        Ok(())
    }

    #[test]
    fn rule_prefers_a_named_owner_over_its_callees_on_equal_evidence() -> Result<(), Failure> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        let body = "function LoadItems(n) {\n if (!n) return false;\n return canRead(n); }\nfunction canRead(n) {\n if (n < 0) return false;\n return true; }";
        let _db = local_rules(
            root,
            "Archive.ts",
            body,
            &[
                (5, "canRead", "Archive LoadItems", "n < 0 → false"),
                (2, "Archive::LoadItems", "Archive", "!n → false"),
            ],
        )?;
        let answer = explore(root, "Когда Archive.LoadItems останавливается?")?;
        assert!(
            answer.starts_with("Archive.ts:2 [rule] Archive::LoadItems · !n → false"),
            "{answer}"
        );
        assert_eq!(answer.matches("[rule]").count(), 1);
        Ok(())
    }

    #[test]
    fn rule_keeps_a_snake_case_method_whole_on_a_full_page() -> Result<(), Failure> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        let body = "fn can_fit(n:i32)->bool {\n if n < 0 { return false; } true }\nfn can_move(n:i32)->bool {\n if n < 0 { return false; } true }";
        let db = local_rules(
            root,
            "store.rs",
            body,
            &[
                (2, "can_fit", "n 0 false", "n < 0 → false"),
                (4, "can_move", "n 0 false", "n < 0 → false"),
            ],
        )?;
        for i in 0..6 {
            put(
                &db,
                root,
                &format!("client{i}.rs"),
                "fn main() { let ok = can_fit(5); }",
            )?;
        }
        let query = "When does can_fit fail?";
        assert_eq!(super::explore(root, query, false)?.split("\n\n").count(), 5);
        let answer = explore(root, query)?;
        assert!(answer.starts_with("store.rs:2 [rule]"), "{answer}");
        assert!(!explore(root, "When does can_fits fail?")?.contains("[rule]"));
        Ok(())
    }

    #[test]
    fn rule_recognizes_qualified_single_word_methods_and_respects_their_class()
    -> Result<(), Failure> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        let body =
            "class ParcelRates { int Price(int n) {\n if (n == 0) return 0; return lookup(n); } }";
        let _db = local_rules(
            root,
            "Rates.cs",
            body,
            &[(2, "Shipping::ParcelRates::Price", "n 0", "n == 0 → 0")],
        )?;
        for task in [
            "How does ParcelRates.Price work?",
            "How does ParcelRates::Price work?",
        ] {
            let answer = explore(root, task)?;
            assert!(answer.starts_with("Rates.cs:2 [rule]"), "{answer}");
        }
        assert!(!explore(root, "How does OtherRates.Price work?")?.contains("[rule]"));
        Ok(())
    }

    #[test]
    fn rule_keeps_qualified_owners_distinct_and_ignores_a_single_unrelated_identifier()
    -> Result<(), Failure> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        let body = "function tryRead() { return false; }\nfunction tryRead() { return true; }";
        let _db = local_rules(
            root,
            "store.ts",
            body,
            &[
                (
                    1,
                    "LocalStore::tryRead",
                    "value DataKind.Valid",
                    "value → DataKind.Valid",
                ),
                (2, "CloudStore::tryRead", "active", "active → true"),
            ],
        )?;
        let answer = explore(root, "When does CloudStore.tryRead succeed?")?;
        assert!(answer.starts_with("store.ts:2 [rule]"), "{answer}");
        assert!(
            !explore(root, "When does BackupStore.tryRead return DataKind?")?.contains("[rule]")
        );
        assert!(!explore(root, "Does SendRequest return DataKind?")?.contains("[rule]"));
        Ok(())
    }

    #[test]
    fn rule_skips_stale_matches_before_deciding_uniqueness() -> Result<(), Failure> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        let db = catalog_db(root)?;
        let mut rules = Vec::new();
        for i in 0..9 {
            let file = format!("gate{i}.py");
            let body = format!("def option{i}(x):\n    if x: return RouteGate\n");
            put(&db, root, &file, &body)?;
            rules.push(RuleHit {
                file: file.clone(),
                line: 2,
                owner: format!("option{i}"),
                summary: "x → RouteGate".into(),
                terms: "RouteGate".into(),
                dependencies: [(file, flows::digest(body.as_bytes()))].into(),
            });
        }
        let tx = db.unchecked_transaction()?;
        publish_rules(&tx, &rules)?;
        tx.commit()?;
        let query = "When is RouteGate returned?";
        for rule in &rules[..8] {
            fs::write(root.join(&rule.file), "# changed")?;
        }
        let answer = explore(root, query)?;
        assert!(answer.starts_with("gate8.py:2 [rule]"), "{answer}");
        fs::write(
            root.join("gate0.py"),
            "def option0(x):\n    if x: return RouteGate\n",
        )?;
        assert!(!explore(root, query)?.contains("[rule]"));
        Ok(())
    }

    #[test]
    fn rule_hides_pending_stale_and_replaced_generations() -> Result<(), Failure> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        let mut db = fee_rules(root)?;
        let query = "why RejectOrder?";
        let original = explore(root, query)?;
        assert!(original.contains("[rule]"));
        db.execute_batch("INSERT INTO publishing VALUES(1)")?;
        let fallback = explore(root, query)?;
        assert!(fallback.starts_with("fee.ts:3:"), "{fallback}");
        db.execute_batch(
            "DELETE FROM publishing; UPDATE architecture_state SET generation='other'",
        )?;
        assert_eq!(explore(root, query)?, fallback);
        db.execute_batch("UPDATE architecture_state SET generation='first'")?;
        let tx = db.transaction()?;
        publish_rules(&tx, &[])?;
        assert_eq!(explore(root, query)?, original);
        tx.commit()?;
        assert_eq!(explore(root, query)?, fallback);
        Ok(())
    }

    #[test]
    fn rule_checks_every_dependency_on_disk_and_against_indexed_hashes() -> Result<(), Failure> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        let db = fee_rules(root)?;
        let query = "when does PlaceOrder return RejectOrder?";
        assert!(explore(root, query)?.contains("[rule]"));
        // The watcher has not indexed the edit yet.
        fs::write(root.join("shop.ts"), "function PlaceOrder() { return 0; }")?;
        assert!(!explore(root, query)?.contains("[rule]"));
        // Source search now sees the new caller under the same path.
        put(&db, root, "shop.ts", "function PlaceOrder() { return 0; }")?;
        let answer = explore(root, query)?;
        assert!(
            answer.contains("return 0") && !answer.contains("[rule]"),
            "{answer}"
        );
        Ok(())
    }

    #[test]
    fn exact_definition_includes_both_call_sites_only_while_current() -> Result<(), crate::Failure>
    {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let db = project(root)?;
        // A popular function still needs room for its outgoing calls.
        put(
            &db,
            root,
            "shop.ts",
            &format!("function run() {{\n{}}}", "cost(5);\n".repeat(16)),
        )?;
        db.execute("UPDATE nodes SET end_line=18 WHERE id=1", [])?;
        for line in 3..=17 {
            db.execute("INSERT INTO edges VALUES (1,2,?1,'calls')", [line])?;
        }
        put(
            &db,
            root,
            "fee.ts",
            "// price\nfunction cost(n) {\n return double(n)\n}\n// beyond",
        )?;
        put(&db, root, "math.ts", "function double(n) { return n * 2 }")?;
        let answer = explore(root, "cost")?;
        for term in [
            "fee.ts:2",
            "return double(n)",
            "shop.ts:2",
            "Bill::run",
            "fee.ts:3",
            "math.ts:1",
        ] {
            assert!(answer.contains(term), "{term} missing in {answer}");
        }
        assert!(!answer.contains("beyond"));
        assert!(explore(root, "Bill::run")?.contains("cost(5)"));
        fs::write(root.join("shop.ts"), "changed")?;
        fs::remove_file(root.join("math.ts"))?;
        let current = explore(root, "cost")?;
        assert!(current.contains("fee.ts:2"));
        assert!(!current.contains("shop.ts") && !current.contains("math.ts"));
        fs::write(root.join("fee.ts"), "stale")?;
        assert!(explore(root, "cost")?.is_empty());
        Ok(())
    }

    #[test]
    fn search_splits_method_names_and_does_not_expose_uncommitted_replacements()
    -> Result<(), crate::Failure> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let mut db = project(root)?;
        let file = "Billing.cs";
        let original = format!("// placeholder\n{} SaveBillingRecord();", "п".repeat(280));
        put(&db, root, file, &original)?;
        for task in ["save billing", "savebillingrecord"] {
            let answer = explore(root, task)?;
            assert!(
                answer.contains("Billing.cs:2") && answer.contains("SaveBillingRecord"),
                "{answer}"
            );
        }
        let tx = db.transaction()?;
        put(&tx, root, file, "RemoveBillingRecord();")?;
        assert!(explore(root, "save billing")?.is_empty());
        assert!(explore(root, "remove billing")?.is_empty());
        tx.commit()?;
        assert!(explore(root, "remove billing")?.contains("RemoveBillingRecord"));
        Ok(())
    }

    #[test]
    fn decision29_follows_only_a_current_unique_call_site() -> Result<(), crate::Failure> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let db = project(root)?;
        let caller = "function run(order) {\n  return cost(order.delivery_zone);\n}";
        let callee = "// policy\nfunction cost(n) {\n  if (n < 0) return 0;\n}";
        put(&db, root, "shop.ts", caller)?;
        put(&db, root, "fee.ts", callee)?;
        put(
            &db,
            root,
            "math.ts",
            "function double(n) { if (n) return n; }",
        )?;
        let ask = || explore(root, "how is the delivery zone checked?");
        let answer = ask()?;
        assert!(answer.starts_with("shop.ts:2:"), "{answer}");
        let short = explore(root, "delivery zone")?;
        assert!(short.contains("via shop.ts:2"), "{short}");
        assert!(
            answer.lines().any(|s| s.starts_with("fee.ts:3:")
                && s.contains("if (n < 0)")
                && s.contains("shop.ts:2")),
            "{answer}"
        );
        assert!(!answer.contains("math.ts"));
        assert!(!explore(root, "Bill::run")?.contains("fee.ts:3:"));
        db.execute_batch("INSERT INTO edges VALUES(1,3,2,'calls')")?;
        assert!(!ask()?.contains("via "));
        db.execute_batch(
            "DELETE FROM edges WHERE source=1 AND target=3;
                          UPDATE files SET generated=1 WHERE path='fee.ts'",
        )?;
        assert!(!ask()?.contains("fee.ts"));
        put(&db, root, "fee.ts", callee)?;
        fs::write(root.join("fee.ts"), format!("\n{callee}"))?;
        assert!(!ask()?.contains("fee.ts"));
        fs::write(root.join("fee.ts"), callee)?;
        fs::write(root.join("shop.ts"), "// old caller removed")?;
        assert!(!ask()?.contains("fee.ts"));
        Ok(())
    }

    #[test]
    fn decision29_an_unrelated_guard_cannot_displace_a_full_page_of_matches()
    -> Result<(), crate::Failure> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let db = project(root)?;
        put(
            &db,
            root,
            "shop.ts",
            "function run(order) {\n  return cost(order.delivery_zone);\n}",
        )?;
        put(
            &db,
            root,
            "fee.ts",
            "// policy\nfunction cost(n) {\n  if (closed) return;\n}",
        )?;
        for i in 1..=4 {
            put(&db, root, &format!("client{i}.ts"), "getDeliveryZone();")?;
        }
        let answer = explore(root, "what handles delivery zone?")?;
        assert!(answer.contains("shop.ts:2:"), "{answer}");
        assert_eq!(answer.matches("client").count(), 4, "{answer}");
        assert!(!answer.contains("fee.ts"), "{answer}");
        Ok(())
    }

    #[test]
    fn decision29_keeps_the_matched_text_when_the_guard_was_already_ranked()
    -> Result<(), crate::Failure> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let db = project(root)?;
        put(
            &db,
            root,
            "shop.ts",
            "function run(order) {\n  return cost(order.delivery_zone);\n}",
        )?;
        put(
            &db,
            root,
            "fee.ts",
            "// policy\nfunction cost(n) {\n  if (n < 0) throw 'delivery zone unavailable';\n}",
        )?;
        let answer = explore(root, "what makes a delivery zone unavailable?")?;
        assert!(answer.contains("delivery zone unavailable"), "{answer}");
        assert!(answer.contains("via shop.ts:2"), "{answer}");
        assert_eq!(answer.matches("fee.ts:3:").count(), 1);
        Ok(())
    }

    #[test]
    fn decision29_prefers_the_requested_caller_over_a_different_owner() -> Result<(), crate::Failure>
    {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let db = project(root)?;
        put(
            &db,
            root,
            "shop.ts",
            "function run(order) {\n return cost(order);\n}",
        )?;
        put(
            &db,
            root,
            "fee.ts",
            "// fee\nfunction cost(n) {\n if (n.limit) return 0;\n}",
        )?;
        put(
            &db,
            root,
            "noise.ts",
            "class Other { run(order) { return double(order.limit); } }",
        )?;
        put(
            &db,
            root,
            "math.ts",
            "function double(n) { if (n.run && n.limit) return 1; }",
        )?;
        db.execute_batch(
            "INSERT INTO nodes VALUES (4,'run','Other::run','method','noise.ts',1,1);
                          INSERT INTO edges VALUES(4,3,1,'calls')",
        )?;
        let answer = explore(root, "Where does Bill.run enforce the limit?")?;
        assert!(answer.contains("via shop.ts:2"), "{answer}");
        assert!(!answer.contains("via noise.ts:1"), "{answer}");
        Ok(())
    }

    #[test]
    fn decision29_follows_the_matched_argument_when_the_caller_calls_twice()
    -> Result<(), crate::Failure> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let db = project(root)?;
        put(
            &db,
            root,
            "shop.ts",
            "function run() {\n cost(x);\n return cost(order.limit);\n}",
        )?;
        put(
            &db,
            root,
            "fee.ts",
            "// fee\nfunction cost(n) {\n if (n <= 0) return 0;\n}",
        )?;
        db.execute_batch(
            "UPDATE nodes SET end_line=4 WHERE id=1;
                          INSERT INTO edges VALUES(1,2,3,'calls')",
        )?;
        let answer = explore(root, "Where does Bill.run enforce the order limit?")?;
        assert!(answer.contains("shop.ts:3:"), "{answer}");
        assert!(answer.contains("via shop.ts:3"), "{answer}");
        Ok(())
    }

    #[test]
    fn decision29_does_not_follow_an_unrelated_call_on_the_previous_line()
    -> Result<(), crate::Failure> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let db = project(root)?;
        put(
            &db,
            root,
            "shop.ts",
            "function run(user) {\n  cost(user);\n  return user.delivery_zone; }",
        )?;
        put(
            &db,
            root,
            "fee.ts",
            "// fee\nfunction cost(user) {\n  if (!user) return;\n}",
        )?;
        let answer = explore(root, "how does user delivery zone work?")?;
        assert!(answer.starts_with("shop.ts:3:"), "{answer}");
        assert!(!answer.contains("fee.ts"), "{answer}");
        Ok(())
    }

    #[test]
    fn decision29_handles_tuple_return_and_skips_anonymous_predicates() -> Result<(), crate::Failure>
    {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let db = project(root)?;
        put(
            &db,
            root,
            "billing.cs",
            "void Run() {\n var (a,b) = Split(invoiceItems);\n}",
        )?;
        put(
            &db,
            root,
            "items.cs",
            "public static (int A, int B) Split(\n Item[] xs)\n{\n var left = xs.Where(x => x.IsValid).ToList();\n if (left.Count == 0) return (0,0);\n return (1,1);\n}",
        )?;
        db.execute_batch("INSERT INTO nodes VALUES (6,'Run','Run','method','billing.cs',1,3),(7,'Split','Split','method','items.cs',1,7);
                          INSERT INTO edges VALUES(6,7,2,'calls')")?;
        let answer = explore(root, "how are invoice items divided?")?;
        assert!(
            answer.contains("items.cs:5: if (left.Count == 0)"),
            "{answer}"
        );
        Ok(())
    }

    #[test]
    fn decision29_uses_a_named_caller_and_keeps_the_branch_within_its_owner()
    -> Result<(), crate::Failure> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let db = project(root)?;
        put(
            &db,
            root,
            "shop.ts",
            "function run(order) {\n return cost(order);\n}",
        )?;
        put(
            &db,
            root,
            "fee.ts",
            "// unrelated\nfunction cost(n) {\n if (n.limit) return 0;\n}\nfunction unrelated() { if (n.limit && n.limit) return 1; }",
        )?;
        let query = "Where does Bill.run enforce the limit?";
        let answer = explore(root, query)?;
        assert!(answer.starts_with("shop.ts:1 Bill::run"), "{answer}");
        assert!(
            answer
                .lines()
                .any(|s| s.starts_with("fee.ts:3:") && s.contains("shop.ts:2")),
            "{answer}"
        );
        assert!(!answer.contains("fee.ts:5:"));
        let repeated = "function run(order) {\n double(1);\n double(2);\n double(3);\n double(4);\n return cost(order);\n}";
        put(&db, root, "shop.ts", repeated)?;
        put(&db, root, "math.ts", "function double(n) { return n * 2; }")?;
        db.execute_batch("UPDATE nodes SET end_line=7 WHERE id=1;
                          UPDATE edges SET line=6 WHERE source=1;
                          INSERT INTO edges VALUES (1,3,2,'calls'),(1,3,3,'calls'),(1,3,4,'calls'),(1,3,5,'calls')")?;
        let repeated = explore(root, query)?;
        assert!(repeated.contains("via shop.ts:6"), "{repeated}");
        db.execute_batch("UPDATE edges SET kind='reads' WHERE source=1")?;
        assert!(!explore(root, query)?.contains("via "));
        Ok(())
    }

    #[test]
    fn behavior28_rare_source_word_beats_unrelated_common_aliases() -> Result<(), crate::Failure> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let db = project(root)?;
        for i in 0..15 {
            put(
                &db,
                root,
                &format!("client{i}.ts"),
                "if (request.user) saveResponse(request, user);",
            )?;
        }
        put(&db, root, "z.ts", "// архивация ответа\nsave(response);")?;
        let hits = explore(
            root,
            "Где при архивации сохраняют ответ на запрос пользователя?",
        )?;
        assert!(hits.starts_with("z.ts:2:"), "{hits}");
        Ok(())
    }

    #[test]
    fn behavior28_prefers_live_logic_unless_asking_for_tests() -> Result<(), crate::Failure> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let db = project(root)?;
        put(
            &db,
            root,
            "test_draw.py",
            "def test_save_cache(): save(cache)",
        )?;
        put(&db, root, "writer.py", "def save_cache(): save(cache)")?;
        assert!(explore(root, "where do we save cache?")?.starts_with("writer.py:1:"));
        assert!(explore(root, "where do we test save cache?")?.starts_with("test_draw.py:1:"));
        Ok(())
    }

    #[test]
    fn behavior28_prefers_decisions_over_banners_and_declarations() -> Result<(), crate::Failure> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let db = project(root)?;
        put(
            &db,
            root,
            "banner.js",
            "const note = \"CacheManager checks the cache limit\";",
        )?;
        put(
            &db,
            root,
            "core.js",
            "class CacheManager {\n  constructor(cache, limit) { }\n\n\n\n  check() {\n    if (cache.length >= limit) return;\n  }\n}",
        )?;
        db.execute_batch(
            "INSERT INTO nodes VALUES (6,'CacheManager','CacheManager','class','core.js',1,9)",
        )?;
        let hits = explore(root, "When does CacheManager check the cache limit?")?;
        let rows: Vec<_> = hits.split("\n\n").collect();
        assert!(
            rows[0].starts_with("core.js:1 ") && rows[1].starts_with("core.js:7:"),
            "{hits}"
        );
        Ok(())
    }

    #[test]
    fn behavior28_late_signal_keeps_the_matched_text() -> Result<(), crate::Failure> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let db = project(root)?;
        put(
            &db,
            root,
            "wide.ts",
            &format!("{} if (queue.isEmpty()) abort()", "列 ".repeat(200)),
        )?;
        let hits = explore(root, "Где проверяют пустую очередь?")?;
        assert!(hits.contains("queue.isEmpty"), "{hits}");
        Ok(())
    }

    #[test]
    fn behavior28_can_show_a_mention_and_a_separate_implementation() -> Result<(), crate::Failure> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let db = project(root)?;
        put(
            &db,
            root,
            "manager.cs",
            "public Manager() {}\n// Отмена запроса пользователя\n\n\n\n\n\nif (request.User.Cancelled) return;",
        )?;
        let hits = explore(root, "Где происходит отмена запроса пользователя?")?;
        assert!(
            hits.starts_with("manager.cs:8:") && hits.contains("manager.cs:2:"),
            "{hits}"
        );
        Ok(())
    }

    #[test]
    fn behavior28_retrieves_a_named_file_before_cutting_off_common_terms()
    -> Result<(), crate::Failure> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let db = project(root)?;
        for i in 0..20 {
            put(
                &db,
                root,
                &format!("client{i}.ts"),
                "if (request.user) saveResponse(request, user);",
            )?;
        }
        put(
            &db,
            root,
            "ResponseStore.ts",
            "if (response) save(response);",
        )?;
        let hits = explore(
            root,
            "where does the server save the response for a user request?",
        )?;
        assert!(hits.contains("ResponseStore.ts:1:"), "{hits}");
        Ok(())
    }

    #[test]
    fn behavior28_keeps_all_token_match_among_partial_matches() -> Result<(), crate::Failure> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let db = project(root)?;
        for i in 0..6 {
            put(&db, root, &format!("a{i}.py"), "if user: save(user)")?;
        }
        put(&db, root, "z.py", "def save_user_by_id(): pass")?;
        let hits = explore(root, "save user by id")?;
        assert!(hits.contains("z.py:1"), "{hits}");
        Ok(())
    }

    #[test]
    fn behavior28_uses_original_unicode_identifier_boundaries() -> Result<(), crate::Failure> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let db = project(root)?;
        put(&db, root, "wide.ts", "if (ЭтоПустаяОчередь()) abort();")?;
        put(&db, root, "narrow.ts", "/* İ */ if (queueEmpty()) abort();")?;
        assert!(explore(root, "где пустая очередь")?.contains("wide.ts:1"));
        assert!(explore(root, "where queue empty")?.contains("narrow.ts:1"));
        Ok(())
    }

    #[test]
    fn behavior28_queue_is_distinct_from_message() -> Result<(), crate::Failure> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let db = project(root)?;
        put(&db, root, "x.ts", "if (messageQueue.isEmpty()) return;")?;
        assert!(explore(root, "где очередь сообщений")?.contains("x.ts:1"));
        Ok(())
    }

    #[test]
    fn behavior28_keeps_qualified_definitions_before_clients() -> Result<(), crate::Failure> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let db = project(root)?;
        put(&db, root, "a.cs", "void Send() {}")?;
        put(&db, root, "b.cs", "void Send() {}")?;
        db.execute_batch("INSERT INTO nodes VALUES (6,'Send','A::Cart::Send','method','a.cs',1,1),(7,'Send','B::Cart::Send','method','b.cs',1,1)")?;
        for i in 0..6 {
            put(
                &db,
                root,
                &format!("client{i}.cs"),
                "if (cart.Send()) dispatch();",
            )?;
        }
        let hits = explore(root, "Где Cart.Send?")?;
        assert!(hits.contains("b.cs:1 B::Cart::Send"), "{hits}");
        Ok(())
    }

    #[test]
    fn behavior28_requires_coverage_inside_the_candidate() -> Result<(), crate::Failure> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let db = project(root)?;
        put(&db, root, "one.py", "error = errors.pop()")?;
        put(&db, root, "two.py", "def unicorn(): pass")?;
        assert!(explore(root, "где error errors unicorn")?.is_empty());
        Ok(())
    }

    #[test]
    fn behavior28_short_bilingual_query_checks_generation_and_unicode() -> Result<(), crate::Failure>
    {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let db = project(root)?;
        put(
            &db,
            root,
            "cache.ts",
            "/* İİ */ if (queueEmpty()) abort(); // K",
        )?;
        assert!(explore(root, "where queue empty")?.contains("cache.ts:1"));
        assert!(explore(root, "пустая очередь")?.contains("cache.ts:1"));
        db.execute_batch("UPDATE files SET generated=1")?;
        assert!(explore(root, "пустая очередь")?.is_empty());
        Ok(())
    }

    #[test]
    fn behavior28_exact_short_tokens_survive_filtering() -> Result<(), crate::Failure> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let db = project(root)?;
        put(&db, root, "store.py", "def get_by_id(): pass")?;
        assert!(explore(root, "get by id")?.contains("store.py:1"));
        Ok(())
    }

    #[test]
    fn behavior28_requires_token_boundaries_and_disjoint_groups() -> Result<(), crate::Failure> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let db = project(root)?;
        put(
            &db,
            root,
            "a.py",
            "def f():\n    return send()\n\ndef g():\n    end()\n    turn()",
        )?;
        let hits = explore(root, "где завершить ход")?;
        assert!(hits.starts_with("a.py:5:"), "{hits}");
        put(&db, root, "b.ts", "const run = () => endTurn();")?;
        assert!(explore(root, "где завершить ход")?.starts_with("b.ts:1:"));
        Ok(())
    }

    #[test]
    fn behavior28_alias_order_does_not_create_hits() -> Result<(), crate::Failure> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let db = project(root)?;
        put(&db, root, "errors.py", "error = errors.pop()")?;
        put(&db, root, "noise.py", "# ошибка ошибки")?;
        for q in [
            "where error errors",
            "where errors error",
            "где error errors",
            "где ошибка ошибки",
        ] {
            assert!(explore(root, q)?.is_empty(), "{q}");
        }
        Ok(())
    }

    #[test]
    fn behavior28_ranks_the_decision_inside_a_named_type() -> Result<(), crate::Failure> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let db = project(root)?;
        put(
            &db,
            root,
            "flow.ts",
            "class TransferManager {\n  send() {\n    if (userCancelled) return false;\n    startTransfer();\n  }\n}",
        )?;
        db.execute_batch("INSERT INTO nodes VALUES (6,'TransferManager','TransferManager','class','flow.ts',1,6)")?;
        put(
            &db,
            root,
            "noise.ts",
            "// TransferManager отменяет операцию пользователя",
        )?;
        let hits = explore(root, "Как TransferManager проверяет отмену пользователем?")?;
        assert!(hits.starts_with("flow.ts:1 TransferManager"), "{hits}");
        assert!(hits.contains("flow.ts:3:"), "{hits}");
        Ok(())
    }

    #[test]
    fn behavior28_distinguishes_actions_from_mentions_and_repeated_words()
    -> Result<(), crate::Failure> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let db = project(root)?;
        put(
            &db,
            root,
            "a.go",
            "// where do we clear a cached response after timeout",
        )?;
        put(
            &db,
            root,
            "b.go",
            "func expire() {\n  if timeout {\n    responseCache.Clear()\n  }\n}",
        )?;
        let hits = explore(root, "Where do we clear a cached response after timeout?")?;
        assert!(hits.starts_with("b.go:3:"), "{hits}");
        assert!(explore(root, "timeout timeout timeouts")?.is_empty());
        put(
            &db,
            root,
            "c.rs",
            "fn save() {\n    if queue.is_empty() { return; }\n}",
        )?;
        let hits = explore(root, "Где проверяют пустую очередь?")?;
        assert!(hits.starts_with("c.rs:2:"), "{hits}");
        fs::write(root.join("c.rs"), "fn gone() {}")?;
        assert!(explore(root, "Где проверяют пустую очередь?")?.is_empty());
        Ok(())
    }

    #[test]
    fn question27_prefers_identifiers_and_current_code_over_prose() -> Result<(), crate::Failure> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let db = project(root)?;
        put(
            &db,
            root,
            "billing.py",
            "def add_item(cart):\n    return cart",
        )?;
        put(&db, root, "log.rs", "fn ItemLog() { }")?;
        put(&db, root, "fee.ts", "// unit\nfunction cost() { return 1 }")?;
        put(&db, root, "writer.go", "func SaveRecord() {}")?;
        for (question, location) in [
            (
                "Кто вызывает add_item и где это происходит?",
                "billing.py:1",
            ),
            (
                "Which module contains the save record function?",
                "writer.go:1",
            ),
            ("Где определяется `cost` и кто его вызывает?", "fee.ts:2"),
            (
                "Где искать получение и дальнейшее сохранение результатов при загрузке документов перед отправкой в SaveRecord?",
                "writer.go:1",
            ),
        ] {
            let answer = explore(root, question)?;
            assert!(answer.starts_with(location), "{question} -> {answer}");
        }
        assert!(explore(root, "what is the missing GhostSignal in my function?")?.is_empty());
        fs::write(root.join("writer.go"), "func Empty() {}")?;
        assert!(explore(root, "Где SaveRecord?")?.is_empty());
        Ok(())
    }

    #[test]
    fn question27_ranks_cooccurring_terms_above_alphabetical_noise() -> Result<(), crate::Failure> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let db = project(root)?;
        for i in 0..15 {
            put(&db, root, &format!("a{i}.rs"), "// queue status")?;
        }
        put(
            &db,
            root,
            "z.rs",
            "// status\n// overflow queue policy\nfn trim() {}",
        )?;
        let answer = explore(root, "what is the queue status on overflow?")?;
        assert!(answer.starts_with("z.rs:2"), "{answer}");
        put(&db, root, "a.cs", "class Handler {}")?;
        put(&db, root, "z.cs", "class Handler { void SendInvoice() {} }")?;
        db.execute_batch(
            "INSERT INTO nodes VALUES (6,'Handler','A.Handler','class','a.cs',1,1),
            (7,'Handler','Z.Handler','class','z.cs',1,1),
            (8,'SendInvoice','Z.Handler::SendInvoice','method','z.cs',1,1)",
        )?;
        let result = explore(root, "Кто вызывает Handler.SendInvoice и где?")?;
        assert!(result.starts_with("z.cs:1"), "{result}");
        Ok(())
    }

    #[test]
    fn question27_keeps_distinct_members_and_short_questions() -> Result<(), crate::Failure> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let db = project(root)?;
        put(
            &db,
            root,
            "foo.ts",
            "function LoadCart() {}\nfunction SaveCart() {}",
        )?;
        put(&db, root, "other.rs", "fn all() { /* alpha */ }")?;
        for q in ["Где LoadCart?", "Где находится LoadCart в коде?"] {
            assert!(explore(root, q)?.starts_with("foo.ts:1"), "{q}");
        }
        let r = explore(root, "Find LoadCart and SaveCart across modules")?;
        assert!(r.contains("foo.ts:1") && r.contains("foo.ts:2"), "{r}");
        Ok(())
    }

    #[test]
    fn question27_owner_is_checked_before_limiting_homonyms() -> Result<(), crate::Failure> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let db = project(root)?;
        for i in 0..10 {
            let file = format!("a{i}Cart.cs");
            put(&db, root, &file, "void Send() {}")?;
            db.execute(
                "INSERT INTO nodes VALUES (?1,'Send',?2,'method',?3,1,1)",
                rusqlite::params![100 + i, format!("Other{i}Cart::Send"), file],
            )?;
        }
        put(&db, root, "z.cs", "void Send() {}")?;
        db.execute_batch(
            "INSERT INTO nodes VALUES (50,'Send','Shop::Cart::Send','method','z.cs',1,1)",
        )?;
        let r = explore(root, "Где Cart.Send?")?;
        assert!(
            r.starts_with("z.cs:1 Shop::Cart::Send") && !r.contains("Other"),
            "{r}"
        );
        Ok(())
    }

    #[test]
    fn task_search_reads_current_utf8_source_and_forgets_replaced_tokens()
    -> Result<(), crate::Failure> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let mut db = project(root)?;
        let file = "цена.py";
        let source = "# updated\ndef fetch_price():\n    return 'расчёт суммы заказа'";
        put(&db, root, file, source)?;
        let answer = explore(root, "\"суммы\" + заказа?")?;
        assert!(
            answer.contains("цена.py:3") && answer.contains("расчёт суммы"),
            "{answer}"
        );
        assert!(explore(root, "fetch price")?.contains("fetch_price"));
        assert!(explore(root, "*()\"")?.is_empty());
        let next = "# replacement";
        fs::write(root.join(file), next)?;
        assert!(explore(root, "суммы")?.is_empty());
        let tx = db.transaction()?;
        put(&tx, root, file, next)?;
        tx.commit()?;
        assert!(explore(root, "суммы")?.is_empty());
        assert!(explore(root, "replacement")?.contains("цена.py:1"));
        update(&db, file, None)?;
        assert!(explore(root, "replacement")?.is_empty());
        drop(db);
        let token = "расчёт суммы заказа".as_bytes();
        assert!(
            !fs::read(root.join(crate::DB))?
                .windows(token.len())
                .any(|s| s == token)
        );
        Ok(())
    }
}
