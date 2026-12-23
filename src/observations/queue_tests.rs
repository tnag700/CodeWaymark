use super::*;

const BATCH: &str = "0123456789abcdef0123456789abcdef";

#[test]
fn distinguishes_confirmed_messages_across_a_leader_loss() {
    let temp = workspace();
    let mut cases = [
        run(1, &[(0, 1), (0, 2), (0, 3)], true),
        run(2, &[(1, 1), (1, 2), (1, 3)], true),
    ];
    for (i, run) in cases.iter_mut().enumerate() {
        for (n, stop) in run["stops"].as_array_mut().unwrap().iter_mut().enumerate() {
            stop["queueEvent"]["brokerKind"] = json!("nats_jetstream");
            stop["queueEvent"]["leaderId"] = json!(if n + i < 2 {
                "private-old"
            } else {
                "private-new"
            });
        }
    }
    let mut input = serde_json::to_value(request(true)).unwrap();
    input["failover"] = json!({"broker": "nats_jetstream", "broker_id":"private-server",
        "queue_id":"private-queue", "group_id":"private-group",
        "previous_leader":"private-old", "current_leader":"private-new"});
    let check = |input: &Value, records: &[Value]| {
        let q: ExecutionQuery = serde_json::from_value(input.clone()).unwrap();
        q.validate(true).unwrap();
        let runs = records
            .iter()
            .cloned()
            .map(|r| serde_json::from_value(r).unwrap())
            .collect::<Vec<_>>();
        let report = link_runs(temp.path(), &None, &q, &rows("a"), &runs).unwrap();
        assert!(
            !serde_json::to_string(&report.rows)
                .unwrap()
                .contains("private-")
        );
        report
            .rows
            .into_iter()
            .filter(|r| r.kind == "observed_queue")
            .map(|r| json!([r.data["broker"], r.data["failover"]]))
            .collect::<Vec<_>>()
    };
    let before = json!(["nats_jetstream", "before"]);
    let across = json!(["nats_jetstream", "across"]);
    let after = json!(["nats_jetstream", "after"]);
    assert_eq!(
        check(&input, &cases),
        [before.clone(), across.clone(), after.clone()]
    );
    assert!(check(&serde_json::to_value(request(true)).unwrap(), &cases).is_empty());
    let mut bad = input.clone();
    bad["failover"]["broker"] = json!("rabbitmq_quorum");
    assert!(check(&bad, &cases).is_empty());
    bad["failover"]["previous_leader"] = json!("private-new");
    assert!(
        serde_json::from_value::<ExecutionQuery>(bad)
            .unwrap()
            .validate(true)
            .is_err()
    );
    let mut missing = cases.clone();
    missing[1]["stops"][1]["queueEvent"]["leaderId"] = json!("private-foreign");
    assert_eq!(check(&input, &missing), [before, after]);
    cases[0]["stops"][0]["queueEvent"]["leaderId"] = json!("private-new");
    assert!(check(&input, &cases).is_empty());
}

fn request(distributed: bool) -> ExecutionQuery {
    let mut q = json!({"trace_file":"trace.json","revision":digest(b"workspace"),
        "build_id":digest(b"build"),"project":"a/app.csproj","target":"queue"});
    if distributed {
        q["batch_id"] = json!(BATCH);
    }
    serde_json::from_value(q).unwrap()
}

fn run(pid: u32, operations: &[(usize, u32)], broker: bool) -> Value {
    let mut run = capture("a");
    run["processId"] = json!(pid);
    run["sessionId"] = json!(format!("private-session-{pid}"));
    if broker {
        run["batchId"] = json!(BATCH);
    }
    let stops = operations
        .iter()
        .enumerate()
        .map(|(i, (kind, message))| {
            let mut stop = run["stops"][*kind].clone();
            stop["stop"] = json!(i + 1);
            let event = &mut stop["queueEvent"];
            event["messageId"] = json!(format!("private-message-{message}"));
            if broker {
                event["brokerId"] = json!("private-server");
                event["groupId"] = json!("private-group");
                event["deliveryId"] = json!(format!("private-entry-{message}"));
                if *kind == 1 {
                    event["consumerId"] = json!(format!("private-worker-{pid}"));
                    event["acknowledged"] = json!(true);
                }
            }
            stop
        })
        .collect::<Vec<_>>();
    run["stops"] = json!(stops);
    run
}

fn processes() -> Vec<Value> {
    vec![
        run(1, &[(0, 1), (0, 2), (0, 3)], true),
        run(2, &[(1, 2)], true),
        run(3, &[(1, 3), (1, 1)], true),
    ]
}

fn check(root: &Path, batch: bool, records: &[Value], hits: usize) -> Vec<Value> {
    let q = request(batch);
    q.validate(true).unwrap();
    let runs: Vec<Capture> = records
        .iter()
        .map(|r| serde_json::from_value(r.clone()).unwrap())
        .collect();
    for r in &runs {
        r.validate(&q.revision).unwrap();
    }
    let report = link_runs(root, &None, &q, &rows("a"), &runs).unwrap();
    let text = serde_json::to_string(&report.rows).unwrap();
    assert!(!text.contains("private-") && !text.contains(BATCH));
    let good = report
        .rows
        .iter()
        .filter(|r| r.kind == "observed_queue")
        .map(|r| r.data.clone())
        .collect::<Vec<_>>();
    assert_eq!(good.len(), hits, "{text}");
    assert_eq!(report.incomplete, report.rows.len() > hits);
    assert!(!report.rows.is_empty());
    good
}

#[test]
fn joins_on_message_and_broker_receipts_independent_of_capture_order() {
    let temp = workspace();
    let mut records = processes();
    let hits = check(temp.path(), true, &records, 3);
    assert_eq!(
        hits.iter()
            .map(|h| h["consumer"].as_str().unwrap())
            .collect::<BTreeSet<_>>()
            .len(),
        2
    );
    assert_eq!(
        hits.iter()
            .map(|h| h["correlation"].as_str().unwrap())
            .collect::<BTreeSet<_>>()
            .len(),
        3
    );
    for hit in &hits {
        assert_ne!(hit["scope"], hit["receiver_scope"]);
        assert_eq!(hit["acknowledged"], true);
    }
    records.reverse();
    assert_eq!(hits, check(temp.path(), true, &records, 3));
    check(temp.path(), false, &records, 0);
}

#[test]
fn preserves_unaffected_messages_and_refuses_ambiguous_receipts() {
    let temp = workspace();
    let root = temp.path();
    for (field, bad) in [
        ("acknowledged", json!(false)),
        ("consumerId", json!("")),
        ("brokerId", json!("other")),
        ("queueId", json!("other")),
        ("groupId", json!("other")),
        ("deliveryId", json!("other")),
        ("sessionId", json!("other")),
        ("batchId", json!("other")),
        ("messageId", Value::Null),
    ] {
        let mut records = processes();
        records[1]["stops"][0]["queueEvent"][field] = bad;
        check(root, true, &records, 2);
    }
    for (key, bad) in [
        ("batchId", json!("other")),
        ("buildId", json!(digest(b"other"))),
        ("project", json!("b/app.csproj")),
        ("testPassed", json!(false)),
    ] {
        let mut records = processes();
        records[1][key] = bad;
        check(root, true, &records, 2);
    }
    let mut records = processes();
    records.push(run(4, &[(1, 2)], true));
    check(root, true, &records, 2);
    records.pop();
    records.push(run(5, &[(0, 2)], true));
    check(root, true, &records, 2);
    records.pop();
    records[1]["stops"][0]["resolvedLine"] = json!(7);
    check(root, true, &records, 2);
    records.remove(1);
    check(root, true, &records, 2);
    let mut records = processes();
    for (index, stop) in [(0, 1), (1, 0)] {
        records[index]["stops"][stop]["queueEvent"]["deliveryId"] = json!("private-entry-3");
    }
    check(root, true, &records, 1);
}

#[test]
fn display_uses_sender_stop_numbers_instead_of_private_message_sort_order() {
    let temp = workspace();
    let records = [
        run(1, &[(0, 3), (0, 1), (0, 2)], true),
        run(2, &[(1, 2), (1, 3), (1, 1)], true),
    ];
    let hits = check(temp.path(), true, &records, 3);
    assert_eq!(
        hits.iter()
            .map(|row| row["stop"].as_u64().unwrap())
            .collect::<Vec<_>>(),
        [1, 2, 3]
    );
    assert_eq!(
        hits.iter()
            .map(|row| row["receive_stop"].as_u64().unwrap())
            .collect::<Vec<_>>(),
        [2, 3, 1]
    );
}

#[test]
fn independent_streams_can_reuse_message_and_entry_ids() {
    let temp = workspace();
    for field in ["brokerId", "queueId", "groupId"] {
        let mut records = processes();
        let mut other = vec![run(4, &[(0, 1)], true), run(5, &[(1, 1)], true)];
        for r in &mut other {
            r["stops"][0]["queueEvent"][field] = json!("private-other-stream");
        }
        records.extend(other);
        let hits = check(temp.path(), true, &records, 4);
        assert_eq!(
            hits.iter()
                .map(|r| r["correlation"].as_str().unwrap())
                .collect::<BTreeSet<_>>()
                .len(),
            4
        );
    }
}

#[test]
fn multiple_local_pairs_obey_per_message_order_and_session_boundaries() {
    let temp = workspace();
    let root = temp.path();
    let ops = [(0, 1), (0, 2), (1, 2), (1, 1)];
    let hits = check(root, false, &[run(1, &ops, false), run(2, &ops, false)], 4);
    assert_eq!(
        hits.iter()
            .map(|r| r["correlation"].as_str().unwrap())
            .collect::<BTreeSet<_>>()
            .len(),
        4
    );
    check(
        root,
        false,
        &[run(1, &[(1, 1), (0, 2), (1, 2), (0, 1)], false)],
        1,
    );
    check(
        root,
        false,
        &[run(1, &ops[..2], false), run(2, &ops[2..], false)],
        0,
    );
    check(root, true, &[run(1, &ops, true)], 0);
}
