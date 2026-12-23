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
fn assert_gap(cfg: &Value, source: &str, offset: usize) {
    let result = explain(cfg, source, "return", offset);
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
    assert_gap(&early_return(), SOURCE, 41);
}

#[test]
fn a_back_edge_to_the_guard_can_reenter_the_selected_return() {
    let mut cfg = early_return();
    cfg["blocks"][4]["fallthrough"]["to"] = json!(1);
    assert_gap(&cfg, SOURCE, 10);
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
        assert_gap(&cfg, SOURCE, 10);
    }
}

const FOREACH: &str = "if (stop) return 1; foreach (var x in xs) Tick(); return 0;";

fn foreach_return() -> Value {
    let mut cfg = early_return();
    cfg["span"] = json!([0, 59]);
    cfg["regions"] = json!([
        {"id":0,"kind":"Root","first":0,"last":7},
        {"id":1,"kind":"TryAndFinally","first":3,"last":5,"parent":0},
        {"id":2,"kind":"Try","first":3,"last":4,"parent":1},
        {"id":3,"kind":"Finally","first":5,"last":5,"parent":1}
    ]);
    let blocks = cfg["blocks"].as_array_mut().unwrap();
    blocks[2]["fallthrough"]["to"] = json!(7);
    let header = json!({"kind":"Invocation","name":"MoveNext","implicit":true,"span":[38,40],
        "loop_header":true,"loop_span":[20,49],"loop_kind":"ForEachStatement"});
    blocks[3]["operations"] = json!([header]);
    blocks[3]["condition"] = header;
    blocks[3]["conditional"] = json!({"kind":"Regular","to":6,"finally":[3]});
    blocks[4]["operations"] = json!([{"kind":"Invocation","name":"Tick","name_span":[42,46],
        "span":[42,48],"loop_span":[20,49],"loop_kind":"ForEachStatement"}]);
    blocks.insert(5, json!({"kind":"Block","condition_kind":"None","operations":[
        {"kind":"Invocation","name":"Dispose","implicit":true,"span":[38,40],"handler":null,
            "symbol":"System.IDisposable.Dispose()","symbol_id":"System.Private.CoreLib:M:System.IDisposable.Dispose",
            "loop_span":[20,49],"loop_kind":"ForEachStatement"}],
        "fallthrough":{"kind":"StructuredExceptionHandling"}}));
    blocks[6]["operations"][0]["span"] = json!([50, 59]);
    blocks[6]["operations"][0]["name_span"] = json!([50, 56]);
    blocks[6]["fallthrough"]["to"] = json!(7);
    for (id, region) in [0, 0, 0, 2, 2, 3, 0, 0].into_iter().enumerate() {
        blocks[id]["id"] = json!(id);
        blocks[id]["region"] = json!(region);
        blocks[id]["reachable"] = json!(true);
    }
    cfg
}

#[test]
fn implicit_foreach_disposal_preserves_the_early_return_guard() {
    let result = explain(&foreach_return(), FOREACH, "return", 10);
    assert_eq!(result["status"], "ok", "{result}");
    assert_eq!(result["condition"]["text"], "stop");
    assert_eq!(result["branches"][0]["current_iteration"], false);
    assert_eq!(result["branches"][1]["current_iteration"], true);
}

#[test]
fn foreach_cleanup_must_only_dispose_the_matching_enumerator() {
    for (path, value) in [
        ("/blocks/5/operations", json!([])),
        ("/blocks/5/operations/0/implicit", json!(false)),
        ("/blocks/5/operations/0/kind", json!("Other")),
        ("/blocks/5/operations/0/name", json!("Other")),
        ("/blocks/5/operations/0/symbol", json!("User.Dispose()")),
        (
            "/blocks/5/operations/0/symbol_id",
            json!("Other:M:User.Dispose"),
        ),
        ("/blocks/5/operations/0/handler", json!("finally")),
        ("/blocks/5/operations/0/loop_span", json!([21, 49])),
        ("/blocks/5/operations/0/loop_kind", json!("WhileStatement")),
        ("/blocks/3/condition/implicit", json!(false)),
        ("/blocks/3/condition/name", json!("Other")),
    ] {
        let mut cfg = foreach_return();
        *cfg.pointer_mut(path).unwrap() = value;
        assert_gap(&cfg, FOREACH, 10);
    }
    let mut cfg = foreach_return();
    cfg["blocks"][5]["operations"]
        .as_array_mut()
        .unwrap()
        .push(json!({
            "kind":"Invocation","name":"Other","span":[38,40],"implicit":true,
            "loop_span":[20,49],"loop_kind":"ForEachStatement"
        }));
    assert_gap(&cfg, FOREACH, 10);
}

#[test]
fn foreach_cleanup_must_belong_to_the_try_and_have_no_redirect() {
    for (path, value) in [
        ("/regions", json!([])),
        ("/regions/1/first", json!(2)),
        ("/regions/3/parent", json!(0)),
        ("/blocks/5/region", json!(2)),
        ("/blocks/3/conditional/finally", json!([3, 2])),
        ("/blocks/5/fallthrough", json!({"kind":"Regular","to":2})),
        (
            "/blocks/5/fallthrough",
            json!({"kind":"StructuredExceptionHandling","to":2}),
        ),
    ] {
        let mut cfg = foreach_return();
        *cfg.pointer_mut(path).unwrap() = value;
        assert_gap(&cfg, FOREACH, 10);
    }
}

// Roslyn's reference enumerator checks for null before calling Dispose.
fn null_guarded_cleanup() -> Value {
    let mut cfg = foreach_return();
    cfg["regions"][0]["last"] = json!(9);
    cfg["regions"][1]["last"] = json!(7);
    cfg["regions"][3]["last"] = json!(7);
    let blocks = cfg["blocks"].as_array_mut().unwrap();
    blocks[2]["fallthrough"]["to"] = json!(9);
    blocks[3]["conditional"]["to"] = json!(8);
    let implicit = |kind| {
        json!({"kind":kind,"implicit":true,"span":[38,40],
        "loop_span":[20,49],"loop_kind":"ForEachStatement"})
    };
    let end = blocks[5]["fallthrough"].take();
    blocks.insert(
        5,
        json!({"id":5,"kind":"Block","region":3,"reachable":true,
        "operations":[implicit("FlowCapture"),implicit("IsNull")],
        "condition_kind":"WhenTrue","condition":implicit("IsNull"),
        "conditional":{"kind":"Regular","to":7},"fallthrough":{"kind":"Regular","to":6}}),
    );
    blocks[6]["id"] = json!(6);
    blocks[6]["fallthrough"] = json!({"kind":"Regular","to":7});
    blocks.insert(
        7,
        json!({"id":7,"kind":"Block","region":3,"reachable":true,
        "operations":[],"fallthrough":end}),
    );
    blocks[8]["id"] = json!(8);
    blocks[8]["fallthrough"]["to"] = json!(9);
    blocks[9]["id"] = json!(9);
    cfg
}

#[test]
fn null_guarded_foreach_cleanup_preserves_the_early_return_guard() {
    let result = explain(&null_guarded_cleanup(), FOREACH, "return", 10);
    assert_eq!(result["status"], "ok", "{result}");
    assert_eq!(result["condition"]["text"], "stop");
    assert_eq!(result["branches"][0]["current_iteration"], false);
    assert_eq!(result["branches"][1]["current_iteration"], true);
}

#[test]
fn null_guarded_foreach_cleanup_rejects_changed_operations_and_transfers() {
    for (path, value) in [
        ("/blocks/5/condition_kind", json!("WhenFalse")),
        ("/blocks/5/operations/0/kind", json!("Invocation")),
        ("/blocks/5/operations/1/span", json!([39, 40])),
        ("/blocks/5/condition/implicit", json!(false)),
        ("/blocks/5/conditional/kind", json!("Throw")),
        ("/blocks/5/fallthrough/to", json!(7)),
        ("/blocks/6/region", json!(2)),
        ("/blocks/6/fallthrough/to", json!(2)),
        (
            "/blocks/7/operations",
            json!([{"kind":"Other","span":[38,40]}]),
        ),
        ("/blocks/7/fallthrough/kind", json!("Regular")),
    ] {
        let mut cfg = null_guarded_cleanup();
        *cfg.pointer_mut(path).unwrap() = value;
        assert_gap(&cfg, FOREACH, 10);
    }
    let mut cfg = null_guarded_cleanup();
    cfg["blocks"][5]["conditional"]["to"] = json!(6);
    cfg["blocks"][5]["fallthrough"]["to"] = json!(7);
    assert_gap(&cfg, FOREACH, 10);
}

#[test]
fn reference_enumerator_can_check_for_null_without_an_extra_capture() {
    let mut cfg = null_guarded_cleanup();
    cfg["blocks"][5]["operations"]
        .as_array_mut()
        .unwrap()
        .remove(0);
    let result = explain(&cfg, FOREACH, "return", 10);
    assert_eq!(result["status"], "ok", "{result}");
    assert_eq!(result["condition"]["text"], "stop");
    cfg["blocks"][5]["operations"][0]["kind"] = json!("FlowCapture");
    assert_gap(&cfg, FOREACH, 10);
}
