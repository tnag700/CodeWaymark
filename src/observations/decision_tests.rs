use super::*;

#[test]
fn semantics31_return_prefix_in_an_identifier_is_not_a_keyword() {
    for (line, expected) in [
        ("returning = 1", false),
        ("returnValue()", false),
        ("return_42", false),
        ("returné", false),
        ("return (n)", true),
        ("return(n)", true),
        ("return false;", true),
    ] {
        let range = json!({"start_byte":0,"end_byte":line.len()});
        assert_eq!(covers_return(line, 1, &range).is_some(), expected, "{line}");
    }
}

#[test]
fn semantics31_only_one_identified_standalone_return_can_match_a_line() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let source = "def check(n):\n    if n:\n        return False\n    return True\n";
    fs::write(root.join("check.py"), source).unwrap();
    let hash = digest(source.as_bytes());
    let frame = json!({"line":3,"source":{"path":"check.py","sha256":hash}});
    let start = source.find("return False").unwrap();
    let end = start + "return False".len();
    let claim = json!({
        "claim_id":digest(b"branch"),"claim_version":digest(b"version"),
        "action":{"kind":"return","line":3,"standalone":true,"value":"False",
                  "range":{"start_byte":start,"end_byte":end}}
    });
    let data = json!({
        "schema":2,"from":"check","sha256":hash,"branches":[claim],
        "tail":{"kind":"action","claim_id":digest(b"tail"),"claim_version":digest(b"tail version"),
            "action":{"kind":"return","line":4,"standalone":true,"value":"True"}}
    });
    let row = |data: Value| {
        Row::new("decision", "check.py", 1, "check".into(), "Tree-sitter", 0).data(data)
    };
    let matched = |rows: &[Row]| match_return(root, &None, rows, &frame, None);
    let hit = matched(&[row(data.clone())]).expect("the guard has its own verified return line");
    assert_eq!(hit.data["claim_id"], claim["claim_id"]);
    assert_eq!(hit.data["claim_version"], claim["claim_version"]);
    assert_eq!(hit.data["basis"], "site_reached");
    assert!(hit.data.get("value").is_none());
    assert!(matched(&[row(data.clone()), row(data.clone())]).is_none());
    for (pointer, replacement) in [
        ("/branches/0/ambiguous", json!(true)),
        ("/branches/0/claim_id", Value::Null),
        ("/branches/0/claim_version", Value::Null),
        ("/branches/0/action/standalone", json!(false)),
        ("/branches/0/action/range/start_byte", json!(start + 1)),
        ("/branches/0/action/range/end_byte", json!(end - 1)),
        ("/branches/0/action/range", Value::Null),
        ("/branches/0/action/range/end_byte", json!(source.len() + 1)),
        ("/branches/0/action/kind", json!("throw")),
        ("/tail/action/line", json!(3)),
        ("/schema", json!(1)),
        ("/sha256", json!(digest(b"other"))),
    ] {
        let mut bad = data.clone();
        let (parent, key) = pointer.rsplit_once('/').unwrap();
        bad.pointer_mut(parent).unwrap()[key] = replacement;
        assert!(matched(&[row(bad)]).is_none(), "{pointer}");
    }
}
