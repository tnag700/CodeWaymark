use super::*;

fn data(language: &str, source: &str) -> Value {
    let rule = decisions(language, source, &mut BTreeMap::new())
        .into_values()
        .next()
        .unwrap();
    evidence(&rule, "module::function", &BTreeMap::new())
}

#[test]
fn decision33_leading_docstring_is_not_a_fact_or_a_legacy_rule() {
    let src =
        "def f(x):\n    \"\"\"private\n    doc\"\"\"\n    if x: return True\n    return False";
    let rule = data("python", src);
    let branch = &rule["branches"][0];
    assert_eq!(branch["line"], 4);
    assert_eq!(slice(src, &branch["range"]), "x");
    assert_eq!(branch["action"]["value"], "True");
    assert!(!rule.to_string().contains("private"));
    assert!(extract("python", src).is_empty());
}

#[test]
fn decision33_python_guards_keep_written_polarity_and_exit() {
    for (test, exit, kind, value) in [
        ("not x", "return False", "return", "False"),
        ("x is not None", "return x", "return", "x"),
        ("x", "return", "return", "None"),
        ("x", "raise ValueError", "throw", "ValueError"),
        ("len(x) < 3", "return 0", "return", "0"),
        ("isinstance(x, str)", "return x", "return", "x"),
        (
            "not isinstance(x, str)",
            "raise TypeError('private')",
            "throw",
            "TypeError",
        ),
    ] {
        let src = format!("def f(x):\n    if {test}: {exit}\n    return True");
        let rule = data("python", &src);
        let branch = &rule["branches"][0];
        assert_eq!(branch["condition"], test);
        assert_eq!(branch["action"]["kind"], kind);
        assert_eq!(branch["action"]["value"], value);
        assert_eq!(slice(&src, &branch["action"]["range"]), exit);
        assert!(!rule.to_string().contains("private"));
        assert!(extract("python", &src).is_empty(), "{src}");
    }
}

#[test]
fn decision33_python_guards_do_not_skip_effects_or_expose_arguments() {
    for body in [
        "f'{work()}'\n    if x: return True",
        "f'private'\n    if x: return True",
        "if x is not TypeName: return True",
        "if not compute(x): return True",
        "if isinstance(x, 'private'): return True",
        "if len(get(x)): return True",
        "if x: raise",
        "if x: raise err",
        "if x: raise from ValueError",
        "if x: raise ValueError from other",
    ] {
        let src = format!("def f(x):\n    {body}\n    return False");
        assert!(catalog("python", &src).is_empty(), "{src}");
    }
    let src = "function f(x) { if(x) return; return 1; }";
    assert!(catalog("javascript", src).is_empty());
}

#[test]
fn decision33_compound_python_guards_preserve_grouping_and_bound_inputs() {
    for test in [
        "n and x or y",
        "not (x is None or (n not in items and y in names))",
        "(x or n) and (y is not None or not ready)",
        "((x or n) and not ready)",
        "len(self.items) <= 1",
        "isinstance(x, types.SimpleNamespace)",
        "not isinstance(x, (str, bytes))",
        "isinstance(x, (str,))",
    ] {
        let src = format!("def f(x):\n    if {test}: return False\n    return True");
        let rule = data("python", &src);
        assert_eq!(rule["branches"][0]["condition"], test);
        assert!(extract("python", &src).is_empty(), "{src}");
    }

    for test in [
        "x in ('private',)",
        "not (x or private())",
        "isinstance(x, (str, private()))",
        "isinstance(x, ('private', str))",
        "len(self.get().items) < 2",
        "not ((((((((((((((x))))))))))))))",
    ] {
        let src = format!("def f(x):\n    if {test}: return False\n    return True");
        assert!(catalog("python", &src).is_empty(), "{src}");
    }
    let large = format!("def f(x):\n    if x or {}y: return False", " ".repeat(384));
    assert!(catalog("python", &large).is_empty());
    let simple = "def f(x):\n    if (x): return False\n    return True";
    assert_eq!(
        extract("python", simple)[&1]["branches"][0]["condition"],
        "x"
    );
}

#[test]
fn decision33_python_alternatives_do_not_promote_a_later_unconditional_return() {
    for alternative in ["else:", "elif ready:"] {
        let src = format!(
            "def f(x):\n    if x:\n        return True\n    {alternative}\n        do_work()\n    return False"
        );
        let rule = data("python", &src);
        assert_eq!(rule["branches"].as_array().unwrap().len(), 1);
        assert_eq!(rule["branches"][0]["action"]["value"], "True");
        assert_eq!(rule["tail"]["kind"], "unknown");
        assert!(extract("python", &src).is_empty());
    }
}

#[test]
fn decision33_python_comments_in_guard_arms_cannot_introduce_actions() {
    let src = "def f(x):\n    if x: # private\n        # private\n        return True  # private\n    return False";
    let rule = data("python", src);
    assert_eq!(rule["branches"][0]["action"]["line"], 4);
    assert_eq!(rule["tail"]["action"]["value"], "False");
    assert!(!rule.to_string().contains("private"));
    assert!(extract("python", src).is_empty());
    let extra = src.replace("return True", "do_work()\n        return True");
    assert!(catalog("python", &extra).is_empty());
}

#[test]
fn decision33_shadowed_python_exception_is_a_written_operand() {
    let src = "def f(x, ValueError):\n    if x: raise ValueError\n    return False";
    let rule = data("python", src);
    let action = &rule["branches"][0]["action"];
    assert_eq!(action["kind"], "throw");
    assert_eq!(action["value"], "ValueError");
    assert_eq!(action["value_status"], "written_operand");
    assert!(decision_summary(&rule).contains("тип исключения неизвестен"));
}

#[test]
fn decision31_prefix() {
    let src = "def f(n):\n    if n < 0: return False\n    return compute(n)";
    let rule = data("python", src);
    let branch = &rule["branches"][0];
    assert_eq!(branch["condition"], "n < 0");
    assert_eq!(branch["action"]["kind"], "return");
    assert_eq!(branch["action"]["value"], "False");
    assert_eq!(branch["action"]["value_status"], "constant");
    assert_eq!(rule["tail"]["kind"], "action");
    assert_eq!(rule["tail"]["action"]["value_status"], "unknown");
    assert!(rule["tail"]["action"].get("value").is_none());
    assert_eq!(rule["gaps"], json!(["unknown_value"]));
    assert_eq!(
        decision_summary(&rule),
        "n < 0 → вернуть False · иначе → если вычисление завершится нормально, метод вернёт его результат, значение неизвестно"
    );
    assert!(extract("python", src).is_empty());
    let src = src.replace("return compute", "compute");
    let rule = data("python", &src);
    assert_eq!(rule["tail"]["kind"], "unknown");
    assert_eq!(rule["tail"]["reason"], "unsupported");
    assert_eq!(
        decision_summary(&rule),
        "n < 0 → вернуть False · продолжение неизвестно"
    );
}

#[test]
fn decision31_throw() {
    let src = "def f(n):\n    if n is None: raise ValueError(\"private\")\n    return n";
    let rule = data("python", src);
    assert_eq!(rule["branches"][0]["action"]["kind"], "throw");
    assert_eq!(rule["branches"][0]["action"]["value"], "ValueError");
    assert_eq!(rule["tail"]["action"]["value"], "n");
    assert_eq!(rule["tail"]["action"]["value_status"], "expression");
    assert!(!rule.to_string().contains("private"));
    let text = decision_summary(&rule);
    assert!(text.contains(
        "выбросить ValueError (если вычисление аргументов и создание исключения завершатся успешно)"
    ));
    assert!(text.ends_with("иначе → вернуть n"));
    assert!(!text.contains("private"));
    assert!(extract("python", src).is_empty());
}

#[test]
fn decision31_limit() {
    let guards = (1..=9)
        .map(|i| format!("if (n == {i}) return {i}; "))
        .collect::<String>();
    let src = format!("function f(n) {{ {guards}return 10; }}");
    let rule = data("javascript", &src);
    assert_eq!(rule["branches"].as_array().unwrap().len(), 8);
    assert_eq!(rule["tail"]["kind"], "unknown");
    assert_eq!(rule["tail"]["reason"], "guard_limit");
    assert!(extract("javascript", &src).is_empty());
}

#[test]
fn decision31_comments_do_not_hide_a_return_or_supply_a_fact() {
    for (language, src) in [
        (
            "csharp",
            "class C { int F(int n) { if(n == 0) return 7;\n // private return 1;\n return Compute(n); } }",
        ),
        (
            "python",
            "def f(n):\n    if n == 0: return 7\n    # private return 1\n    return compute(n)",
        ),
        (
            "rust",
            "fn f(n:i32)->i32 { if n == 0 {return 7;}\n /* private return 1; */\n return compute(n); }",
        ),
    ] {
        let rule = data(language, src);
        assert_eq!(
            rule["tail"]["action"]["value_status"], "unknown",
            "{src}: {rule}"
        );
        assert_eq!(rule["branches"].as_array().unwrap().len(), 1);
        assert!(!rule.to_string().contains("private"));
        assert!(extract(language, src).is_empty());
    }
    let complete = "def f(n):\n    if n == 0: return 7\n    # private\n    return 8";
    assert_eq!(data("python", complete)["tail"]["action"]["value"], "8");
    assert!(extract("python", complete).is_empty());
}

#[test]
fn decision31_csharp_retry_type_tests_keep_unknown_negated_binding() {
    let source = r#"class Policy {
        bool Retry(Exception ex, Endpoint endpoint) {
            if (ex is ListUnavailable) return true; // before dispatch
            if (endpoint.ExactRouting) return false;
            if (ex is WaitTimedOut) return true;
            if (ex is not Failure status) return false;
            return status.ServerError;
        }
    }"#;
    let decisions = decisions("csharp", source, &mut BTreeMap::new());
    let rule = decisions.get(&2).expect("C# identifier pattern");
    let value = evidence(rule, "policy", &BTreeMap::new());
    assert_eq!(value["branches"].as_array().unwrap().len(), 3);
    for (i, test) in [
        "ex is ListUnavailable",
        "endpoint.ExactRouting",
        "ex is WaitTimedOut",
    ]
    .iter()
    .enumerate()
    {
        assert_eq!(value["branches"][i]["condition"], *test);
    }
    assert_eq!(value["tail"]["reason"], "unsupported");
    assert!(legacy(rule).is_none());
}

#[test]
fn decision31_type_test_does_not_generalize_to_python_identity_or_csharp_bindings() {
    for (lang, src) in [
        (
            "python",
            "def check(ex):\n    if ex is Failure: return True\n    return False",
        ),
        (
            "csharp",
            "class C { bool Check(object x) { if (x is Error e) return true; return false; } }",
        ),
        (
            "csharp",
            "class C { bool Check(object x) { if (x is not Error e) return true; return false; } }",
        ),
        (
            "csharp",
            "class C { bool Check(object x) { if (x is { Retry: true }) return true; return false; } }",
        ),
    ] {
        assert!(
            decisions(lang, src, &mut BTreeMap::new()).is_empty(),
            "{src}"
        );
    }
}

#[test]
fn decision31_invalid() {
    for src in [
        "function f(n){ if(n) return 1; return 0; } function other(){}",
        "function f(n){ if(n) return 1; return missing(; }",
        "function f(n){ if(n) { log(n); return 1; } return 0; }",
        "function f(n){ while(n){ if(n) continue; } return 0; }",
        "function f(n){ if(n) return compute(n); return 0; }",
        "function f(n){ if(n) return 'hidden'; return 0; }",
        "function f(n){ if(n) return 1; else return 2; }",
        "function f(n){ if(n || ready) return 1; return 2; }",
        "function f(n){ if(n) throw buildError('hidden'); return 0; }",
        "function f(n){ try{ if(n) return 1; } finally { return 0; } }",
    ] {
        assert!(catalog("javascript", src).is_empty(), "{src}");
    }
}

#[test]
fn decision31_only_verified_void_method_can_end_normally() {
    let src = r#"class C {
    private static void CheckRevision(TaskCard card, long? revision)
    {
        if (card.Revision != revision)
            throw new InvalidOperationException($"private {card.Id}");
    }
}"#;
    let rule = data("csharp", src);
    assert_eq!(rule["tail"]["kind"], "normal_end");
    assert_eq!(rule["tail"]["line"], 6);
    assert_eq!(slice(src, &rule["tail"]["range"]), "}");
    assert_eq!(rule["gaps"], json!([]));
    assert!(decision_summary(&rule).ends_with("метод завершается без возвращаемого значения"));
    assert!(!rule.to_string().contains("private"));
    assert!(extract("csharp", src).is_empty());
    let java = "class C { void f(boolean n) { if(n) throw new BadInput(); } }";
    assert_eq!(data("java", java)["tail"]["kind"], "normal_end");
    let nonvoid = src.replace("void", "Task");
    let not_done = src.replace("    }\n}", "        log();\n    }\n}");
    for (language, text) in [
        ("csharp", nonvoid.as_str()),
        ("csharp", not_done.as_str()),
        (
            "javascript",
            "function f(n) { if(n) throw new Error('hidden'); }",
        ),
        ("python", "def f(n):\n    if n: return False"),
        (
            "rust",
            "fn f(n: i32) -> i32 { if n < 0 { return 0; } compute(n) }",
        ),
    ] {
        let rule = data(language, text);
        assert_eq!(rule["tail"]["kind"], "unknown", "{text}");
        assert!(rule["tail"].get("action").is_none());
    }
}

#[test]
fn decision31_never_crosses_an_unsupported_step() {
    let compute = "class C { int[]? Compute(List<ChatMessage> messages) {
        if (messages.Count == 0) { return null; }
        var anchors = new List<int>();
        for (var i = 0; i < messages.Count; i++) { anchors.Add(i); }
        return Build(anchors);
    }}";
    let rule = data("csharp", compute);
    assert_eq!(rule["branches"][0]["action"]["value"], "null");
    assert_eq!(rule["branches"][0]["action"]["value_status"], "constant");
    assert_eq!(rule["tail"]["kind"], "unknown");
    for stmt in [
        "if n == 1: log(n)",
        "if n: raise make_error('private')",
        "if load(n): return True",
        "if n and x or compute(y): return True",
        "for i in items: continue",
        "log(n)",
    ] {
        let src = format!("def f(n):\n    if n < 0: return False\n    {stmt}\n    return True");
        let rule = data("python", &src);
        assert_eq!(rule["branches"].as_array().unwrap().len(), 1);
        assert_eq!(rule["tail"]["kind"], "unknown", "{stmt}");
        assert_eq!(rule["gaps"], json!(["unsupported"]));
        assert!(!rule.to_string().contains("private"));
        assert!(extract("python", &src).is_empty());
    }
}

fn slice<'a>(src: &'a str, span: &Value) -> &'a str {
    &src[span["start_byte"].as_u64().unwrap() as usize..span["end_byte"].as_u64().unwrap() as usize]
}

#[test]
fn decision31_keeps_subsequent_opaque_returns_only_after_a_supported_first_guard() {
    let src = r#"class C {
        string ConvertCardinal(long number) {
            if (number == 0) { return profile.ZeroWord; }
            if (number < 0) { return profile.NegativeWord + " " + ConvertMagnitude(GetAbsoluteValue(number)); }
            return ConvertMagnitude((ulong)number);
        }
    }"#;
    let rule = data("csharp", src);
    assert_eq!(rule["branches"][1]["condition"], "number < 0");
    for action in [&rule["branches"][1]["action"], &rule["tail"]["action"]] {
        assert_eq!(action["kind"], "return");
        assert_eq!(action["value_status"], "unknown");
        assert!(action.get("value").is_none());
    }
    assert_eq!(rule["gaps"], json!(["unknown_value"]));
    assert!(!rule.to_string().contains("NegativeWord"));
    assert!(extract("csharp", src).is_empty());
    for expr in ["compute(n)", "'private'"] {
        let body = format!("    if n: return {expr}\n    return True");
        let src = format!("def f(n):\n{body}");
        assert!(decisions("python", &src, &mut BTreeMap::new()).is_empty());
        let src = format!("def f(n):\n    if n < 0: return False\n{body}");
        let d = decisions("python", &src, &mut BTreeMap::new())
            .remove(&1)
            .unwrap();
        let rule = evidence(&d, "f", &BTreeMap::new());
        assert_eq!(rule["branches"][1]["action"]["value_status"], "unknown");
        assert_eq!(rule["tail"]["action"]["value"], "True");
        assert!(legacy(&d).is_none());
        for text in [
            rule.to_string(),
            decision_summary(&rule),
            catalog_summary(&d),
            d.terms(),
        ] {
            assert!(!text.contains("private") && !text.contains("compute"));
        }
    }
}

#[test]
fn decision31_catalog_reads_supported_outcomes_and_conditions_only() {
    let src = "function f(n:number){\n  if(n < LIMIT) return LOW;\n  if(n === BAD) throw new Error(HIDDEN);\n  return HIGH;\n}";
    let d = decisions("typescript", src, &mut BTreeMap::new())
        .remove(&1)
        .unwrap();
    assert!(d.reads(2, "LIMIT"));
    assert!(d.reads(2, "LOW"));
    assert!(d.reads(4, "HIGH"));
    assert!(!d.reads(4, "LOW"));
    assert!(!d.reads(3, "HIDDEN"));
    assert!(!d.reads(3, "Error"));
    assert_eq!(d.lines(), BTreeSet::from([2, 3, 4]));
    let source = "class C { int F(int n) {\n if (n <\n    Policy.LIMIT) return\n    LOW;\n return\n    HIGH;\n} }";
    let multiline = decisions("csharp", source, &mut BTreeMap::new())
        .remove(&1)
        .unwrap();
    assert!(multiline.reads(3, "LIMIT"));
    assert!(multiline.reads(4, "LOW"));
    assert!(multiline.reads(6, "HIGH"));
    assert!(!multiline.reads(6, "LIMIT"));
}

#[test]
fn decision31_ranges_and_dap_standalone_are_exact() {
    let src = "# заказ\r\ndef сумма(цена):\r\n    if цена < 0:\r\n        return False\r\n    return цена\r\n";
    let rule = data("python", src);
    let branch = &rule["branches"][0];
    assert_eq!(slice(src, &branch["range"]), "цена < 0");
    assert_eq!(slice(src, &branch["action"]["range"]), "return False");
    assert_eq!(
        slice(src, &branch["basis"]["range"]),
        "цена < 0:\r\n        return False"
    );
    assert_eq!(branch["action"]["standalone"], true);
    assert_eq!(branch["action"]["line"], 4);
    let tail = &rule["tail"];
    assert_eq!(tail["action"]["standalone"], true);
    assert_eq!(slice(src, &tail["action"]["range"]), "return цена");
    let src = "function f(x) { if (x) return true; return false; }";
    let rule = data("javascript", src);
    assert_eq!(rule["branches"][0]["action"]["standalone"], false);
    assert_eq!(rule["tail"]["action"]["standalone"], false);
    let src = "function f(x) {\n  if (x)\n    return true; return false;\n}";
    let rule = data("javascript", src);
    assert_eq!(rule["branches"][0]["action"]["standalone"], false);
    assert_eq!(rule["tail"]["action"]["standalone"], false);
}

#[test]
fn decision31_identity_separates_location_priority_and_dependencies() {
    let src = "def f(n):\n    if n < limit: return False\n    return True";
    let initial = data("python", src);
    let moved = data(
        "python",
        &format!("# сдвиг\n{}", src.replace("n < limit", "n<limit")),
    );
    let prior = data(
        "python",
        &src.replace("    if", "    if n == 1: return True\n    if"),
    );
    let first = &initial["branches"][0];
    for field in ["claim_id", "claim_version"] {
        assert_eq!(first[field].as_str().unwrap().len(), 64);
        assert_eq!(first[field], moved["branches"][0][field]);
        assert_eq!(initial["tail"][field], moved["tail"][field]);
    }
    assert_ne!(first["range"], moved["branches"][0]["range"]);
    assert_eq!(first["claim_id"], prior["branches"][1]["claim_id"]);
    assert_ne!(
        first["claim_version"],
        prior["branches"][1]["claim_version"]
    );
    assert_eq!(initial["tail"]["claim_id"], prior["tail"]["claim_id"]);
    assert_ne!(
        initial["tail"]["claim_version"],
        prior["tail"]["claim_version"]
    );
    assert_eq!(
        prior["branches"][1]["previous_false"],
        json!([prior["branches"][0]["claim_id"]])
    );
    assert_eq!(
        prior["tail"]["previous_false"],
        json!([prior["branches"][0]["claim_id"], first["claim_id"]])
    );
    let decision = decisions("python", src, &mut BTreeMap::new())
        .remove(&1)
        .unwrap();
    let changed = evidence(
        &decision,
        "module::function",
        &BTreeMap::from([("lib.limit".into(), "v2".into())]),
    );
    assert_eq!(first["claim_id"], changed["branches"][0]["claim_id"]);
    assert_ne!(
        first["claim_version"],
        changed["branches"][0]["claim_version"]
    );
    let other = evidence(&decision, "other::function", &BTreeMap::new());
    assert_ne!(first["claim_id"], other["branches"][0]["claim_id"]);
    for variant in ["n > limit", "n <= limit", "limit > n", "n < Limit"] {
        let changed = data("python", &src.replace("n < limit", variant));
        assert_ne!(first["claim_id"], changed["branches"][0]["claim_id"]);
    }
}

#[test]
fn decision31_duplicate_claims_cannot_reuse_observations() {
    let src = "function f(x) { if(x) return true; if(x) return true; return false; }";
    let rule = data("javascript", src);
    let (a, b) = (&rule["branches"][0], &rule["branches"][1]);
    assert_eq!(a["claim_id"], b["claim_id"]);
    assert_ne!(a["range"], b["range"]);
    for branch in [a, b] {
        assert_eq!(branch["ambiguous"], true);
        assert_eq!(branch["gaps"], json!(["ambiguous"]));
        assert_eq!(branch["scope"]["kind"], "callable");
        assert_eq!(branch["strength"], "syntax");
        assert_eq!(branch["basis"]["source"], "Tree-sitter");
        assert!(!branch["assumptions"].as_array().unwrap().is_empty());
    }
    let unique = data(
        "javascript",
        &src.replacen("return true", "return false", 1),
    );
    assert_ne!(unique["branches"][0]["claim_id"], b["claim_id"]);
    assert_eq!(unique["branches"][1]["claim_id"], b["claim_id"]);
    assert_eq!(unique["gaps"], json!([]));
}

#[test]
fn decision31_opaque_values_are_hidden_but_affect_identity() {
    let src =
        "def f(n):\n    if n is None: raise ValueError('private')\n    return compute('private')";
    let initial = data("python", src);
    let changed = data("python", &src.replace("private", "other"));
    for (a, b) in [
        (&initial["branches"][0], &changed["branches"][0]),
        (&initial["tail"], &changed["tail"]),
    ] {
        assert_ne!(a["claim_id"], b["claim_id"]);
    }
    for hidden in ["private", "compute"] {
        assert!(!initial.to_string().contains(hidden));
        assert!(!decision_summary(&initial).contains(hidden));
        let d = decisions("python", src, &mut BTreeMap::new())
            .remove(&1)
            .unwrap();
        assert!(!catalog_summary(&d).contains(hidden));
        assert!(!d.terms().contains(hidden));
        assert!(d.fallback().is_none());
    }
}

#[test]
fn decision31_six_languages_retain_the_original_legacy_boundary() {
    for (language, src, legacy) in [
        (
            "javascript",
            "function f(n) { if(n === 0) return false; return true; }",
            true,
        ),
        (
            "typescript",
            "const f = (n: number) => { if(n <= 0) return false; return true; };",
            true,
        ),
        (
            "python",
            "def f(n):\n    if n == 0: return False\n    return True",
            true,
        ),
        (
            "csharp",
            "class C { bool F(int n) { if(n == 0) return false; return true; } }",
            true,
        ),
        (
            "rust",
            "fn f(n:i32)->bool { if n == 0 { return false; } true }",
            true,
        ),
        (
            "java",
            "class C { boolean f(int n) { if(n == 0) return false; return true; } }",
            false,
        ),
        (
            "rust",
            "fn f(n:N)->bool { if n.count == 0 { return false; } true }",
            false,
        ),
        (
            "python",
            "def f(n):\n    if n is None: return False\n    return True",
            false,
        ),
        (
            "csharp",
            "class C { bool F(Item n) { if(n.item.Count == 0) return false; return true; } }",
            false,
        ),
        (
            "typescript",
            "function f(n: number) { if(n === null) return false; return true; }",
            false,
        ),
    ] {
        let rule = data(language, src);
        assert_eq!(
            rule["branches"][0]["action"]["value_status"], "constant",
            "{src}"
        );
        assert_eq!(rule["tail"]["action"]["value_status"], "constant", "{src}");
        assert_eq!(!extract(language, src).is_empty(), legacy, "{src}");
    }
}
