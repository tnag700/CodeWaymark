//! Register each requested scenario once. The writer revisits registrations only
//! after publication, so readers and documents use the same graph.
use super::*;
use architecture::scenarios::{self, Document, ScenarioQuery};
use serde_json::Value;
#[path = "documents/binding.rs"]
mod binding;
#[cfg(test)]
#[path = "documents/execution_tests.rs"]
mod execution_tests;
#[path = "documents/publication.rs"]
mod publication;
use binding::Binding;
use publication::Generation;

pub(super) fn claim_owner(card: &Card, name: &str, line: u32) -> Option<String> {
    Binding::claim_owner(card, name, line)
}

#[test]
fn pending_registrations_retry_even_when_only_an_unrelated_file_publishes() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    fs::write(
        root.join("service.js"),
        "function send(){ api.callTool('job'); }\nfunction run(){}\napi.registerTool('job', run);",
    )?;
    let mut engine = index::Engine::open(root)?;
    engine.refresh(root, &Paths::new())?;
    let db = rusqlite::Connection::open(root.join(crate::DB))?;
    db.execute("INSERT INTO publishing VALUES(1)", [])?;
    let page = build(serde_json::from_value(serde_json::json!({
        "project_path":root,"file":"service.js","symbol":"send","include_inferred":true
    }))?)?;
    assert_eq!(page["incomplete"], true);
    db.execute("DELETE FROM publishing", [])?;
    fs::write(root.join("unrelated.py"), "def other(): pass\n")?;
    engine.refresh(root, &Paths::from(["unrelated.py".into()]))?;
    let registry = registry(root)?.1;
    let key = registry.documents.keys().next().unwrap();
    let doc: Value =
        serde_json::from_slice(&fs::read(root.join(DIR).join(format!("{key}.json")))?)?;
    assert_eq!(doc["incomplete"], false, "{doc}");
    assert!(
        doc["rows"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["kind"] == "tool"),
        "{doc}"
    );
    Ok(())
}

#[test]
fn requesting_a_page_between_edit_and_publication_keeps_the_dependency() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    fs::write(
        root.join("a.py"),
        "from b import fee\ndef pay(): return fee()\n",
    )?;
    fs::write(root.join("b.py"), "def fee(): return 10\n")?;
    let mut engine = index::Engine::open(root)?;
    engine.refresh(root, &Paths::new())?;
    let request = || {
        serde_json::from_value(
            serde_json::json!({"project_path":root,"file":"a.py","symbol":"pay"}),
        )
        .unwrap()
    };
    build(request())?;
    let doc = fs::read_dir(root.join(DIR))?
        .flatten()
        .map(|e| e.path())
        .find(|f| f.extension().is_some_and(|s| s == "md"))
        .unwrap();
    assert!(fs::read_to_string(&doc)?.contains("b.py"));
    fs::write(root.join("b.py"), "def fee(): return 11\n")?;
    assert_eq!(build(request())?["incomplete"], true);
    engine.refresh(root, &Paths::from(["b.py".into()]))?;
    assert!(fs::read_to_string(doc)?.contains("b.py"));
    Ok(())
}

const DIR: &str = ".codewaymark/scenarios";
const REGISTRY: &str = ".codewaymark/scenarios/registry.json";
pub(crate) const OUTLINE: &str = ".codewaymark/index.md";
const TITLE: &str = "# Сценарии проекта";
const SELECTED: &str = "\n<!-- selected scenarios -->\n";
const CONTENT: &str = "\n<!-- automatic scenarios -->\n";

pub(super) fn publish_outline(root: &Path, body: &str) -> Result<()> {
    let (_lock, registry) = registry(root)?;
    let (header, content) = body.split_once('\n').ok_or("Missing outline generation")?;
    registry.outline(
        &path(root, OUTLINE)?,
        &format!("{MARKER}\n{TITLE}\n\n{header}"),
        content,
    )
}

pub(crate) fn current_outline(root: &Path, generation: &str) -> Option<String> {
    use std::io::Read;
    let mut file = File::open(path(root, OUTLINE).ok()?).ok()?;
    let expected = format!("{MARKER}\n{TITLE}\n\nСнимок `{generation}`");
    let mut prefix = vec![0; expected.len()];
    file.read_exact(&mut prefix).ok()?;
    (prefix == expected.as_bytes()).then(|| OUTLINE.to_owned())
}

#[test]
fn newly_connected_result_refreshes_only_the_opted_in_document() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    fs::write(root.join("rates.py"), "def price():\n    return 3\n")?;
    let mut engine = index::Engine::open(root)?;
    engine.refresh(root, &Paths::new())?;
    for opt in [false, true] {
        build(serde_json::from_value(
            serde_json::json!({"project_path":root,"file":"rates.py","symbol":"price","include_outcomes":opt}),
        )?)?;
    }
    let read_docs = || -> Result<BTreeMap<bool, Vec<u8>>> {
        let registry: Registry = serde_json::from_slice(&fs::read(root.join(REGISTRY))?)?;
        registry
            .documents
            .into_iter()
            .map(|(id, s)| {
                Ok((
                    s.query.include_outcomes.unwrap_or(false),
                    fs::read(root.join(DIR).join(format!("{id}.json")))?,
                ))
            })
            .collect()
    };
    let before = read_docs()?;
    assert_eq!(before.len(), 2);
    fs::write(
        root.join("order.py"),
        "from rates import price\ndef buy():\n    total = price()\n",
    )?;
    engine.refresh(root, &Paths::from(["order.py".into()]))?;
    let after = read_docs()?;
    assert_eq!(before[&false], after[&false]);
    assert!(std::str::from_utf8(&after[&true])?.contains("total"));
    Ok(())
}

#[test]
fn incoming_only_change_keeps_scenario_bytes() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    fs::write(
        root.join("a.py"),
        "from b import fee\ndef pay(): return fee()\n",
    )?;
    fs::write(root.join("b.py"), "def fee(): return 10\n")?;
    let mut engine = index::Engine::open(root)?;
    engine.refresh(root, &Paths::new())?;
    build(serde_json::from_value(
        serde_json::json!({"project_path":root,"file":"b.py","symbol":"fee"}),
    )?)?;
    let before = fs::read(root.join(REGISTRY))?;
    fs::write(
        root.join("a.py"),
        "\nfrom b import fee\ndef pay(): return fee()\n",
    )?;
    let changed = engine.refresh(root, &Paths::from(["a.py".into()]))?;
    assert!(changed.contains("b.py"));
    assert!(
        fs::read(root.join(REGISTRY))? == before,
        "incoming caller moved but the scenario did not"
    );
    Ok(())
}

#[test]
fn manual_document_does_not_block_publication_of_other_scenarios() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    let source = root.join("buy.py");
    fs::write(&source, "def buy(): return 42\n")?;
    let mut engine = index::Engine::open(root)?;
    engine.refresh(root, &Paths::new())?;
    for depth in [1, 2] {
        build(serde_json::from_value(
            serde_json::json!({"project_path":root,"file":"buy.py","symbol":"buy","max_hops":depth}),
        )?)?;
    }
    let mut docs = fs::read_dir(root.join(DIR))?
        .flatten()
        .map(|e| e.path())
        .filter(|f| f.extension().is_some_and(|s| s == "md"))
        .collect::<Vec<_>>();
    docs.sort();
    fs::write(&docs[0], "manual edits")?;
    fs::write(source, "def save(): pass\ndef buy(): save()\n")?;
    engine.refresh(root, &Paths::from(["buy.py".into()]))?;
    assert_eq!(fs::read_to_string(&docs[0])?, "manual edits");
    assert!(fs::read_to_string(&docs[1])?.contains("save"));
    Ok(())
}

#[derive(Clone, Serialize, Deserialize)]
struct Spec {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    history: Option<observed::history::Selection>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    expires_at: Option<i64>,
    query: ScenarioQuery,
    cards: BTreeMap<String, Option<String>>,
    transfers: Option<String>,
    stale: bool,
    #[serde(default)]
    binding: Option<Binding>,
    #[serde(default)]
    active: Option<Generation>,
    #[serde(default)]
    pending: bool,
}

#[derive(Default, Serialize, Deserialize)]
struct Registry {
    documents: BTreeMap<String, Spec>,
    reverse: BTreeMap<String, Paths>,
}

impl Registry {
    fn outline(&self, file: &Path, header: &str, body: &str) -> Result<()> {
        use std::fmt::Write as _;
        if !owned_markdown(file) {
            return Err("Unowned project outline".into());
        }
        let mut page = format!("{header}{SELECTED}");
        if !self.documents.is_empty() {
            page.push_str("\n## Выбранные сценарии\n\n");
            for (id, spec) in &self.documents {
                if id.len() != 32 || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
                    continue;
                }
                let name = display(&spec.query.symbol);
                let mut file = format!("`{}`", display(&spec.query.file));
                if spec.query.behavior_version == Some(2) {
                    file.push_str(" · формат 2");
                }
                if let Some(action) = &spec.query.action {
                    file.push_str(&format!(" · действие `{}`", display(&action.name)));
                }
                if spec.pending || spec.active.is_none() {
                    let _ = writeln!(page, "- `{name}` · {file} · ожидает обновления");
                } else {
                    let state = if spec.stale { " · устарел" } else { "" };
                    let _ = writeln!(page, "- [`{name}`](scenarios/{id}.md) · {file}{state}");
                }
            }
        }
        page.push_str(CONTENT);
        page.push_str(body);
        publish(file, page.as_bytes())
    }

    fn reindex(&mut self) {
        self.reverse.clear();
        for (key, spec) in &self.documents {
            for file in spec.cards.keys().chain([&spec.query.file]) {
                self.reverse
                    .entry(file.clone())
                    .or_default()
                    .insert(key.clone());
            }
        }
    }

    fn save(&mut self, root: &Path) -> Result<()> {
        self.reindex();
        publish(&path(root, REGISTRY)?, &serde_json::to_vec(self)?)?;
        // A newly selected scenario can arrive without a source edit. The
        // registry lock also serializes this header with the writer's mirror.
        if let Ok(file) = path(root, OUTLINE)
            && let Ok(old) = fs::read_to_string(&file)
            && let Some((header, rest)) = old.split_once(SELECTED)
            && let Some((_, body)) = rest.split_once(CONTENT)
            && let Err(error) = self.outline(&file, header, body)
        {
            eprintln!("CodeWaymark: selected scenarios not mirrored: {error}");
        }
        Ok(())
    }

    fn affected(&self, touched: &Paths, first: bool) -> Paths {
        if first {
            return self.documents.keys().cloned().collect();
        }
        touched
            .iter()
            .filter_map(|file| self.reverse.get(file))
            .flatten()
            .cloned()
            .collect()
    }
}

fn path(root: &Path, file: &str) -> Result<PathBuf> {
    let output = root.join(file);
    if !plain(root, &output) {
        return Err("Unsafe scenario path".into());
    }
    Ok(output)
}

fn registry(root: &Path) -> Result<(File, Registry)> {
    let lock = open_lock(root, ".scenarios.lock")?;
    lock.lock()?;
    let file = path(root, REGISTRY)?;
    let specs = if file.try_exists()? {
        let bytes = fs::read(file)?;
        if let Ok(current) = serde_json::from_slice::<Registry>(&bytes) {
            current
        } else {
            let mut legacy = Registry {
                documents: serde_json::from_slice(&bytes)?,
                ..Registry::default()
            };
            legacy.reindex();
            legacy
        }
    } else {
        Registry::default()
    };
    Ok((lock, specs))
}

pub(super) fn invalidate_history(root: &Path) -> Result<File> {
    let (guard, mut registry) = registry(root)?;
    let mut dirty = false;
    for spec in registry
        .documents
        .values_mut()
        .filter(|s| s.expires_at.is_some())
    {
        spec.pending = true;
        dirty = true;
    }
    if dirty {
        registry.save(root)?;
    }
    Ok(guard)
}

fn transfers(q: &ScenarioQuery, files: &Paths) -> Result<Option<String>> {
    if q.include_inferred == Some(true) || q.include_outcomes == Some(true) {
        let key = scenarios::inferred_key(q, files)?;
        // Refresh pre-rule documents once without changing their public paths.
        Ok(Some(if q.include_outcomes == Some(true) {
            format!("rules-v3:{key}")
        } else {
            key
        }))
    } else {
        Ok(None)
    }
}

fn display(value: &str) -> String {
    value
        .replace(['\r', '\n', '`'], " ")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn content(q: &ScenarioQuery, rows: &[Value], partial: bool, stale: bool) -> String {
    use std::fmt::Write;
    let mut md = format!(
        "{MARKER}\n# Сценарий `{}`\n\nВход в `{}`. Глубина до {} переходов.\n\n",
        display(&q.symbol),
        display(&q.file),
        q.max_hops.unwrap_or(3)
    );
    if stale {
        md.push_str("Устарел. Проверьте точку входа и заново выполните build_flow.\n");
        return md;
    }
    if partial {
        md.push_str("Сценарий неполный. Проверьте пробелы в шагах, ограничения обхода и свежесть индекса.\n\n");
    }
    md.push_str("Статический анализ. Глубина считается от входа. У каждого шага указано основание. Гипотезы отмечены `inferred`.\n\n");
    for row in rows
        .iter()
        .filter(|row| row["kind"] == "control_dependency")
    {
        let data = &row["data"];
        let _ = writeln!(
            md,
            "## Причина действия\n\n{}\n",
            display(row["label"].as_str().unwrap_or_default())
        );
        if let Some(id) = data["control_dependency_id"].as_str() {
            for step in data["required_before"].as_array().into_iter().flatten() {
                let _ = writeln!(
                    md,
                    "До проверки требуется `{}` = `{}`.\n",
                    display(step["text"].as_str().unwrap_or_default()),
                    step["value"]
                );
            }
            let _ = writeln!(
                md,
                "Основание `{id}`. Анализ предполагает нормальное выполнение операций на пути.\n"
            );
        }
        let source = &data["source"];
        if source["status"] == "ok" {
            let _ = writeln!(
                md,
                "Ключ `{}`, множество `{}`, источник `{}`, операции `{}`.\n",
                display(source["key"].as_str().unwrap_or_default()),
                display(source["receiver"].as_str().unwrap_or_default()),
                display(source["source"].as_str().unwrap_or_default()),
                display(&source["steps"].to_string())
            );
        } else if source["status"] == "semantic_gap" {
            let _ = writeln!(
                md,
                "Происхождение данных не установлено (`{}`).\n",
                display(source["reason"].as_str().unwrap_or_default())
            );
        }
        if data["partial_compilation"] == true {
            let _ = writeln!(
                md,
                "Частичная компиляция. Ошибок вне метода — {}.\n",
                data["diagnostics"]["other_errors"]
            );
        }
    }
    if q.include_outcomes == Some(true) {
        md.push_str("## При каких условиях и что произойдёт\n\nДля каждого метода действует первое подходящее условие. Показаны выражения из кода.\n");
        for row in rows
            .iter()
            .filter(|r| r["kind"] == "rule" || r["kind"] == "decision")
        {
            let data = &row["data"];
            let rule = &data["rule"];
            let _ = writeln!(
                md,
                "\n### `{}` · `{}:{}` · `{}`\n",
                display(data["from"].as_str().unwrap_or_default()),
                display(row["file"].as_str().unwrap_or_default()),
                row["line"],
                display(row["provenance"].as_str().unwrap_or_default())
            );
            if row["kind"] == "decision" {
                append_decision(&mut md, data);
                continue;
            }
            for branch in rule["branches"].as_array().into_iter().flatten() {
                let _ = writeln!(
                    md,
                    "- Если `{}` (стр. {}), вернуть `{}` (стр. {}).",
                    branch["condition"].as_str().unwrap_or_default(),
                    branch["line"],
                    branch["then"]["value"].as_str().unwrap_or_default(),
                    branch["then"]["line"]
                );
            }
            let fallback = &rule["otherwise"];
            let _ = writeln!(
                md,
                "- Иначе вернуть `{}` (стр. {}).",
                fallback["value"].as_str().unwrap_or_default(),
                fallback["line"]
            );
        }
        md.push_str("\n## Шаги сценария\n\n");
    }
    for row in rows {
        let field = |k: &str| display(row[k].as_str().unwrap_or_default());
        let target = row["to"]["file"]
            .as_str()
            .map(|s| format!(" → `{}:{}`", display(s), row["to"]["line"]))
            .unwrap_or_default();
        let _ = writeln!(
            md,
            "- {} · `{}` · `{}` · `{}:{}`{target} · `{}`",
            row["depth"],
            field("kind"),
            field("label"),
            field("file"),
            row["line"],
            field("provenance")
        );
    }
    md
}

fn append_decision(md: &mut String, data: &Value) {
    use std::fmt::Write;
    for branch in data["branches"].as_array().into_iter().flatten() {
        let condition = branch["condition"].as_str().unwrap_or_default();
        let action = &branch["action"];
        let _ = writeln!(
            md,
            "- Если `{condition}` (стр. {}), {} (стр. {}).",
            branch["line"],
            scenarios::action_text(action, true),
            action["line"]
        );
    }
    let tail = &data["tail"];
    let text = scenarios::tail_text(tail, true);
    if let Some(line) = tail["action"]["line"]
        .as_u64()
        .or_else(|| tail["line"].as_u64())
    {
        let _ = writeln!(md, "- Иначе {text} (стр. {line}).");
    } else {
        let _ = writeln!(md, "- Иначе {text}.");
    }
    if let Some(gaps) = data["gaps"].as_array().filter(|gaps| !gaps.is_empty()) {
        let names = gaps
            .iter()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>()
            .join(", ");
        let _ = writeln!(md, "\nПробелы анализа — `{names}`.");
    }
}

fn append_recovery(md: &mut String, stages: &Value) {
    use std::fmt::Write;
    let late = if stages[4]["late_probe"] == true {
        "позднюю запись получили"
    } else {
        "позднюю запись не наблюдали"
    };
    let _ = writeln!(
        md,
        "Клиент обнаружил разрыв связи с лидером и автоматически переподключился с узла {} к узлу {}. Пробная публикация без кворума осталась без подтверждения. Кворум восстановлен, {late}. После подключения третьего узла новая доставка подтверждена.",
        stages[0]["node"], stages[1]["node"],
    );
    md.push_str(
        "\n| Остановка | Строка | Этап | Лидер | Узел клиента | Соединение № | Результат |\n",
    );
    md.push_str("|---:|---:|---|---:|---:|---:|---|\n");
    for stage in stages.as_array().into_iter().flatten() {
        let phase = match stage["phase"].as_str() {
            Some("baseline") => "До сбоя",
            Some("partition") => "Разделение сети",
            Some("no_quorum") => "Без большинства",
            Some("recovered") => "Кворум восстановлен",
            Some("rejoined") => "Все узлы в сети",
            _ => continue,
        };
        let leader = stage["leader"]
            .as_u64()
            .map_or_else(|| "—".into(), |n| n.to_string());
        let _ = writeln!(
            md,
            "| {} | {} | {phase} | {leader} | {} | {} | `{}` |",
            stage["stop"],
            stage["line"],
            stage["node"],
            stage["generation"],
            stage["outcome"].as_str().unwrap_or_default()
        );
    }
}

fn append_redelivery(md: &mut String, data: &Value) {
    use std::fmt::Write;
    let _ = writeln!(
        md,
        "второй сеанс `{}`.\n\nВ опыте участвовали два процесса. Первый завершили после фиксации транзакции до подтверждения сообщения. После отказа виртуального хоста лидера произошла повторная доставка. Второй процесс распознал дубликат и подтвердил сообщение. Итог — один зафиксированный эффект в SQLite.",
        data["retry_scope"].as_str().unwrap_or_default()
    );
    md.push_str("\n| Процесс | Остановка | Строка | Этап | Активные узлы | Лидер | Эффектов в SQLite | Подтверждено |\n");
    md.push_str("|---:|---:|---:|---|---|---:|---:|---|\n");
    for stage in data["stages"].as_array().into_iter().flatten() {
        let (process, phase) = match stage["phase"].as_str() {
            Some("committed") => (1, "Транзакция зафиксирована"),
            Some("duplicate") => (2, "Дубликат пропущен"),
            Some("acknowledged") => (2, "Доставка подтверждена"),
            _ => continue,
        };
        let ack = if stage["acknowledged"] == true {
            "да"
        } else {
            "нет"
        };
        let _ = writeln!(
            md,
            "| {process} | {} | {} | {phase} | {} | {} | {} | {ack} |",
            stage["stop"], stage["line"], stage["live"], stage["leader"], stage["effects"]
        );
    }
}

const QUEUE_EVIDENCE: &str = "Для подтверждения доставки нужны остановки у отправителя и получателя и квитанции с одинаковыми идентификаторами очереди и сообщения.\n";

fn append_observations(md: &mut String, runs: &[Value]) {
    let (gaps, hits): (Vec<_>, Vec<_>) = runs
        .iter()
        .partition(|run| run["kind"] == "observation_gap");
    if !hits.is_empty() {
        append_hits(md, &hits);
    }
    if !gaps.is_empty() {
        md.push_str("\n## Неподтверждённые наблюдения\n");
        if hits.is_empty() && gaps[0]["data"]["target"] == "queue" {
            md.push('\n');
            md.push_str(QUEUE_EVIDENCE);
        }
        observation_rows(md, &gaps);
    }
}

fn append_hits(md: &mut String, runs: &[&Value]) {
    md.push_str("\n## Видели в запуске\n\nНаблюдения относятся только к указанным тестам. ");
    match runs.first().and_then(|run| run["data"]["target"].as_str()) {
        Some("redelivery") => md.push_str("Доверенный экспортёр проверяет отказ виртуального хоста и состояние базы. Этот опыт не гарантирует однократное применение произвольных операций.\n"),
        Some("recovery") => md.push_str("Для проверки восстановления нужны пять остановок одного процесса с данными о кластере и операциях приложения.\n"),
        Some("queue") => md.push_str(QUEUE_EVIDENCE),
        _ if runs.first().is_some_and(|r|r["data"]["basis"]=="site_reached") => md.push_str(
            "Остановка подтверждает позицию инструкции возврата. Результат её выполнения не измерялся.\n",
        ),
        _ => md.push_str(
            "Остановка на строке возврата показывает выбранную ветвь. Значение взято из кода.\n",
        ),
    }
    observation_rows(md, runs);
}

fn observation_rows(md: &mut String, runs: &[&Value]) {
    use std::fmt::Write;
    for run in runs {
        let data = &run["data"];
        if run["kind"] == "observation_gap"
            && data["target"] == "queue"
            && data.get("scope").is_none()
        {
            let _ = writeln!(
                md,
                "\n- Данные очереди · доставка не подтверждена ({}).",
                display(run["label"].as_str().unwrap_or_default())
            );
            continue;
        }
        let build = data["build"]
            .as_str()
            .map_or_else(|| "не совпадает".to_owned(), |id| format!("`{id}`"));
        let _ = write!(
            md,
            "\n- Запуск `{}` · сборка {build} · ревизия `{}` · ",
            data["scope"].as_str().unwrap_or_default(),
            data["revision"].as_str().unwrap_or_default()
        );
        let label = display(run["label"].as_str().unwrap_or_default());
        if data["otlp"]["contract"] == "redis.v1" {
            let _ = write!(
                md,
                "OTLP · попытка `{}` · связь `{}` → `{}` · ",
                data["otlp"]["attempt"].as_str().unwrap_or_default(),
                data["otlp"]["from_span"].as_str().unwrap_or_default(),
                data["otlp"]["to_span"].as_str().unwrap_or_default()
            );
        }
        if let Some(project) = data["project"].as_str() {
            let _ = write!(md, "проект `{}` · ", display(project));
        }
        if let Some(stop) = data["stop"].as_u64() {
            let _ = write!(md, "остановка №{stop} · ");
        }
        let broker = match data["broker"].as_str() {
            Some("nats_jetstream") => Some("NATS JetStream"),
            Some("rabbitmq_quorum") => Some("RabbitMQ quorum queue"),
            _ => None,
        };
        if data["target"] == "redelivery" {
            let _ = write!(md, "{} · ", broker.unwrap_or_default());
            if run["kind"] != "observed_redelivery" {
                let _ = writeln!(md, "повторная доставка не подтверждена ({label}).");
                continue;
            }
            append_redelivery(md, data);
        } else if data["target"] == "recovery" {
            let _ = write!(md, "{} · ", broker.unwrap_or_default());
            if run["kind"] != "observed_recovery" {
                let _ = writeln!(md, "восстановление не подтверждено ({label}).");
                continue;
            }
            append_recovery(md, &data["stages"]);
        } else if run["kind"] == "observed_queue" {
            let phase = match data["failover"].as_str() {
                Some("before") => Some("доставка до смены лидера"),
                Some("across") => Some("отправлено до смены лидера, получено после"),
                Some("after") => Some("доставка после смены лидера"),
                _ => None,
            };
            if let (Some(broker), Some(phase)) = (broker, phase) {
                let _ = write!(md, "{broker} · {phase} · ");
            }
            if let (Some(receiver), Some(consumer)) =
                (data["receiver_scope"].as_str(), data["consumer"].as_str())
            {
                let _ = write!(
                    md,
                    "получатель `{consumer}` в сеансе `{receiver}` · подтверждение брокера получено · "
                );
            }
            let _ = writeln!(
                md,
                "доставка `{}` · `{label}` · `{}:{}` → `{}:{}` (остановка №{}) · тест прошёл.",
                data["correlation"].as_str().unwrap_or_default(),
                display(run["file"].as_str().unwrap_or_default()),
                run["line"],
                display(run["to"]["file"].as_str().unwrap_or_default()),
                run["to"]["line"],
                data["receive_stop"]
            );
        } else if data["target"] == "queue" {
            let _ = writeln!(md, "доставка не подтверждена ({label}).");
        } else if run["kind"] == "observed_outcome" {
            let arm = data["guard"]
                .as_u64()
                .map_or_else(|| "иначе".to_owned(), |i| format!("условие {i}"));
            let _ = writeln!(
                md,
                "`{}:{}` · {arm} · `{label}` · тест прошёл.",
                display(run["file"].as_str().unwrap_or_default()),
                run["line"]
            );
            if data["basis"] == "site_reached" {
                md.push_str("  Отладчик достиг инструкции. Брокер и хранилище не измерялись.\n");
            }
        } else {
            let _ = writeln!(md, "ветвь не подтверждена ({label}).");
        }
    }
}

fn write_doc(
    root: &Path,
    key: &str,
    spec: &mut Spec,
    data: Option<Document>,
    index: &architecture::Index,
) -> Result<()> {
    spec.stale = data.is_none();
    let Document {
        history,
        rows,
        mut files,
        incomplete: partial,
        pending,
        reasons,
    } = data.unwrap_or_else(|| {
        let mut stale = Document {
            files: spec.cards.keys().cloned().collect(),
            incomplete: true,
            ..Document::default()
        };
        stale.reasons.analysis.insert("stale_binding".into());
        stale
    });
    files.insert(spec.query.file.clone());
    // During publication there may be no skipped files, yet the graph
    // omitted registrations. Never stamp that document with a complete key.
    spec.transfers = if pending.registrations {
        None
    } else {
        transfers(&spec.query, &files)?
    };
    spec.cards = files
        .into_iter()
        .map(|f| {
            let h = index.scenario_stamp(&f);
            (f, h)
        })
        .collect();
    // A query during a save must be revisited when its skipped sources publish.
    for file in pending.files {
        spec.cards.insert(file, Some(String::new()));
    }
    let (observations, rows): (Vec<_>, Vec<_>) = rows.into_iter().partition(|r| {
        matches!(
            r["kind"].as_str(),
            Some(
                "observed_outcome"
                    | "observed_queue"
                    | "observed_recovery"
                    | "observed_redelivery"
                    | "observation_gap"
            )
        )
    });
    spec.expires_at = observations
        .iter()
        .filter_map(|row| row["data"]["expires_at"].as_i64())
        .min();
    let mut body = content(&spec.query, &rows, partial, spec.stale);
    let mut output =
        serde_json::json!({"rows":rows,"incomplete":partial,"stale":spec.stale,"cards":spec.cards});
    if spec.query.behavior_version == Some(2) {
        output["behavior_version"] = Value::from(2);
        output["incomplete_reasons"] = serde_json::to_value(reasons)?;
    }
    if !observations.is_empty() {
        append_observations(&mut body, &observations);
        output["observations"] = Value::Array(observations);
    }
    if spec.stale {
        let lines = binding::candidates(&spec.query);
        let reason = match lines.len() {
            0 => "Точка входа не найдена в актуальной карточке.",
            1 => "Не удалось подтвердить прежнее объявление.",
            _ => "Нет однозначного соответствия прежнему объявлению.",
        };
        body.push_str(&format!("\n{reason} Строки кандидатов — {lines:?}.\n"));
        output["reason"] = Value::from(reason);
        output["candidates"] = serde_json::json!(lines);
    }
    // Pending paths were explicitly omitted from the walk. Published facts
    // must still describe the bytes on disk, even before the next index event.
    if spec.cards.iter().any(|(file, stamp)| {
        stamp.as_deref() != Some("") && !index.scenario_source_current(root, file)
    }) {
        return Err("Исходники изменились во время обхода.".into());
    }
    let bytes = serde_json::to_vec(&output)?;
    if let Some(prepared) = &spec.query.prepared {
        if index.generation.as_ref() != Some(&prepared.generation)
            || view::current(root, &spec.query.file)
                .is_none_or(|card| card.sha256 != prepared.row.data["sha256"])
        {
            return Err("Исходник действия устарел.".into());
        }
        if let Some(expected) = prepared.row.data["inputs_sha256"].as_str()
            && expected != digest(&serde_json::to_vec(&index::roslyn_inputs(root)?)?)
        {
            return Err("Состав компиляции изменился перед публикацией.".into());
        }
    }
    // A failed publication remains pending. Its retry can recover the committed
    // facts without reopening the caller's export.
    if let Some(batch) = history {
        batch.commit()?;
    }
    let next = publication::write(root, key, spec.active.as_ref(), body.as_bytes(), &bytes)?;
    if index.generation != architecture::Index::load(root)?.generation {
        return Err("Индекс изменился во время публикации.".into());
    }
    spec.active = Some(next);
    spec.pending = false;
    Ok(())
}

fn options(q: &ScenarioQuery) -> Vec<Value> {
    // Keep the four-element byte sequence used by saved alpha.10 bindings.
    let mut options = vec![
        Value::from(q.max_hops.unwrap_or(3)),
        Value::from(q.include_tests.unwrap_or(false)),
        Value::from(q.include_inferred.unwrap_or(false)),
        Value::from(q.include_outcomes.unwrap_or(false)),
    ];
    if q.behavior_version == Some(2) {
        options.push(Value::from(2));
    }
    if let Some(action) = &q.action {
        options.push(serde_json::json!([
            action.name,
            action.line,
            action.column,
            action.enabled.unwrap_or(true)
        ]));
    }
    options
}

fn migrate(spec: &mut Spec, index: &architecture::Index) {
    // A previous line alone cannot identify a declaration after an edit.
    if spec.binding.is_none()
        && !spec.stale
        && spec.cards.get(&spec.query.file).is_some_and(|stamp| {
            stamp.is_some() && *stamp == index.scenario_stamp(&spec.query.file)
        })
    {
        spec.binding = Binding::select(&spec.query);
    }
}

pub(crate) fn build(mut q: ScenarioQuery) -> Result<Value> {
    let root = q.project_path.clone();
    q.file = q.file.replace('\\', "/");
    q.validate()?;
    // Never wait on the writer while holding its scenario registry lock.
    q.prepared = actions::prepare(&q, &mut |method| actions::request(&root, method))?;
    let (_lock, mut registry) = registry(&root)?;
    let index = architecture::Index::load(&root)?;
    let binding = Binding::select(&q)
        .ok_or("Укажите единственное объявление. Проверьте имя, сигнатуру и line.")?;
    let mut key = digest(&serde_json::to_vec(&(&binding, options(&q)))?)[..32].to_owned();
    for (id, spec) in &mut registry.documents {
        if spec.query.file != q.file || options(&spec.query) != options(&q) {
            continue;
        }
        spec.query.project_path = root.clone();
        migrate(spec, &index);
        if spec.binding.as_ref() == Some(&binding) {
            key = id.clone();
            break;
        }
    }
    let mut selection = registry
        .documents
        .get(&key)
        .and_then(|spec| spec.history.clone());
    let (mut page, doc) =
        scenarios::scenario(&q, Some(format!("{DIR}/{key}.md")), selection.as_ref())?;
    // A second process can read the index but cannot query its Roslyn
    // worker. A transient transport gap must not replace the owner's proof.
    if let Some(action) = &q.prepared
        && matches!(
            action.row.data["reason"].as_str(),
            Some(
                "owner_unavailable" | "owner_timeout" | "adapter_out_of_sync" | "snapshot_changed"
            )
        )
    {
        page["document"] = Value::Null;
        return Ok(page);
    }
    if doc.history.is_some() {
        selection = q.observations.as_ref().map(|request| request.selection());
    }
    q.observations = None;
    // As with observations, the editor's optimistic check applies only
    // to the current request. The watcher follows subsequent saves.
    if let Some(action) = &mut q.action {
        action.sha256 = None;
    }
    q.page = crate::Page::default();
    if index.generation != architecture::Index::load(&root)?.generation
        || Binding::select(&q).as_ref() != Some(&binding)
    {
        return Err("Индекс изменился во время обхода. Повторите запрос.".into());
    }
    let spec = registry
        .documents
        .entry(key.clone())
        .or_insert_with(|| Spec {
            history: None,
            expires_at: None,
            query: q.clone(),
            cards: BTreeMap::new(),
            transfers: None,
            stale: false,
            binding: Some(binding),
            active: None,
            pending: true,
        });
    spec.history = selection;
    spec.query = q;
    spec.pending = true;
    registry.save(&root)?;
    let spec = registry.documents.get_mut(&key).unwrap();
    write_doc(&root, &key, spec, Some(doc), &index)?;
    registry.save(&root)?;
    Ok(page)
}

fn rebuild(root: &Path, key: &str, spec: &mut Spec, index: &architecture::Index) -> Result<()> {
    spec.query.project_path = root.to_owned();
    migrate(spec, index);
    let line = spec.binding.as_ref().and_then(|b| b.resolve(&spec.query));
    let doc = if let Some(line) = line {
        spec.query.line = Some(line);
        Some(scenarios::scenario(&spec.query, None, spec.history.as_ref())?.1)
    } else {
        None
    };
    write_doc(root, key, spec, doc, index)
}

pub(super) fn refresh(
    root: &Path,
    touched: &Paths,
    first: bool,
    index: &architecture::Index,
    mut analyze: impl FnMut(&crate::semantic::Method) -> Result<Value>,
) -> Result<()> {
    if !root.join(REGISTRY).try_exists()? {
        return Ok(());
    }
    let (lock, mut registry) = registry(root)?;
    let affected = registry.affected(touched, first);
    let mut work = Paths::new();
    let now = observed::history::clock()?;
    for (key, spec) in &mut registry.documents {
        if spec.expires_at.is_some_and(|deadline| deadline <= now) {
            spec.pending = true;
        }
        if !first && touched.is_empty() && !spec.pending {
            continue;
        }
        spec.query.project_path = root.to_owned();
        let changed = affected.contains(key)
            && spec.cards.iter().any(|(file, stamp)| {
                (first || touched.contains(file)) && index.scenario_stamp(file) != *stamp
            });
        let repair = first
            && (spec.stale
                || spec
                    .active
                    .as_ref()
                    .is_some_and(|g| !publication::intact(root, key, g)));
        if spec.pending
            || spec.query.action.is_some()
                && (first
                    || touched
                        .iter()
                        .any(|f| crate::semantic::language(f) == Some("Roslyn")))
            || spec.active.is_none()
            || changed
            || repair
            || spec.transfers != transfers(&spec.query, &spec.cards.keys().cloned().collect())?
        {
            spec.pending = true;
            work.insert(key.clone());
        }
    }
    if work.is_empty() {
        return Ok(());
    }
    registry.save(root)?;
    let snapshot = architecture::Index::load(root)?;
    if work
        .iter()
        .any(|key| registry.documents[key].query.action.is_some())
    {
        // Release the registry while the owner talks to Roslyn. Another
        // reader may publish during this time. Reload before applying work.
        drop(lock);
        let mut prepared = BTreeMap::new();
        for key in &work {
            let spec = registry.documents.get_mut(key).unwrap();
            if spec.query.action.is_none() {
                continue;
            }
            migrate(spec, &snapshot);
            if let Some(line) = spec.binding.as_ref().and_then(|b| b.resolve(&spec.query)) {
                spec.query.line = Some(line);
                prepared.insert(key.clone(), actions::prepare(&spec.query, &mut analyze)?);
            }
        }
        let (_guard, mut current) = self::registry(root)?;
        for (key, result) in prepared {
            if let Some(spec) = current.documents.get_mut(&key) {
                spec.query.prepared = result;
            }
        }
        work.retain(|key| current.documents.get(key).is_some_and(|s| s.pending));
        return publish_pending(root, &mut current, work, &snapshot);
    }
    publish_pending(root, &mut registry, work, &snapshot)
}

fn publish_pending(
    root: &Path,
    registry: &mut Registry,
    work: Paths,
    snapshot: &architecture::Index,
) -> Result<()> {
    for key in work {
        let spec = registry.documents.get_mut(&key).unwrap();
        let mut next = spec.clone();
        match rebuild(root, &key, &mut next, snapshot) {
            Ok(()) => *spec = next,
            Err(error) => eprintln!("CodeWaymark: pending scenario {key}: {error}"),
        }
    }
    registry.save(root)
}

#[test]
fn rule30_rebuild_legacy_outcomes_on_reopen() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    fs::write(
        root.join("a.py"),
        "def check(n):\n    if n < 0: return False\n    return True",
    )?;
    let mut engine = index::Engine::open(root)?;
    engine.refresh(root, &Paths::new())?;
    let page = build(serde_json::from_value(
        serde_json::json!({"project_path":root,"file":"a.py","symbol":"check","include_outcomes":true}),
    )?)?;
    let path = root.join(page["document"].as_str().unwrap());
    let mut specs: Registry = serde_json::from_slice(&fs::read(root.join(REGISTRY))?)?;
    let spec = specs.documents.values_mut().next().unwrap();
    spec.transfers = Some(scenarios::inferred_key(
        &spec.query,
        &spec.cards.keys().cloned().collect(),
    )?);
    fs::write(root.join(REGISTRY), serde_json::to_vec(&specs)?)?;
    fs::write(&path, format!("{MARKER}\n# Сценарий `check`\n"))?;
    refresh(
        root,
        &Paths::new(),
        true,
        architecture::Index::load(root)?.as_ref(),
        |_| unreachable!(),
    )?;
    assert!(fs::read_to_string(path)?.contains("n < 0"));
    Ok(())
}

#[test]
fn semantics31_normal_end_links_the_closing_brace() {
    let data = serde_json::json!({"tail":{"kind":"normal_end","line":80}});
    let mut md = String::new();
    append_decision(&mut md, &data);
    assert!(
        md.contains("метод завершается без возвращаемого значения (стр. 80)"),
        "{md}"
    );
}

#[test]
fn lifecycle30_relocates_and_refuses_ambiguous_entry() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let file = root.join("check.py");
    let source = "def check(n):\n    if n < 0: return False\n    return True\n";
    fs::write(&file, source)?;
    let mut engine = index::Engine::open(root)?;
    engine.refresh(root, &Paths::new())?;
    let request = |line| {
        serde_json::from_value(serde_json::json!({"project_path":root,"file":"check.py","symbol":"check","line":line,"include_outcomes":true})).unwrap()
    };
    let initial = build(request(1))?;
    let md = root.join(initial["document"].as_str().unwrap());
    let saved = || -> Result<Value> {
        Ok(serde_json::from_slice(&fs::read(
            md.with_extension("json"),
        )?)?)
    };
    let dirty = Paths::from(["check.py".into()]);
    fs::write(&file, format!("\n{source}"))?;
    engine.refresh(root, &dirty)?;
    assert_eq!(saved()?["rows"][0]["line"], 2);
    assert_eq!(build(request(2))?["document"], initial["document"]);
    fs::write(&file, format!("\n{source}{source}"))?;
    engine.refresh(root, &dirty)?;
    assert_eq!(saved()?["stale"], true);
    assert_eq!(saved()?["candidates"], serde_json::json!([2, 5]));
    assert!(build(request(2)).is_err());
    fs::write(&file, format!("\n\n{source}"))?;
    engine.refresh(root, &dirty)?;
    assert_eq!(saved()?["rows"][0]["line"], 3);
    assert_eq!(build(request(3))?["document"], initial["document"]);
    Ok(())
}

#[test]
fn lifecycle30_retries_on_unrelated_edit_after_json_failure() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let source = root.join("shop.py");
    fs::write(&source, "def pay(): return 1\n")?;
    let mut engine = index::Engine::open(root)?;
    engine.refresh(root, &Paths::new())?;
    let page = build(serde_json::from_value(
        serde_json::json!({"project_path":root,"file":"shop.py","symbol":"pay"}),
    )?)?;
    let json = root
        .join(page["document"].as_str().unwrap())
        .with_extension("json");
    let old = fs::read(&json)?;
    let before = fs::read(json.with_extension("md"))?;
    fs::rename(&json, root.join("saved.bin"))?;
    fs::create_dir(&json)?;
    fs::write(&source, "\ndef pay(): return 1\n")?;
    engine.refresh(root, &Paths::from(["shop.py".into()]))?;
    assert_eq!(fs::read(json.with_extension("md"))?, before);
    fs::remove_dir(&json)?;
    fs::write(&json, &old)?;
    let state = registry(root)?.1;
    let (key, spec) = state.documents.iter().next().unwrap();
    assert!(spec.pending);
    let active = spec.active.as_ref().unwrap();
    let staged = root.join(format!("{DIR}/generations/{key}/{}.json", active.slot));
    assert_eq!(fs::read(staged)?, old);
    fs::write(root.join("other.py"), "x = 0")?;
    engine.refresh(root, &Paths::from(["other.py".into()]))?;
    let fresh: Value = serde_json::from_slice(&fs::read(&json)?)?;
    assert_eq!(fresh["rows"][0]["line"], 2);
    Ok(())
}

#[test]
fn lifecycle30_legacy_requires_same_snapshot_even_without_line() -> Result<()> {
    for changed in [false, true] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let file = root.join("shop.py");
        fs::write(&file, "class Old:\n    def pay(self): return 1\n")?;
        let mut engine = index::Engine::open(root)?;
        engine.refresh(root, &Paths::new())?;
        let request = || {
            serde_json::from_value(
                serde_json::json!({"project_path":root,"file":"shop.py","symbol":"pay"}),
            )
            .unwrap()
        };
        build(request())?;
        let mut saved = registry(root)?.1;
        let mut spec = saved.documents.pop_first().unwrap().1;
        spec.binding = None;
        spec.active = None;
        let key = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        fs::write(
            root.join(REGISTRY),
            serde_json::to_vec(&BTreeMap::from([(key, spec)]))?,
        )?;
        if changed {
            fs::write(&file, "class New:\n    def pay(self): return 2\n")?;
        }
        engine.refresh(root, &Paths::new())?;
        let state = registry(root)?.1;
        assert_eq!(state.documents[key].stale, changed);
        assert!(state.reverse["shop.py"].contains(key));
        let next = build(request())?;
        assert_eq!(next["document"] == format!("{DIR}/{key}.md"), !changed);
    }
    Ok(())
}

#[test]
fn lifecycle30_refuses_to_commit_when_source_changes_after_walk() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let file = root.join("shop.py");
    fs::write(&file, "def pay(): return 1\n")?;
    let mut engine = index::Engine::open(root)?;
    engine.refresh(root, &Paths::new())?;
    build(serde_json::from_value(
        serde_json::json!({"project_path":root,"file":"shop.py","symbol":"pay"}),
    )?)?;
    let mut state = registry(root)?.1;
    let (key, spec) = state.documents.iter_mut().next().unwrap();
    let snapshot = architecture::Index::load(root)?;
    let data = scenarios::document(&spec.query)?;
    fs::write(&file, "def pay(): return 2\n")?;
    assert!(write_doc(root, key, spec, Some(data), &snapshot).is_err());
    Ok(())
}

#[test]
fn lifecycle30_retries_when_registry_was_unavailable() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let file = root.join("shop.py");
    fs::write(&file, "def pay(): return 1\n")?;
    let mut engine = index::Engine::open(root)?;
    engine.refresh(root, &Paths::new())?;
    let page = build(serde_json::from_value(
        serde_json::json!({"project_path":root,"file":"shop.py","symbol":"pay"}),
    )?)?;
    let store = root.join(REGISTRY);
    let backup = root.join("saved.bin");
    fs::rename(&store, &backup)?;
    fs::create_dir(&store)?;
    fs::write(&file, "\ndef pay(): return 1\n")?;
    engine.refresh(root, &Paths::from(["shop.py".into()]))?;
    fs::remove_dir(&store)?;
    fs::rename(&backup, &store)?;
    fs::write(root.join("other.py"), "x=1")?;
    engine.refresh(root, &Paths::from(["other.py".into()]))?;
    let json = root
        .join(page["document"].as_str().unwrap())
        .with_extension("json");
    let doc: Value = serde_json::from_slice(&fs::read(json)?)?;
    assert_eq!(doc["rows"][0]["line"], 2);
    Ok(())
}
