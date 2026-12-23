use super::*;

const FILE: &str = "application.py";
const SOURCE: &str = "def exercise():\n    result = apply()\n    log(result)\n    ack()\n    log_ack()\ndef other():\n    log(1)\n";
const BATCH: &str = "1123456789abcdef0123456789abcdef";

fn query(broker: &str) -> Value {
    json!({"trace_file":"private-runs.jsonl","revision":digest(SOURCE.as_bytes()),
        "build_id":digest(b"build"),"batch_id":BATCH,"target":"redelivery","broker":broker})
}

fn pair(broker: &str) -> [Value; 2] {
    let stop = |number, line, event: Value| {
        json!({"stop":number,"reason":"breakpoint",
        "verified":true,"requestedLine":line,"resolvedLine":line,
        "stackFrames":[{"line":line,"source":{"path":FILE,"sha256":digest(SOURCE.as_bytes())}}],
        "redeliveryEvent":event})
    };
    let run = |session, pid, stops: Vec<Value>| {
        json!({"sessionId":session,"processId":pid,
        "revision":digest(SOURCE.as_bytes()),"buildId":digest(b"build"),"batchId":BATCH,
        "testPassed":true,"stops":stops})
    };
    let committed = json!({"brokerKind":broker,"phase":"committed","leader":2,"node":2,
        "boots":["private-a","private-b","private-c"],"messageId":"private-message",
        "recordId":"private-record","redelivered":false,"applied":true,"effects":1,
        "acknowledged":false,"terminatedBeforeAck":true,"log":"private-log"});
    let duplicate = json!({"brokerKind":broker,"phase":"duplicate","leader":1,"node":1,
        "boots":["private-a",null,"private-c"],"messageId":"private-message",
        "recordId":"private-record","redelivered":true,"applied":false,"effects":1,
        "acknowledged":false,"terminatedBeforeAck":false});
    let mut acknowledged = duplicate.clone();
    acknowledged["phase"] = json!("acknowledged");
    acknowledged["acknowledged"] = json!(true);
    [
        run("private-first", 82193, vec![stop(1, 3, committed)]),
        run(
            "private-retry",
            93521,
            vec![stop(1, 3, duplicate), stop(2, 5, acknowledged)],
        ),
    ]
}

fn link(root: &Path, broker: &str, records: &[Value]) -> Row {
    let q: ExecutionQuery = serde_json::from_value(query(broker)).unwrap();
    q.validate(false).unwrap();
    let runs = records
        .iter()
        .map(|r| Capture::deserialize(r).unwrap())
        .collect::<Vec<_>>();
    for run in &runs {
        run.validate(&q.revision).unwrap();
    }
    let entry = Row::new("entry", FILE, 1, "exercise".into(), "indexed", 0);
    let mut report = link_runs(root, &None, &q, &[entry], &runs).unwrap();
    assert_eq!(report.rows.len(), 1);
    let row = report.rows.pop().unwrap();
    assert_eq!(report.incomplete, row.kind == "observation_gap");
    let text = serde_json::to_string(&row).unwrap();
    assert!(!text.contains("private-") && !text.contains(BATCH));
    row
}

#[test]
fn redelivery_links_the_two_sessions_and_only_exposes_verified_stages() {
    let temp = tempfile::tempdir().unwrap();
    fs::write(temp.path().join(FILE), SOURCE).unwrap();
    for broker in ["nats_jetstream", "rabbitmq_quorum"] {
        let row = link(temp.path(), broker, &pair(broker));
        assert_eq!(row.kind, "observed_redelivery", "{row:?}");
        assert_eq!(row.provenance, "observed");
        assert_eq!(row.data["target"], "redelivery");
        assert_eq!(row.data["broker"], broker);
        assert_eq!(row.data["revision"], digest(SOURCE.as_bytes()));
        assert_eq!(row.data["build"], digest(b"build"));
        assert_eq!(row.data["scope"].as_str().unwrap().len(), 24);
        assert_eq!(row.data["retry_scope"].as_str().unwrap().len(), 24);
        assert_ne!(row.data["scope"], row.data["retry_scope"]);
        assert_eq!(
            row.data["stages"],
            json!([
                {"phase":"committed","stop":1,"line":3,"live":[1,2,3],"leader":2,
                 "redelivered":false,"applied":true,"effects":1,"acknowledged":false},
                {"phase":"duplicate","stop":1,"line":3,"live":[1,3],"leader":1,
                 "redelivered":true,"applied":false,"effects":1,"acknowledged":false},
                {"phase":"acknowledged","stop":2,"line":5,"live":[1,3],"leader":1,
                 "redelivered":true,"applied":false,"effects":1,"acknowledged":true}
            ])
        );
    }
}

#[test]
fn redelivery_requires_a_single_consistent_pair_of_sessions() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    fs::write(root.join(FILE), SOURCE).unwrap();
    let broker = "nats_jetstream";
    let runs = pair(broker);
    assert_eq!(link(root, broker, &runs[..1]).kind, "observation_gap");
    let mut extra = runs.to_vec();
    extra.push(runs[1].clone());
    assert_eq!(link(root, broker, &extra).kind, "observation_gap");
    for key in [
        "phase",
        "brokerKind",
        "boots",
        "leader",
        "node",
        "messageId",
        "recordId",
        "redelivered",
        "applied",
        "effects",
        "acknowledged",
        "terminatedBeforeAck",
    ] {
        let mut bad = runs.clone();
        bad[1]["stops"][0]["redeliveryEvent"]
            .as_object_mut()
            .unwrap()
            .remove(key)
            .unwrap();
        assert_eq!(
            link(root, broker, &bad).kind,
            "observation_gap",
            "missing {key}"
        );
    }
    for (index, field, value) in [
        (0, "/testPassed", json!(false)),
        (1, "/testPassed", json!(false)),
        (0, "/waits", json!([{}])),
        (0, "/stops/0/queueEvent", json!({})),
        (1, "/stops/1/recoveryEvent", json!({})),
        (1, "/sessionId", runs[0]["sessionId"].clone()),
        (1, "/processId", runs[0]["processId"].clone()),
        (1, "/batchId", json!("private-other")),
        (1, "/buildId", json!("private-other")),
        (0, "/stops/0/stop", json!(2)),
        (1, "/stops/1/stop", json!(3)),
        (1, "/stops/1/verified", json!(false)),
        (
            0,
            "/stops/0/stackFrames/0/source/sha256",
            json!(digest(b"other")),
        ),
        (1, "/stops/0/stackFrames/0/synthetic", json!(true)),
        (
            1,
            "/stops/0/redeliveryEvent/sessionId",
            json!("private-other"),
        ),
        (
            1,
            "/stops/0/redeliveryEvent/brokerKind",
            json!("rabbitmq_quorum"),
        ),
        (1, "/stops/1/redeliveryEvent/phase", json!("duplicate")),
        (1, "/stops/0/redeliveryEvent/node", json!(3)),
        (0, "/stops/0/redeliveryEvent/leader", json!(0)),
        (1, "/stops/0/redeliveryEvent/leader", json!(2)),
        (1, "/stops/1/redeliveryEvent/leader", json!(3)),
        (0, "/stops/0/redeliveryEvent/boots/1", json!("private-a")),
        (0, "/stops/0/redeliveryEvent/boots/1", json!(" ")),
        (1, "/stops/0/redeliveryEvent/boots/1", json!("private-b")),
        (
            1,
            "/stops/1/redeliveryEvent/boots/0",
            json!("private-reboot"),
        ),
        (
            0,
            "/stops/0/redeliveryEvent/terminatedBeforeAck",
            json!(false),
        ),
        (
            1,
            "/stops/1/redeliveryEvent/terminatedBeforeAck",
            json!(true),
        ),
        (
            0,
            "/stops/0/redeliveryEvent/messageId",
            json!("private-other"),
        ),
        (
            1,
            "/stops/0/redeliveryEvent/recordId",
            json!("private-other"),
        ),
        (1, "/stops/1/redeliveryEvent/recordId", Value::Null),
        (0, "/stops/0/redeliveryEvent/redelivered", json!(true)),
        (1, "/stops/0/redeliveryEvent/redelivered", json!(false)),
        (1, "/stops/0/redeliveryEvent/applied", json!(true)),
        (1, "/stops/1/redeliveryEvent/effects", json!(2)),
        (1, "/stops/0/redeliveryEvent/effects", json!(true)),
        (0, "/stops/0/redeliveryEvent/acknowledged", json!(true)),
        (1, "/stops/1/redeliveryEvent/acknowledged", json!(false)),
    ] {
        let mut bad = runs.clone();
        let (prefix, key) = field.rsplit_once('/').unwrap();
        if let Ok(i) = key.parse::<usize>() {
            bad[index].pointer_mut(prefix).unwrap()[i] = value;
        } else {
            bad[index].pointer_mut(prefix).unwrap()[key] = value;
        }
        assert_eq!(
            link(root, broker, &bad).kind,
            "observation_gap",
            "{index} {field}"
        );
    }
    for (process, stop, line) in [(0, 0, 4), (1, 0, 4), (1, 1, 3), (1, 1, 7), (1, 1, 2)] {
        let mut bad = runs.clone();
        let sample = &mut bad[process]["stops"][stop];
        sample["requestedLine"] = json!(line);
        sample["resolvedLine"] = json!(line);
        sample["stackFrames"][0]["line"] = json!(line);
        assert_eq!(
            link(root, broker, &bad).kind,
            "observation_gap",
            "{process} {stop} {line}"
        );
    }
}

#[test]
fn redelivery_document_replaces_the_table_on_incomplete_evidence() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    fs::write(root.join(FILE), SOURCE)?;
    let mut engine = index::Engine::open(root)?;
    engine.refresh(root, &Paths::new())?;
    let broker = "rabbitmq_quorum";
    let request = query(broker);
    let args = json!({"project_path":root,"file":FILE,"symbol":"exercise",
        "include_outcomes":true,"observations":request});
    let mut runs = pair(broker);
    for kind in ["observed_redelivery", "observation_gap"] {
        let export = runs
            .iter()
            .map(|run| json!({"codewaymarkObservations":run}).to_string())
            .collect::<Vec<_>>()
            .join("\n");
        fs::write(root.join(request["trace_file"].as_str().unwrap()), export)?;
        let page = documents::build(serde_json::from_value(args.clone())?)?;
        let path = root.join(page["document"].as_str().unwrap());
        let md = fs::read_to_string(&path)?;
        let saved: Value = serde_json::from_slice(&fs::read(path.with_extension("json"))?)?;
        let observations = saved["observations"].as_array().unwrap();
        assert_eq!(observations.len(), 1);
        assert_eq!(observations[0]["kind"], kind);
        assert!(
            saved["rows"]
                .as_array()
                .unwrap()
                .iter()
                .all(|row| row["kind"] != kind)
        );
        if kind == "observation_gap" {
            assert_eq!(page["incomplete"], true);
            assert!(!md.contains("SQLite") && !md.contains("| Процесс |"));
        } else {
            assert!(md.contains("SQLite") && md.contains("виртуального хоста"));
            for prefix in ["| 1 | 1 | 3 |", "| 2 | 1 | 3 |", "| 2 | 2 | 5 |"] {
                assert!(md.contains(prefix), "{md}");
            }
        }
        for text in [md, saved.to_string(), page.to_string()] {
            assert!(!text.contains("private-") && !text.contains(BATCH));
        }
        runs[1]["stops"][1]["redeliveryEvent"]["acknowledged"] = json!(false);
    }
    Ok(())
}
