use crate::flows::{digest, digest_hex, plain};
use rmcp::schemars;
use serde::Serialize;
use serde_json::Value;
use serde_json::json;
use std::{
    collections::{BTreeMap, BTreeSet, HashSet},
    fs,
    path::Path,
};

#[derive(Clone, Default, Serialize)]
pub(crate) struct IncompleteReasons {
    pub analysis: BTreeSet<String>,
    pub observations: BTreeSet<String>,
}

#[derive(Default)]
pub(crate) struct Report {
    pub rows: Vec<Row>,
    pub callback_gaps: Vec<Value>,
    pub incomplete: bool,
    pub readiness: Option<&'static str>,
    pub notes: Vec<String>,
    pub document: Option<String>,
    pub behavior: Option<IncompleteReasons>,
}

#[derive(Serialize, Debug, Clone)]
pub(crate) struct Location {
    pub file: String,
    pub line: u32,
}

// Keep fields in JSON key order. IDs hash the same bytes as json!(row).to_string().
#[derive(Serialize, Debug, Clone)]
pub(crate) struct Row {
    #[serde(skip_serializing_if = "Value::is_null")]
    pub data: Value,
    pub depth: u8,
    pub file: String,
    pub kind: String,
    pub label: String,
    pub line: u32,
    pub provenance: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub to: Option<Location>,
}

impl Row {
    pub fn new(
        kind: &str,
        file: &str,
        line: u32,
        label: String,
        provenance: &str,
        depth: u8,
    ) -> Self {
        Self {
            kind: kind.into(),
            file: file.into(),
            line,
            label,
            provenance: provenance.into(),
            depth,
            to: None,
            data: Value::Null,
        }
    }
    pub fn to(mut self, file: &str, line: u32) -> Self {
        self.to = Some(Location {
            file: file.into(),
            line,
        });
        self
    }
    pub fn data(mut self, data: Value) -> Self {
        self.data = data;
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn discovery_keeps_effect_priority_but_respects_focus() {
        let dir = tempfile::tempdir().unwrap();
        let mut report = Report::default();
        report.rows.push(Row::new(
            "scenario",
            "app.py",
            1,
            "persist".into(),
            "inferred",
            3,
        ));
        report.rows.push(Row::new(
            "scenario",
            "app.py",
            2,
            "local".into(),
            "inferred",
            0,
        ));
        let page = Report {
            rows: report.rows.clone(),
            ..Report::default()
        }
        .page(dir.path(), "discover", &Page::default(), None)
        .unwrap();
        assert_eq!(page["rows"][0]["label"], "persist");
        let options = Page {
            focus: Some("local".into()),
            ..Page::default()
        };
        assert_eq!(
            report.page(dir.path(), "discover", &options, None).unwrap()["rows"][0]["depth"],
            0
        );
    }
    #[test]
    fn row_bytes_and_page_keys_match_the_original_json_encoding() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let first = Row::new("call", "from.rs", 12, "a → b".into(), "indexed", 1)
            .to("to.rs", 2)
            .data(json!({"to":"b", "from":"a", "bindings":[["x", "y\n"]]}));
        let second = Row::new("module", "to.rs", 1, "other".into(), "indexed", 1);
        let mut ids = Vec::new();
        for row in [&first, &second] {
            let canonical = json!(row).to_string();
            assert_eq!(serde_json::to_string(row).unwrap(), canonical);
            ids.push(digest(canonical.as_bytes())[..20].to_owned());
        }
        let key = json!([root, "query", "", null, {"from.rs":null, "to.rs":null}, ids, false, []]);
        let expected = digest(key.to_string().as_bytes());
        let report = Report {
            rows: vec![first.clone(), first, second],
            ..Report::default()
        };
        let options = Page {
            page_size: Some(1),
            ..Page::default()
        };
        let page = report.page(root, "query", &options, None).unwrap();
        assert_eq!(page["total"], 2);
        assert_eq!(page["rows"][0]["id"], ids[0]);
        assert_eq!(page["snapshot"], &expected[..24]);
        assert_eq!(page["next_cursor"], format!("{}.1", &expected[..24]));
    }

    #[test]
    fn cursor_cannot_skip_a_row_after_reordering() {
        let dir = tempfile::tempdir().unwrap();
        let first = |order: [u32; 2], cursor: Option<String>| {
            let mut r = Report::default();
            for n in order {
                r.rows
                    .push(Row::new("call", "a.rs", n, "call".into(), "indexed", 1));
            }
            r.page(
                dir.path(),
                "x",
                &Page {
                    page_size: Some(1),
                    cursor,
                    ..Page::default()
                },
                None,
            )
        };
        let a = first([1, 2], None).unwrap();
        assert!(first([2, 1], Some(a["next_cursor"].as_str().unwrap().into())).is_err());
    }
    #[test]
    fn bounded_pages_rank_exact_sources_and_bind_cursors_to_live_files() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let src = root.join("x.ts");
        std::fs::write(&src, "a").unwrap();
        let page = |focus: &str, cursor: Option<String>, size: u32| {
            let mut r = Report::default();
            for (line, name, engine) in [
                (1, "store_log", "inferred"),
                (2, "load", "TypeScript"),
                (3, "store", "TypeScript"),
                (3, "store", "TypeScript"),
            ] {
                r.rows
                    .push(Row::new("argument", "x.ts", line, name.into(), engine, 1));
            }
            let options = Page {
                budget_tokens: Some(size),
                focus: Some(focus.into()),
                page_size: Some(1),
                cursor,
            };
            r.page(root, "query", &options, None)
        };
        let first = page("store", None, 200).unwrap();
        assert_eq!(first["rows"][0]["line"], 3);
        assert!(first.to_string().len() <= 600);
        assert_eq!(first["total"], 3);
        let cursor = first["next_cursor"].as_str().unwrap().to_string();
        let second = page("store", Some(cursor.clone()), 200).unwrap();
        assert_ne!(second["rows"][0]["id"], first["rows"][0]["id"]);
        assert!(page("load", Some(cursor.clone()), 200).is_err());
        assert!(page("store", None, 10).is_err());
        std::fs::write(src, "b").unwrap();
        assert!(page("store", Some(cursor), 200).is_err());
    }
}

#[derive(Default, Clone, serde::Serialize, serde::Deserialize, rmcp::schemars::JsonSchema)]
pub(crate) struct Page {
    /// Approximate response limit, three bytes per token. Defaults to 2000 (16000 for behavior_version=2).
    pub budget_tokens: Option<u32>,
    /// Prefer paths mentioning this symbol, file, test or flow step.
    pub focus: Option<String>,
    /// Request a ranked page of up to this many evidence records.
    pub page_size: Option<u32>,
    /// Resume the same query on the same evidence snapshot.
    pub cursor: Option<String>,
}

impl Report {
    pub fn page(
        self,
        root: &Path,
        query: &str,
        options: &Page,
        revision: Option<&str>,
    ) -> Result<Value, String> {
        self.page_verified(root, query, options, revision, &BTreeMap::new())
    }

    pub(crate) fn page_verified(
        mut self,
        root: &Path,
        query: &str,
        options: &Page,
        revision: Option<&str>,
        verified: &BTreeMap<&str, &str>,
    ) -> Result<Value, String> {
        // A decision and its ordered guards are one indivisible evidence row.
        let default_budget = if self.behavior.is_some() { 16000 } else { 2000 };
        let limit = options.budget_tokens.unwrap_or(default_budget) as usize * 3;
        let count = options.page_size.unwrap_or(100) as usize;
        if count == 0 {
            return Err("page_size должен быть положительным".into());
        }
        let focus = options.focus.as_deref().unwrap_or("").trim().to_lowercase();
        // A long entry method must not crowd every reachable call off page one.
        let scenario = self.rows.first().is_some_and(|r| r.kind == "entry");
        self.rows.sort_by_cached_key(|r| {
            let (relevance, inferred, depth) = r.rank(&focus);
            let terminal = scenario
                && !matches!(r.kind.as_str(), "entry" | "control_dependency")
                && r.to.is_none();
            (relevance, inferred, depth.max(u8::from(terminal)), terminal)
        });
        let mut files = BTreeMap::new();
        let mut seen = HashSet::with_capacity(self.rows.len());
        let mut items = Vec::with_capacity(self.rows.len());
        let mut ids = Vec::with_capacity(self.rows.len());
        let mut bytes = Vec::new();
        for row in &self.rows {
            for name in std::iter::once(&row.file).chain(row.to.iter().map(|t| &t.file)) {
                files.entry(name).or_insert_with(|| {
                    verified
                        .get(name.as_str())
                        .map(|s| (*s).to_owned())
                        .or_else(|| fingerprint(root, name))
                });
            }
            bytes.clear();
            serde_json::to_writer(&mut bytes, row).unwrap();
            let hash = digest_hex(&bytes);
            let id = hash.first_chunk::<20>().unwrap();
            if seen.insert(*id) {
                ids.push(str::from_utf8(id).unwrap().to_owned());
                items.push(row);
            }
        }
        bytes.clear();
        serde_json::to_writer(
            &mut bytes,
            &(
                root,
                query,
                focus,
                revision,
                files,
                &ids,
                self.incomplete,
                &self.notes,
            ),
        )
        .unwrap();
        if !self.callback_gaps.is_empty() {
            serde_json::to_writer(&mut bytes, &self.callback_gaps).unwrap();
        }
        let hash = digest(&bytes);
        let snapshot = &hash[..24];
        let start = match options.cursor.as_deref() {
            None => 0,
            Some(cursor) => cursor
                .split_once('.')
                .and_then(|(key, n)| {
                    n.parse::<usize>()
                        .ok()
                        .filter(|&v| key == snapshot && v > 0 && v < items.len())
                })
                .ok_or("Недействительный cursor или изменившийся снимок. Начните запрос заново.")?,
        };
        let mut response = json!({"version":1,"snapshot":snapshot,"revision":revision,
            "incomplete":self.incomplete,"notes":self.notes,"total":items.len(),
            "rows":[],"next_cursor":null});
        if let Some(state) = self.readiness {
            response["readiness"] = json!(state);
        }
        if !self.callback_gaps.is_empty() {
            response["semantic_coverage"] = json!("partial");
            response["callback_gaps"] = json!(self.callback_gaps);
        }
        if let Some(document) = self.document {
            response["document"] = json!(document);
        }
        if let Some(reasons) = self.behavior {
            response["behavior_version"] = json!(2);
            response["incomplete_reasons"] = json!(reasons);
        }
        let mut size = response.to_string().len();
        let mut end = start;
        let mut selected = Vec::new();
        for (row, id) in items.iter().zip(ids).skip(start).take(count) {
            let mut item = json!(row);
            item["id"] = Value::String(id);
            let next = end + 1;
            let mut extra = item.to_string().len() + usize::from(end != start);
            let cursor_size = if next == items.len() {
                0
            } else {
                snapshot.len() + 1 + next.to_string().len() - 2
            };
            if end == start
                && size + extra + cursor_size > limit
                && item["data"]["operations"].is_array()
            {
                item["data"].as_object_mut().unwrap().remove("operations");
                item["data"]["operations_omitted"] = json!(true);
                extra = item.to_string().len();
            }
            if size + extra + cursor_size > limit {
                break;
            }
            size += extra;
            end = next;
            selected.push(item);
        }
        if size > limit || (end == start && start < items.len()) {
            return Err(
                "Одно доказательство не помещается в budget_tokens. Увеличьте бюджет.".into(),
            );
        }
        if end < items.len() {
            response["next_cursor"] = json!(format!("{snapshot}.{end}"));
        }
        response["rows"] = Value::Array(selected);
        Ok(response)
    }
}

impl Row {
    fn rank(&self, focus: &str) -> (u8, bool, u8) {
        let relevance = if focus.is_empty() {
            0
        } else {
            let target = self.to.as_ref().map_or("", |t| t.file.as_str());
            let terms = format!("{} {} {}", self.label, self.file, target).to_lowercase();
            if terms
                .split(|c: char| !c.is_alphanumeric() && c != '_')
                .any(|s| s == focus)
            {
                0
            } else if terms.contains(focus) {
                1
            } else {
                2
            }
        };
        (
            relevance,
            matches!(self.provenance.as_str(), "inferred" | "heuristic"),
            // Discovery pre-ranks effects. A short local return should not
            // displace a more informative cross-file path on the first page.
            if self.kind == "scenario" {
                0
            } else {
                self.depth
            },
        )
    }
}

pub(crate) const MAX_HASH_BYTES: u64 = 2 * 1024 * 1024;

// Bind pagination to the actual files as well as coordinates. A body-only edit
// can leave every identifier and position in a report unchanged.
pub(crate) fn fingerprint(root: &Path, file: &str) -> Option<String> {
    #[cfg(test)]
    FINGERPRINT_READS.set(FINGERPRINT_READS.get() + 1);
    let path = root.join(file);
    if file.is_empty() || !plain(root, &path) {
        return None;
    }
    let meta = fs::metadata(&path).ok()?;
    if !meta.is_file() {
        return None;
    }
    if meta.len() > MAX_HASH_BYTES {
        return Some(format!("{}:{:?}", meta.len(), meta.modified().ok()?));
    }
    fs::read(path).ok().map(|b| digest(&b))
}

#[cfg(test)]
thread_local! {
    pub(crate) static FINGERPRINT_READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}
