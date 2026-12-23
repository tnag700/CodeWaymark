use serde_json::{Value, json};
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

fn text(reply: &Value) -> &str {
    assert_ne!(reply["result"]["isError"], true, "{reply}");
    reply["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_else(|| panic!("{reply}"))
}

fn wait_for(description: &str, mut ready: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !ready() {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {description}"
        );
        thread::sleep(Duration::from_millis(100));
    }
}

fn pricing(rate: &str) -> String {
    format!(
        "def {rate}(amount):\n    return amount * 2\n\ndef compute_price(amount):\n    return {rate}(amount)\n"
    )
}

fn check_background_updates(a: &Path, b: &Path) {
    let output = a.join(".codewaymark/cards");
    let pair = |name: &str| ["md", "json"].map(|ext| output.join(format!("{name}.py.{ext}")));
    let published = |name: &str, rate: &str| {
        let [md, json] = pair(name).map(|p| fs::read_to_string(p).unwrap_or_default());
        let current = |s: &str| {
            s.contains("compute_price")
                && s.contains(rate)
                && s.contains("amount")
                && (rate == "old_rate" || !s.contains("old_rate"))
        };
        current(&md)
            && current(&json)
            && md.contains("```mermaid")
            && serde_json::from_str::<Value>(&json).is_ok()
            && json.contains("\"calls\"")
    };
    let removed = |name| pair(name).iter().all(|p| !p.exists());
    wait_for("initial docs and graph", || {
        published("pricing", "old_rate") && pair("ledger").iter().all(|p| p.is_file())
    });
    let unrelated = || pair("ledger").map(|p| fs::metadata(p).unwrap().modified().unwrap());
    let before = unrelated();
    fs::write(a.join("pricing.py"), pricing("new_rate")).unwrap();
    wait_for("new call without another MCP request", || {
        published("pricing", "new_rate")
    });
    for path in pair("pricing") {
        assert!(!b.join(path.strip_prefix(a).unwrap()).exists());
    }
    fs::rename(a.join("pricing.py"), a.join("invoice.py")).unwrap();
    wait_for("renamed artifacts", || {
        removed("pricing") && published("invoice", "new_rate")
    });
    fs::remove_file(a.join("invoice.py")).unwrap();
    wait_for("deleted artifacts", || removed("invoice"));
    assert_eq!(unrelated(), before);
}

#[test]
fn trace_rust_receiver_across_modules_after_reopening_v1_index() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    fs::write(
        root.join("driver.rs"),
        "mod index;\nfn run(){\n let mut index = index::Engine::open();\n index.refresh();\n}",
    )
    .unwrap();
    fs::write(root.join("index.rs"),"pub struct Engine;\nimpl Engine {\n pub fn open()->Self { Self }\n pub fn refresh(&mut self){ self.replace(); }\n fn replace(&self){}\n}").unwrap();
    fs::write(
        root.join("other.rs"),
        "struct Engine;\nimpl Engine { fn refresh(&mut self){} }",
    )
    .unwrap();
    fs::write(root.join("untouched.py"), "def run(): pass").unwrap();
    let untouched = root.join(".codewaymark/cards/untouched.py.json");
    let (mut child, mut call) = client();
    let request = json!({"project_path":root,"_tool":"trace_flow","file":"driver.rs","symbol":"run","target_symbol":"replace","max_hops":2});
    call(request.clone());
    drop(call);
    assert!(child.wait().unwrap().success());
    let stamp = fs::metadata(&untouched).unwrap().modified().unwrap();
    // Simulate 1.0's stored caller with the same SHA, but no typed receiver.
    {
        let db = rusqlite::Connection::open(root.join(".codewaymark/index.db")).unwrap();
        let mut data: Value = serde_json::from_slice(
            &db.query_row(
                "SELECT model FROM files WHERE path='driver.rs'",
                [],
                |row| row.get::<_, Vec<u8>>(0),
            )
            .unwrap(),
        )
        .unwrap();
        data.as_object_mut().unwrap().remove("rust_version");
        data["tree"]["refs"] = json!([]);
        db.execute(
            "UPDATE files SET model=? WHERE path='driver.rs'",
            [serde_json::to_vec(&data).unwrap()],
        )
        .unwrap();
        db.execute(
            "DELETE FROM edges WHERE source IN (SELECT id FROM nodes WHERE file_path='driver.rs')",
            [],
        )
        .unwrap();
        let path = root.join(".codewaymark/cards/driver.rs.json");
        let mut card: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        card["edges"] = json!([]);
        fs::write(path, serde_json::to_vec(&card).unwrap()).unwrap();
    }
    let (mut child, mut call) = client();
    let answer = call(request);
    let report = &answer["result"]["structuredContent"];
    assert_eq!(report["total"], 1, "{answer}");
    let steps = &report["rows"][0]["data"]["steps"];
    assert_eq!(steps[0]["to"]["file"], "index.rs");
    assert_eq!(steps[0]["to"]["line"], 4);
    assert_eq!(steps[1]["to"]["line"], 5);
    assert_eq!(stamp, fs::metadata(untouched).unwrap().modified().unwrap());
    drop(call);
    assert!(child.wait().unwrap().success());
}

#[test]
fn native_index_relinks_only_unambiguous_imports_without_external_service() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    fs::write(
        root.join("checkout.py"),
        "from rates import fee\ndef checkout(n):\n    return fee(n)\n",
    )
    .unwrap();
    fs::write(root.join("rates.py"), "def fee(n): return n * 2\n").unwrap();
    fs::write(root.join("other.py"), "def fee(x): return x\n").unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_codewaymark-mcp"));
    command
        .stderr(Stdio::piped())
        .env("CODEWAYMARK_PROFILE", "1");
    let (mut child, mut call) = start_client(command);
    let request = json!({"project_path":root,"symbol":"checkout","wait_for_index":true});
    let stderr = child.stderr.take().unwrap();
    let (writer, profiles) = mpsc::channel();
    let reader = thread::spawn(move || {
        for line in BufReader::new(stderr).lines().map_while(Result::ok) {
            if let Some(record) = line.strip_prefix("CodeWaymarkProfile ") {
                let row: Value = serde_json::from_str(record).unwrap();
                if row["edited"] == 1 {
                    writer.send(row).unwrap();
                }
            }
        }
    });
    assert!(text(&call(request)).contains("checkout.py"));
    assert!(root.join(".codewaymark/index.db").is_file());
    assert!(!root.join(".codegraph").exists());
    let path = root.join(".codewaymark/cards/checkout.py.json");
    let targets = || {
        let body = fs::read(&path).ok()?;
        let card: Value = serde_json::from_slice(&body).ok()?;
        Some(
            card["edges"]
                .as_array()?
                .iter()
                .filter(|e| e["kind"] == "calls")
                .map(|e| {
                    (
                        e["to"]["file"].as_str().unwrap().to_owned(),
                        e["to"]["line"].as_u64().unwrap(),
                    )
                })
                .collect::<Vec<_>>(),
        )
    };
    wait_for("qualified target", || {
        targets() == Some(vec![("rates.py".into(), 1)])
    });
    fs::write(root.join("rates.py"), "\ndef fee(n): return n * 2\n").unwrap();
    wait_for("line shift in both cards", || {
        let provider = fs::read(root.join(".codewaymark/cards/rates.py.json")).unwrap();
        let card: Value = serde_json::from_slice(&provider).unwrap();
        targets() == Some(vec![("rates.py".into(), 2)])
            && card["edges"].as_array().unwrap().iter().any(|e| {
                e["from"]["file"] == "checkout.py" && e["line"] == 3 && e["to"]["line"] == 2
            })
    });
    let profile = profiles.recv_timeout(Duration::from_secs(10)).unwrap();
    assert_eq!(profile["cards"], 2, "{profile}");
    assert!(profile["cards_us"].is_u64() && profile["architecture_us"].is_u64());
    fs::remove_file(root.join("rates.py")).unwrap();
    wait_for("removed target stays unresolved", || {
        targets() == Some(vec![])
    });
    fs::write(root.join("rates.py"), "# restored\ndef fee(n): return n\n").unwrap();
    wait_for("new definition without touching caller", || {
        targets() == Some(vec![("rates.py".into(), 2)])
    });
    drop(call);
    assert!(child.wait().unwrap().success());
    reader.join().unwrap();
}

#[test]
fn codewaymark_uses_its_own_index_and_leaves_existing_state_untouched() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let legacy = root.join(".graphwatch");
    fs::create_dir(&legacy).unwrap();
    fs::write(legacy.join("index.db"), b"keep existing index").unwrap();
    fs::write(legacy.join("ignored.py"), "def stale_marker(): pass").unwrap();
    fs::write(root.join("fee.py"), pricing("fee")).unwrap();
    for _ in 0..2 {
        let (mut child, mut call) = client();
        let result = call(json!({"project_path":root,"task":"fee","wait_for_index":true}));
        assert!(text(&result).contains("fee.py"), "{result}");
        assert!(root.join(".codewaymark/index.db").is_file());
        assert!(root.join(".codewaymark/cards/fee.py.json").is_file());
        assert!(
            !root
                .join(".codewaymark/cards/.graphwatch/ignored.py.json")
                .exists()
        );
        drop(call);
        assert!(child.wait().unwrap().success());
        assert_eq!(
            fs::read(legacy.join("index.db")).unwrap(),
            b"keep existing index"
        );
        assert_eq!(fs::read_dir(&legacy).unwrap().count(), 2);
    }
}

#[test]
fn get_context_tracks_edits_and_isolates_projects() {
    let temp = tempfile::tempdir().unwrap();
    let a = temp.path().join("Первый проект");
    let b = temp.path().join("Second project");
    for (root, value) in [(&a, "alpha_value"), (&b, "beta_value")] {
        fs::create_dir(root).unwrap();
        fs::write(
            root.join("ledger.py"),
            format!("def lookup_balance():\n    return '{value}'\n"),
        )
        .unwrap();
    }
    fs::write(a.join("README.md"), "lookup_balance uses alpha_policy.").unwrap();
    fs::write(a.join("pricing.py"), pricing("old_rate")).unwrap();

    let (mut child, mut call) = client();
    check_context(temp.path(), &a, &b, &mut call);
    drop(call);
    assert!(child.wait().unwrap().success());
    temp.close().unwrap();
}

#[test]
fn git_queries_leave_the_mcp_input_open() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let git = |args: &[&str]| {
        let r = Command::new("git")
            .current_dir(root)
            .args([
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
                "-c",
                "core.hooksPath=",
                "-c",
                "commit.gpgSign=false",
            ])
            .args(args)
            .output()
            .unwrap();
        assert!(r.status.success(), "{r:?}");
        String::from_utf8(r.stdout).unwrap().trim().to_string()
    };
    git(&["init", "-q"]);
    fs::write(root.join("a.py"), pricing("fee")).unwrap();
    git(&["add", "a.py"]);
    git(&["commit", "-qm", "fixture"]);
    let sha = git(&["rev-parse", "HEAD"]);
    let (mut child, mut call) = client();
    let tr = json!({"resourceSpans":[{"resource":{"attributes":[{"key":"vcs.ref.head.revision","value":{"stringValue":sha}}]},
        "scopeSpans":[{"spans":[{"traceId":"123456789012345678901234567890ab","spanId":"1234567890123456",
        "attributes":[{"key":"code.file.path","value":{"stringValue":"a.py"}},{"key":"code.line.number","value":{"intValue":2}}]}]}]}]});
    fs::create_dir(root.join(".traces")).unwrap();
    fs::write(root.join(".traces/test.json"), tr.to_string()).unwrap();
    let response = call(
        json!({"_tool":"inspect_trace","project_path":root,"trace_file":".traces/test.json","revision":"0000"}),
    );
    assert_eq!(
        response["result"]["structuredContent"]["rows"][0]["provenance"], "observed",
        "{response}"
    );
    let cold = call(
        json!({"_tool":"inspect_trace","project_path":root,"trace_file":".traces/test.json","compare_static":true}),
    );
    assert_eq!(
        cold["result"]["structuredContent"]["rows"][0]["data"]["card_current"], true,
        "{cold}"
    );
    let sarif = json!({"version":"2.1.0","runs":[{"tool":{"driver":{"name":"lint"}},
        "versionControlProvenance":[{"revisionId":sha}],
        "results":[{"ruleId":"W001","message":{"text":"SECRET"},
        "locations":[{"physicalLocation":{"artifactLocation":{"uri":"a.py"},"region":{"startLine":2}}}]}]}]});
    fs::write(root.join("lint.sarif"), sarif.to_string()).unwrap();
    let query = json!({"_tool":"inspect_sarif","project_path":root,"report_file":"lint.sarif"});
    let findings = call(query.clone());
    let first = &findings["result"]["structuredContent"]["rows"][0];
    assert_eq!(first["data"]["rule"], "W001", "{findings}");
    assert_eq!(first["data"]["verification"], "git_head");
    assert!(!findings.to_string().contains("SECRET"));
    fs::write(root.join("a.py"), pricing("fee").replace("* 2", "* 3")).unwrap();
    let stale = call(query);
    assert_eq!(stale["result"]["structuredContent"]["total"], 0, "{stale}");
    assert_eq!(stale["result"]["structuredContent"]["incomplete"], true);
    let context = call(json!({"project_path":root,"file":"a.py","symbol":"fee","structured":true}));
    assert_eq!(
        context["result"]["structuredContent"]["revision"], sha,
        "{context}"
    );
    let response = call(json!({"_tool":"analyze_changes","project_path":root,"depth":1}));
    let rows = response["result"]["structuredContent"]["rows"]
        .as_array()
        .expect("working diff");
    assert!(
        rows.iter()
            .any(|r| r["kind"] == "change" && r["file"] == "a.py"),
        "{response}"
    );
    assert!(
        rows.iter().any(|r| r["kind"] == "caller" && r["line"] == 5),
        "{response}"
    );
    drop(call);
    assert!(child.wait().unwrap().success());
}

fn client() -> (std::process::Child, impl FnMut(Value) -> Value) {
    start_client(Command::new(env!("CARGO_BIN_EXE_codewaymark-mcp")))
}

fn start_client(mut command: Command) -> (std::process::Child, impl FnMut(Value) -> Value) {
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let stdout = child.stdout.take().unwrap();
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        for line in BufReader::new(stdout).lines() {
            if tx.send(line.unwrap()).is_err() {
                break;
            }
        }
    });
    let mut stdin = child.stdin.take().unwrap();
    let mut id = 0;
    let mut request = move |method: &str, params: Value| {
        id += 1;
        let mut msg = json!({"jsonrpc":"2.0", "method":method, "params":params});
        let notify = method.starts_with("notifications/");
        if !notify {
            msg["id"] = json!(id);
        }
        writeln!(stdin, "{msg}").unwrap();
        if notify {
            return Value::Null;
        }
        loop {
            let line = rx
                .recv_timeout(Duration::from_secs(30))
                .unwrap_or_else(|e| panic!("{method} #{id}: {e}"));
            let reply: Value = serde_json::from_str(&line).unwrap();
            if reply["id"] == id {
                return reply;
            }
        }
    };
    let hello = request(
        "initialize",
        json!({"protocolVersion":"2025-06-18", "capabilities":{},
               "clientInfo":{"name":"codewaymark-test","version":"1"}}),
    );
    assert_eq!(hello["result"]["serverInfo"]["name"], "codewaymark-mcp");
    assert_eq!(
        hello["result"]["serverInfo"]["version"],
        env!("CARGO_PKG_VERSION")
    );
    assert!(
        hello["result"]["capabilities"]["tools"].is_object(),
        "{hello}"
    );
    request("notifications/initialized", json!({}));
    let list = request("tools/list", json!({}));
    let tools = list["result"]["tools"].as_array().unwrap();
    assert!(list.to_string().contains(".codewaymark/"));
    assert!(tools.iter().any(|tool| tool["name"] == "get_context"));
    assert!(tools.iter().any(|tool| tool["name"] == "audit_flows"));
    for name in [
        "get_context",
        "navigate",
        "get_architecture",
        "get_feature",
        "discover_flows",
        "analyze_async",
        "build_flow",
        "trace_flow",
        "audit_flows",
        "analyze_changes",
        "inspect_trace",
        "inspect_sarif",
    ] {
        let schema = &tools
            .iter()
            .find(|t| t["name"] == name)
            .expect("missing MCP tool")["inputSchema"];
        assert!(schema["properties"]["cursor"].is_object(), "{schema}");
        if name == "analyze_async" {
            for option in ["deep", "diagnostics_only", "group_by_cause", "predict"] {
                assert!(schema["properties"].get(option).is_none(), "{schema}");
            }
        }
    }
    // Codex requests both catalogs when discovering the available MCP tools.
    for (method, key) in [
        ("resources/list", "resources"),
        ("resources/templates/list", "resourceTemplates"),
    ] {
        assert_eq!(request(method, json!({}))["result"][key], json!([]));
    }
    let call = move |mut args: Value| {
        let name = if let Some(tool) = args.as_object_mut().unwrap().remove("_tool") {
            tool.as_str().unwrap().to_string()
        } else if args.get("manifest").is_some() {
            "audit_flows".into()
        } else {
            "get_context".into()
        };
        let mut params = json!({"name":name});
        if let Some(meta) = args.as_object_mut().unwrap().remove("_meta") {
            params["_meta"] = meta;
        }
        params["arguments"] = args;
        request("tools/call", params)
    };
    (child, call)
}

#[test]
fn catalog30_same_contract_in_six_languages_without_saved_scenarios() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let fixtures = [
        (
            "rates.py",
            "def validAmount(n):\n    if n <= 0: return False\n    return True",
            "validAmount",
        ),
        (
            "stock.rs",
            "fn has_stock(n:i32)->bool { if n <= 0 { return false; } true }",
            "has_stock",
        ),
        (
            "quote.js",
            "function allowQuote(n) { if (n <= 0) return false; return true; }",
            "allowQuote",
        ),
        (
            "amount.ts",
            "export const validSize = (n: number) => { if (n <= 0) return false; return true; };",
            "validSize",
        ),
        (
            "Parcel.cs",
            "class Parcel { public bool CanShip(int n) { if (n <= 0) return false; return true; } }",
            "CanShip",
        ),
        (
            "Item.java",
            "class Item { boolean mayReserve(int n) { if (n <= 0) return false; return true; } }",
            "mayReserve",
        ),
    ];
    for (name, code, _) in fixtures {
        fs::write(root.join(name), code).unwrap();
    }
    let (mut child, mut call) = client();
    for (name, _, method) in fixtures {
        let response = call(
            json!({"project_path":root,"task":format!("When does {method} return false?"),"wait_for_index":true}),
        );
        let line = text(&response).lines().next().unwrap();
        assert!(
            line.starts_with(name)
                && line.contains("[rule]")
                && line
                    .to_lowercase()
                    .contains("n <= 0 → false · иначе → true"),
            "{name} {response}"
        );
    }
    let doc = fs::read_to_string(root.join(".codewaymark/index.md")).unwrap();
    assert_eq!(doc.matches("n <= 0 →").count(), 6, "{doc}");
    drop(call);
    assert!(child.wait().unwrap().success());
}

#[test]
fn catalog30_opens_without_a_map_and_follows_edits_across_restarts() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let path = root.join(".codewaymark/index.md");
    let src = root.join("limits.py");
    let rule = |op| {
        format!(
            "def allow_order(stock):\n    if stock {op} 0:\n        return False\n    return True\n"
        )
    };
    fs::write(&src, rule("<=")).unwrap();
    fs::write(root.join("orders.py"), "from limits import allow_order\ndef submit_order(n):\n    return allow_order(n)\nsubmit_order(2)\n").unwrap();
    fs::write(
        root.join("tax.rs"),
        "pub fn tax_band(cost:i32)->i32 { if cost < 5 { return 1; } 2 }",
    )
    .unwrap();
    fs::write(
        root.join("test_limits.py"),
        "from limits import allow_order\ndef test_order():\n    assert allow_order(2)\n",
    )
    .unwrap();
    let query = json!({"project_path":root,"task":"How does submit_order check stock in allow_order?", "wait_for_index":true});
    let (mut child, mut call) = client();
    let result = call(query.clone());
    let first = text(&result);
    assert!(path.is_file(), "missing automatic catalogue; {first}");
    let doc = fs::read_to_string(&path).unwrap();
    for item in [
        "submit_order",
        "allow_order",
        "stock <= 0 → False",
        "../limits.py#L2",
        "tax_band",
        "cost < 5 → 1",
        "test_limits.py",
    ] {
        assert!(doc.contains(item), "{item} absent from {doc}");
    }
    assert!(
        first.starts_with("limits.py:2 [rule]") && first.contains("stock <= 0 → False"),
        "{first}"
    );
    assert!(!root.join(".codewaymark/scenarios/registry.json").exists());
    fs::write(&src, format!("\n{}", rule("<"))).unwrap();
    wait_for(
        "updated condition and coordinates without an MCP rebuild",
        || {
            fs::read_to_string(&path).is_ok_and(|s| {
                s.contains("stock < 0 → False")
                    && s.contains("../limits.py#L3")
                    && !s.contains("stock <= 0")
            })
        },
    );
    let saved = fs::read(&path).unwrap();
    drop(call);
    assert!(child.wait().unwrap().success());
    let (mut child, mut call) = client();
    let answer = call(query.clone());
    assert!(text(&answer).starts_with("limits.py:3 [rule]"), "{answer}");
    assert_eq!(fs::read(&path).unwrap(), saved);
    fs::remove_file(src).unwrap();
    wait_for("removed rule", || {
        fs::read_to_string(&path).is_ok_and(|s| !s.contains("stock < 0"))
    });
    assert!(!text(&call(query)).contains("[rule]"));
    drop(call);
    assert!(child.wait().unwrap().success());
}

#[test]
fn coverage_and_slice_are_separate_from_plain_context() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    fs::write(
        root.join("price.py"),
        "\n\ndef price(amount):\n    return amount\n",
    )
    .unwrap();
    fs::write(root.join("read.py"), "def read():\n    return price(1)\n").unwrap();
    let (mut child, mut call) = client();
    let args = json!({"_tool":"inspect_coverage","project_path":root,"page_size":1});
    let first = call(args.clone());
    let data = &first["result"]["structuredContent"];
    assert_eq!(data["total"], 2, "{first}");
    assert_eq!(data["rows"][0]["kind"], "coverage");
    assert_eq!(data["rows"][0]["data"]["membership"], "unknown");
    assert_eq!(data["rows"][0]["data"]["count_basis"], "project_index");
    let mut next = args;
    next["cursor"] = data["next_cursor"].clone();
    assert!(next["cursor"].is_string());
    fs::write(root.join("Cargo.toml"), "[workspace]\n").unwrap();
    let stale = call(next);
    assert!(stale.to_string().contains("cursor"), "{stale}");
    let invalid = call(json!({"project_path":root,"file":"price.py","slice":true}));
    assert!(invalid.to_string().contains("slice"), "{invalid}");
    let res = call(json!({"project_path":root,"file":"price.py","symbol":"price","slice":true}));
    let data = &res["result"]["structuredContent"];
    assert_eq!(data["rows"][0]["kind"], "slice_summary", "{res}");
    assert_eq!(data["rows"][0]["line"], 3);
    child.kill().unwrap();
    child.wait().unwrap();
}

#[test]
fn configured_typescript_resolves_local_package_metadata() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    fs::create_dir(root.join("lib")).unwrap();
    fs::write(
        root.join("tsconfig.json"),
        r#"{"compilerOptions":{"moduleResolution":"node"},"files":["run.ts"]}"#,
    )
    .unwrap();
    fs::write(root.join("lib/package.json"), r#"{"types":"api.ts"}"#).unwrap();
    fs::write(root.join("lib/api.ts"), "export function send(){}").unwrap();
    fs::write(
        root.join("run.ts"),
        "import {send} from './lib'; export function run(){send();}",
    )
    .unwrap();
    let (mut child, mut call) = client();
    let args = json!({"_tool":"inspect_coverage","project_path":root,"configuration":"tsconfig.json","file":"run.ts","symbol":"run"});
    let response = call(args.clone());
    let data = &response["result"]["structuredContent"];
    assert_eq!(data["readiness"], "found", "{response}");
    assert_eq!(data["rows"][0]["to"]["file"], "lib/api.ts");
    fs::write(root.join("lib/package.json"), r#"{"types":"other.ts"}"#).unwrap();
    let response = call(args);
    let data = &response["result"]["structuredContent"];
    assert_eq!(data["readiness"], "empty", "{response}");
    assert_eq!(data["incomplete"], true, "{response}");
    child.kill().unwrap();
    child.wait().unwrap();
}

#[test]
fn configured_typescript_hierarchy_tracks_closed_files_and_config_changes() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    fs::write(
        root.join("api.ts"),
        "export function put(v: number) { return v; }",
    )
    .unwrap();
    fs::write(
        root.join("worker.ts"),
        "import { put } from './api';\nexport function send(){return put(9);}",
    )
    .unwrap();
    let cfg = root.join("tsconfig.json");
    fs::write(&cfg, r#"{"files":["worker.ts"]}"#).unwrap();
    fs::write(root.join("tsconfig.other.json"), r#"{"files":["api.ts"]}"#).unwrap();
    let (mut child, mut call) = client();
    let args = json!({"_tool":"inspect_coverage","project_path":root,"configuration":"tsconfig.json","file":"api.ts","symbol":"put"});
    let result = call(args.clone());
    let rows = result["result"]["structuredContent"]["rows"]
        .as_array()
        .unwrap_or_else(|| panic!("{result}"));
    assert!(
        rows.iter()
            .any(|r| r["kind"] == "caller" && r["file"] == "worker.ts" && r["line"] == 2),
        "{result}"
    );
    assert!(
        rows.iter()
            .any(|r| r["file"] == "api.ts" && r["data"]["membership"] == "imported")
    );
    let first = rows.iter().find(|r| r["kind"] == "caller").unwrap();
    assert_eq!(first["data"]["configuration"], "tsconfig.json");
    assert_eq!(first["data"]["program_sha256"].as_str().unwrap().len(), 64);
    let mut other = args.clone();
    other["configuration"] = json!("tsconfig.other.json");
    let outside = call(other);
    assert!(
        !outside["result"]["structuredContent"]["rows"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["kind"] == "caller")
    );
    fs::write(&cfg, r#"{"files":["api.ts"]}"#).unwrap();
    let result = call(args);
    let rows = result["result"]["structuredContent"]["rows"]
        .as_array()
        .unwrap();
    assert!(!rows.iter().any(|r| r["kind"] == "caller"), "{result}");
    assert!(
        rows.iter()
            .any(|r| r["file"] == "worker.ts" && r["data"]["membership"] == "outside")
    );
    fs::write(&cfg, r#"{"include":["**/*.ts"],"exclude":["worker.ts"]}"#).unwrap();
    let response = call(
        json!({"_tool":"inspect_coverage","project_path":root,"configuration":"tsconfig.json","file":"worker.ts","symbol":"send"}),
    );
    let data = &response["result"]["structuredContent"];
    assert_eq!(data["incomplete"], true, "{response}");
    assert_eq!(data["readiness"], "outside");
    fs::write(&cfg, r#"{"include":["**/*.ts"]}"#).unwrap();
    let response = call(
        json!({"_tool":"inspect_coverage","project_path":root,"configuration":"tsconfig.json","file":"worker.ts","symbol":"send"}),
    );
    let data = &response["result"]["structuredContent"];
    assert_eq!(data["readiness"], "found", "{response}");
    assert!(
        data["rows"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["kind"] == "call" && r["to"]["file"] == "api.ts")
    );
    child.kill().unwrap();
    child.wait().unwrap();
}

#[test]
fn control_flow_reports_a_gap_for_a_selected_razor_method() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    fs::write(
        root.join("Panel.razor"),
        "<p>Example</p>\n@code {\n int Read(int n) { return n; }\n}",
    )
    .unwrap();
    let (mut child, mut call) = client();
    let mut args =
        json!({"project_path":root,"file":"Panel.razor","symbol":"Read","control_flow":true});
    let response = call(args.clone());
    args["symbol"] = json!("Panel");
    let invalid = call(args);
    drop(call);
    assert!(child.wait().unwrap().success());
    let report = &response["result"]["structuredContent"];
    assert_eq!(report["incomplete"], true, "{response}");
    assert_eq!(report["total"], 1);
    let gap = &report["rows"][0];
    assert_eq!(gap["file"], "Panel.razor");
    assert_eq!(gap["line"], 3);
    assert_eq!(gap["kind"], "control_gap");
    assert!(
        gap["data"]["reason"]
            .as_str()
            .unwrap()
            .contains("unsupported")
    );
    assert_eq!(gap["data"]["hint"], "slice");
    assert!(invalid["result"]["isError"] == true || invalid["error"].is_object());
}

#[test]
fn context26_keeps_individual_compiler_sites_without_guessing_an_aggregate_argument() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    fs::write(
        root.join("Sale.cs"),
        "class Sale {\n int Id(int n) => n;\n void Run(int a, int b) {\n  Id(a); Id (b);\n  Id(a); Id(a);\n  System.Console.WriteLine(\"PRIVATE_LITERAL\");\n }\n}",
    )
    .unwrap();
    let (mut child, mut call) = client();
    let response = call(
        json!({"project_path":root,"file":"Sale.cs","symbol":"Run","structured":true,"budget_tokens":8000}),
    );
    drop(call);
    assert!(child.wait().unwrap().success());
    let report = &response["result"]["structuredContent"];
    let rows = report["rows"]
        .as_array()
        .unwrap_or_else(|| panic!("{response}"));
    let edge = rows
        .iter()
        .find(|r| r["kind"] == "calls" && r["line"] == 4)
        .unwrap();
    assert_eq!(edge["data"]["arguments"], "");
    let calls: Vec<_> = rows
        .iter()
        .filter(|r| r["kind"] == "call" && r["line"] == 5)
        .collect();
    assert_eq!(calls.len(), 2, "{report}");
    assert_ne!(calls[0]["data"]["span"], calls[1]["data"]["span"]);
    assert_eq!(calls[0]["data"]["argument_parameters"], json!(["n"]));
    let id = &calls[0]["data"]["symbol_id"];
    assert!(id.is_string() && id == &calls[1]["data"]["symbol_id"]);
    assert!(!report.to_string().contains("PRIVATE_LITERAL"));
    assert!(
        rows.iter()
            .filter_map(|row| row["data"]["symbol_id"].as_str())
            .all(|id| !id.contains(root.to_str().unwrap()))
    );
}

#[test]
fn control_flow_reports_versioned_writes_and_joins_without_source_text() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    fs::create_dir(root.join("src")).unwrap();
    fs::write(root.join("src/price.py"),"def price(flag):\n    amount = 'sensitive string'\n    if flag:\n        amount = 2\n    return amount\n").unwrap();
    let (mut child, mut call) = client();
    let args = json!({"project_path":root,"file":"src\\price.py","symbol":"price","control_flow":true,"value":"amount","budget_tokens":8000});
    let response = call(args.clone());
    let data = &response["result"]["structuredContent"];
    let rows = data["rows"]
        .as_array()
        .unwrap_or_else(|| panic!("{response}"));
    assert!(
        rows.iter()
            .any(|r| r["kind"] == "block" && r["data"]["kind"] == "branch"),
        "{data}"
    );
    assert!(
        rows.iter()
            .any(|r| r["kind"] == "version" && r["data"]["kind"] == "phi")
    );
    assert!(rows.iter().all(|r| r["file"] == "src/price.py"));
    assert!(rows.iter().any(|r| r["kind"] == "use" && r["line"] == 5));
    assert!(
        rows.iter()
            .any(|r| r["kind"] == "exit" && r["line"] == 5 && r["data"]["kind"] == "value")
    );
    assert!(!data.to_string().contains("sensitive string"));
    let mut invalid = args;
    invalid["direction"] = json!("backward");
    let error = call(invalid);
    assert!(error["result"]["isError"] == true || error["error"].is_object());
    drop(call);
    assert!(child.wait().unwrap().success());
}

#[test]
fn async_graph_keeps_separate_sites_without_tracing_helpers_or_grouping_causes() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(root.join("tasks.py"),"import time\ndef slow():\n    time.sleep(1); time.sleep(2)\nasync def first():\n    slow()\nasync def other():\n    slow()\n").unwrap();
    let (mut child, mut call) = client();
    let args = json!({"project_path":root,"_tool":"analyze_async","page_size":1});
    let mut legacy = args.clone();
    for option in ["deep", "diagnostics_only", "group_by_cause", "predict"] {
        legacy[option] = json!(true);
    }
    let report = call(legacy)["result"]["structuredContent"].clone();
    assert_eq!(report["readiness"], "ready");
    assert_eq!(report["total"], 2, "{report}");
    assert_eq!(report, call(args.clone())["result"]["structuredContent"]);
    let mut args = args;
    args["cursor"] = report["next_cursor"].clone();
    let next = call(args);
    let first = &report["rows"][0];
    let last = &next["result"]["structuredContent"]["rows"][0];
    assert_ne!(first["data"]["column"], last["data"]["column"]);
    for row in [first, last] {
        assert_eq!(row["line"], 3);
        assert!(row.get("to").is_none());
        let d = &row["data"];
        assert_eq!(d["from"], "slow");
        assert_eq!(d["to"], "time.sleep");
        assert_eq!(d["relation"], "blocking");
        assert_eq!(d["approximate"], true);
        for key in ["cause", "steps", "diagnostic", "prediction", "lifecycle"] {
            assert!(d.get(key).is_none(), "{d}");
        }
    }
    drop(call);
    assert!(child.wait().unwrap().success());
}

#[test]
fn async_graph_reuses_overloaded_declaration_lines_as_symbol_filters() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    fs::write(
        root.join("Case.cs"),
        r#"class C
{
    [System.Obsolete]
    async Task Run() {
        await Run(1);
    }
    [System.Obsolete]
    async Task Run(int i) {
        await Task.Delay(i);
    }
}"#,
    )
    .unwrap();
    let (mut child, mut call) = client();
    let mut args = json!({"_tool":"analyze_async","project_path":root,"path":"Case.cs"});
    let all = call(args.clone());
    let rows = all["result"]["structuredContent"]["rows"]
        .as_array()
        .unwrap();
    assert_eq!(rows.len(), 2, "{all}");
    let caller = rows.iter().find(|row| row["line"] == 5).unwrap();
    let callee = rows.iter().find(|row| row["line"] == 9).unwrap();
    assert_eq!(caller["data"]["declaration"], 4, "{rows:?}");
    assert_eq!(caller["to"]["line"], 8);
    assert_eq!(callee["data"]["declaration"], caller["to"]["line"]);
    for row in [caller, callee] {
        args["symbol"] = row["data"]["from"].clone();
        args["line"] = row["data"]["declaration"].clone();
        let response = call(args.clone());
        assert_eq!(
            response["result"]["structuredContent"]["rows"],
            json!([row]),
            "{response}"
        );
    }
    drop(call);
    assert!(child.wait().unwrap().success());
}

#[test]
fn async_graph_filters_by_caller_and_tracks_target_after_reindexing() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    fs::write(root.join("handler.py"),"from remote import load\nasync def serve():\n    await load()\nasync def detached():\n    await client.send('sensitive string')\n").unwrap();
    let api = "async def load():\n    return 2\n";
    fs::write(root.join("remote.py"), api).unwrap();
    let (mut child, mut call) = client();
    let mut scan = |symbol: &str| {
        let response = call(json!({"project_path":root,"_tool":"analyze_async",
            "path":"handler.py","symbol":symbol}));
        response["result"]["structuredContent"].clone()
    };
    let report = scan("serve");
    assert_eq!(report["total"], 1, "{report}");
    let row = &report["rows"][0];
    assert_eq!(row["line"], 3);
    assert_eq!(row["data"]["relation"], "await");
    assert_eq!(row["to"], json!({"file":"remote.py","line":1}));
    let external = scan("detached");
    assert_eq!(external["total"], 1, "{external}");
    assert_eq!(external["rows"][0]["data"]["to"], "client.send");
    assert!(!external.to_string().contains("sensitive string"));
    fs::write(root.join("remote.py"), format!("\n{api}")).unwrap();
    let mut updated = false;
    for _ in 0..80 {
        std::thread::sleep(std::time::Duration::from_millis(100));
        let page = scan("serve");
        if page["incomplete"] == false
            && page["rows"][0]["to"]["line"] == 2
            && page["snapshot"] != report["snapshot"]
        {
            updated = true;
            break;
        }
    }
    drop(call);
    assert!(child.wait().unwrap().success());
    assert!(updated, "async target did not follow publication");
}

#[test]
fn discover_and_refresh_async_graph_without_a_map() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let path = root.join("orders.py");
    let src =
        "async def charge():\n    return 17\nasync def checkout():\n    charge()\n    return 1\n";
    fs::write(&path, src).unwrap();
    let (mut child, mut call) = client();
    let query =
        json!({"project_path":root,"_tool":"analyze_async","path":"orders.py","symbol":"checkout"});
    let response = call(query.clone());
    let page = &response["result"]["structuredContent"];
    assert_eq!(page["total"], 1, "{response}");
    assert_eq!(page["rows"][0]["line"], 4);
    assert_eq!(page["rows"][0]["data"]["relation"], "call");
    assert_eq!(page["rows"][0]["data"]["to"], "charge");
    let flows = call(json!({"project_path":root,"_tool":"discover_flows","path":"orders.py"}));
    let scenarios = flows["result"]["structuredContent"]["rows"]
        .as_array()
        .unwrap_or_else(|| panic!("{flows}"));
    assert!(
        scenarios.iter().any(|r| r["kind"] == "scenario"
            && r["data"]["from"] == "checkout"
            && r["data"]["effect"]["line"].is_number()),
        "{flows}"
    );
    assert!(!root.join(".codewaymark/cards/.audit.json").exists());
    fs::write(&path, src.replace("    charge()", "    await charge()")).unwrap();
    let mut fixed = false;
    for _ in 0..80 {
        std::thread::sleep(std::time::Duration::from_millis(100));
        let response = call(query.clone());
        let page = &response["result"]["structuredContent"];
        if page["total"] == 1
            && page["incomplete"] == false
            && page["rows"][0]["data"]["relation"] == "await"
            && page["rows"][0]["line"] == 4
        {
            fixed = true;
            break;
        }
    }
    child.kill().unwrap();
    child.wait().unwrap();
    assert!(fixed, "async facts did not follow publication");
}

#[test]
fn ordinary_indexing_does_not_activate_a_debug_manifest() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    fs::create_dir_all(root.join("docs/flows")).unwrap();
    fs::write(
        root.join("docs/flows/graph.json"),
        json!({"sources":{"sample":"b".repeat(40)},"flows":{}}).to_string(),
    )
    .unwrap();
    fs::write(root.join("price.py"), pricing("rate")).unwrap();
    let (mut child, mut call) = client();
    let page = call(json!({"project_path":root,"_tool":"get_architecture","level":"file"}));
    assert!(text(&page).contains("price.py"), "{page}");
    let path = root.join(".codewaymark/cards/.audit.json");
    let automatic = path.exists();
    let audit = call(json!({"project_path":root,"_tool":"audit_flows","revision":"b".repeat(40)}));
    assert!(path.exists(), "{audit}");
    child.kill().unwrap();
    child.wait().unwrap();
    assert!(!automatic);
}

#[test]
fn trace_compares_calls_without_adding_async_predictions() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let rev = "a".repeat(40);
    fs::write(
        root.join("race.js"),
        "async function race(left, right) {\n await Promise.race([left, right]);\n}",
    )
    .unwrap();
    let trace = json!({"resourceSpans":[{"resource":{"attributes":[{"key":"vcs.ref.head.revision","value":{"stringValue":rev}}]},
       "scopeSpans":[{"spans":[{"traceId":"a".repeat(32),"spanId":"b".repeat(16),
       "startTimeUnixNano":"10","endTimeUnixNano":"32",
       "attributes":[{"key":"code.file.path","value":{"stringValue":"race.js"}},{"key":"code.line.number","value":{"intValue":2}}]}]}]}]});
    fs::write(root.join("sample.json"), trace.to_string()).unwrap();
    let (mut child, mut call) = client();
    let inspect = |compare| json!({"_tool":"inspect_trace","project_path":root,"trace_file":"sample.json","revision":rev,"compare_static":compare});
    let raw = call(inspect(false));
    let res = call(inspect(true));
    drop(call);
    assert!(child.wait().unwrap().success());
    let observed = &raw["result"]["structuredContent"]["rows"][0]["data"];
    assert_eq!(observed["duration_ns"], 22, "{raw}");
    assert!(observed["static_prediction"].is_null());
    let row = &res["result"]["structuredContent"]["rows"][0];
    assert!(row["data"].get("static_prediction").is_none(), "{res}");
    assert_eq!(row["data"]["duration_ns"], 22);
    assert_eq!(row["provenance"], "observed");
    assert_eq!(res["result"]["structuredContent"]["total"], 1);
}

#[test]
fn coverage_accepts_relative_windows_paths_and_rejects_traversal() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    fs::create_dir(root.join("pkg")).unwrap();
    fs::write(root.join("pkg/tsconfig.json"), r#"{"files":["run.ts"]}"#).unwrap();
    fs::write(root.join("pkg/run.ts"), "export function run(){}").unwrap();
    let (mut child, mut call) = client();
    let mut args = json!({"_tool":"inspect_coverage","project_path":root,"configuration":r"pkg\tsconfig.json","file":r"pkg\run.ts"});
    let response = call(args.clone());
    let data = &response["result"]["structuredContent"];
    assert_eq!(data["rows"][0]["data"]["membership"], "root", "{response}");
    args["file"] = json!("../private.ts");
    let response = call(args);
    assert!(response.to_string().contains("relative"), "{response}");
    drop(call);
    assert!(child.wait().unwrap().success());
}

#[test]
fn audit24_typescript_explicit_member_requires_compatible_unique_method() {
    let (mut child, mut call) = client();
    for (heritage, parameter, matched) in [
        ("implements Shop", "number", true),
        ("", "number", false),
        ("implements Shop", "string", false),
    ] {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let source = format!(
            "interface Shop {{\n pay(n: number): number;\n}}\ninterface Price {{\n total(n: number): number;\n}}\nclass Impl {heritage} {{\n constructor(private price: Price) {{}}\n pay(n: {parameter}) {{\n return this.price.total(n);\n }}\n}}"
        );
        fs::write(root.join("shop.ts"), source).unwrap();
        let manifest = root.join("graph.json");
        let rev = "a".repeat(40);
        fs::write(
            &manifest,
            json!({"sources":{"sample":rev},"flows":{"orders":{"parts":["step.json"]}}})
                .to_string(),
        )
        .unwrap();
        fs::write(root.join("step.json"),json!({"flow":"orders","nodes":{"a":{"type":"Shop"},"b":{"type":"Price"}},
            "edges":[{"step":1,"from":"a","to":"b","source":"shop.ts:9-11","kind":"call","contract":"Price.total(n)"}]}).to_string()).unwrap();
        let response = call(
            json!({"project_path":root,"manifest":manifest,"revision":rev,"source":"sample","structured":true,"budget_tokens":8000}),
        );
        let step = &response["result"]["structuredContent"]["rows"][0]["data"];
        assert_eq!(step["coverage"] == "matched", matched, "{response}");
        if matched {
            assert_eq!(step["evidence"], "implementation_call");
            assert_eq!(step["link"]["provenance"], "TypeScript");
        }
    }
    drop(call);
    assert!(child.wait().unwrap().success());
}

#[test]
fn audit23_alternatives_and_generic_dispatch_keep_receiver_identity() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    fs::write(root.join("orders.py"),"class Queue:\n    def push(self): pass\n    def pull(self): pass\n    def start(self, flag):\n        if flag: self.push()\n        else: self.pull()\n").unwrap();
    fs::write(root.join("messages.ts"),"class Bus {\n  dispatch<T>(msg: T){}\n}\nclass Sender {\n  publish(bus: Bus){\n    bus.dispatch<string>('event');\n  }\n}\n").unwrap();
    let manifest = root.join("graph.json");
    let rev = "a".repeat(40);
    fs::write(
        &manifest,
        json!({"sources":{"sample":rev},"flows":{"orders":{"parts":["step.json"]}}}).to_string(),
    )
    .unwrap();
    let call_step = |step, to| json!({"step":step,"from":"b","to":to,"source":"messages.ts:6","kind":"call","contract":"bus.dispatch<string>(msg)"});
    fs::write(root.join("step.json"),json!({"flow":"orders","nodes":{
        "a":{"type":"Queue"},"b":{"type":"Sender"},"c":{"type":"Proxy / Bus"},"d":{"type":"Wrong.Bus"}},
        "edges":[{"step":1,"from":"a","to":"b","source":"orders.py:4-6","kind":"write","contract":"push() | pull()"},
            call_step(2,"c"),call_step(3,"d"),
            {"step":4,"from":"b","to":"c","source":"messages.ts:6","kind":"call","contract":"bus.dispatch<number>(123)"}]}).to_string()).unwrap();
    let (mut child, mut call) = client();
    let response = call(
        json!({"project_path":root,"manifest":manifest,"revision":rev,"source":"sample","structured":true,"budget_tokens":8000}),
    );
    drop(call);
    assert!(child.wait().unwrap().success());
    let rows = &response["result"]["structuredContent"]["rows"];
    let first = &rows[0]["data"];
    assert_eq!(first["coverage"], "partial", "{response}");
    assert_ne!(first["chain"], "linked");
    assert_eq!(first["operations"][0]["line"], 5);
    assert_eq!(first["operations"][1]["line"], 6);
    assert_eq!(rows[1]["data"]["coverage"], "matched", "{response}");
    assert_eq!(rows[2]["data"]["coverage"], "partial", "{response}");
    assert_eq!(rows[3]["data"]["coverage"], "none", "{response}");
    assert_eq!(rows[3]["data"]["operations"][0]["status"], "missing");
}

#[test]
fn audit_write_route_requires_the_named_value_and_field() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let rev = "a".repeat(40);
    fs::write(root.join("Feed.cs"),"class Feed {\n public void Send(Store store, int amount, int other){\n store.Save(amount, other);\n store.Change(amount);\n }\n}").unwrap();
    fs::write(
        root.join("Store.cs"),
        "class Store {\n public int Total;\n public void Save(int n,int m){\n Total = n;\n }\n public void Change(int n){\n n.Reset(); Total = n;\n }\n}\nstatic class Extensions {public static void Reset(this ref int value){value=0;}}",
    )
    .unwrap();
    let manifest = root.join("graph.json");
    fs::write(
        &manifest,
        json!({"sources":{"sample":rev},"flows":{"orders":{"parts":["step.json"]}}}).to_string(),
    )
    .unwrap();
    let steps = [
        "Save(amount, other) → Store.Total",
        "Save(other, amount) → Store.Total",
        "Save(amount, other) → Other.Total",
        "Save(amount, other) → Store.Balance",
        "Change(amount) → Store.Total",
    ];
    let edges:Vec<_>=steps.iter().enumerate().map(|(i,c)|json!({"step":i+1,"kind":"write","from":"a","to":"b","source":"Feed.cs:3-4","contract":c})).collect();
    fs::write(
        root.join("step.json"),
        json!({"flow":"orders","nodes":{"a":{"type":"Feed"},"b":{"type":"Store"}},"edges":edges})
            .to_string(),
    )
    .unwrap();
    let (mut child, mut call) = client();
    let res = call(
        json!({"project_path":root,"manifest":manifest,"revision":rev,"source":"sample","structured":true,"budget_tokens":8000}),
    );
    drop(call);
    assert!(child.wait().unwrap().success());
    let rows = &res["result"]["structuredContent"]["rows"];
    let first = &rows[0]["data"];
    assert_eq!(first["link"]["write"]["line"], 4, "{first}");
    assert_eq!(first["link"]["input"], "amount");
    assert_eq!(first["link"]["parameter"], "n");
    assert_eq!(first["evidence"], "write_route");
    assert_eq!(first["coverage"], "partial");
    for rejected in [1, 2, 3, 4] {
        assert!(rows[rejected]["data"].is_object());
        assert!(rows[rejected]["data"]["link"].is_null(), "{rejected}");
    }
}

#[test]
fn replace27_identifies_a_file_effect_only_in_the_declared_method() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let rev = "b".repeat(40);
    let doc = root.join("graph.json");
    fs::write(
        root.join("Archive.cs"),
        r#"using System.IO;
class Archive {
public string Store(string path, byte[] payload) {
 var draft=path+".pending";
 File.WriteAllBytes(draft,payload);
 File.Move(draft,path);
 return path;
}
}"#,
    )
    .unwrap();
    fs::write(
        &doc,
        json!({"sources":{"sample":rev},"flows":{"files":{"parts":["step.json"]}}}).to_string(),
    )
    .unwrap();
    fs::write(root.join("step.json"),json!({"flow":"files","nodes":{"a":{"type":"Archive"},"b":{"type":"Other"}},"edges":[
        {"step":1,"kind":"write","from":"a","to":"a","source":"Archive.cs:3-8","contract":"Archive.Store(string path, byte[] payload) → string"},
        {"step":2,"kind":"write","from":"a","to":"b","source":"Archive.cs:3-8","contract":"Archive.Store(path, payload) → string"},
        {"step":3,"kind":"write","from":"a","to":"a","source":"Archive.cs:3-8","contract":"Archive.Store(path, ignored) → string"}
    ]}).to_string()).unwrap();
    let (mut child, mut call) = client();
    let res = call(
        json!({"project_path":root,"manifest":doc,"source":"sample","revision":rev,"structured":true}),
    );
    let response = call(
        json!({"project_path":root,"file":"Archive.cs","symbol":"Store","structured":true,"budget_tokens":5000}),
    );
    let rows = response["result"]["structuredContent"]["rows"]
        .as_array()
        .unwrap();
    assert!(
        rows.iter()
            .any(|r| r["data"]["replacement"]["destination"] == "path"
                && r["data"]["replacement"]["input"] == "payload"
                && r["data"]["replacement"]["move_line"] == 6),
        "{response}"
    );
    drop(call);
    assert!(child.wait().unwrap().success());
    let rows = &res["result"]["structuredContent"]["rows"];
    let ok = &rows[0]["data"];
    assert_eq!(ok["evidence"], "file_replace", "{res}");
    assert_eq!(ok["coverage"], "matched");
    assert_eq!(ok["link"]["storage"]["input"], "payload");
    assert_eq!(ok["link"]["storage"]["move_line"], 6);
    assert_eq!(ok["link"]["storage"]["persistence"], "unknown");
    for i in [1, 2] {
        assert_ne!(rows[i]["data"]["coverage"], "matched");
    }
}

#[test]
fn wiring27_verifies_the_registration_file_and_rechecks_detach() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let rev = "a".repeat(40);
    fs::write(root.join("Feed.cs"),"using System;\nclass Feed {\n public event Action Changed;\n public void Send(){\n Changed?.Invoke();\n }\n}").unwrap();
    fs::write(
        root.join("View.cs"),
        "class View {\n public void Refresh() {}\n}",
    )
    .unwrap();
    let manifest = root.join("graph.json");
    fs::write(
        &manifest,
        json!({"sources":{"sample":rev},"flows":{"alerts":{"parts":["step.json"]}}}).to_string(),
    )
    .unwrap();
    fs::write(root.join("step.json"),json!({"flow":"alerts","nodes":{"a":{"type":"Feed"},"b":{"type":"View"}},"edges":[
        {"step":1,"kind":"event","from":"a","to":"b","source":"Wire.cs:3","contract":"Changed → View.Refresh()"}
    ]}).to_string()).unwrap();
    let (mut child, mut call) = client();
    for (i, detach) in ["", "feed.Changed -= view.Refresh;", ""].iter().enumerate() {
        fs::write(root.join("Wire.cs"),format!("class Wire {{\n public void Attach(Feed feed, View view){{\n feed.Changed += view.Refresh;\n {detach}\n }}\n}}")).unwrap();
        wait_for("subscription after changing wiring", || {
            let res = call(
                json!({"project_path":root,"manifest":manifest,"revision":rev,"source":"sample","structured":true}),
            );
            let report = &res["result"]["structuredContent"];
            let d = &report["rows"][0]["data"];
            report["readiness"] == "ready"
                && if i == 1 {
                    d["coverage"] == "partial"
                } else {
                    d["coverage"] == "matched"
                        && d["link"]["subscription"]["line"] == 3
                        && d["link"]["subscription"]["file"] == "Wire.cs"
                        && d["link"]["definition"]["file"] == "View.cs"
                        && d["link"]["site"]["file"] == "Feed.cs"
                }
        });
    }
    drop(call);
    assert!(child.wait().unwrap().success());
}

#[test]
fn event_audit_keeps_publication_subscription_and_handler_distinct() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let rev = "a".repeat(40);
    fs::write(root.join("Feed.cs"),"using System;\nclass Feed {\n public event Action Changed;\n public void Send(){\n Changed?.Invoke();\n }\n}").unwrap();
    fs::write(root.join("View.cs"),"class View {\n public void Attach(Feed feed){\n feed.Changed += Refresh;\n }\n void Refresh() {}\n}").unwrap();
    let manifest = root.join("graph.json");
    fs::write(
        &manifest,
        json!({"sources":{"sample":rev},"flows":{"alerts":{"parts":["step.json"]}}}).to_string(),
    )
    .unwrap();
    fs::write(root.join("step.json"),json!({"flow":"alerts","nodes":{"a":{"type":"Feed"},"b":{"type":"View"}},"edges":[
        {"step":1,"kind":"event","from":"a","to":"b","source":"Feed.cs:5","contract":"Changed → View.Refresh()"},
        {"step":2,"kind":"event","from":"a","to":"b","source":"Feed.cs:5","contract":"Missing → View.Refresh()"},
        {"step":3,"kind":"event","from":"a","to":"b","source":"Feed.cs:5","contract":"Changed → View.Missing()"},
        {"step":4,"kind":"event","from":"a","to":"b","source":"Feed.cs:5","contract":"Missing → View.Changed()"},
        {"step":5,"kind":"event","from":"a","to":"b","source":"Feed.cs:5","contract":"Other.Changed → View.Refresh()"}
    ]}).to_string()).unwrap();
    let (mut child, mut call) = client();
    let res = call(
        json!({"project_path":root,"manifest":manifest,"revision":rev,"source":"sample","structured":true}),
    );
    drop(call);
    assert!(child.wait().unwrap().success());
    let rows = &res["result"]["structuredContent"]["rows"];
    let first = &rows[0]["data"];
    assert_eq!(first["link"]["subscription"]["line"], 3, "{res}");
    assert_eq!(first["link"]["definition"]["line"], 5);
    assert_eq!(first["link"]["site"]["file"], "Feed.cs");
    assert_eq!(first["coverage"], "matched");
    assert_eq!(first["evidence"], "event_binding");
    assert_eq!(first["assessment"]["coverage_2_4"], "partial");
    assert_eq!(first["link"]["binding"]["delivery"], "unknown");
    for rejected in [1, 2, 3, 4] {
        assert!(rows[rejected]["data"]["link"].is_null(), "{rejected}");
    }
}

#[test]
fn debug_prefix_selects_exactly_one_source_on_the_wire() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let rev = "b".repeat(40);
    fs::write(root.join("price.py"), pricing("rate")).unwrap();
    let manifest = root.join("graph.json");
    fs::write(&manifest,json!({"sources":{"fork":rev,"main":"c".repeat(40)},"flows":{"price":{"parts":["step.json"]}}}).to_string()).unwrap();
    let steps:Vec<_>=["","!","@"].iter().enumerate().map(|(i,prefix)|json!({"step":i+1,"from":"a","to":"b","kind":"call","source":format!("{prefix}price.py:4-5"),"contract":"Rates.rate(amount)"})).collect();
    fs::write(
        root.join("step.json"),
        json!({"flow":"price","nodes":{"a":{"type":"Shop"},"b":{"type":"Rates"}},"edges":steps})
            .to_string(),
    )
    .unwrap();
    let (mut child, mut call) = client();
    let response = call(
        json!({"project_path":root,"manifest":manifest,"revision":rev,"source":"fork","path_prefix":"!","flow":"price","structured":true}),
    );
    child.kill().unwrap();
    child.wait().unwrap();
    let result = &response["result"]["structuredContent"];
    assert_eq!(result["total"], 1, "{response}");
    assert_eq!(result["rows"][0]["data"]["step"], 2, "{result}");
    assert_eq!(result["rows"][0]["file"], "price.py");
    assert_eq!(result["rows"][0]["data"]["source"], "!price.py:4-5");
}

#[test]
fn import_repository_is_explicit_and_rejects_non_public_locations() {
    let temp = tempfile::tempdir().unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_codewaymark-mcp"));
    command.env("CODEWAYMARK_REPOSITORIES", temp.path());
    let (mut child, mut call) = start_client(command);
    let reply = call(json!({"_tool":"import_repository","url":"file:///local/repo"}));
    child.kill().unwrap();
    child.wait().unwrap();
    assert!(reply.to_string().contains("HTTPS"), "{reply}");
    assert_eq!(fs::read_dir(temp.path()).unwrap().count(), 0);
}

#[test]
fn web_is_bound_to_one_project_and_persists_defaults_for_mcp() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    fs::write(root.join("a.py"), pricing("rate")).unwrap();
    let mut web = Command::new(env!("CARGO_BIN_EXE_codewaymark-mcp"))
        .arg("--web")
        .arg(root)
        .stdout(Stdio::piped())
        .stdin(Stdio::null())
        .spawn()
        .unwrap();
    let mut line = String::new();
    BufReader::new(web.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    let (host, key) = line
        .trim()
        .strip_prefix("http://")
        .unwrap()
        .split_once('/')
        .unwrap();
    assert!(host.starts_with("127.0.0.1:") && key.len() >= 32);
    let request = |path: &str, origin: &str, payload: Value| {
        let mut sock = std::net::TcpStream::connect(host).unwrap();
        let verb = if payload.is_null() { "GET" } else { "POST" };
        let body = payload.to_string();
        write!(sock,"{verb} /{path} HTTP/1.1\r\nHost: {host}\r\nOrigin: {origin}\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",body.len()).unwrap();
        let mut reply = String::new();
        sock.read_to_string(&mut reply).unwrap();
        reply
    };
    let origin = format!("http://{host}");
    let info = format!("{key}api/info");
    let settings = format!("{key}api/settings");
    assert!(request("api/info", &origin, Value::Null).starts_with("HTTP/1.1 404"));
    assert!(request(&info, "https://other.invalid", Value::Null).starts_with("HTTP/1.1 403"));
    let content = request(&info, &origin, Value::Null);
    assert!(content.contains("get_feature") && content.contains("build_flow"));
    assert!(content.contains("discover_flows") && content.contains("analyze_async"));
    assert!(content.contains("import_repository"));
    assert!(
        request(
            &info,
            &format!("{origin}\r\nX-CodeWaymark-Snapshot: ../other"),
            Value::Null
        )
        .starts_with("HTTP/1.1 400")
    );
    let mut config = json!({"max_hops":0,"depth":2,"budget_tokens":3000,"include_inferred":false,"include_tests":false});
    assert!(request(&settings, &origin, config.clone()).starts_with("HTTP/1.1 400"));
    config["max_hops"] = json!(2);
    assert!(request(&settings, &origin, config).starts_with("HTTP/1.1 200"));
    let call = |name: &str, args: Value| {
        request(
            &format!("{key}api/call"),
            &origin,
            json!({"name":name,"arguments":args}),
        )
    };
    assert!(call("audit_flows", json!({"manifest":"other.json"})).starts_with("HTTP/1.1 400"));
    for name in ["discover_flows", "analyze_async"] {
        assert!(call(name, json!({"path":"a.py"})).starts_with("HTTP/1.1 200"));
    }
    assert!(
        call(
            "get_context",
            json!({"project_path":"elsewhere","file":"a.py"})
        )
        .contains("compute_price")
    );
    web.kill().unwrap();
    web.wait().unwrap();
    let (mut child, mut mcp) = client();
    let req =
        json!({"project_path":root,"_tool":"build_flow","file":"a.py","symbol":"compute_price"});
    let initial = mcp(req.clone());
    text(&initial);
    let mut explicit = req;
    explicit["max_hops"] = json!(2);
    assert_eq!(text(&initial), text(&mcp(explicit)));
    let mut scoped =
        json!({"_tool":"build_flow","project_path":root,"file":"a.py","symbol":"compute_price"});
    scoped["max_hops"] = json!(1);
    assert_ne!(text(&initial), text(&mcp(scoped)));
    drop(mcp);
    assert!(child.wait().unwrap().success());
}

#[test]
fn new_handler_reconnects_an_existing_scenario_across_languages() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    fs::write(
        root.join("client.js"),
        "function checkout() {\n  fetch('/invoice');\n}\n",
    )
    .unwrap();
    let (mut child, mut call) = client();
    let request = json!({"project_path":root,"_tool":"build_flow","file":"client.js","symbol":"checkout","include_inferred":true});
    text(&call(request.clone()));
    let doc = fs::read_dir(root.join(".codewaymark/scenarios"))
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .find(|p| p.extension().is_some_and(|s| s == "md"))
        .unwrap();
    let current = || fs::read_to_string(&doc).unwrap_or_default();
    assert!(!current().contains("server.py"));
    let handler = root.join("server.py");
    fs::write(
        &handler,
        "@app.get('/invoice')\ndef invoice():\n    return 42\n",
    )
    .unwrap();
    wait_for("linked HTTP handler", || current().contains("server.py"));
    let result = call(request);
    assert!(
        result["result"]["structuredContent"]["rows"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["kind"] == "http" && row["provenance"] == "inferred"),
        "{result}"
    );
    fs::write(
        &handler,
        "@app.post('/invoice')\ndef invoice():\n    return 42\n",
    )
    .unwrap();
    wait_for("removed HTTP handler", || {
        !current().contains("server.py") && current().contains("checkout")
    });
    drop(call);
    assert!(child.wait().unwrap().success());
}

#[test]
fn published_scenarios_follow_only_their_inputs_and_survive_restart() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let file = root.join("pricing.py");
    fs::write(&file, pricing("old_rate")).unwrap();
    fs::write(root.join("ledger.py"), "def balance(): return 42\n").unwrap();
    let (mut child, mut call) = client();
    let build = |name: &str, symbol: &str| json!({"_tool":"build_flow","project_path":root,"symbol":symbol,"file":name});
    let req = build("pricing.py", "compute_price");
    let reply = call(req.clone());
    assert!(text(&reply).contains("old_rate"), "{reply}");
    let feature = call(json!({"project_path":root,"_tool":"get_feature","query":"compute_price"}));
    assert!(text(&feature).contains("pricing.py"));
    text(&call(build("ledger.py", "balance")));
    let find_doc = |name: &str| {
        fs::read_dir(root.join(".codewaymark/scenarios"))
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .find(|p| {
                p.extension().is_some_and(|e| e == "md")
                    && fs::read_to_string(p).unwrap().contains(name)
            })
            .unwrap()
    };
    let doc = find_doc("compute_price");
    let ledger = find_doc("balance");
    let stamp = || fs::metadata(&ledger).unwrap().modified().unwrap();
    let unrelated = stamp();
    let current = || fs::read_to_string(&doc).unwrap_or_default();
    assert!(current().contains("old_rate"));
    fs::write(&file, pricing("new_rate")).unwrap();
    wait_for("updated scenario without MCP call", || {
        current().contains("new_rate")
    });
    assert!(!current().contains("old_rate"));
    assert_eq!(unrelated, stamp());
    drop(call);
    assert!(child.wait().unwrap().success());
    fs::remove_file(&file).unwrap();
    let (mut child, mut call) = client();
    text(&call(
        json!({"project_path":root,"_tool":"get_architecture"}),
    ));
    assert!(current().contains("Устарел") && !current().contains("new_rate"));
    fs::write(file, pricing("recovered")).unwrap();
    wait_for("recreated entry", || current().contains("recovered"));
    assert_eq!(unrelated, stamp());
    drop(call);
    assert!(child.wait().unwrap().success());
}

#[test]
fn profile_is_opt_in_and_contains_only_timings_and_counts() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    fs::write(root.join("example.py"), "def invoice(): return 42").unwrap();
    for enabled in [true, false] {
        let mut command = Command::new(env!("CARGO_BIN_EXE_codewaymark-mcp"));
        command
            .stderr(Stdio::piped())
            .env_remove("CODEWAYMARK_PROFILE");
        if enabled {
            command.env("CODEWAYMARK_PROFILE", "1");
        }
        let (mut child, mut call) = start_client(command);
        let reply = call(
            json!({"project_path":root,"symbol":"invoice","wait_for_index":true,
            "_meta":{"codewaymark/task":42}}),
        );
        assert!(text(&reply).contains("example.py"));
        let error = call(json!({"_tool":"invoice","_meta":{"codewaymark/task":42}}));
        assert!(error["error"].is_object());
        let structured = call(json!({"project_path":root,"_tool":"get_architecture",
            "_meta":{"codewaymark/task":"invoice"}}));
        assert!(structured["result"]["structuredContent"].is_object());
        drop(call);
        assert!(child.wait().unwrap().success());
        let mut stderr = String::new();
        child
            .stderr
            .take()
            .unwrap()
            .read_to_string(&mut stderr)
            .unwrap();
        let record = stderr
            .lines()
            .find_map(|s| s.strip_prefix("CodeWaymarkProfile "));
        assert_eq!(record.is_some(), enabled, "{stderr}");
        let requests: Vec<Value> = stderr
            .lines()
            .filter_map(|s| s.strip_prefix("CodeWaymarkRequest "))
            .map(|s| serde_json::from_str(s).unwrap())
            .collect();
        assert_eq!(requests.len(), if enabled { 3 } else { 0 }, "{stderr}");
        if enabled {
            assert!(
                !stderr.contains("invoice") && !stderr.contains("example.py"),
                "{stderr}"
            );
            for (i, request) in requests.iter().enumerate() {
                assert_eq!(request["call"], i + 1);
                assert_eq!(request["task"], if i < 2 { json!(42) } else { Value::Null });
                assert!(request["elapsed_us"].is_u64());
                assert_eq!(request["failed"], i == 1);
            }
            assert_eq!(requests[0]["tool"], "get_context");
            assert_eq!(requests[0]["response_bytes"], text(&reply).len());
            assert_eq!(
                requests[0]["tokens_estimate"],
                text(&reply).len().div_ceil(3)
            );
            assert_eq!(requests[1]["tool"], "unknown");
            assert_eq!(requests[2]["response_bytes"], text(&structured).len());
        }
        if let Some(data) = record {
            let value: Value = serde_json::from_str(data).unwrap();
            for name in [
                "scan_us",
                "analysis_us",
                "replace_us",
                "materialize_us",
                "publish_us",
                "cards_us",
                "incoming_us",
                "architecture_us",
                "scenarios_us",
            ] {
                assert!(value[name].is_u64(), "{data}");
            }
            for name in ["edited", "candidates", "cards"] {
                assert_eq!(value[name], 1);
            }
            assert_eq!(value["semantic_files"], 0);
            assert_eq!(value["remapped_files"], 0);
            let measured: u64 = ["cards_us", "incoming_us", "architecture_us", "scenarios_us"]
                .iter()
                .map(|name| value[name].as_u64().unwrap())
                .sum();
            assert!((measured..=measured + 3).contains(&value["publish_us"].as_u64().unwrap()));
            assert!(value.as_object().unwrap().values().all(Value::is_u64));
        }
    }
}

#[test]
fn behavior28_russian_question_tracks_the_retry_check_after_an_edit() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let file = root.join("worker.py");
    let source = "def run(job):\n    if job.attempt >= job.retry_limit:\n        return False\n    return job.send()\n";
    fs::write(&file, source).unwrap();
    fs::write(root.join("notes.py"), "# Лимит перед повторной попыткой\n").unwrap();
    let (mut child, mut call) = client();
    let query = json!({"project_path":root,"wait_for_index":true,
        "task":"Где проверяется лимит перед повторной попыткой?"});
    let first = call(query.clone());
    assert!(text(&first).contains("worker.py:2"), "{first}");

    fs::write(&file, format!("import time\n\n{source}")).unwrap();
    wait_for("moved retry check", || {
        let reply = call(query.clone());
        text(&reply).contains("worker.py:4") && !text(&reply).contains("worker.py:2")
    });
    drop(call);
    assert!(child.wait().unwrap().success());
}

#[test]
fn decision29_tracks_the_callee_guard_after_an_edit() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    fs::write(
        root.join("shop.py"),
        "from rules import check\ndef submit(item):\n    return check(item.order_stock_limit)\n",
    )
    .unwrap();
    let file = root.join("rules.py");
    let source = "def check(n):\n    if n <= 0:\n        return False\n    return True\n";
    fs::write(&file, source).unwrap();
    let (mut child, mut call) = client();
    let query = json!({"project_path":root,"wait_for_index":true,"budget_tokens":1000,
        "task":"Where is the order stock limit enforced?"});
    let has_guard = |body: &str, location: &str| {
        body.lines().any(|line| {
            line.contains(location) && line.contains("if n <= 0:") && line.contains("shop.py:3")
        })
    };
    let first = call(query.clone());
    assert!(has_guard(text(&first), "rules.py:2"), "{first}");
    let symbol = call(json!({"project_path":root,"symbol":query["task"],"wait_for_index":true}));
    assert!(!text(&symbol).contains("decision? via"), "{symbol}");
    let small = call(json!({"project_path":root,"task":query["task"],"budget_tokens":24}));
    assert!(text(&small).len() <= 72);

    fs::write(&file, format!("\n{source}")).unwrap();
    wait_for("moved callee guard", || {
        let reply = call(query.clone());
        has_guard(text(&reply), "rules.py:3") && !has_guard(text(&reply), "rules.py:2")
    });
    drop(call);
    assert!(child.wait().unwrap().success());
}

#[test]
fn short_context_prioritizes_indexed_definition() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    fs::write(root.join("example.py"), "def invoice(): return 42").unwrap();
    fs::write(root.join("README.md"), "invoice ".repeat(100)).unwrap();
    let (mut child, mut call) = client();
    let reply = call(
        json!({"project_path":root,"symbol":"invoice","wait_for_index":true,"budget_tokens":64}),
    );
    let body = text(&reply);
    assert!(body.contains("example.py:1") && body.len() <= 192, "{body}");
    drop(call);
    assert!(child.wait().unwrap().success());
}

fn check_context(temp: &Path, a: &Path, b: &Path, call: &mut impl FnMut(Value) -> Value) {
    let query = json!({"project_path":a,"symbol":"lookup_balance"});
    // The preview must not depend on completing the cold initialization.
    fs::create_dir(a.join(".codewaymark")).unwrap();
    let lease = fs::File::create(a.join(".codewaymark/.codewaymark-init")).unwrap();
    lease.lock().unwrap();
    let first = call(query.clone());
    assert!(text(&first).contains("Предпросмотр"), "{first}");
    assert!(text(&first).contains("ledger.py:1"), "{first}");
    assert!(text(&first).contains("alpha_value"), "{first}");
    assert!(text(&first).contains("alpha_policy"), "{first}");
    assert!(!a.join(".codewaymark/index.db").exists());
    let brief = call(json!({"project_path":a,"symbol":"lookup_balance","budget_tokens":64}));
    assert!(text(&brief).contains("Предпросмотр") && text(&brief).len() <= 192);
    drop(lease);
    let second = call(json!({"project_path":b,"task":"lookup_balance"}));
    assert!(text(&second).contains("beta_value"), "{second}");
    assert!(!text(&second).contains("alpha_"), "{second}");
    wait_for("available card", || {
        a.join(".codewaymark/cards/pricing.py.json").exists()
    });
    let doc = call(json!({"project_path":a,"file":"pricing.py"}));
    assert!(text(&doc).contains("mermaid") && text(&doc).contains("old_rate"));
    let architecture = json!({"project_path":a,"_tool":"get_architecture",
        "level":"symbol","path":"pricing.py","kind":"call","page_size":1});
    let graph = call(architecture.clone());
    let link = &graph["result"]["structuredContent"]["rows"][0];
    assert_eq!(link["data"]["to"], "old_rate", "{graph}");
    assert_eq!(link["line"], 5);
    let path = call(
        json!({"project_path":a,"_tool":"trace_flow","file":"pricing.py",
        "symbol":"compute_price","target_symbol":"old_rate","max_hops":2}),
    );
    let route = &path["result"]["structuredContent"]["rows"][0];
    assert_eq!(route["data"]["steps"][0]["kind"], "call", "{path}");
    assert_eq!(route["data"]["steps"][0]["line"], 5);
    assert_eq!(route["to"]["line"], 1);
    for (field, bad) in [
        ("file", json!("../pricing.py")),
        ("symbol", json!("")),
        ("max_hops", json!(7)),
    ] {
        let mut args = json!({"project_path":a,"_tool":"trace_flow","file":"pricing.py","symbol":"compute_price"});
        args[field] = bad;
        assert_eq!(call(args)["result"]["isError"], true);
    }
    let isolated = call(json!({"project_path":b,"_tool":"get_architecture","level":"file"}));
    assert!(text(&isolated).contains("ledger.py") && !text(&isolated).contains("pricing.py"));
    for (field, invalid) in [("level", "x"), ("kind", "y"), ("path", "../a")] {
        let mut bad = architecture.clone();
        bad[field] = json!(invalid);
        assert_eq!(call(bad)["result"]["isError"], true);
    }
    let method =
        call(json!({"project_path":a,"file":"pricing.py","symbol":"compute_price","depth":2}));
    assert!(text(&method).contains("compute_price") && text(&method).contains("old_rate"));
    assert!(text(&method).contains("Сценарий"), "{method}");
    for inferred in [false, true] {
        let trace = call(
            json!({"project_path":a,"file":"pricing.py","symbol":"compute_price",
            "value":"amount","include_inferred":inferred}),
        );
        assert_eq!(
            text(&trace).contains("amount → old_rate.amount"),
            inferred,
            "{trace}"
        );
        assert_eq!(text(&trace).contains(" · inferred"), inferred, "{trace}");
    }
    let absent = call(json!({"project_path":a,"file":"pricing.py","symbol":"missing_method"}));
    assert_eq!(absent["result"]["isError"], true);
    let brief = call(json!({"project_path":a,"file":"pricing.py","budget_tokens":40}));
    assert!(text(&brief).len() <= 120);
    let manifest = temp.join("graph.json");
    let rev = "a".repeat(40);
    let span = |id: &str, line: u32| {
        json!({"traceId":"123456789012345678901234567890ab","spanId":id,"attributes":[
        {"key":"code.file.path","value":{"stringValue":"pricing.py"}},{"key":"code.line.number","value":{"intValue":line}}]})
    };
    let mut child = span("2222222222222222", 1);
    child["parentSpanId"] = json!("1111111111111111");
    fs::create_dir(a.join(".traces")).unwrap();
    fs::write(a.join(".traces/sale.json"),json!({"resourceSpans":[{"resource":{"attributes":[
       {"key":"vcs.ref.head.revision","value":{"stringValue":rev}}]},"scopeSpans":[{"spans":[span("1111111111111111",5),child]}]}]}).to_string()).unwrap();
    let trace = call(
        json!({"project_path":a,"_tool":"inspect_trace","trace_file":".traces/sale.json","revision":rev,"compare_static":true}),
    );
    assert!(
        trace["result"]["structuredContent"]["rows"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["kind"] == "parent"
                && row["data"]["static_match"]["level"] == "coordinates"),
        "{trace}"
    );
    fs::write(
        &manifest,
        json!({"sources":{"fixture":rev},"flows":{"price":{"parts":["step.json"]}}}).to_string(),
    )
    .unwrap();
    fs::write(temp.join("step.json"),json!({"flow":"price","nodes":{"a":{"type":"Shop"},"b":{"type":"Rates"}},"edges":[{"step":1,"from":"a","to":"b","kind":"call","source":"pricing.py:4-5","contract":"Rates.old_rate(amount)"}]}).to_string()).unwrap();
    let report = call(json!({"project_path":a,"manifest":manifest,"revision":rev,"flow":"price"}));
    assert!(text(&report).contains("price #1"));
    let data = call(
        json!({"project_path":a,"manifest":manifest,"revision":rev,"flow":"price","structured":true}),
    );
    let result = &data["result"]["structuredContent"];
    assert_eq!(result["revision"], rev, "{data}");
    assert_eq!(result["rows"][0]["data"]["step"], 1, "{data}");
    assert_eq!(result["rows"][0]["file"], "pricing.py");
    let suggestions =
        call(json!({"project_path":a,"manifest":manifest,"revision":rev,"suggestions_only":true}));
    assert_eq!(
        suggestions["result"]["structuredContent"]["total"], 0,
        "{suggestions}"
    );
    let unchanged =
        call(json!({"project_path":a,"manifest":manifest,"revision":rev,"drift_only":true}));
    assert_eq!(
        unchanged["result"]["structuredContent"]["total"], 0,
        "{unchanged}"
    );
    let ranked = call(
        json!({"project_path":a,"file":"pricing.py","symbol":"compute_price","focus":"old_rate"}),
    );
    assert_eq!(
        ranked["result"]["structuredContent"]["rows"][0]["line"], 5,
        "{ranked}"
    );
    let lookup = call(json!({"project_path":a,"symbol":"old_rate","structured":true}));
    assert_eq!(
        lookup["result"]["structuredContent"]["rows"][0]["file"], "pricing.py",
        "{lookup}"
    );
    let args = json!({"project_path":a,"file":"pricing.py","symbol":"old_rate","value":"amount",
        "direction":"backward","include_inferred":true});
    let back = call(args);
    assert_eq!(
        back["result"]["structuredContent"]["rows"][0]["provenance"], "inferred",
        "{back}"
    );
    for args in [
        json!({"_tool":"analyze_changes","project_path":a}),
        json!({"_tool":"inspect_trace","project_path":a,"trace_file":"../outside.json","revision":rev}),
        json!({"_tool":"inspect_sarif","project_path":a,"report_file":"../outside.sarif"}),
        json!({"project_path":a,"file":"pricing.py","direction":"backward"}),
        json!({"project_path":a,"file":"pricing.py","direction":"wrong"}),
    ] {
        let bad = call(args);
        assert!(
            bad["result"]["isError"] == true || bad["error"].is_object(),
            "{bad}"
        );
    }
    check_background_updates(a, b);
    wait_for("manual map rechecked on removal", || {
        fs::read_to_string(a.join(".codewaymark/cards/.audit.json"))
            .is_ok_and(|s| s.contains("missing_source"))
    });
    fs::write(
        b.join("ledger.py"),
        "def updated_balance():\n    return 17\n",
    )
    .unwrap();
    let updated = call(json!({"project_path":b,"file":"ledger.py"}));
    assert!(text(&updated).contains("updated_balance"));
    assert!(!text(&updated).contains("lookup_balance"));

    fs::write(a.join("README.md"), "lookup_balance uses revised_policy.").unwrap();
    fs::write(
        a.join("ledger.py"),
        "def lookup_balance():\n    return 'revised_value'\n",
    )
    .unwrap();
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let updated = call(query.clone());
        if text(&updated).contains("revised_value") && !text(&updated).contains("pending sync") {
            assert!(text(&updated).contains("revised_policy"), "{updated}");
            assert!(!text(&updated).contains("alpha_value"), "{updated}");
            assert!(!text(&updated).contains("beta_value"), "{updated}");
            break;
        }
        assert!(Instant::now() < deadline, "{updated}");
        thread::sleep(Duration::from_millis(150));
    }
    let short = call(json!({"project_path":a,"symbol":"lookup_balance","budget_tokens":64}));
    assert!((1..=192).contains(&text(&short).len()), "{short}");
    for args in [
        json!({"project_path":a.join("missing"),"symbol":"lookup_balance"}),
        json!({"project_path":a,"symbol":"lookup_balance","budget_tokens":0}),
        json!({"project_path":a,"file":"../ledger.py"}),
        json!({"project_path":a,"symbol":"lookup_balance","value":"amount"}),
        json!({"project_path":a,"file":"ledger.py","value":"amount"}),
        json!({"project_path":a,"file":"ledger.py","symbol":"lookup_balance","value":"  "}),
        json!({"project_path":a,"file":"ledger.py","depth":4}),
        json!({"project_path":a,"file":b.join("ledger.py")}),
        json!({"project_path":a}),
    ] {
        let reply = call(args);
        assert!(
            reply["result"]["isError"] == true || reply["error"].is_object(),
            "{reply}"
        );
    }
    let c = temp.join("custom");
    fs::create_dir(&c).unwrap();
    fs::write(
        c.join("ledger.custom"),
        "lookup_balance returns custom_value",
    )
    .unwrap();
    let custom = call(json!({"project_path":c,"symbol":"lookup_balance"}));
    assert!(text(&custom).contains("custom_value"), "{custom}");
    assert!(!text(&custom).contains("Предпросмотр"), "{custom}");
    let fallback = c.join(".codewaymark/cards/ledger.custom.json");
    wait_for("text-only coverage", || fallback.is_file());
    let overview = call(json!({"project_path":c,"_tool":"get_architecture"}));
    assert!(text(&overview).contains("text-only"), "{overview}");
    let snapshot = fs::read_to_string(&fallback).unwrap();
    assert!(snapshot.contains("text-only"));
    fs::write(c.join("ledger.custom"), "revised content").unwrap();
    wait_for("unindexed file update", || {
        fs::read_to_string(&fallback).is_ok_and(|new| new != snapshot)
    });
    let nested = c.join("incoming");
    fs::create_dir(&nested).unwrap();
    fs::rename(c.join("ledger.custom"), nested.join("ledger.custom")).unwrap();
    let moved = c.join(".codewaymark/cards/incoming/ledger.custom.json");
    wait_for("move into a new directory", || {
        moved.is_file() && !fallback.exists()
    });
    fs::rename(nested, c.join("archive")).unwrap();
    wait_for("directory rename", || {
        !moved.exists()
            && c.join(".codewaymark/cards/archive/ledger.custom.json")
                .is_file()
    });
}

#[test]
#[ignore = "requires the TypeScript service"]
fn value_trace_follows_a_renamed_parameter_without_editing_the_caller() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let source = root.join("money.ts");
    let provider = |name: &str| {
        format!(
            "export const price=({name}:number)=>{name};\nexport function store(charge:number){{return charge;}}\n"
        )
    };
    fs::write(&source, provider("net")).unwrap();
    fs::write(root.join("local.ts"),"import {store} from './money';\nexport function adjusted(n:number){\n const copy=n;\n const total=copy*2;\n return store(total);\n}").unwrap();
    fs::write(root.join("shop.ts"),"import {price as fee,store} from './money';\nexport function launch(n:number){\n const total=fee(n);\n return store(total);\n}").unwrap();
    let (mut child, mut call) = client();
    let trace =
        |value: &str| json!({"project_path":root,"file":"shop.ts","symbol":"launch","value":value});
    let before = call(trace("n"));
    assert!(text(&before).contains("n → price.net"), "{before}");
    let query = json!({"project_path":root,"file":"money.ts","symbol":"store",
        "value":"charge","direction":"backward","focus":"adjusted","page_size":1});
    let first = call(query.clone());
    let body = &first["result"]["structuredContent"];
    assert_eq!(body["rows"][0]["file"], "local.ts", "{first}");
    assert!(text(&first).contains("adjusted"));
    let mut next = query.clone();
    next["cursor"] = body["next_cursor"].clone();
    assert!(next["cursor"].is_string(), "{first}");
    let second = call(next.clone());
    assert_eq!(
        second["result"]["structuredContent"]["rows"][0]["file"], "shop.ts",
        "{second}"
    );
    let mut forward = trace("n");
    forward["structured"] = true.into();
    let focused = call(forward);
    let row = &focused["result"]["structuredContent"]["rows"][0];
    assert_eq!(row["data"]["parameter"], "net", "{focused}");
    assert_eq!(row["data"]["caller_line"], 2);
    assert!(
        row["data"]["callee_symbol"]
            .as_str()
            .unwrap()
            .ends_with("price")
    );
    assert_eq!(row["to"]["file"], "money.ts");
    let result = call(trace("total"));
    assert!(
        text(&result).contains("total → store.charge (результат L3)"),
        "{result}"
    );
    fs::write(&source, provider("gross")).unwrap();
    wait_for("caller updated without request", || {
        fs::read_to_string(root.join(".codewaymark/cards/shop.ts.md"))
            .is_ok_and(|s| s.contains("n → gross"))
    });
    let after = call(trace("n"));
    let stale = call(next);
    assert_eq!(stale["result"]["isError"], true, "{stale}");
    let source = call(
        json!({"project_path":root,"file":"money.ts","symbol":"price",
        "value":"gross","direction":"backward"}),
    );
    assert_eq!(
        source["result"]["structuredContent"]["rows"][0]["data"]["input"], "n",
        "{source}"
    );
    assert!(
        text(&after).contains("n → price.gross") && !text(&after).contains("price.net"),
        "{after}"
    );
    let derived =
        call(json!({"project_path":root,"file":"local.ts","symbol":"adjusted","value":"n"}));
    for step in ["n → copy", "copy → total", "total → store.charge"] {
        assert!(text(&derived).contains(step), "{derived}");
    }
    drop(call);
    assert!(child.wait().unwrap().success());
}

#[test]
fn restart_serves_saved_context_then_watches() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let source = root.join("ledger.py");
    fs::write(&source, "def get_total():\n    return 'saved_value'\n").unwrap();
    fs::write(root.join("README.md"), "get_total uses saved_policy").unwrap();
    let file = json!({"project_path":root,"file":"ledger.py","symbol":"get_total"});
    let query = json!({"project_path":root,"symbol":"get_total"});
    let (mut child, mut call) = client();
    let full = call(json!({"project_path":root,"symbol":"get_total","wait_for_index":true}));
    assert!(
        text(&full).contains("saved_value") && !text(&full).contains("Предпросмотр"),
        "{full}"
    );
    assert!(text(&call(file.clone())).contains("get_total"));
    drop(call);
    assert!(child.wait().unwrap().success());

    // Neither response may depend on the backend being ready.
    let lease = fs::File::options()
        .write(true)
        .open(root.join(".codewaymark/.codewaymark-init"))
        .unwrap();
    lease.lock().unwrap();
    let (mut child, mut call) = client();
    let saved = call(query);
    for expected in [
        "Снимок",
        "ledger.py",
        "saved_value",
        "saved_policy",
        "Сценарий",
    ] {
        assert!(text(&saved).contains(expected), "{saved}");
    }
    assert!(text(&call(file)).contains("Сценарий"));
    drop(lease);
    fs::write(&source, "def revised_total():\n    return 17\n").unwrap();
    wait_for("edit after restart without more requests", || {
        fs::read_to_string(root.join(".codewaymark/cards/ledger.py.json"))
            .is_ok_and(|s| s.contains("revised_total") && !s.contains("get_total"))
    });
    drop(call);
    assert!(child.wait().unwrap().success());
    let (mut child, mut call) = client();
    let fresh = call(json!({"project_path":root,"symbol":"revised_total","wait_for_index":true}));
    assert!(
        text(&fresh).contains("return 17") && !text(&fresh).contains("Снимок"),
        "{fresh}"
    );
    drop(call);
    assert!(child.wait().unwrap().success());
    temp.close().unwrap();
}

#[test]
#[ignore = "requires the TypeScript service"]
fn value_route_returns_to_the_exact_consumer_and_stops_at_unknown_origins() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    fs::write(root.join("factory.ts"), "export function create(raw:number){ const scaled=raw*2; return scaled; }\nexport function other(raw:number){ return 0; }\nexport function store(charge:number){}").unwrap();
    fs::write(
        root.join("shop.ts"),
        r#"import {create,other,store} from './factory';
export function launch(n:number,m:number){
 const total=create(n);
 store(total);
 const second=create(m);
 store(second);
 let reset=create(n); reset=m; store(reset);
 const ignored=other(n); store(ignored);
 {const x=create(n); store(x);} {const x=create(m); store(x);}
}"#,
    )
    .unwrap();
    let batch: String = (0..70)
        .map(|i| format!("const item{i}=create(n);\n"))
        .collect();
    fs::write(
        root.join("batch.ts"),
        format!(
            "import {{ create }} from './factory';\nexport function launch(n:number){{\n{batch}}}"
        ),
    )
    .unwrap();
    let (mut child, mut call) = client();
    let trace = |depth| json!({"project_path":root,"file":"shop.ts","symbol":"launch","value":"n","depth":depth,"structured":true});
    let forward = call(trace(3));
    let rows = forward["result"]["structuredContent"]["rows"]
        .as_array()
        .unwrap_or_else(|| panic!("{forward}"));
    let stores: Vec<_> = rows
        .iter()
        .filter(|r| r["data"]["callee"] == "store")
        .collect();
    assert_eq!(stores.len(), 1, "{forward}");
    assert_eq!(stores[0]["line"], 4);
    assert_eq!(stores[0]["data"]["source_line"], 3);
    assert_eq!(stores[0]["depth"], 3);
    assert!(stores[0]["data"]["trail"].as_array().unwrap().len() >= 2);
    assert!(rows.iter().any(|r| r["kind"] == "result"
        && r["data"]["result"] == "total"
        && r["data"]["return_line"] == 1));
    let short = call(trace(2));
    assert!(!text(&short).contains("store.charge"), "{short}");
    let mut plain = trace(3);
    plain["structured"] = false.into();
    let rendered = call(plain);
    assert!(
        text(&rendered).contains("total → store.charge (результат L3)"),
        "{rendered}"
    );
    let backward = call(
        json!({"project_path":root,"file":"factory.ts","symbol":"store","value":"charge","direction":"backward"}),
    );
    assert!(
        backward["result"]["structuredContent"]["rows"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["kind"] == "result"
                && r["data"]["input"] == "n"
                && r["data"]["result"] == "total"),
        "{backward}"
    );
    let mut batch = trace(3);
    batch["file"] = "batch.ts".into();
    let limited = call(batch);
    let report = &limited["result"]["structuredContent"];
    assert_eq!(report["incomplete"], true);
    assert!(
        report["total"].as_u64().unwrap() <= 128,
        "{}",
        report["total"]
    );
    drop(call);
    assert!(child.wait().unwrap().success());
}

#[test]
#[ignore = "requires the TypeScript service"]
fn value_route_dispatches_a_unique_factory_without_promoting_inferred_steps() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    fs::write(root.join("shop.ts"), "export interface Factory { create(offset:number, source:number): number; }\nfunction store(charge:number){}\nexport function launch(factory:Factory,n:number){\n const total=factory.create(1,n);\n store(total);\n}").unwrap();
    let implementation = "import {Factory} from './shop';\nexport class Local implements Factory {\n create(skip:number,raw:number){return raw;}\n}";
    fs::write(root.join("local.ts"), implementation).unwrap();
    let (mut child, mut call) = client();
    let trace = |include| json!({"project_path":root,"file":"shop.ts","symbol":"launch","value":"n","include_inferred":include,"structured":true});
    let direct = call(trace(false));
    assert!(!text(&direct).contains("store.charge"), "{direct}");
    let forward = call(trace(true));
    let rows = forward["result"]["structuredContent"]["rows"]
        .as_array()
        .unwrap_or_else(|| panic!("{forward}"));
    assert!(
        rows.iter().any(|r| r["kind"] == "dispatch"
            && r["to"]["file"] == "local.ts"
            && r["data"]["parameter"] == "raw"),
        "{forward}"
    );
    assert!(
        rows.iter()
            .any(|r| r["data"]["callee"] == "store" && r["provenance"] == "inferred"),
        "{forward}"
    );
    assert!(
        rows.iter()
            .filter(|r| r["provenance"] != "inferred")
            .all(|r| r["data"]["parameter"] == "source")
    );
    let sources = |include| json!({"project_path":root,"file":"shop.ts","symbol":"store","value":"charge","direction":"backward","include_inferred":include});
    let strict = call(sources(false));
    assert!(!text(&strict).contains("Local::create"), "{strict}");
    let via = call(sources(true));
    assert!(
        via["result"]["structuredContent"]["rows"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["kind"] == "result"
                && r["provenance"] == "inferred"
                && r["to"]["file"] == "local.ts"
                && r["data"]["input"] == "n"
                && r["data"]["parameter"] == "source"
                && r["data"]["implementation_parameter"] == "raw"),
        "{via}"
    );
    fs::write(root.join("other.ts"), implementation).unwrap();
    wait_for("second factory", || {
        root.join(".codewaymark/cards/other.ts.json").is_file()
    });
    let ambiguous = call(trace(true));
    assert!(
        !text(&ambiguous).contains("store.charge") && !text(&ambiguous).contains("Local::create"),
        "{ambiguous}"
    );
    let ambiguous = call(sources(true));
    assert!(!text(&ambiguous).contains("Local::create"), "{ambiguous}");
    drop(call);
    assert!(child.wait().unwrap().success());
}

#[test]
#[ignore = "requires the Roslyn service"]
fn value_route_constructed_result_is_inferred_and_stops_at_multiple_returns() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    fs::write(
        root.join("Factory.cs"),
        r#"record Packet(int Code);
class Factory {
    Packet Build(int raw) { return new Packet(raw); }
    Packet Choose(int raw) { if (raw > 0) return new Packet(raw); return new Packet(0); }
    void Save(Packet message) {}
    void Run(int n, IFactory factory) {
        var packet = Build(n);
        Save(packet);
        var uncertain = Choose(n);
        Save(uncertain);
        var fallback = factory.Make(n);
        Save(fallback);
    }
}
interface IFactory { Packet Make(int input) { return new Packet(input); } }
class First : IFactory { public Packet Make(int input) { return new Packet(1); } }
class Second : IFactory { public Packet Make(int input) { return new Packet(2); } }"#,
    )
    .unwrap();
    let (mut child, mut call) = client();
    let trace = |include| json!({"project_path":root,"file":"Factory.cs","symbol":"Run","value":"n","include_inferred":include,"structured":true});
    let direct = call(trace(false));
    assert!(!text(&direct).contains("Factory.Save"), "{direct}");
    let inferred = call(trace(true));
    let rows = inferred["result"]["structuredContent"]["rows"]
        .as_array()
        .unwrap_or_else(|| panic!("{inferred}"));
    let saved: Vec<_> = rows
        .iter()
        .filter(|r| r["data"]["callee"] == "Factory.Save")
        .collect();
    assert_eq!(saved.len(), 1, "{inferred}");
    assert_eq!(saved[0]["line"], 8);
    assert_eq!(saved[0]["provenance"], "inferred");
    assert!(rows.iter().any(|r| r["kind"] == "return"
        && r["data"]["via"][0]["operation"] == "new"
        && r["provenance"] == "inferred"));
    let sources = |symbol, value, include| json!({"project_path":root,"file":"Factory.cs","symbol":symbol,"value":value,"direction":"backward","include_inferred":include});
    for (symbol, value) in [("Build", "return"), ("Save", "message")] {
        let strict = call(sources(symbol, value, false));
        assert!(
            !text(&strict).contains("Factory.Build.raw") && !text(&strict).contains("operation"),
            "{strict}"
        );
        let via = call(sources(symbol, value, true));
        assert!(via["result"]["structuredContent"]["rows"].as_array().unwrap().iter().any(|r| r["data"]["via"][0]["operation"] == "new" && r["provenance"] == "inferred"), "{via}");
        assert!(
            via["result"]["structuredContent"]["rows"]
                .as_array()
                .unwrap()
                .iter()
                .all(|r| r["data"]["result"] != "fallback" || r["data"]["via"].is_null()),
            "{via}"
        );
    }
    drop(call);
    assert!(child.wait().unwrap().success());
}

#[test]
#[ignore = "requires the Roslyn service"]
fn value_route_roslyn_requires_the_actual_interface_member_in_both_directions() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    fs::write(
        root.join("Contracts.cs"),
        "interface I { int Make(int x) { return 0; } }\ninterface J { int Make(int x); }",
    )
    .unwrap();
    fs::write(root.join("Classes.cs"), "class A : I { public string Make(string x) { return x; } }\nclass B : J { public int Make(int y) { return y; } }").unwrap();
    fs::write(
        root.join("App.cs"),
        r#"class App {
    void Save(int v) {}
    void Run(int n) {
        I a = new A();
        var wrong = a.Make(n);
        Save(wrong);
        J b = new B();
        var real = b.Make(n);
        Save(real);
    }
}"#,
    )
    .unwrap();
    let (mut child, mut call) = client();
    let forward = call(
        json!({"project_path":root,"file":"App.cs","symbol":"Run","value":"n","structured":true,"include_inferred":true}),
    );
    let rows = forward["result"]["structuredContent"]["rows"]
        .as_array()
        .unwrap_or_else(|| panic!("{forward}"));
    let saved: Vec<_> = rows
        .iter()
        .filter(|r| r["data"]["callee"] == "App.Save")
        .map(|r| &r["data"]["input"])
        .collect();
    assert_eq!(saved, ["real"], "{forward}");
    assert!(!text(&forward).contains("A::Make"), "{forward}");
    let backward = call(
        json!({"project_path":root,"file":"App.cs","symbol":"Save","value":"v","direction":"backward","include_inferred":true}),
    );
    assert!(!text(&backward).contains("A::Make"), "{backward}");
    assert!(text(&backward).contains("B::Make"), "{backward}");
    drop(call);
    assert!(child.wait().unwrap().success());
}

#[test]
fn value_route_tree_sitter_counts_every_argument_against_the_row_limit() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let functions: String = (0..65).map(|i| format!("def f{i}(a,b): pass\n")).collect();
    let calls: String = (0..65).map(|i| format!("    f{i}(n,n)\n")).collect();
    fs::write(
        root.join("batch.py"),
        format!("{functions}def launch(n):\n{calls}"),
    )
    .unwrap();
    let (mut child, mut call) = client();
    let result = call(
        json!({"project_path":root,"file":"batch.py","symbol":"launch","value":"n","structured":true,"include_inferred":true}),
    );
    let report = &result["result"]["structuredContent"];
    assert_eq!(report["total"], 128);
    assert_eq!(report["incomplete"], true);
    drop(call);
    assert!(child.wait().unwrap().success());
}

#[test]
#[ignore = "requires the TypeScript service"]
fn value_route_nested_method_does_not_supply_the_outer_return() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    fs::write(root.join("app.ts"), "function pick(x:number){\n function pick(x:number){return x;}\n}\nfunction save(y:unknown){}\nfunction run(n:number){ const y=pick(n); save(y); }").unwrap();
    let (mut child, mut call) = client();
    let result = call(
        json!({"project_path":root,"file":"app.ts","symbol":"run","value":"n","structured":true}),
    );
    let report = &result["result"]["structuredContent"];
    assert_eq!(report["rows"][0]["data"]["callee"], "pick", "{result}");
    assert_eq!(report["total"], 1, "{result}");
    drop(call);
    assert!(child.wait().unwrap().success());
}

#[test]
fn wrapper27_requires_one_forwarded_write_on_the_same_receiver() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let revision = "a".repeat(40);
    let manifest = root.join("graph.json");
    fs::write(
        &manifest,
        json!({"sources":{"sample":revision},"flows":{"orders":{"parts":["step.json"]}}})
            .to_string(),
    )
    .unwrap();
    fs::write(root.join("step.json"), json!({"flow":"orders","nodes":{"a":{"type":"Shop"},"b":{"type":"Stock"}},"edges":[
        {"step":1,"kind":"write","from":"a","to":"b","source":"Shop.cs:3","contract":"Adjust(n)"}
    ]}).to_string()).unwrap();
    fs::write(
        root.join("Shop.cs"),
        "class Shop {\n public void Pay(Stock stock,int n) {\n stock.Adjust(n);\n }\n}",
    )
    .unwrap();
    let wrapper = |body: &str| {
        fs::write(root.join("Adjust.cs"), format!("partial class Stock {{\n Stock other;\n public void Adjust(int count) {{\n {body}\n }}\n}}")).unwrap();
    };
    let store = |body: &str| {
        fs::write(root.join("Store.cs"), format!("partial class Stock {{\n int quantity;\n void Store(int value) {{\n {body}\n }}\n}}")).unwrap();
    };
    let forward = "this.Store(count);";
    let write = "this.quantity = value;";
    wrapper(forward);
    store(write);
    let (mut child, mut call) = client();
    let mut read = || {
        let response = call(
            json!({"project_path":root,"manifest":manifest,"revision":revision,
            "source":"sample","structured":true,"budget_tokens":5000}),
        );
        let report = &response["result"]["structuredContent"];
        (report["readiness"] == "ready").then(|| report["rows"][0]["data"].clone())
    };
    let step = read().unwrap();
    assert_eq!(step["evidence"], "write_effect", "{step}");
    assert_eq!(step["coverage"], "partial");
    assert_eq!(step["link"]["via"]["site"]["file"], "Adjust.cs");
    assert_eq!(step["link"]["via"]["definition"]["file"], "Store.cs");
    let effect = &step["link"]["writes"][0];
    assert_eq!(effect["symbol"], "Stock.quantity");
    assert_eq!(effect["input"], "n");
    assert_eq!(effect["line"], 4);
    for bad in [
        "other.\n quantity = value;",
        "",
        "other.quantity = value;",
        "value++; this.quantity = value;",
        "this.quantity = value;\n Store(value);",
    ] {
        store(bad);
        wait_for("stale lower write removed", || {
            read().is_some_and(|s| s["evidence"] == "effect_call" && s["link"].is_null())
        });
        store(write);
        wait_for("stored write restored", || {
            read().is_some_and(|s| s["evidence"] == "write_effect")
        });
    }
    for bad in [
        "other.Store(count);",
        "Store(1);",
        "Store(count); Store(count);",
    ] {
        wrapper(bad);
        wait_for("ambiguous or incorrect delegation rejected", || {
            read().is_some_and(|s| s["evidence"] == "effect_call" && s["link"].is_null())
        });
        wrapper(forward);
        wait_for("unambiguous delegation restored", || {
            read().is_some_and(|s| s["evidence"] == "write_effect")
        });
    }
    drop(call);
    assert!(child.wait().unwrap().success());
}

#[test]
fn navigation30_field_reads_and_type_have_distinct_targets() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(
        root.join("a.cs"),
        "class A {\n int F;\n int Pick()=>F;\n int Run()=>Pick();\n}",
    )
    .unwrap();
    fs::write(
        root.join("a.ts"),
        "class A {\n field = 1;\n read(){return this.field;}\n}",
    )
    .unwrap();
    let (mut child, mut call) = client();
    for (file, column) in [("a.cs", 14), ("a.ts", 21)] {
        let reply = call(
            json!({"_tool":"navigate","project_path":root,"operation":"definition",
            "file":file,"line":3,"column":column}),
        );
        let page = &reply["result"]["structuredContent"];
        assert_eq!(page["rows"][0]["to"]["line"], 2, "{reply}");
    }
    let reply = call(
        json!({"_tool":"navigate","project_path":root,"operation":"type",
        "file":"a.cs","line":4,"column":13}),
    );
    let row = &reply["result"]["structuredContent"]["rows"][0];
    assert_eq!(row["data"]["value_type"], "int", "{reply}");
    assert!(
        row.get("to").is_none(),
        "method declaration is not the type declaration"
    );
    drop(call);
    assert!(child.wait().unwrap().success());
}

#[test]
fn navigation30_syntax_diagnostics_are_versioned_and_paginated() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(
        root.join("broken.py"),
        "def first():\n    a = )\n    pass\ndef second():\n    b = )\n    pass\n",
    )
    .unwrap();
    let (mut child, mut call) = client();
    let mut args = json!({"_tool":"navigate","project_path":root,"operation":"diagnostics",
        "file":"broken.py","page_size":1,"budget_tokens":300});
    let reply = call(args.clone());
    let page = &reply["result"]["structuredContent"];
    assert_eq!(page["status"], "ok", "{reply}");
    assert_eq!(page["engine"], "Tree-sitter");
    assert_eq!(page["rows"][0]["kind"], "syntax_error");
    assert!(page["rows"][0]["data"]["span"].is_array());
    assert!(page.to_string().len() <= 900);
    assert!(page["next_cursor"].is_string());
    args["cursor"] = page["next_cursor"].clone();
    let next = call(args);
    let second = &next["result"]["structuredContent"];
    assert_eq!(second["snapshot"], page["snapshot"], "{next}");
    assert_ne!(second["rows"][0]["id"], page["rows"][0]["id"]);
    drop(call);
    assert!(child.wait().unwrap().success());
}

#[test]
fn navigation30_refuses_to_merge_same_line_interface_slots() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let src = "interface I { void F(int x); void F(string x); }\nclass Impl : I {\n public void F(int x) { }\n public void F(string x) { }\n void Run(I item){ item.F(4); }\n}";
    fs::write(root.join("i.cs"), src).unwrap();
    let (mut child, mut call) = client();
    let reply = call(
        json!({"_tool":"navigate","project_path":root,"operation":"implementation",
        "file":"i.cs","line":5,"column":25}),
    );
    let page = &reply["result"]["structuredContent"];
    assert_eq!(page["status"], "ambiguous", "{reply}");
    assert_eq!(page["total"], 0);
    drop(call);
    assert!(child.wait().unwrap().success());
}

#[test]
fn navigation30_interface_and_overloaded_ts_implementation() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(root.join("api.cs"),"interface I {\n bool Accept(int n);\n}\nclass Store: I {\n public bool Accept(int n) => n > 0;\n}").unwrap();
    fs::write(root.join("price.ts"),"function pick(n: number): boolean;\nfunction pick(value: string): boolean;\nfunction pick(value: any) { if (value) return true; return false; }\nfunction run(x: number) { return pick(x); }").unwrap();
    let (mut child, mut call) = client();
    let reply = call(
        json!({"_tool":"navigate","project_path":root,"operation":"implementation",
        "file":"api.cs","line":2,"symbol":"Accept"}),
    );
    let page = &reply["result"]["structuredContent"];
    assert_eq!(page["status"], "ok", "{reply}");
    assert_eq!(page["rows"][0]["line"], 5);
    for (op, line) in [("definition", 1), ("implementation", 3)] {
        let reply = call(
            json!({"_tool":"navigate","project_path":root,"operation":op,
            "file":"price.ts","line":4,"column":34}),
        );
        let page = &reply["result"]["structuredContent"];
        assert_eq!(page["status"], "ok", "{reply}");
        let row = &page["rows"][0];
        assert_eq!(
            if op == "definition" {
                &row["to"]["line"]
            } else {
                &row["line"]
            },
            line,
            "{row}"
        );
    }
    let reply = call(
        json!({"_tool":"build_flow","project_path":root,"file":"price.ts","symbol":"pick","line":3,"include_outcomes":true}),
    );
    let page = &reply["result"]["structuredContent"];
    text(&reply);
    assert!(
        page["rows"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["kind"] == "rule_call"
                && r["line"] == 4
                && r["to"]["line"] == 3
                && r["data"]["bindings"][0]["parameter"] == "value"),
        "{page}"
    );
    let nested = call(
        json!({"_tool":"build_flow","project_path":root,"file":"price.ts","symbol":"run","line":4,"include_outcomes":true}),
    );
    text(&nested);
    let rows = nested["result"]["structuredContent"]["rows"]
        .as_array()
        .unwrap();
    assert!(
        rows.iter().any(|r| r["kind"] == "rule" && r["line"] == 3),
        "{rows:?}"
    );
    assert!(
        rows.iter()
            .any(|r| r["kind"] == "rule_call" && r["data"]["bindings"][0]["parameter"] == "value")
    );
    drop(call);
    assert!(child.wait().unwrap().success());
}

#[test]
fn navigation30_overloads_positions_and_versions() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(root.join("Rate.cs"), "class Rate {\r\n public static int Pick(int n)=>n;\r\n public static bool Pick(bool ok)=>ok;\r\n}").unwrap();
    let line = "void Run(int a, bool b) { /*цена🚲*/ var x=Rate.Pick(a); var y=Rate.Pick(b); }";
    fs::write(root.join("App.cs"), format!("class App {{\r\n{line}\r\n}}")).unwrap();
    let (mut child, mut call) = client();
    let mut request = json!({"_tool":"navigate","project_path":root,"operation":"definition",
        "file":"App.cs","line":2});
    for (pos, target, ty) in [
        (line.find("Pick").unwrap(), 2, "int"),
        (line.rfind("Pick").unwrap(), 3, "bool"),
    ] {
        request["column"] = json!(line[..pos].encode_utf16().count() + 1);
        let reply = call(request.clone());
        let result = &reply["result"]["structuredContent"];
        assert_eq!(result["status"], "ok", "{reply}");
        assert_eq!(result["total"], 1);
        let row = &result["rows"][0];
        assert_eq!(row["to"]["file"], "Rate.cs");
        assert_eq!(row["to"]["line"], target);
        assert_eq!(row["data"]["value_type"], ty);
        let refs = call(
            json!({"_tool":"navigate","project_path":root,"operation":"references",
            "file":"Rate.cs","line":target,"symbol":"Pick"}),
        );
        let refs = &refs["result"]["structuredContent"];
        assert_eq!(refs["total"], 1, "{refs}");
        assert_eq!(refs["rows"][0]["data"]["span"], row["data"]["span"]);
    }
    request["column"] = json!(line[..line.find("(b)").unwrap()].encode_utf16().count() + 2);
    assert_eq!(
        call(request.clone())["result"]["structuredContent"]["status"],
        "empty"
    );
    request["sha256"] = json!("0".repeat(64));
    assert_eq!(
        call(request)["result"]["structuredContent"]["status"],
        "stale"
    );
    drop(call);
    assert!(child.wait().unwrap().success());
}

#[test]
#[ignore = "requires installed rust-analyzer and cargo"]
fn navigation30_real_rust_positions() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::create_dir(root.join("src")).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname=\"probe\"\nversion=\"0.1.0\"\nedition=\"2021\"\n",
    )
    .unwrap();
    let line = "pub fn checkout() -> u8 { /*цена🚲*/ costs::price() }";
    fs::write(root.join("src/lib.rs"), format!("mod costs;\r\n{line}\r\n")).unwrap();
    fs::write(
        root.join("src/costs.rs"),
        concat!(
            "pub fn price() -> u8 { 9 }\n",
            "pub trait Quote { fn price(&self) -> u8; }\n",
            "pub struct Cart;\n",
            "impl Quote for Cart { fn price(&self) -> u8 { 9 } }\n",
            "pub fn example(){ let cart = Cart; cart.price(); }\n"
        ),
    )
    .unwrap();
    let (mut child, mut call) = client();
    let column = line[..line.find("price").unwrap()].encode_utf16().count() + 1;
    let reply = call(
        json!({"_tool":"navigate","project_path":root,"operation":"definition",
        "file":"src/lib.rs","line":2,"column":column}),
    );
    let page = &reply["result"]["structuredContent"];
    assert_eq!(page["status"], "ok", "{reply}");
    assert_eq!(page["rows"][0]["file"], "src/costs.rs");
    let refs = call(
        json!({"_tool":"navigate","project_path":root,"operation":"references",
        "file":"src/costs.rs","line":1,"column":8}),
    );
    let row = &refs["result"]["structuredContent"]["rows"][0];
    assert_eq!(row["file"], "src/lib.rs", "{refs}");
    assert_eq!(row["data"]["range"]["start"]["character"], column - 1);
    for (operation, line, column, expected) in [
        ("type", 5, 36, 3),
        ("implementation", 2, 11, 4),
        ("hover", 1, 8, 1),
    ] {
        let reply = call(
            json!({"_tool":"navigate","project_path":root,"operation":operation,
            "file":"src/costs.rs","line":line,"column":column}),
        );
        let page = &reply["result"]["structuredContent"];
        assert_eq!(page["status"], "ok", "{reply}");
        let row = &page["rows"][0];
        assert_eq!(row["file"], "src/costs.rs", "{reply}");
        assert_eq!(row["line"], expected, "{reply}");
        if operation == "hover" {
            assert!(
                row["data"]["contents"].to_string().contains("u8"),
                "{reply}"
            );
        }
    }
    drop(call);
    assert!(child.wait().unwrap().success());
}

#[test]
fn navigation30_distinguishes_unavailable_and_unsupported() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(
        root.join("a.cs"),
        "class A {\n bool Check(int n) { if (n < 0) return false; return true; }\n}",
    )
    .unwrap();
    fs::write(root.join("a.py"), "def a(): pass").unwrap();
    fs::write(root.join("a.rs"), "fn a() {}").unwrap();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_codewaymark-mcp"));
    cmd.env("CODEWAYMARK_ROSLYN", root.join("missing.dll"))
        .env("CODEWAYMARK_RUST_ANALYZER", root.join("missing.exe"));
    let (mut child, mut call) = start_client(cmd);
    for (file, status) in [
        ("a.cs", "unavailable"),
        ("a.py", "unsupported"),
        ("a.rs", "unavailable"),
    ] {
        let reply = call(
            json!({"_tool":"navigate","project_path":root,"operation":"definition",
            "file":file,"line":1,"column":1}),
        );
        assert_eq!(
            reply["result"]["structuredContent"]["status"], status,
            "{reply}"
        );
    }
    let reply = call(
        json!({"_tool":"build_flow","project_path":root,"file":"a.cs",
        "symbol":"Check","include_outcomes":true}),
    );
    text(&reply);
    let page = &reply["result"]["structuredContent"];
    let rows = page["rows"].as_array().unwrap();
    assert!(rows.iter().any(|r| r["kind"] == "rule"));
    assert!(
        rows.iter()
            .any(|r| r["kind"] == "semantic_gap" && r["data"]["engine"] == "Roslyn"),
        "{page}"
    );
    assert_eq!(page["incomplete"], true);
    drop(call);
    assert!(child.wait().unwrap().success());
}

#[test]
fn language30_rule_tracks_an_external_constant_and_result_consumer() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let edit = |value| {
        fs::write(
            root.join("settings.ts"),
            format!("export const LIMIT = {value};"),
        )
        .unwrap()
    };
    edit("7");
    fs::write(root.join("policy.ts"),"import { LIMIT } from './settings';\nexport function low(n: number) {\n if (n < LIMIT) return true;\n return false;\n}").unwrap();
    fs::write(root.join("shop.ts"),"import { low } from './policy';\nfunction read(){return 5}\nfunction run(){\n const count = read();\n const stop = low(count);\n if (stop) return;\n}").unwrap();
    let (mut child, mut call) = client();
    let reply = call(
        json!({"_tool":"build_flow","project_path":root,"file":"policy.ts","symbol":"low","include_outcomes":true}),
    );
    text(&reply);
    let page = &reply["result"]["structuredContent"];
    let md = root.join(page["document"].as_str().unwrap());
    let rows = page["rows"].as_array().unwrap();
    let caller = rows
        .iter()
        .find(|r| r["kind"] == "rule_call")
        .unwrap_or_else(|| panic!("{page}"));
    assert_eq!(caller["file"], "shop.ts");
    assert_eq!(caller["data"]["bindings"][0]["parameter"], "n");
    assert_eq!(caller["data"]["bindings"][0]["source_line"], 4);
    assert_eq!(caller["data"]["consumer_line"], 6);
    assert_eq!(caller["data"]["consumer_kind"], "if");
    assert!(fs::read_to_string(&md).unwrap().contains("LIMIT = 7"));
    edit("11");
    wait_for("automatic rule refresh on constant change", || {
        let doc = fs::read_to_string(&md).unwrap_or_default();
        let json = fs::read_to_string(md.with_extension("json")).unwrap_or_default();
        doc.contains("LIMIT = 11")
            && !doc.contains("LIMIT = 7")
            && json.contains("\"constant\":\"11\"")
    });
    let shop = root.join("shop.ts");
    let revised = fs::read_to_string(&shop)
        .unwrap()
        .replace("count", "remaining");
    fs::write(
        &shop,
        revised.replace("if (stop) return;", "switch (stop) { default: return; }"),
    )
    .unwrap();
    wait_for("changed argument and consumer on the same lines", || {
        let doc = fs::read_to_string(&md).unwrap_or_default();
        doc.contains("remaining → n")
            && !doc.contains("count → n")
            && doc.contains("switch (стр. 6)")
    });
    fs::write(
        root.join("extra.ts"),
        "import {low} from './policy';\nfunction batch(left:number){ low(left); }",
    )
    .unwrap();
    wait_for("new caller discarding the result", || {
        fs::read_to_string(&md)
            .unwrap_or_default()
            .contains("left → n")
    });
    edit("1_000");
    wait_for("numeric separators", || {
        fs::read_to_string(&md)
            .unwrap_or_default()
            .contains("LIMIT = 1000")
    });
    drop(call);
    assert!(child.wait().unwrap().success());
}

fn behavior_query(root: &Path) -> Value {
    json!({"_tool":"build_flow","project_path":root,"file":"rules.py","symbol":"check",
        "include_outcomes":true,"behavior_version":2,"budget_tokens":16000})
}

fn behavior_page(reply: Value) -> Value {
    text(&reply);
    reply["result"]["structuredContent"].clone()
}

fn decision(page: &Value) -> &Value {
    &page["rows"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["kind"] == "decision")
        .unwrap_or_else(|| panic!("no decision in {page}"))["data"]
}

#[test]
fn semantics31_roundtrip() {
    for (body, action, status, partial, phrase) in [
        (
            "    if n < 0: return False\n    return compute(n)",
            "return",
            "unknown",
            true,
            "значение неизвестно",
        ),
        (
            "    if n is None: raise ValueError(\"private\")\n    return n",
            "throw",
            "expression",
            false,
            "выбросить `ValueError`",
        ),
        (
            "    if n < 0: return False\n    compute(n)",
            "return",
            "",
            true,
            "продолжение неизвестно",
        ),
        (
            "    if n < 0: return False\n    return True",
            "return",
            "constant",
            false,
            "вернуть `True`",
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::write(root.join("rules.py"), format!("def check(n):\n{body}\n")).unwrap();
        let (mut child, mut call) = client();
        let mut query = behavior_query(root);
        query["page_size"] = json!(1);
        let mut page = behavior_page(call(query.clone()));
        let md = root.join(page["document"].as_str().unwrap());
        let saved: Value =
            serde_json::from_slice(&fs::read(md.with_extension("json")).unwrap()).unwrap();
        let rendered = fs::read_to_string(&md).unwrap();
        assert!(rendered.contains(phrase), "{rendered}");
        assert!(!rendered.contains("private") && !saved.to_string().contains("private"));
        assert_eq!(saved["behavior_version"], 2);
        let data = decision(&saved);
        assert_eq!(data["branches"][0]["action"]["kind"], action);
        assert_eq!(data["branches"][0]["line"], 2);
        assert_eq!(data["branches"][0]["action"]["line"], 2);
        if status.is_empty() {
            assert_eq!(data["tail"]["kind"], "unknown");
        } else {
            assert_eq!(data["tail"]["action"]["value_status"], status);
        }
        let snapshot = page["snapshot"].clone();
        let mut found = 0;
        loop {
            assert_eq!(page["snapshot"], snapshot);
            assert_eq!(page["behavior_version"], 2);
            assert_eq!(page["incomplete_reasons"], saved["incomplete_reasons"]);
            assert_eq!(page["incomplete_reasons"]["observations"], json!([]));
            assert_eq!(
                !page["incomplete_reasons"]["analysis"]
                    .as_array()
                    .unwrap()
                    .is_empty(),
                partial,
                "{page}"
            );
            assert_eq!(page["incomplete"], partial, "{page}");
            if page["rows"][0]["kind"] == "decision" {
                assert_eq!(decision(&page), data);
                found += 1;
            }
            if page["next_cursor"].is_null() {
                break;
            }
            query["cursor"] = page["next_cursor"].take();
            page = behavior_page(call(query.clone()));
        }
        assert_eq!(found, 1);
        drop(call);
        assert!(child.wait().unwrap().success());
    }
}

#[test]
fn semantics31_identity() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let edit = |prefix: &str, first: &str, condition: &str| {
        fs::write(
            root.join("rules.py"),
            format!(
                "{prefix}def check(n):\n{first}    if {condition}: return False\n    return True\n"
            ),
        )
        .unwrap();
    };
    let mut previous = Value::Null;
    let mut document = Value::Null;
    let mut initial = Value::Null;
    for (step, (prefix, first, condition, idx)) in [
        ("", "", "n < 0", 0),
        ("# комментарий\n", "", "n < 0", 0),
        ("", "    if n == -1: return True\n", "n < 0", 1),
        ("", "    if n == -1: return True\n", "n <= 0", 1),
        ("", "    if n <= 0: return False\n", "n <= 0", 1),
    ]
    .into_iter()
    .enumerate()
    {
        edit(prefix, first, condition);
        let (mut child, mut call) = client();
        let page = behavior_page(call(behavior_query(root)));
        let claim = &decision(&page)["branches"][idx];
        assert_eq!(claim["condition"], condition);
        for key in ["claim_id", "claim_version"] {
            assert_eq!(claim[key].as_str().unwrap().len(), 64);
        }
        if step == 0 {
            document = page["document"].clone();
            initial = claim.clone();
        }
        assert_eq!(page["document"], document);
        match step {
            1 => {
                assert_eq!(initial["claim_id"], claim["claim_id"]);
                assert_eq!(initial["claim_version"], claim["claim_version"]);
                assert_ne!(initial["range"], claim["range"]);
            }
            2 => {
                assert_eq!(initial["claim_id"], claim["claim_id"]);
                assert_ne!(initial["claim_version"], claim["claim_version"]);
            }
            3 => assert_ne!(previous["claim_id"], claim["claim_id"]),
            4 => {
                assert_eq!(claim["ambiguous"], true);
                assert_eq!(decision(&page)["branches"][0]["ambiguous"], true);
                assert_eq!(page["incomplete"], true);
            }
            _ => {}
        }
        previous = claim.clone();
        drop(call);
        assert!(child.wait().unwrap().success());
    }
}

#[test]
fn semantics31_constant_refreshes_version_without_changing_guard() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let update = |limit, answer, unrelated| {
        fs::write(
            root.join("settings.ts"),
            format!("export const LIMIT = {limit};\nexport const ANSWER = {answer};\nexport const OTHER = {unrelated};\n"),
        )
        .unwrap();
    };
    update(7, 42, 0);
    fs::write(root.join("policy.ts"),"import { LIMIT, ANSWER } from './settings';\nexport function low(n: number) {\n if (n <\n     LIMIT) return ANSWER;\n return 0;\n}").unwrap();
    let (mut child, mut call) = client();
    let query = json!({"project_path":root,"_tool":"build_flow","file":"policy.ts","symbol":"low","include_outcomes":true,"behavior_version":2});
    let page = behavior_page(call(query.clone()));
    let initial = &decision(&page)["branches"][0];
    let mut previous = initial["claim_version"].clone();
    let file = root
        .join(page["document"].as_str().unwrap())
        .with_extension("json");
    for (limit, answer, text) in [(11, 42, "LIMIT = 11"), (11, 99, "ANSWER = 99")] {
        update(limit, answer, 0);
        wait_for("publication after external constant update", || {
            fs::read_to_string(&file).unwrap_or_default().contains(text)
        });
        let updated: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
        let branch = &decision(&updated)["branches"][0];
        assert_eq!(branch["claim_id"], initial["claim_id"]);
        assert_ne!(branch["claim_version"], previous, "{text}");
        previous = branch["claim_version"].clone();
        assert_eq!(
            decision(&updated),
            decision(&behavior_page(call(query.clone())))
        );
    }
    drop(call);
    assert!(child.wait().unwrap().success());
    update(11, 99, 1);
    let (mut child, mut call) = client();
    let reopened = behavior_page(call(query));
    assert_eq!(
        decision(&reopened)["branches"][0]["claim_version"],
        previous
    );
    drop(call);
    assert!(child.wait().unwrap().success());
}

#[test]
fn semantics31_limit_budget_and_stale_cursor() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let edit = |count| {
        let guards = (0..count)
            .map(|i| format!("    if n == {i}: return {i}\n"))
            .collect::<String>();
        fs::write(
            root.join("rules.py"),
            format!("def check(n):\n{guards}    return 100\n"),
        )
        .unwrap();
    };
    edit(8);
    let (mut child, mut call) = client();
    let mut q = behavior_query(root);
    q.as_object_mut().unwrap().remove("budget_tokens");
    let page = behavior_page(call(q.clone()));
    assert_eq!(decision(&page)["branches"].as_array().unwrap().len(), 8);
    assert_eq!(decision(&page)["tail"]["action"]["value"], "100");
    assert_eq!(page["incomplete"], false);
    let mut tight = q.clone();
    tight["budget_tokens"] = json!(512);
    tight["focus"] = json!("иначе");
    let reply = call(tight);
    assert!(
        reply["result"]["isError"] == true && reply.to_string().contains("budget_tokens"),
        "{reply}"
    );
    q["page_size"] = json!(1);
    let first = behavior_page(call(q.clone()));
    let mut stale = q.clone();
    stale["cursor"] = first["next_cursor"].clone();
    let md = root.join(page["document"].as_str().unwrap());
    edit(9);
    wait_for("ninth guard", || {
        fs::read_to_string(&md)
            .unwrap_or_default()
            .contains("guard_limit")
    });
    let error = call(stale);
    assert!(error["result"]["isError"] == true && error.to_string().contains("cursor"));
    let updated = behavior_page(call(behavior_query(root)));
    assert_eq!(decision(&updated)["branches"].as_array().unwrap().len(), 8);
    assert_eq!(decision(&updated)["tail"]["reason"], "guard_limit");
    assert_eq!(updated["incomplete"], true);
    assert!(!fs::read_to_string(&md).unwrap().contains("вернуть `100`"));
    drop(call);
    assert!(child.wait().unwrap().success());
}

#[test]
fn semantics31_legacy() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(
        root.join("rules.py"),
        "def check(n):\n    if n < 0: return False\n    compute(n)\n",
    )
    .unwrap();
    let (mut child, mut call) = client();
    let mut q = behavior_query(root);
    q["page_size"] = json!(1);
    let v2 = behavior_page(call(q.clone()));
    let file = root
        .join(v2["document"].as_str().unwrap())
        .with_extension("json");
    let bytes = fs::read(&file).unwrap();
    q.as_object_mut().unwrap().remove("behavior_version");
    let old = behavior_page(call(q.clone()));
    assert_eq!(
        old["document"],
        ".codewaymark/scenarios/62c812dbad2a1fd37d089731628bb555.md"
    );
    assert_ne!(old["document"], v2["document"]);
    assert_eq!(fs::read(&file).unwrap(), bytes);
    assert!(old.get("behavior_version").is_none());
    q["behavior_version"] = json!(1);
    assert_eq!(behavior_page(call(q.clone())), old);
    assert!(v2["next_cursor"].is_string());
    q["cursor"] = v2["next_cursor"].clone();
    assert_eq!(call(q.clone())["result"]["isError"], true);
    q["cursor"] = old["next_cursor"].clone();
    q["behavior_version"] = json!(2);
    assert_eq!(call(q.clone())["result"]["isError"], true);
    for (version, enabled) in [(0, true), (3, true), (255, true), (2, false)] {
        let mut invalid = behavior_query(root);
        invalid["behavior_version"] = json!(version);
        invalid["include_outcomes"] = json!(enabled);
        let error = call(invalid);
        assert!(error.to_string().contains("behavior_version"), "{error}");
        assert!(error["result"]["isError"] == true || error["error"].is_object());
    }
    drop(call);
    assert!(child.wait().unwrap().success());
}

#[test]
fn rule30_document_tracks_guard_in_callee() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(
        root.join("shop.py"),
        "from rules import check\ndef submit(item):\n    return check(item.order_stock_limit)\n",
    )
    .unwrap();
    let edit = |condition: &str| {
        fs::write(
            root.join("rules.py"),
            format!("def check(n):\n    if {condition}:\n        return False\n    return True\n"),
        )
        .unwrap()
    };
    edit("n <= 0");
    let (mut child, mut call) = client();
    let request = json!({"_tool":"build_flow","project_path":root,"file":"shop.py","symbol":"submit","include_outcomes":true});
    let read = |reply: Value| {
        text(&reply);
        reply["result"]["structuredContent"].clone()
    };
    let initial = read(call(request.clone()));
    assert_eq!(initial["rows"][0]["kind"], "entry");
    assert!(
        initial["rows"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["kind"] == "rule" && r["label"].as_str().unwrap().contains("n <= 0"))
    );
    let rule = |page: &Value| {
        page["rows"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["kind"] == "rule" && r["file"] == "rules.py")
            .map(|r| r["data"]["rule"].clone())
            .unwrap_or_default()
    };
    assert_eq!(
        rule(&initial)["branches"][0]["condition"],
        "n <= 0",
        "{initial}"
    );
    let md = root.join(initial["document"].as_str().unwrap());
    assert!(fs::read_to_string(&md).unwrap().contains("n <= 0"));
    let saved = || {
        serde_json::from_slice::<Value>(&fs::read(md.with_extension("json")).unwrap_or_default())
            .unwrap_or_default()
    };
    assert_eq!(rule(&saved()), rule(&initial));
    edit("n < 0");
    wait_for("rule changed without MCP request", || {
        fs::read_to_string(&md)
            .unwrap_or_default()
            .contains("n < 0")
            && saved().to_string().contains("n < 0")
    });
    let updated = read(call(request.clone()));
    assert_eq!(rule(&updated), rule(&saved()));
    assert_eq!(rule(&updated)["branches"][0]["condition"], "n < 0");
    assert_eq!(initial["document"], updated["document"]);
    edit("validate(n)");
    wait_for("unsupported rule removed", || {
        saved()["rows"].as_array().is_some_and(|rows| {
            rows.iter()
                .any(|r| r["file"] == "rules.py" && r["kind"] == "rule_gap")
        })
    });
    let unsupported = read(call(request));
    assert!(rule(&unsupported).is_null());
    assert_eq!(unsupported["incomplete"], true);
    drop(call);
    assert!(child.wait().unwrap().success());
}

#[test]
fn lifecycle30_preserves_ids_across_languages_and_restart() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let fixtures = [
        (
            "a.rs",
            "fn check(n: i32) -> bool { if n < 0 { return false; } true }",
        ),
        (
            "b.js",
            "function check(n) { if (n < 0) return false; return true; }",
        ),
        (
            "c.ts",
            "export const check = (n: number) => { if (n < 0) return false; return true; };",
        ),
        (
            "d.py",
            "def check(n):\n    if n < 0: return False\n    return True",
        ),
        (
            "E.cs",
            "class E { public bool check(int n) { if (n < 0) return false; return true; } }",
        ),
    ];
    for (name, code) in fixtures {
        fs::write(root.join(name), code).unwrap();
    }
    let request = |name: &str, line: u32| json!({"project_path":root,"_tool":"build_flow","file":name,"symbol":"check","line":line,"include_outcomes":true});
    let (mut child, mut call) = client();
    let docs = fixtures.map(|(name, _)| {
        let reply = call(request(name, 1));
        text(&reply);
        root.join(
            reply["result"]["structuredContent"]["document"]
                .as_str()
                .unwrap(),
        )
    });
    drop(call);
    assert!(child.wait().unwrap().success());
    for (name, code) in fixtures {
        fs::write(root.join(name), format!("\n{code}")).unwrap();
    }
    let (mut child, mut call) = client();
    text(&call(
        json!({"project_path":root,"_tool":"get_architecture"}),
    ));
    for ((name, _), md) in fixtures.into_iter().zip(docs) {
        let doc: Value =
            serde_json::from_slice(&fs::read(md.with_extension("json")).unwrap()).unwrap();
        assert_eq!(doc["rows"][0]["line"], 2, "{name}: {doc}");
        assert!(
            doc["rows"]
                .as_array()
                .unwrap()
                .iter()
                .any(|r| r["kind"] == "rule"),
            "{name}: {doc}"
        );
        let reply = call(request(name, 2));
        text(&reply);
        assert_eq!(
            root.join(
                reply["result"]["structuredContent"]["document"]
                    .as_str()
                    .unwrap()
            ),
            md
        );
    }
    drop(call);
    assert!(child.wait().unwrap().success());
}

#[test]
fn lifecycle30_recovers_while_idle() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let file = root.join("shop.py");
    fs::write(&file, "def pay(): return 1\n").unwrap();
    let (mut child, mut call) = client();
    let reply =
        call(json!({"project_path":root,"_tool":"build_flow","file":"shop.py","symbol":"pay"}));
    text(&reply);
    let md = root.join(
        reply["result"]["structuredContent"]["document"]
            .as_str()
            .unwrap(),
    );
    let json = md.with_extension("json");
    let registry = md.parent().unwrap().join("registry.json");
    let id = md.file_stem().unwrap().to_str().unwrap();
    let read = |path: &Path| {
        serde_json::from_slice::<Value>(&fs::read(path).unwrap_or_default()).unwrap_or_default()
    };
    fs::rename(&json, root.join("saved.bin")).unwrap();
    fs::create_dir(&json).unwrap();
    fs::write(&file, "\ndef pay(): return 1\n").unwrap();
    wait_for("publication started", || {
        read(&registry)["documents"][id]["pending"] == true
    });
    thread::sleep(Duration::from_millis(300));
    fs::remove_dir(&json).unwrap();
    wait_for("idle retry", || {
        read(&json)["rows"][0]["line"] == 2 && read(&registry)["documents"][id]["pending"] == false
    });
    drop(call);
    assert!(child.wait().unwrap().success());
}
