use super::*;
use serde_json::json;

const SOURCE: &str = "def check(n):\n    if n <= 0:\n        return False\n    return True\n";
const TRACE: &str = "private-trace.jsonl";

#[test]
fn recovery_document_distinguishes_unconfirmed_publication_and_late_receipt() {
    for (broker, label, late, observed) in [
        (
            "nats_jetstream",
            "NATS JetStream",
            true,
            "позднюю запись получили",
        ),
        (
            "rabbitmq_quorum",
            "RabbitMQ quorum queue",
            false,
            "позднюю запись не наблюдали",
        ),
    ] {
        let stages: Vec<_> = [
            "baseline",
            "partition",
            "no_quorum",
            "recovered",
            "rejoined",
        ]
        .into_iter()
        .enumerate()
        .map(|(i, phase)| {
            let node = if i == 0 { 1 } else { 2 };
            json!({"phase":phase, "node":node, "leader":(i != 2).then_some(node),
                    "generation":node, "stop":i+1, "line":5+2*i, "late_probe":late && i == 4,
                    "outcome":if i == 2 {"timeout"} else {"ack"}})
        })
        .collect();
        let mut md = String::new();
        append_observations(
            &mut md,
            &[json!({"kind":"observed_recovery",
            "data":{"target":"recovery","broker":broker,"stages":stages}})],
        );
        for token in [
            label,
            "разрыв связи",
            "автоматически переподключился",
            "без кворума",
            "без подтверждения",
            "timeout",
            observed,
            "восстановлен",
        ] {
            assert!(md.contains(token), "{token} in {md}");
        }
        assert!(!md.contains("возврата") && !md.contains("потерян"));
    }
}

#[test]
fn recovery_document_does_not_claim_a_reconnect_without_complete_evidence() {
    let mut md = String::new();
    append_observations(
        &mut md,
        &[json!({"kind":"observation_gap","label":"нет остановок",
        "data":{"target":"recovery","broker":"rabbitmq_quorum"}})],
    );
    assert!(md.contains("восстановление не подтверждено"));
    assert!(md.contains("нет остановок"));
    assert!(!md.contains("переподключился") && !md.contains("ветвь"));
}

#[test]
fn queue_document_distinguishes_the_two_debug_sessions() {
    let mut md = String::new();
    append_observations(
        &mut md,
        &[json!({"kind":"observed_queue","label":"A → Q → B",
        "file":"x.cs","line":2,"to":{"file":"x.cs","line":5},
        "data":{"target":"queue","scope":"sender","receiver_scope":"reader",
        "broker":"nats_jetstream","failover":"across",
        "correlation":"pair","consumer":"worker","stop":4,"receive_stop":2,"acknowledged":true}})],
    );
    for token in [
        "sender",
        "reader",
        "worker",
        "pair",
        "№4",
        "№2",
        "подтверждение брокера",
        "NATS JetStream",
        "отправлено до смены лидера, получено после",
    ] {
        assert!(md.contains(token), "{token}");
    }
}

#[test]
fn queue_document_explains_receipts_even_when_the_link_is_missing() {
    let mut md = String::new();
    append_observations(
        &mut md,
        &[json!({"kind":"observation_gap","label":"нет связи",
        "data":{"target":"queue"}})],
    );
    assert!(md.contains("квитанции"));
    assert!(md.contains("доставка не подтверждена"));
    assert!(md.contains("## Неподтверждённые наблюдения"));
    assert!(!md.contains("## Видели в запуске"));
    assert!(!md.contains("возврата"));
}

fn run(number: u32, line: u32) -> Value {
    json!({
        "revision": digest(SOURCE.as_bytes()), "sessionId":format!("private-run-{number}"),
        "processId":number, "buildId": digest(b"build"), "testPassed":true,
        "stops":[{"stop":1,"reason":"breakpoint","requestedLine":line,"resolvedLine":line,
            "verified":true,"stackFrames":[{"line":line,"name":"private-frame",
                "variables":{"private-key":"private-value"},
                "source":{"path":"rules.py","sha256":digest(SOURCE.as_bytes())}}]}]
    })
}

fn query(root: &Path) -> Value {
    json!({"project_path":root,"file":"rules.py","symbol":"check","include_outcomes":true,
        "observations":{"trace_file":TRACE,"revision":digest(SOURCE.as_bytes()),
        "build_id":digest(b"build")}})
}

fn export(root: &Path, runs: &[Value]) -> Result<()> {
    let lines = runs
        .iter()
        .map(|r| json!({"codewaymarkObservations":r}).to_string())
        .collect::<Vec<_>>()
        .join("\n");
    fs::write(root.join(TRACE), lines)?;
    Ok(())
}

fn setup(root: &Path) -> Result<index::Engine> {
    fs::write(root.join("rules.py"), SOURCE)?;
    let mut engine = index::Engine::open(root)?;
    engine.refresh(root, &Paths::new())?;
    Ok(engine)
}

fn decision_runs(code: &str, mut runs: Vec<Value>) -> Result<(Value, String, Value)> {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    fs::write(root.join("rules.py"), code)?;
    let mut engine = index::Engine::open(root)?;
    engine.refresh(root, &Paths::new())?;
    let revision = digest(code.as_bytes());
    for run in &mut runs {
        run["revision"] = json!(revision);
        run["stops"][0]["stackFrames"][0]["source"]["sha256"] = json!(revision);
    }
    export(root, &runs)?;
    let mut args = query(root);
    args["behavior_version"] = json!(2);
    args["observations"]["revision"] = json!(revision);
    let page = build(serde_json::from_value(args)?)?;
    let path = root.join(page["document"].as_str().unwrap());
    let saved: Value = serde_json::from_slice(&fs::read(path.with_extension("json"))?)?;
    assert_eq!(page["incomplete_reasons"], saved["incomplete_reasons"]);
    assert_eq!(page["incomplete"], saved["incomplete"]);
    Ok((page, fs::read_to_string(path)?, saved))
}

#[test]
fn history34_rebuild_without_export_preserves_only_compatible_sites() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    let mut engine = setup(root)?;
    export(root, &[run(1, 3), run(2, 4)])?;
    let mut args = query(root);
    args["behavior_version"] = json!(2);
    let request = |q: &Value| build(serde_json::from_value(q.clone())?);
    let hits = |page: &Value| {
        page["rows"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|row| row["kind"] == "observed_outcome")
            .cloned()
            .collect::<Vec<_>>()
    };
    let original = request(&args)?;
    assert_eq!(hits(&original).len(), 2);
    let imported = args.clone();
    args.as_object_mut().unwrap().remove("observations");
    fs::remove_file(root.join(TRACE))?;
    let restored = request(&args)?;
    assert_eq!(hits(&restored).len(), 2);
    assert_eq!(hits(&restored), hits(&original));
    let db = root.join(".codewaymark/observations.db");
    assert!(db.is_file());
    assert!(!String::from_utf8_lossy(&fs::read(db)?).contains("private-"));
    export(root, &[run(1, 3), run(2, 4)])?;
    request(&imported)?;
    assert_eq!(hits(&request(&args)?).len(), 2);
    fs::write(root.join("rules.py"), SOURCE.replace("n <= 0", "n < 0"))?;
    engine.refresh(root, &Paths::from(["rules.py".into()]))?;
    assert!(hits(&request(&args)?).is_empty());
    let stale = request(&imported)?;
    assert!(hits(&stale).is_empty());
    assert!(
        stale["incomplete_reasons"]["observations"]
            .as_array()
            .is_some_and(|a| !a.is_empty())
    );
    assert!(
        !fs::read_to_string(root.join(stale["document"].as_str().unwrap()))?
            .contains("## Видели в запуске")
    );
    Ok(())
}

#[test]
fn history34_excludes_other_builds_and_quarantines_contradictory_test_receipts() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    let mut engine = setup(root)?;
    let mut args = query(root);
    args["behavior_version"] = json!(2);
    let mut plain = args.clone();
    plain.as_object_mut().unwrap().remove("observations");
    let request = |v: &Value| build(serde_json::from_value(v.clone())?);
    let mut event = run(1, 3);
    for build_id in [digest(b"build"), digest(b"other")] {
        event["buildId"] = json!(build_id);
        args["observations"]["build_id"] = json!(build_id);
        export(root, &[event.clone()])?;
        request(&args)?;
    }
    let restored = request(&plain)?;
    let mut hits = restored["rows"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|r| r["kind"] == "observed_outcome");
    assert_eq!(hits.next().unwrap()["data"]["build"], digest(b"other"));
    assert!(hits.next().is_none());
    event["testPassed"] = json!(false);
    export(root, &[event])?;
    let conflict = request(&args)?;
    for page in [conflict, request(&plain)?] {
        assert!(page["incomplete"].as_bool().unwrap());
        assert!(
            page["rows"]
                .as_array()
                .unwrap()
                .iter()
                .any(|r| r["kind"] == "observation_gap" && r["data"]["conflict"] == true)
        );
        assert!(
            !page["rows"]
                .as_array()
                .unwrap()
                .iter()
                .any(|r| r["kind"] == "observed_outcome")
        );
    }
    let clear: observed::history::HistoryQuery =
        serde_json::from_value(json!({"project_path":root,"operation":"clear"}))?;
    assert_eq!(clear.execute()?["deleted"], 2);
    engine.refresh_documents(root, &Paths::new(), false);
    let body = fs::read_to_string(root.join(restored["document"].as_str().unwrap()))?;
    assert!(!body.contains("## Видели в запуске") && !body.contains("конфликт наблюдений"));
    Ok(())
}

#[test]
fn semantics31_observed_site() -> Result<()> {
    let prefix = SOURCE.replace("return True", "compute(n)");
    let (page, md, saved) = decision_runs(&prefix, vec![run(1, 3)])?;
    let hit = &saved["observations"][0];
    assert_eq!(hit["kind"], "observed_outcome", "{saved}");
    assert_eq!(hit["line"], 3);
    assert_eq!(hit["data"]["basis"], "site_reached");
    assert_eq!(hit["data"]["action"], "return");
    assert!(hit["data"].get("value").is_none());
    let rows = page["rows"].as_array().unwrap();
    let rule = &rows.iter().find(|row| row["kind"] == "decision").unwrap()["data"];
    assert_eq!(rule["tail"]["kind"], "unknown");
    let branch = &rule["branches"][0];
    assert_eq!(branch["action"]["value"], "False");
    for field in ["claim_id", "claim_version"] {
        assert!(branch[field].is_string());
        assert_eq!(hit["data"][field], branch[field]);
    }
    assert!(rows.iter().any(|row| row["data"] == hit["data"]));
    assert_eq!(page["incomplete"], true);
    let reasons = &page["incomplete_reasons"];
    assert!(!reasons["analysis"].as_array().unwrap().is_empty());
    assert_eq!(reasons["observations"], json!([]));
    assert!(!md.contains("## Неподтверждённые наблюдения"));
    let (_, section) = md.split_once("## Видели в запуске").unwrap();
    assert!(
        section.contains("позици") && !section.contains("False"),
        "{section}"
    );
    Ok(())
}

#[test]
fn semantics31_multiline_guard_and_crlf_action_position() -> Result<()> {
    let code = "# пример\r\ndef check(n):\r\n    if (n <=\r\n        0):\r\n        return False\r\n    return True\r\n";
    let (_, _, saved) = decision_runs(code, vec![run(1, 4), run(2, 5)])?;
    assert_eq!(saved["observations"][0]["kind"], "observation_gap");
    assert_eq!(saved["observations"][1]["data"]["basis"], "site_reached");
    assert_eq!(saved["observations"][1]["line"], 5);
    Ok(())
}

#[test]
fn semantics31_tail_return_is_not_a_measured_value() -> Result<()> {
    for expression in ["n > 0", "compute(n)"] {
        let code = SOURCE.replace("True", expression);
        let (_, md, saved) = decision_runs(&code, vec![run(1, 4)])?;
        let hit = &saved["observations"][0];
        assert_eq!(hit["kind"], "observed_outcome", "{saved}");
        assert_eq!(hit["data"]["basis"], "site_reached");
        assert_eq!(hit["line"], 4);
        assert!(hit["data"].get("value").is_none());
        let rule = saved["rows"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["kind"] == "decision")
            .unwrap();
        let tail = &rule["data"]["tail"];
        assert_eq!(hit["data"]["claim_id"], tail["claim_id"]);
        assert_eq!(hit["data"]["claim_version"], tail["claim_version"]);
        let (_, section) = md.split_once("## Видели в запуске").unwrap();
        assert!(!section.contains(expression) && !hit.to_string().contains(expression));
    }
    Ok(())
}

#[test]
fn semantics31_ambiguous_line() -> Result<()> {
    for (code, line) in [
        (
            "def check(n):\n    if n: return False; return True\n    return True\n",
            2,
        ),
        (
            "def check(n):\n    if (n <=\n        0): return False\n    return True\n",
            3,
        ),
        (
            "def check(n):\n    if n is None:\n        raise ValueError('private-detail')\n    return n\n",
            3,
        ),
        (
            "def check(n):\n    if n:\n        return False\n    if n:\n        return False\n    return True\n",
            3,
        ),
    ] {
        let (page, md, saved) = decision_runs(code, vec![run(1, line)])?;
        assert_eq!(
            saved["observations"][0]["kind"], "observation_gap",
            "{code} {saved}"
        );
        assert_eq!(page["incomplete"], true);
        assert!(md.contains("## Неподтверждённые наблюдения"));
        assert!(!md.contains("## Видели в запуске"));
        assert!(
            md.contains("не подтверждена") && !md.contains("private-"),
            "{md}"
        );
    }
    Ok(())
}

#[test]
fn semantics31_site_requires_the_same_build_project_and_test() -> Result<()> {
    let mut invalid = (1..=4).map(|id| run(id, 3)).collect::<Vec<_>>();
    invalid[0]["buildId"] = json!(digest(b"other build"));
    invalid[1]["project"] = json!("foreign.csproj");
    invalid[2]["testPassed"] = json!(false);
    invalid[3]["stops"][0]["resolvedLine"] = json!(4);
    let (_, md, saved) = decision_runs(SOURCE, invalid)?;
    let gaps = saved["observations"].as_array().unwrap();
    assert_eq!(gaps.len(), 4);
    assert!(gaps.iter().all(|row| row["kind"] == "observation_gap"));
    assert_eq!(gaps[0]["data"]["build"], Value::Null);
    let reasons = &saved["incomplete_reasons"];
    assert_eq!(reasons["analysis"], json!([]));
    let missing = reasons["observations"].as_array().unwrap();
    assert!(gaps.iter().all(|gap| missing.contains(&gap["label"])));
    assert!(md.contains("## Неподтверждённые наблюдения"));
    assert!(!md.contains("## Видели в запуске"));
    Ok(())
}

#[test]
fn semantics31_mixed_stops_keep_their_own_sections() -> Result<()> {
    let prefix = SOURCE.replace("return True", "compute(n)");
    let (_, md, saved) = decision_runs(&prefix, vec![run(1, 4), run(2, 3)])?;
    let reasons = &saved["incomplete_reasons"];
    assert!(!reasons["analysis"].as_array().unwrap().is_empty());
    assert!(!reasons["observations"].as_array().unwrap().is_empty());
    let (_, section) = md.split_once("## Видели в запуске").unwrap();
    let (hits, gaps) = section
        .split_once("## Неподтверждённые наблюдения")
        .unwrap();
    assert!(hits.contains("rules.py:3") && !hits.contains("не подтверждена"));
    assert!(gaps.contains("не подтверждена") && !gaps.contains("rules.py:3"));
    Ok(())
}

#[test]
fn two_runs_are_separate_from_static_rules_and_expire_on_edit() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    let mut engine = setup(root)?;
    export(root, &[run(1, 3), run(2, 4)])?;
    let expected = digest(b"build").to_ascii_uppercase();
    let mut args = query(root);
    args["observations"]["build_id"] = json!(expected);
    let page = build(serde_json::from_value(args)?)?;
    let path = root.join(page["document"].as_str().unwrap());
    let md = fs::read_to_string(&path)?;
    let saved: Value = serde_json::from_slice(&fs::read(path.with_extension("json"))?)?;
    let hits = page["rows"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|r| r["kind"] == "observed_outcome")
        .collect::<Vec<_>>();
    assert_eq!(hits.len(), 2, "{page}");
    let observed = saved["observations"].as_array().unwrap();
    assert_eq!(observed.len(), 2);
    for (row, (line, branch, value)) in observed
        .iter()
        .zip([(3, "then", "False"), (4, "otherwise", "True")])
    {
        assert_eq!(row["provenance"], "observed");
        assert_eq!(row["file"], "rules.py");
        assert_eq!(row["line"], line);
        assert_eq!(row["data"]["branch"], branch);
        assert_eq!(row["data"]["value"], value);
        assert_eq!(row["data"]["declaration"], 1);
        assert_eq!(row["data"]["sha256"], digest(SOURCE.as_bytes()));
        assert_eq!(row["data"]["build"], expected);
        assert!(hits.iter().any(|hit| hit["data"] == row["data"]));
    }
    assert_ne!(observed[0]["data"]["scope"], observed[1]["data"]["scope"]);
    assert!(
        saved["rows"]
            .as_array()
            .unwrap()
            .iter()
            .all(|r| r["provenance"] != "observed")
    );
    let (static_text, runs) = md.split_once("## Видели в запуске").unwrap();
    assert!(static_text.contains("n <= 0"));
    assert!(runs.contains("rules.py:3") && runs.contains("rules.py:4"));
    assert_eq!(runs.matches(&expected).count(), 2);
    for text in [
        md,
        saved.to_string(),
        page.to_string(),
        fs::read_to_string(root.join(REGISTRY))?,
    ] {
        assert!(!text.contains("private-"));
    }
    fs::remove_file(root.join(TRACE))?;
    fs::write(root.join("rules.py"), SOURCE.replace("<=", "<"))?;
    engine.refresh(root, &Paths::from(["rules.py".into()]))?;
    let updated = fs::read_to_string(&path)?;
    assert!(updated.contains("n < 0") && !updated.contains("Видели в запуске"));
    let updated: Value = serde_json::from_slice(&fs::read(path.with_extension("json"))?)?;
    assert!(updated.get("observations").is_none());
    Ok(())
}

#[test]
fn rejects_moved_wrong_build_and_unreliable_stops_without_confirming_a_branch() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    let _engine = setup(root)?;
    let mut invalid = (1..=15).map(|id| run(id, 3)).collect::<Vec<_>>();
    invalid[0]["stops"][0]["requestedLine"] = json!(2);
    invalid[1]["stops"][0]["resolvedLine"] = json!(4);
    invalid[2]["buildId"] = json!(digest(b"other build"));
    invalid[3]["testPassed"] = json!(false);
    invalid[4]["stops"][0]["reason"] = json!("step");
    invalid[5]["stops"][0]["verified"] = json!(false);
    invalid[6]["stops"][0]["stackFrames"][0]["synthetic"] = json!(true);
    invalid[7]["stops"][0]["stackFrames"][0]["source"]["sha256"] = json!(digest(b"old"));
    invalid[8] = run(9, 2);
    invalid[9]["stops"][0]["stackFrames"][0]["line"] = json!(4);
    invalid[10]["stops"][0]["stackFrames"][0]["source"]["sourceReference"] = json!(7);
    invalid[11]["stops"][0]["stackFrames"][0]["buildId"] = json!(digest(b"foreign"));
    invalid[12].as_object_mut().unwrap().remove("testPassed");
    invalid[13]["stops"][0]["stackFrames"][0]["source"]
        .as_object_mut()
        .unwrap()
        .remove("sha256");
    invalid[14]["buildId"] = json!("private-foreign-id");
    export(root, &invalid)?;
    let mut args: ScenarioQuery = serde_json::from_value(query(root))?;
    args.page.page_size = Some(5);
    let mut gaps = Vec::new();
    let path = loop {
        let page = build(args.clone())?;
        assert_eq!(page["incomplete"], true);
        assert!(!page.to_string().contains("private-"));
        for row in page["rows"].as_array().unwrap() {
            assert_ne!(row["kind"], "observed_outcome");
            if row["kind"] == "observation_gap" {
                gaps.push(row["data"].clone());
            }
        }
        let Some(next) = page["next_cursor"].as_str() else {
            break root.join(page["document"].as_str().unwrap());
        };
        assert_ne!(args.page.cursor.as_deref(), Some(next));
        args.page.cursor = Some(next.into());
    };
    let saved: Value = serde_json::from_slice(&fs::read(path.with_extension("json"))?)?;
    let md = fs::read_to_string(path)?;
    assert_eq!(gaps.len(), invalid.len());
    let observations = saved["observations"].as_array().unwrap();
    assert_eq!(observations.len(), invalid.len());
    for row in observations {
        assert_eq!(row["kind"], "observation_gap");
        assert!(gaps.contains(&row["data"]));
        if row["label"] == "другая сборка" {
            assert_eq!(row["data"].get("build"), Some(&Value::Null));
        }
    }
    for text in [md.as_str(), &saved.to_string()] {
        assert!(!text.contains("private-") && !text.contains(&digest(b"other build")));
    }
    assert_eq!(md.matches("сборка не совпадает").count(), 2);
    assert_eq!(md.matches("ветвь не подтверждена").count(), invalid.len());
    assert!(md.contains("## Неподтверждённые наблюдения"));
    assert!(!md.contains("## Видели в запуске"));
    Ok(())
}

#[test]
fn inspect_trace_ignores_extra_revision_inside_an_individual_wait() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    fs::write(root.join("rules.py"), SOURCE)?;
    let mut capture = run(1, 3);
    capture.as_object_mut().unwrap().remove("stops");
    capture["waits"] = json!([{"revision":"private-extra", "line":3,
        "OriginatingTaskID":1, "TaskID":2, "ContinueWithTaskID":3, "Behavior":2,
        "source":{"path":"rules.py","sha256":digest(SOURCE.as_bytes())}}]);
    export(root, &[capture])?;
    let report = observed::inspect(root, TRACE, &digest(SOURCE.as_bytes()))?;
    assert_eq!(report.rows.len(), 1);
    assert_eq!(report.rows[0].kind, "task_wait");
    assert!(!report.rows[0].data.to_string().contains("private-"));
    Ok(())
}

#[test]
fn excludes_return_on_last_line_of_multiline_condition() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    let mut engine = setup(root)?;
    let code = "def check(n):\n    if (n <=\n        0): return False\n    return True\n";
    fs::write(root.join("rules.py"), code)?;
    engine.refresh(root, &Paths::from(["rules.py".into()]))?;
    let mut runs = [run(1, 3), run(2, 4)];
    for r in &mut runs {
        r["stops"][0]["stackFrames"][0]["source"]["sha256"] = json!(digest(code.as_bytes()));
        r["revision"] = json!(digest(code.as_bytes()));
    }
    export(root, &runs)?;
    let mut args = query(root);
    args["observations"]["revision"] = json!(digest(code.as_bytes()));
    let page = build(serde_json::from_value(args)?)?;
    let hits = page["rows"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|r| r["kind"] == "observed_outcome")
        .map(|r| r["line"].as_u64().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(hits, [4]);
    Ok(())
}

#[test]
fn explicit_request_validates_the_export_before_replacing_a_document() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    let _engine = setup(root)?;
    export(root, &[run(1, 3)])?;
    let build_query = |q| build(serde_json::from_value(q).unwrap());
    let first = build_query(query(root))?;
    let path = root
        .join(first["document"].as_str().unwrap())
        .with_extension("json");
    let before = fs::read(&path)?;
    for (field, invalid) in [
        ("revision", digest(b"other")),
        ("trace_file", "../outside".to_string()),
        ("build_id", "".to_string()),
    ] {
        let mut bad = query(root);
        bad["observations"][field] = json!(invalid);
        assert!(build_query(bad).is_err());
    }
    let mut disabled = query(root);
    disabled["include_outcomes"] = json!(false);
    assert!(build_query(disabled).is_err());
    export(root, &[run(1, 3), run(1, 4)])?;
    assert!(build_query(query(root)).is_err());
    assert_eq!(fs::read(&path)?, before);
    let mut plain = query(root);
    plain.as_object_mut().unwrap().remove("observations");
    assert_eq!(build_query(plain)?["document"], first["document"]);
    assert!(!fs::read_to_string(path)?.contains("observed_outcome"));
    Ok(())
}
