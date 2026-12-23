use super::*;
use crate::flows::architecture::scenarios;

fn project(text: &str) -> Result<tempfile::TempDir> {
    let temp = tempfile::tempdir()?;
    fs::write(temp.path().join("demo.cs"), text)?;
    index::Engine::open(temp.path())?.refresh(temp.path(), &Paths::new())?;
    Ok(temp)
}

#[test]
fn semantics32_only_supported_control_dependencies_receive_an_identity() {
    let make = |status: &str, start: u32| {
        attach_control(
            "a.cs",
            4,
            "write".into(),
            json!({
                "status":status,"sha256":"snapshot","condition":{"text":"ok"},
                "branches":[{"value":false,"current_iteration":false},{"value":true,"current_iteration":true}],
                "action":{"name":"write","span":[start,start+10]}
            }),
        )
    };
    let first = make("ok", 30);
    assert_eq!(first.kind, "control_dependency");
    let id = &first.data["control_dependency_id"];
    assert!(id.is_string());
    assert_eq!(id, &make("ok", 30).data["control_dependency_id"]);
    assert_ne!(id, &make("ok", 40).data["control_dependency_id"]);
    for status in ["independent", "semantic_gap", "ambiguous", "limit"] {
        assert!(make(status, 30).data.get("control_dependency_id").is_none());
    }
}

#[test]
fn semantics32_control_id_follows_branch_meaning_across_block_renumbering() {
    let make = |header: u32, hits: bool| {
        attach_control(
            "a.cs",
            4,
            "write".into(),
            json!({
                "status":"ok","sha256":"snapshot","action":{"span":[90,98]},
                "condition":{"text":"ok","span":[68,70]},
                "scope":{"kind":"iteration","span":[42,105],"header":header},
                "branches":[
                    {"value":false,"current_iteration":!hits,"to":header+1},
                    {"value":true,"current_iteration":hits,"to":header+2}
                ]
            }),
        )
        .data["control_dependency_id"]
            .clone()
    };
    assert_eq!(make(1, true), make(38, true));
    assert_ne!(make(1, true), make(1, false));
}

#[test]
fn semantics32_rule_source_links_the_exact_producer_and_consumer() -> Result<()> {
    let temp = project(
        "class C {
    string Echo(string x){return x;}
    bool Pass(string x){if(x == null)return false;return true;}
    void Run(string a,string b){ var first=Echo(a); var second=Echo(b); Pass(second); Pass(first); }
}",
    )?;
    let request = serde_json::from_value(
        json!({"project_path":temp.path(),"file":"demo.cs","symbol":"Pass","include_outcomes":true,"behavior_version":2}),
    )?;
    let doc = scenarios::document(&request)?;
    let sources: Vec<_> = doc
        .rows
        .iter()
        .filter(|r| r["kind"] == "rule_source")
        .collect();
    assert_eq!(sources.len(), 2, "{:?}", doc.rows);
    for row in sources {
        let source = &row["data"];
        assert!(source["producer_id"].is_string());
        assert!(source["call_id"].is_string());
        assert_ne!(source["producer_id"], source["call_id"]);
        assert!(doc.rows.iter().any(|r| r["kind"] == "rule_call"
            && r["data"]["call_id"] == source["call_id"]
            && r["data"]["bindings"][0]["input"] == source["input"]
            && r["data"]["span"] == source["call_span"]));
    }
    Ok(())
}

#[test]
fn semantics32_scenario_reports_where_the_source_chain_was_cut() -> Result<()> {
    let chain = (1..10)
        .map(|i| format!("var p{i}=Echo(p{});", i - 1))
        .collect::<String>();
    let temp = project(&format!(
        "class C {{
    string Echo(string x){{return x;}}
    bool Pass(string x){{if(x == null)return false;return true;}}
    void Run(string a){{ var p0=Echo(a); {chain} Pass(p9); }}
}}"
    ))?;
    let request = serde_json::from_value(
        json!({"project_path":temp.path(),"file":"demo.cs","symbol":"Pass","include_outcomes":true,"behavior_version":2}),
    )?;
    let doc = scenarios::document(&request)?;
    let sources: Vec<_> = doc
        .rows
        .iter()
        .filter(|r| r["kind"] == "rule_source")
        .collect();
    assert_eq!(sources.len(), 8);
    assert!(doc.incomplete);
    assert!(doc.rows.iter().any(|r| r["kind"] == "limit"
        && r["data"]["reason"] == "depth budget"
        && r["data"]["call_id"] == sources.last().unwrap()["data"]["producer_id"]));
    Ok(())
}

#[test]
fn semantics32_same_line_alias_and_overload_match_only_their_own_site() -> Result<()> {
    let temp = project(
        "class C {
    public string Id(string x){if(x == null) return null;return x;}
    public bool Id(bool x){if(x) return false;return true;}
    public string Run(C first,C second,string a,string b,bool flag){
        var alias = first; var left = alias.Id(a); var right = second.Id(b); var ok = first.Id(flag);
        return right;
    }
}",
    )?;
    let root = temp.path();
    let data = analyze(root, "demo.cs", "Run", None, None)?;
    let rows = data["paths"].as_array().unwrap();
    let calls: Vec<_> = rows
        .iter()
        .filter(|r| r["kind"] == "call")
        .map(|r| &r["calls"][0])
        .collect();
    assert_eq!(calls.len(), 3, "{data}");
    let ids = calls
        .iter()
        .map(|c| c["call_id"].as_str())
        .collect::<BTreeSet<_>>();
    assert_eq!(ids.len(), 3, "{data}");
    assert!(!ids.contains(&None));
    assert_eq!(calls[0]["symbol_id"], calls[1]["symbol_id"]);
    assert_ne!(calls[0]["symbol_id"], calls[2]["symbol_id"]);
    for (i, (receiver, input, result)) in [
        ("first", "a", "left"),
        ("second", "b", "right"),
        ("first", "flag", "ok"),
    ]
    .into_iter()
    .enumerate()
    {
        assert_eq!(calls[i]["receiver"], receiver);
        assert_eq!(calls[i]["arguments"]["x"], input);
        assert_eq!(calls[i]["result"], result);
        assert!(
            rows.iter()
                .any(|r| r["kind"] == "return" && r["target"] == result)
        );
        for row in rows
            .iter()
            .filter(|r| r["kind"] == "return" && r["target"] == result)
        {
            assert_eq!(row["calls"][0], *calls[i], "{row}");
            assert!(
                row["source"] == input
                    || matches!(row["source"].as_str(), Some("true" | "false" | "null")),
                "{row}"
            );
        }
    }
    let request = serde_json::from_value(json!({
        "project_path":root,"file":"demo.cs","symbol":"Id","line":2,
        "include_outcomes":true,"behavior_version":2
    }))?;
    let doc = scenarios::document(&request)?;
    let sites: Vec<_> = doc
        .rows
        .iter()
        .filter(|r| r["kind"] == "rule_call")
        .map(|r| &r["data"])
        .collect();
    assert_eq!(sites.len(), 2, "{:?}", doc.rows);
    for (i, receiver) in ["alias", "second"].into_iter().enumerate() {
        let site = sites
            .iter()
            .find(|r| r["call_id"] == calls[i]["call_id"])
            .unwrap();
        assert_eq!(site["receiver"], receiver);
        assert_eq!(site["bindings"][0]["input"], calls[i]["arguments"]["x"]);
        assert_eq!(site["result"], calls[i]["result"]);
    }
    Ok(())
}

#[test]
fn semantics32_nested_site_is_shared_but_invocation_context_is_not() -> Result<()> {
    let temp = project(
        "class C {
    string Echo(string x){return x;}
    string Wrap(string v){return Echo(v);}
    string Run(string a,string b){ var first=Wrap(a); var second=Wrap(b); return second; }
}",
    )?;
    let data = analyze(temp.path(), "demo.cs", "Run", None, None)?;
    let returns: Vec<_> = data["paths"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|r| r["kind"] == "return" && r["calls"].as_array().unwrap().len() == 2)
        .collect();
    assert_eq!(returns.len(), 2, "{data}");
    for (r, (input, result)) in returns.iter().zip([("a", "first"), ("b", "second")]) {
        assert_eq!(r["source"], input);
        assert_eq!(r["target"], result);
    }
    let a = &returns[0]["calls"][1];
    let b = &returns[1]["calls"][1];
    assert_eq!(a["call_id"], b["call_id"]);
    assert_ne!(a["context_id"], b["context_id"]);
    assert_eq!(
        analyze(temp.path(), "demo.cs", "Run", None, None)?["paths"],
        data["paths"]
    );
    Ok(())
}

#[test]
fn semantics32_an_ambiguous_receiver_cannot_write_to_the_callers_this() -> Result<()> {
    let temp = project(
        "class C {
    string field;
    void Save(string v){this.field=v;}
    void Run(C first,C second,bool swap,string a){
        var alias=first;
        if(swap) alias=second;
        alias.Save(a);
    }
    void Choose(C first,C second,bool swap,string a){
        (swap ? first : second).Save(a);
    }
}",
    )?;
    for symbol in ["Run", "Choose"] {
        let data = analyze(temp.path(), "demo.cs", symbol, None, Some("a"))?;
        assert!(
            data["gaps"]
                .as_array()
                .unwrap()
                .iter()
                .any(|g| g["reason"] == "unknown receiver" && g["call_id"].is_string()),
            "{data}"
        );
        assert!(
            !data["paths"]
                .as_array()
                .unwrap()
                .iter()
                .any(|r| r["kind"] == "write"),
            "{data}"
        );
    }
    Ok(())
}

#[test]
fn semantics32_active_recursion_stops_before_budget_exhaustion() -> Result<()> {
    let temp = project("class C { string Run(string a){return Run(a);} }")?;
    let data = analyze(temp.path(), "demo.cs", "Run", None, None)?;
    assert_eq!(data["incomplete"], true);
    assert_eq!(
        data["gaps"][0]["reason"], "repeated active call context",
        "{data}"
    );
    assert!(data["gaps"][0]["call_id"].is_string());
    assert_eq!(data["methods"], 2);
    assert!(
        !data["paths"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["kind"] == "return")
    );
    Ok(())
}

#[test]
fn semantics32_limits_stop_before_charging_excess_nodes_or_calls() -> Result<()> {
    let chain = (0..12)
        .map(|i| format!("string F{i}(string x){{return F{}(x);}}\n", i + 1))
        .collect::<String>();
    let temp = project(&format!(
        "class C {{
        {chain}
        string F12(string x){{return x;}}
        void Leaf(string x){{}}
        void Wide(string a){{ {} }}
        void Busy(string x){{ {} }}
        void Many(string a){{ {} }}
    }}",
        "Leaf(a);".repeat(75),
        "x=x;".repeat(300),
        "Busy(a);".repeat(30)
    ))?;
    for (name, reason) in [
        ("F0", "depth budget"),
        ("Wide", "method budget"),
        ("Many", "node budget"),
    ] {
        let data = analyze(temp.path(), "demo.cs", name, None, Some("absent"))?;
        assert_eq!(data["incomplete"], true, "{data}");
        assert_eq!(data["gaps"][0]["reason"], reason, "{data}");
        assert!(data["methods"].as_u64().unwrap() <= 64);
        assert!(data["nodes"].as_u64().unwrap() <= 10_000);
    }
    Ok(())
}
