//! A closure is not a call edge unless the adapter identified its executor.
use super::*;

pub(super) fn bound(f: &Fact) -> Option<&Callback> {
    let c = f.callback.as_deref()?;
    (!c.id.is_empty() && matches!(c.kind.as_str(), "task_run" | "invoked_parameter")).then_some(c)
}

pub(super) fn current(site: &Callback, graph: &Snapshot) -> bool {
    site.kind == "task_run"
        || graph
            .files
            .get(site.invoke_file.as_str())
            .is_some_and(|entry| entry.sha == site.invoke_sha256)
}

#[derive(Serialize, Deserialize)]
pub(super) struct Gap {
    #[serde(default)]
    id: String,
    owner: String,
    line: u32,
    column: u32,
    calls: bool,
    state: bool,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    targets: BTreeSet<(String, u32, bool)>,
}

pub(super) fn gaps(card: &Card) -> Vec<Gap> {
    let mut gaps = BTreeMap::new();
    if card.analyzer != "Roslyn" {
        return Vec::new();
    }
    for f in &card.facts {
        let Some([line, column]) = f.closure else {
            continue;
        };
        if bound(f).is_some() {
            continue;
        }
        let gap = gaps.entry((line, column)).or_insert_with(|| {
            let owner = f
                .callback
                .as_ref()
                .map(|c| c.owner.clone())
                .or_else(|| {
                    card.symbols
                        .iter()
                        .filter(|s| {
                            matches!(s.kind.as_str(), "function" | "method" | "constructor")
                                && (s.line..=s.end).contains(&line)
                        })
                        .min_by_key(|s| s.end - s.line)
                        .map(|s| s.name.clone())
                })
                .unwrap_or_else(|| "<anonymous>".into());
            Gap {
                id: f
                    .callback
                    .as_ref()
                    .map(|c| c.id.clone())
                    .unwrap_or_default(),
                owner,
                line,
                column,
                calls: false,
                state: false,
                targets: BTreeSet::new(),
            }
        });
        gap.calls |= matches!(f.kind.as_str(), "call" | "unknown_call");
        gap.state |= matches!(f.kind.as_str(), "write" | "read" | "storage");
        if !f.target_file.is_empty() && f.target_line > 0 {
            gap.targets
                .insert((f.target_file.clone(), f.target_line, f.kind == "call"));
        }
    }
    gaps.into_values().collect()
}

pub(super) fn diagnose(
    report: &mut Report,
    file: &str,
    entry: &Entry,
    focus: Option<&routes::Method>,
    kind: &str,
) {
    // A legacy writer cannot prove the absence of callbacks. Restrict this
    // warning to the C# files touched by a call or state analysis.
    if entry.language == "csharp"
        && entry.callback_version != Some(crate::semantic::CALLBACK_VERSION)
    {
        const NOTE: &str =
            "Для анализа лямбд C# обновите Roslyn и перезапустите индексатор CodeWaymark.";
        report.incomplete = true;
        if !report.notes.iter().any(|s| s == NOTE) {
            report.notes.push(NOTE.into());
        }
    }
    for gap in &entry.callback_gaps {
        if (kind == "state" && !gap.state)
            || (matches!(
                kind,
                "call" | "dispatch" | "http" | "websocket" | "rpc" | "queue"
            ) && !gap.calls)
            || (kind == "dependency" && !gap.targets.iter().any(|(_, _, call)| !call))
            || focus.is_some_and(|m| !m.accepts(&gap.owner, gap.line))
        {
            continue;
        }
        emit(report, file, gap);
    }
}

// An incoming query must see the unresolved caller even outside the selected
// directory. Do not mark unrelated targets partial just because a lambda exists.
pub(super) fn incoming(
    report: &mut Report,
    file: &str,
    entry: &Entry,
    kind: &str,
    accepts: impl Fn(&str, u32) -> bool,
) {
    for gap in &entry.callback_gaps {
        if gap.targets.iter().any(|(target, line, call)| {
            (kind == "all" || *call == (kind == "call")) && accepts(target, *line)
        }) {
            emit(report, file, gap);
        }
    }
}

fn emit(report: &mut Report, file: &str, gap: &Gap) {
    report.incomplete = true;
    if report.callback_gaps.is_empty() {
        report
            .notes
            .push("Не установлено исполнение анонимной функции. Показаны до 8 мест.".into());
    }
    if report.callback_gaps.len() == 8 {
        return;
    }
    let mut item = json!({"kind":"unlinked_lambda","file":file,"line":gap.line,
            "column":gap.column,"owner":gap.owner});
    if !gap.id.is_empty() {
        item["id"] = json!(gap.id);
    }
    if !report.callback_gaps.contains(&item) {
        report.callback_gaps.push(item);
    }
}

// SQL coalesces identical dependencies on one line. Keep each proven lambda
// and any direct use, while suppressing dependencies found only in a deferred body.
type Dependency<'a> = (u32, &'a str, u32, &'a str, &'a str);

pub(super) fn dependencies(card: &Card) -> BTreeMap<Dependency<'_>, Vec<Option<&Callback>>> {
    let mut sites = BTreeMap::new();
    if card.analyzer != "Roslyn" || !card.facts.iter().any(|f| f.closure.is_some()) {
        return sites;
    }
    for f in &card.facts {
        let kind = match f.kind.as_str() {
            "read" => "reads",
            "write" => "writes",
            "event" | "references" => "references",
            "instantiates" => "instantiates",
            _ => continue,
        };
        let name = view::short(&f.name).rsplit('.').next().unwrap_or_default();
        let key = (f.line, f.target_file.as_str(), f.target_line, kind, name);
        let values = sites.entry(key).or_insert_with(Vec::new);
        let site = bound(f);
        if (f.closure.is_none() || site.is_some()) && !values.contains(&site) {
            values.push(site);
        }
    }
    sites
}
