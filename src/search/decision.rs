//! A navigation hint, never a new evidence edge. Follow at most one hop.
use super::{Connection, Failure, Hit, Sources, behavior::Matcher};
use std::cmp::Reverse;

// A line alone cannot distinguish overloads or nested calls with different
// targets. Group before filtering generated or unsupported destinations.
const CALLS: &str = "WITH sites AS (
    SELECT e.line, min(e.target) AS target, min(e.source) AS owner
    FROM nodes s JOIN edges e ON e.source=s.id
    WHERE s.file_path=?1 AND ?2 BETWEEN s.start_line AND s.end_line
      AND ((?3 IS NULL AND e.line=?2) OR s.id=?3)
      AND e.kind='calls' AND e.line BETWEEN s.start_line AND s.end_line
    GROUP BY e.line
    HAVING min(e.target)=max(e.target) AND min(e.source)=max(e.source) AND min(e.source)<>min(e.target)
)
SELECT min(sites.line),t.id,t.name,t.file_path,t.start_line,t.end_line,f.content_hash,sites.owner
FROM sites JOIN nodes t ON t.id=sites.target JOIN files f ON f.path=t.file_path
WHERE t.kind IN ('function','method','constructor') AND f.generated=0
  AND t.start_line>0 AND t.end_line BETWEEN t.start_line AND t.start_line+159
GROUP BY sites.owner,t.id ORDER BY min(sites.line) LIMIT 4";

struct Site {
    rank: usize,
    explicit: bool,
    line: usize,
    target: i64,
    name: String,
    file: String,
    start: usize,
    end: usize,
    hash: String,
}

pub(super) fn expand(
    db: &Connection,
    sources: &mut Sources,
    matcher: &Matcher,
    hits: &mut Vec<Hit>,
    named: usize,
) -> Result<(), Failure> {
    let mut calls = db.prepare(CALLS)?;
    let mut sites = Vec::new();
    for (rank, hit) in hits.iter().enumerate() {
        let mut rows = calls.query((&hit.file, hit.line as i64, hit.declaration))?;
        while let Some(row) = rows.next()? {
            let owner = row.get::<_, i64>(7)?;
            sites.push(Site {
                rank,
                explicit: hits[..named].iter().any(|h| h.declaration == Some(owner)),
                line: row.get::<_, u32>(0)? as usize,
                target: row.get(1)?,
                name: row.get(2)?,
                file: row.get(3)?,
                start: row.get::<_, u32>(4)? as usize,
                end: row.get::<_, u32>(5)? as usize,
                hash: row.get(6)?,
            });
        }
    }
    // Deduplicate after preferring the requested owner and the call that
    // matched in source, even if an earlier invocation has the same target.
    sites.sort_by_key(|s| (!s.explicit, hits[s.rank].declaration.is_some()));
    let mut seen = std::collections::HashSet::new();
    let mut best = None;
    for site in sites.into_iter().filter(|s| seen.insert(s.target)).take(4) {
        let Site {
            rank,
            explicit,
            line: site,
            name,
            file,
            start,
            end,
            hash,
            ..
        } = site;
        let caller = &hits[rank].file;
        let direct = hits[rank].declaration.is_none();
        let Some(source) = sources.get(&file, &hash) else {
            continue;
        };
        let body = source
            .lines()
            .take(end)
            .skip(start - 1)
            .collect::<Vec<_>>()
            .join("\n");
        if body.len() > 12 * 1024 {
            continue;
        }
        let Some((score, offset, hint)) = matcher.decision(&file, &name, &body) else {
            continue;
        };
        // A sole guard like check(n) can explain check(stock_limit). On a full
        // page require independent evidence for its file before evicting a hit.
        let corroborated = hits
            .iter()
            .enumerate()
            .any(|(i, h)| i != rank && h.file == file);
        if score == 0 && (!direct || (hits.len() == 5 && !corroborated)) {
            continue;
        }
        let priority = (explicit, score, Reverse(rank));
        if best.as_ref().is_none_or(|(key, _)| priority > *key) {
            let line = start + offset;
            let via = format!("  [decision? via {caller}:{site} → {name}]");
            best = Some((priority, (file, line, hint, via)));
        }
    }
    if let Some((_, (file, line, hint, via))) = best {
        if let Some(existing) = hits.iter_mut().find(|h| h.file == file && h.line == line) {
            if existing.declaration.is_none() {
                existing.text.push_str(&via);
            }
        } else {
            hits.insert(
                named.max(1),
                Hit {
                    text: format!("{file}:{line}: {hint}{via}"),
                    file,
                    line,
                    declaration: None,
                },
            );
        }
    }
    Ok(())
}
