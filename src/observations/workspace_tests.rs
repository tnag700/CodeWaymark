use super::*;

#[path = "queue_tests.rs"]
mod queue_tests;

// Keep all bytes and runtime identifiers identical in sibling projects.
const PROJECT: &str = "<Project/>";
const PROGRAM: &str = "void Put() {\n    Box.Enqueue(item);\n}\nvoid Read() {\n    var item = Box.Dequeue();\n}\nbool Check() {\n    if (!ok)\n        return false;\n    return true;\n}\n";

fn workspace() -> tempfile::TempDir {
    let temp = tempfile::tempdir().unwrap();
    for folder in ["a", "b"] {
        let dir = temp.path().join(folder);
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("app.csproj"), PROJECT).unwrap();
        fs::write(dir.join("x.cs"), PROGRAM).unwrap();
    }
    temp
}

fn capture(dir: &str) -> Value {
    let stops = [2, 5, 9]
        .into_iter()
        .enumerate()
        .map(|(i, line)| {
            let mut stop = json!({"stop":i+1, "reason":"breakpoint","verified":true,
            "requestedLine":line,"resolvedLine":line,"stackFrames":[{"line":line,
            "source":{"path":format!("{dir}/x.cs"),"sha256":digest(PROGRAM.as_bytes())}}]});
            if i != 2 {
                stop["queueEvent"] = json!({"kind":(["send","receive"][i]),
                "messageId":"private-id","queueId":"private-queue"});
            }
            stop
        })
        .collect::<Vec<_>>();
    json!({"sessionId":"private-session","processId":12,"revision":digest(b"workspace"),
        "project":format!("{dir}/app.csproj"),"projectSha256":digest(PROJECT.as_bytes()),
        "testPassed":true,"buildId":digest(b"build"),"stops":stops})
}

fn rows(dir: &str) -> Vec<Row> {
    let file = format!("{dir}/x.cs");
    vec![
        Row::new("entry",&file,1,"Put".into(),"indexed",0),
        Row::new("queue",&file,2,"Put → Q.Box → Read".into(),"inferred",1)
            .to(&file,5).data(json!({"channel_file":file,"from":"Put","to":"Read","channel":"Q.Box","alternatives":2})),
        Row::new("rule",&file,7,"Check".into(),"Tree-sitter",1)
            .data(json!({"sha256":digest(PROGRAM.as_bytes()),"from":"Check","rule":{
                "branches":[{"then":{"line":9,"value":"false"}}],"otherwise":{"line":10,"value":"true"}}})),
    ]
}

fn import(root: &Path, dir: &str, target: &str, run: &Value, rows: &[Row]) -> Row {
    let request: ExecutionQuery = serde_json::from_value(
        json!({"trace_file":"trace.json","revision":digest(b"workspace"),
        "build_id":digest(b"build"),"project":format!("{dir}/app.csproj"),"target":target}),
    )
    .unwrap();
    let run: Capture = serde_json::from_value(run.clone()).unwrap();
    run.validate(&request.revision).unwrap();
    request.validate(true).unwrap();
    let mut result = link_runs(root, &None, &request, rows, &[run]).unwrap();
    assert_eq!(result.rows.len(), 1);
    let row = result.rows.pop().unwrap();
    assert_eq!(result.incomplete, row.kind == "observation_gap");
    assert!(!serde_json::to_string(&row).unwrap().contains("private-"));
    row
}

#[test]
fn return_and_delivery_are_distinct_answers_in_each_project() {
    let temp = workspace();
    let root = temp.path();
    let mut keys = BTreeSet::new();
    for dir in ["a", "b"] {
        let run = capture(dir);
        let branch = import(root, dir, "return", &run, &rows(dir));
        assert_eq!(branch.kind, "observed_outcome");
        assert_eq!(branch.data["branch"], "then");
        let queue = import(root, dir, "queue", &run, &rows(dir));
        assert_eq!(queue.kind, "observed_queue");
        assert_eq!(queue.line, 2);
        assert_eq!(queue.to.unwrap().line, 5);
        assert_eq!(queue.data["channel"], "Q.Box");
        assert_eq!(queue.data["project"], format!("{dir}/app.csproj"));
        assert_eq!(queue.data["scope"], branch.data["scope"]);
        assert!(keys.insert(queue.data["scope"].to_string()));
        assert!(keys.insert(queue.data["correlation"].as_str().unwrap().to_string()));
    }
}

#[test]
fn selected_target_requires_the_corresponding_stops() {
    let temp = workspace();
    let mut run = capture("a");
    let rows = rows("a");
    let branch = |run: &Value| import(temp.path(), "a", "return", run, &rows);
    let queue = |run: &Value| import(temp.path(), "a", "queue", run, &rows);
    let mut pair = run.clone();
    pair["stops"].as_array_mut().unwrap().pop();
    assert_eq!(queue(&pair).kind, "observed_queue");
    assert_eq!(branch(&pair).kind, "observation_gap");
    for i in 0..2 {
        run["stops"][i] = run["stops"][2].clone();
        run["stops"][i]["stop"] = json!(i + 1);
    }
    assert_eq!(branch(&run).kind, "observation_gap");
    assert_eq!(queue(&run).kind, "observation_gap");
}

#[test]
fn queue_requires_explicit_project_and_inferred_edges() {
    let mut request: ExecutionQuery = serde_json::from_value(json!({
        "trace_file":"trace.json", "revision":digest(b"workspace"),
        "build_id":digest(b"build"), "target":"queue"
    }))
    .unwrap();
    assert!(request.validate(true).is_err());
    request.project = Some("a/app.csproj".to_owned());
    assert!(request.validate(false).is_err());
    assert!(request.validate(true).is_ok());
}

#[test]
fn nested_project_and_dirty_manifest_do_not_belong_to_parent() {
    let temp = workspace();
    let root = temp.path();
    let child = root.join("a/child");
    fs::create_dir(&child).unwrap();
    let file = "a/child/x.cs";
    fs::write(root.join(file), PROGRAM).unwrap();
    let project = "a/app.csproj";
    let clean = Some(Paths::from([file.to_owned()]));
    assert!(workspace::manifest(root, &clean, project, file).is_none());
    assert!(workspace::manifest(root, &None, project, file).is_some());
    fs::write(child.join("nested.csproj"), PROJECT).unwrap();
    assert!(!workspace::owns(root, project, file));
    assert!(workspace::owns(root, "a/child/nested.csproj", file));
}

#[test]
fn scoped_trace_does_not_assign_a_sibling_frame_to_the_declared_project() {
    let temp = workspace();
    let root = temp.path();
    let mut run = capture("a");
    run["stops"][1]["stackFrames"][0]["source"]["path"] = json!("b/x.cs");
    fs::write(
        root.join("trace.json"),
        json!({"codewaymarkObservations":run}).to_string(),
    )
    .unwrap();
    let inspect = || super::super::inspect(root, "trace.json", &digest(b"workspace")).unwrap();
    let report = inspect();
    assert!(report.incomplete);
    assert_eq!(report.rows.len(), 2);
    assert!(report.rows.iter().all(|r| r.file == "a/x.cs"));
    fs::write(root.join("a/app.csproj"), "<Changed/>").unwrap();
    assert!(inspect().rows.is_empty());
}

#[test]
fn never_join_by_order_alone_or_guess_a_static_edge() {
    let temp = workspace();
    let root = temp.path();
    let queue = |run: &Value, rows: &[Row]| import(root, "a", "queue", run, rows);
    let original = capture("a");
    let mut ambiguous = rows("a");
    ambiguous.push(ambiguous[1].clone());
    assert_eq!(queue(&original, &ambiguous).kind, "observation_gap");
    assert_eq!(queue(&original, &ambiguous[..1]).kind, "observation_gap");
    for (pointer, value) in [
        ("/stops/1/queueEvent/messageId", json!("private-foreign")),
        ("/stops/0/queueEvent/queueId", json!(" ")),
        ("/stops/1/queueEvent/queueId", json!("private-other")),
        ("/stops/1/queueEvent", Value::Null),
        ("/stops/0/queueEvent/kind", json!("receive")),
        ("/stops/1/stop", json!(1)),
        ("/stops/0/verified", json!(false)),
        ("/stops/1/resolvedLine", json!(6)),
        ("/stops/1/stackFrames/0/source/path", json!("b/x.cs")),
        (
            "/stops/0/stackFrames/0/source/sha256",
            json!(digest(b"old")),
        ),
        ("/testPassed", json!(false)),
        ("/projectSha256", json!(digest(b"old"))),
        ("/project", json!("b/app.csproj")),
    ] {
        let mut run = original.clone();
        *run.pointer_mut(pointer).unwrap() = value;
        assert_eq!(queue(&run, &rows("a")).kind, "observation_gap", "{pointer}");
    }
    let mut run = original;
    run["stops"][1]["queueEvent"]["processId"] = json!(22);
    assert_eq!(queue(&run, &rows("a")).kind, "observation_gap");
    run["stops"][1]["sessionId"] = json!("private-another");
    run["stops"][1]["queueEvent"]
        .as_object_mut()
        .unwrap()
        .remove("processId");
    assert_eq!(queue(&run, &rows("a")).kind, "observation_gap");
}

#[test]
fn nearest_manifest_must_be_unique_current_and_own_the_entry_and_sites() {
    let temp = workspace();
    let root = temp.path();
    let mut run = capture("a");
    let branch = |run: &Value, rows: &[Row]| import(root, "a", "return", run, rows);
    run["stops"].as_array_mut().unwrap().drain(0..2);
    assert_eq!(branch(&run, &rows("a")).kind, "observed_outcome");
    assert_eq!(branch(&capture("b"), &rows("a")).kind, "observation_gap");
    let mut mixed = rows("a");
    mixed[0].file = "b/x.cs".into();
    assert_eq!(branch(&run, &mixed).kind, "observation_gap");
    mixed[0].file = "a/x.cs".into();
    mixed[2].file = "b/x.cs".into();
    let mut foreign = run.clone();
    foreign["stops"][0]["stackFrames"][0]["source"]["path"] = json!("b/x.cs");
    assert_eq!(branch(&foreign, &mixed).kind, "observation_gap");
    fs::write(root.join("a/app.csproj"), "<Changed/>").unwrap();
    assert_eq!(branch(&run, &rows("a")).kind, "observation_gap");
    fs::write(root.join("a/app.csproj"), PROJECT).unwrap();
    fs::write(root.join("a/extra.csproj"), PROJECT).unwrap();
    assert_eq!(branch(&run, &rows("a")).kind, "observation_gap");
}
