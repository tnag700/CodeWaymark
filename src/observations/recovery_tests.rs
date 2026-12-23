use super::*;

const SOURCE: &str = r#"def helper():
    ping()
def trial(client):
    a = client.send()
    audit(a)
    b = client.send()
    audit(b)
    c = client.probe()
    audit(c)
    d = client.send()
    audit(d)
    e = client.send()
    log.append(e)
    def nested():
        audit(0)
def other():
    audit(1)
"#;
const FILE: &str = "experiment.py";
const BATCH: &str = "1123456789abcdef0123456789abcdef";

fn query(broker: &str) -> Value {
    json!({"trace_file":"private-export.json","revision":digest(b"source"),
        "build_id":digest(b"build"),"batch_id":BATCH,"target":"recovery","broker":broker})
}

fn capture(broker: &str) -> Value {
    let mut stops = vec![];
    for (i, (phase, line, node, leader, generation, outcome)) in [
        ("baseline", 5, 2, Some(2), 1, "ack"),
        ("partition", 7, 3, Some(1), 2, "ack"),
        ("no_quorum", 9, 3, None, 2, "timeout"),
        ("recovered", 11, 1, Some(3), 3, "ack"),
        ("rejoined", 13, 1, Some(2), 3, "ack"),
    ]
    .into_iter()
    .enumerate()
    {
        let id = format!("private-message-{i}");
        stops.push(json!({"stop":i+1,"reason":"breakpoint","verified":true,
            "requestedLine":line,"resolvedLine":line,
            "stackFrames":[{"line":line,"source":{"path":FILE,"sha256":digest(SOURCE.as_bytes())},
                "variables":{"private-key":"private-value"}}],
            "recoveryEvent":{"brokerKind":broker,"phase":phase,"running":[1,2,3],
                "connected":if i == 0 || i == 4 {vec![1,2,3]} else {vec![1,3]},
                "paused":if i == 2 {vec![1]} else {vec![]},
                "node":node,"leader":leader,"generation":generation,"failures":i.min(1),
                "messageId":id,"receivedId":(i != 2).then_some(&id),"outcome":outcome,
                "lateProbe":i >= 3,"details":"private-log"}}));
    }
    json!({"sessionId":"private-session","processId":91234,"revision":digest(b"source"),
        "buildId":digest(b"build"),"batchId":BATCH,"testPassed":true,"stops":stops})
}

fn link(root: &Path, broker: &str, records: &[Value]) -> Row {
    let q: ExecutionQuery = serde_json::from_value(query(broker)).unwrap();
    q.validate(false).unwrap();
    let runs = records
        .iter()
        .cloned()
        .map(|r| serde_json::from_value(r).unwrap())
        .collect::<Vec<_>>();
    for run in &runs {
        Capture::validate(run, &q.revision).unwrap();
    }
    let entry = Row::new("entry", FILE, 3, "trial".into(), "indexed", 0);
    let mut report = link_runs(root, &None, &q, &[entry], &runs).unwrap();
    assert_eq!(report.rows.len(), 1);
    let row = report.rows.pop().unwrap();
    assert_eq!(report.incomplete, row.kind == "observation_gap");
    let text = serde_json::to_string(&row).unwrap();
    assert!(!text.contains("private-") && !text.contains(BATCH));
    row
}

#[test]
fn recovery_document_keeps_evidence_separate_and_replaces_it_on_a_gap() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    fs::write(root.join(FILE), SOURCE)?;
    let mut engine = index::Engine::open(root)?;
    engine.refresh(root, &Paths::new())?;
    let broker = "nats_jetstream";
    let request = query(broker);
    let args = json!({"project_path":root,"file":FILE,"symbol":"trial",
        "include_outcomes":true,"observations":request});
    let mut run = capture(broker);
    for kind in ["observed_recovery", "observation_gap"] {
        fs::write(
            root.join(request["trace_file"].as_str().unwrap()),
            json!({"codewaymarkObservations":run}).to_string(),
        )?;
        let page = documents::build(serde_json::from_value(args.clone())?)?;
        let path = root.join(page["document"].as_str().unwrap());
        let md = fs::read_to_string(&path)?;
        let saved: Value = serde_json::from_slice(&fs::read(path.with_extension("json"))?)?;
        let observations = saved["observations"].as_array().unwrap();
        assert_eq!(observations.len(), 1);
        assert_eq!(observations[0]["kind"], kind, "{saved}");
        assert!(
            saved["rows"]
                .as_array()
                .unwrap()
                .iter()
                .all(|row| row["kind"] != kind)
        );
        assert!(
            page["rows"]
                .as_array()
                .unwrap()
                .iter()
                .any(|row| row["kind"] == kind)
        );
        assert_eq!(
            md.contains("автоматически переподключился"),
            kind == "observed_recovery"
        );
        if kind == "observation_gap" {
            assert_eq!(page["incomplete"], true);
            assert!(!md.contains("| Остановка |"));
        } else {
            assert!(md.contains("| 2 | 7 | Разделение сети | 1 | 3 | 2 | `ack` |"));
            assert!(md.contains("| 3 | 9 | Без большинства | — | 3 | 2 | `timeout` |"));
        }
        for text in [md, saved.to_string(), page.to_string()] {
            assert!(!text.contains("private-") && !text.contains(BATCH));
        }
        run["stops"][2]["recoveryEvent"]["paused"] = json!([]);
    }
    Ok(())
}

#[test]
fn recovery_binds_all_five_stops_and_publishes_only_their_public_fields() {
    let temp = tempfile::tempdir().unwrap();
    fs::write(temp.path().join(FILE), SOURCE).unwrap();
    for broker in ["nats_jetstream", "rabbitmq_quorum"] {
        let mut run = capture(broker);
        if broker == "rabbitmq_quorum" {
            run["stops"][2]["recoveryEvent"]["outcome"] = json!("unavailable");
            run["stops"][3]["recoveryEvent"]["lateProbe"] = json!(false);
            run["stops"][4]["recoveryEvent"]["lateProbe"] = json!(false);
        }
        let row = link(temp.path(), broker, &[run]);
        assert_eq!(row.kind, "observed_recovery", "{row:?}");
        assert_eq!(row.provenance, "observed");
        assert_eq!(row.data["target"], "recovery");
        assert_eq!(row.data["broker"], broker);
        assert_eq!(row.data["scope"].as_str().unwrap().len(), 24);
        let stages = row.data["stages"].as_array().unwrap();
        assert_eq!(stages.len(), 5);
        assert_eq!(
            stages[1],
            json!({"phase":"partition","line":7,"stop":2,
            "connected":[1,3],"paused":[],"leader":1,"node":3,"generation":2,
            "failures":1,"outcome":"ack","late_probe":false})
        );
        assert_eq!(stages[2]["leader"], Value::Null);
        assert_eq!(
            stages[2]["outcome"],
            if broker == "nats_jetstream" {
                "timeout"
            } else {
                "unavailable"
            }
        );
        assert_eq!(stages[4]["late_probe"], broker == "nats_jetstream");
    }
}

#[test]
fn recovery_request_needs_one_supported_broker_and_batch_without_queue_parameters() {
    let valid =
        |v| serde_json::from_value::<ExecutionQuery>(v).is_ok_and(|q| q.validate(false).is_ok());
    let q = query("nats_jetstream");
    assert!(valid(q.clone()));
    for (key, value) in [
        ("broker", json!("unknown")),
        ("broker", Value::Null),
        ("batch_id", Value::Null),
        ("batch_id", json!("0".repeat(32))),
        ("batch_id", json!("x".repeat(32))),
        ("project", json!("app.csproj")),
        (
            "failover",
            json!({"broker":"nats_jetstream","broker_id":"b","queue_id":"q",
            "group_id":"g","previous_leader":"a","current_leader":"b"}),
        ),
    ] {
        let mut bad = q.clone();
        bad[key] = value;
        assert!(!valid(bad), "{key}");
    }
}

#[test]
fn recovery_needs_exactly_one_complete_run_bound_to_the_entry() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    fs::write(root.join(FILE), SOURCE).unwrap();
    fs::write(root.join("other.py"), SOURCE).unwrap();
    let broker = "rabbitmq_quorum";
    let run = capture(broker);
    let mut second = run.clone();
    second["sessionId"] = json!("another");
    second["processId"] = json!(2);
    assert_eq!(
        link(root, broker, &[run.clone(), second]).kind,
        "observation_gap"
    );
    let mut short = run.clone();
    short["stops"].as_array_mut().unwrap().pop();
    assert_eq!(link(root, broker, &[short]).kind, "observation_gap");

    for (field, value) in [
        ("/buildId", json!("private-wrong")),
        ("/testPassed", json!(false)),
        ("/batchId", json!("private-other")),
        ("/stops/4/stop", json!(6)),
        ("/stops/1/queueEvent", json!({"kind":"send"})),
        ("/stops/2/verified", json!(false)),
        ("/stops/2/reason", json!("step")),
        ("/stops/1/requestedLine", json!(6)),
        ("/stops/0/resolvedLine", json!(6)),
        ("/stops/2/stackFrames/0/synthetic", json!(true)),
        ("/stops/3/stackFrames/0/source/path", json!("other.py")),
        (
            "/stops/4/stackFrames/0/source/sha256",
            json!(digest(b"changed")),
        ),
        ("/stops/4/stackFrames/0/source/sourceReference", json!(2)),
        (
            "/stops/3/stackFrames/0/source/buildId",
            json!("private-wrong"),
        ),
        ("/stops/1/stackFrames/0/processId", json!(1)),
        ("/stops/2/sessionId", json!("private-wrong")),
        ("/stops/1/recoveryEvent/batchId", json!("private-wrong")),
        ("/stops/0/recoveryEvent/revision", json!(digest(b"foreign"))),
        ("/stops/2/recoveryEvent", Value::Null),
    ] {
        let mut bad = run.clone();
        let (prefix, key) = field.rsplit_once('/').unwrap();
        bad.pointer_mut(prefix).unwrap()[key] = value;
        assert_eq!(
            link(root, broker, &[bad]).kind,
            "observation_gap",
            "{field}"
        );
    }

    for line in [2, 10, 11, 12, 15, 17] {
        let mut bad = run.clone();
        let last = &mut bad["stops"][4];
        last["requestedLine"] = json!(line);
        last["resolvedLine"] = json!(line);
        last["stackFrames"][0]["line"] = json!(line);
        assert_eq!(
            link(root, broker, &[bad]).kind,
            "observation_gap",
            "line {line}"
        );
    }
}

#[test]
fn recovery_rejects_impossible_topology_progress_or_receipts() {
    let temp = tempfile::tempdir().unwrap();
    fs::write(temp.path().join(FILE), SOURCE).unwrap();
    let broker = "nats_jetstream";
    let run = capture(broker);
    for (i, key, value) in [
        (1, "brokerKind", json!("rabbitmq_quorum")),
        (4, "phase", json!("recovered")),
        (0, "running", json!([1, 2])),
        (1, "running", json!([1, 3])),
        (2, "running", json!([3])),
        (0, "connected", json!([2, 3])),
        (0, "node", json!(3)),
        (0, "leader", json!(1)),
        (0, "generation", json!(2)),
        (0, "failures", json!(1)),
        (1, "connected", json!([1, 2, 3])),
        (1, "connected", json!([3, 1])),
        (1, "connected", json!([1, 1, 3])),
        (1, "paused", json!([1])),
        (1, "node", json!(2)),
        (1, "leader", json!(2)),
        (1, "generation", json!(1)),
        (1, "failures", json!(0)),
        (1, "lateProbe", json!(true)),
        (2, "leader", json!(3)),
        (2, "connected", json!([2, 3])),
        (2, "paused", json!([])),
        (2, "paused", json!([3])),
        (2, "paused", json!([2])),
        (2, "lateProbe", json!(true)),
        (2, "receivedId", json!("private-message-2")),
        (2, "outcome", json!("ack")),
        (2, "outcome", json!("private-error")),
        (2, "failures", json!(0)),
        (2, "generation", json!(2.5)),
        (2, "failures", json!(true)),
        (3, "connected", json!([1, 2, 3])),
        (3, "paused", json!([3])),
        (3, "leader", json!(2)),
        (3, "generation", json!(2)),
        (3, "outcome", json!("unavailable")),
        (4, "connected", json!([1, 3])),
        (4, "node", json!(4)),
        (4, "leader", Value::Null),
        (4, "generation", json!(2)),
        (4, "lateProbe", json!(false)),
        (4, "lateProbe", json!("true")),
        (4, "receivedId", json!("private-other")),
        (2, "messageId", json!("private-message-1")),
        (2, "messageId", json!(" ")),
    ] {
        let mut bad = run.clone();
        bad["stops"][i]["recoveryEvent"][key] = value;
        assert_eq!(
            link(temp.path(), broker, &[bad]).kind,
            "observation_gap",
            "{i} {key}"
        );
    }
    for key in ["running", "leader", "receivedId", "lateProbe", "paused"] {
        let mut bad = run.clone();
        bad["stops"][2]["recoveryEvent"]
            .as_object_mut()
            .unwrap()
            .remove(key);
        assert_eq!(
            link(temp.path(), broker, &[bad]).kind,
            "observation_gap",
            "{key}"
        );
    }
}
