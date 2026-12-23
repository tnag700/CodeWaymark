use super::explain;
use serde_json::{Value, json};

const SOURCE: &str = "if (stop) return 1; while (more) Tick(); return 0;";

fn early_return() -> Value {
    json!({"span":[0,50],"blocks":[
        {"id":0,"kind":"Entry","fallthrough":{"kind":"Regular","to":1}},
        {"id":1,"kind":"Block","condition_kind":"WhenFalse","condition":{"span":[4,8]},
            "conditional":{"kind":"Regular","to":3},"fallthrough":{"kind":"Regular","to":2}},
        {"id":2,"kind":"Block","operations":[
            {"kind":"Return","name":"return","name_span":[10,16],"span":[10,19]}],
            "fallthrough":{"kind":"Return","to":6}},
        {"id":3,"kind":"Block","condition_kind":"WhenFalse",
            "condition":{"span":[27,31],"loop_span":[20,40],"loop_kind":"WhileStatement","loop_header":true},
            "conditional":{"kind":"Regular","to":5},"fallthrough":{"kind":"Regular","to":4}},
        {"id":4,"kind":"Block","operations":[
            {"kind":"Invocation","name":"Tick","name_span":[33,37],"span":[33,39],
                "loop_span":[20,40],"loop_kind":"WhileStatement"}],
            "fallthrough":{"kind":"Regular","to":3}},
        {"id":5,"kind":"Block","reachable":true,"operations":[
            {"kind":"Return","name":"return","name_span":[41,47],"span":[41,50]}],
            "fallthrough":{"kind":"Return","to":6}},
        {"id":6,"kind":"Exit"}
    ]})
}

#[test]
fn return_before_a_loop_depends_on_the_guard_in_either_branch_order() {
    for (kind, conditional, fallthrough) in [("WhenFalse", 3, 2), ("WhenTrue", 2, 3)] {
        let mut cfg = early_return();
        let guard = &mut cfg["blocks"][1];
        guard["condition_kind"] = json!(kind);
        guard["conditional"]["to"] = json!(conditional);
        guard["fallthrough"]["to"] = json!(fallthrough);
        let result = explain(&cfg, SOURCE, "return", 10);
        assert_eq!(result["status"], "ok", "{kind} {result}");
        assert_eq!(result["scope"]["kind"], "method");
        assert_eq!(result["condition"]["text"], "stop");
        assert_eq!(result["required_before"], json!([]));
        for (index, value) in [false, true].into_iter().enumerate() {
            let branch = &result["branches"][index];
            assert_eq!(branch["value"], value);
            assert_eq!(branch["current_iteration"], value);
            assert_eq!(branch["to"], if value { 2 } else { 3 });
        }
    }
}

#[test]
fn nested_cycles_on_the_other_arm_cannot_reach_the_early_return() {
    let source = "if (stop) return 1; while (more) while (inner) Tick(); return 0;";
    let mut cfg = early_return();
    cfg["span"] = json!([0, 64]);
    cfg["blocks"][3]["condition"]["loop_span"] = json!([20, 54]);
    cfg["blocks"][4] = json!({"id":4,"kind":"Block","condition_kind":"WhenFalse",
        "condition":{"span":[40,45],"loop_span":[33,54],"loop_kind":"WhileStatement","loop_header":true},
        "conditional":{"kind":"Regular","to":3},"fallthrough":{"kind":"Regular","to":7}});
    cfg["blocks"][5]["operations"][0]["span"] = json!([55, 64]);
    cfg["blocks"][5]["operations"][0]["name_span"] = json!([55, 61]);
    cfg["blocks"].as_array_mut().unwrap().push(json!({
        "id":7,"kind":"Block","operations":[
            {"kind":"Invocation","name":"Tick","name_span":[47,51],"span":[47,53],
                "loop_span":[33,54],"loop_kind":"WhileStatement"}],
        "fallthrough":{"kind":"Regular","to":4}
    }));
    let result = explain(&cfg, source, "return", 10);
    assert_eq!(result["status"], "ok", "{result}");
    assert_eq!(result["condition"]["text"], "stop");
    assert_eq!(result["branches"][0]["current_iteration"], false);
    assert_eq!(result["branches"][1]["current_iteration"], true);
}

#[track_caller]
fn assert_gap(cfg: &Value, offset: usize) {
    let result = explain(cfg, SOURCE, "return", offset);
    assert_eq!(result["status"], "semantic_gap", "{result} for {cfg}");
    for key in [
        "condition",
        "branches",
        "required_before",
        "control_dependency_id",
    ] {
        assert!(result.get(key).is_none(), "{result}");
    }
}

#[test]
fn a_loop_can_reach_the_later_return_without_guaranteeing_it() {
    assert_gap(&early_return(), 41);
}

#[test]
fn a_back_edge_to_the_guard_can_reenter_the_selected_return() {
    let mut cfg = early_return();
    cfg["blocks"][4]["fallthrough"]["to"] = json!(1);
    assert_gap(&cfg, 10);
}

#[test]
fn a_cycle_does_not_hide_unchecked_transfers_or_malformed_blocks() {
    for (path, value) in [
        ("/blocks/4/fallthrough/kind", json!("Unknown")),
        (
            "/blocks/4/fallthrough",
            json!({"kind":"Regular","to":3,"finally":[1]}),
        ),
        (
            "/blocks/4/operations",
            json!([{"span":[33,39],"handler":"exception"}]),
        ),
        ("/blocks/3/conditional", Value::Null),
        ("/blocks/3/conditional/to", Value::Null),
        ("/blocks/3/conditional/to", json!(99)),
        ("/blocks/3/condition", Value::Null),
        ("/blocks/3/condition_kind", json!("Unknown")),
        ("/blocks/4/kind", json!("Unknown")),
        ("/blocks/4/kind", json!("Exit")),
        ("/blocks/5/reachable", json!(false)),
        ("/blocks/5/fallthrough", Value::Null),
    ] {
        let mut cfg = early_return();
        *cfg.pointer_mut(path).unwrap() = value;
        assert_gap(&cfg, 10);
    }
}
