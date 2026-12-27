mod common;

use common::Env;
use serde_json::{Value, json};

fn batch(env: &Env, input: &str) -> Value {
    let (success, stdout, stderr) = env.run(&["--json", "batch"], input);
    assert!(success, "{stderr}");
    serde_json::from_str(&stdout).unwrap()
}

/// Expect a rollback that leaves no trace; returns the error document.
fn rejected(env: &Env, input: &str) -> Value {
    let before = env.json(&["log"]);
    let (success, stdout, stderr) = env.run(&["--json", "batch"], input);
    assert!(!success, "succeeded: {stdout}");
    assert_eq!(env.json(&["log"]), before);
    serde_json::from_str(&stderr).unwrap()
}

fn assert_error(error: &Value, step: u64, text: &str) {
    assert_eq!(error["step"], step, "{error}");
    assert!(error["error"].as_str().unwrap().contains(text), "{error}");
}

fn version(env: &Env, id: &str) -> String {
    env.json(&["get", id])["version"].to_string()
}

#[test]
fn steps_commit_together_and_refer_to_new_entities() {
    let env = Env::new();
    env.ok(&["new", "ticket", "--title", "one"]);
    let v = version(&env, "T-1");
    let out = batch(
        &env,
        &format!(
            r#"["move", "--version", "{v}", "T-1", "ready/can_be_worked_on"]
["new", "ticket", "--title", "costs $1", "--body", "see [[$1]] not $1"]
["link", "$1", "blocks", "T-1"]
["comment", "$1", "$0"]
["embed", "enable", "$1"]
["unlink", "$1", "blocks", "T-1"]
"#
        ),
    );
    assert_eq!(out[0]["state"], "ready/can_be_worked_on");
    assert_eq!(out[1]["id"], "T-2");
    assert_eq!(out[1]["title"], "costs $1");
    assert_eq!(
        out[2],
        json!({ "src": "T-2", "rel": "blocks", "dst": "T-1" })
    );
    assert_eq!(out[3]["comments"][0]["text"], "$0");
    assert_eq!(out[4], json!({ "id": "T-2", "embed": true }));
    assert_eq!(out[5]["src"], "T-2");
    assert_eq!(env.json(&["get", "T-2"])["body"], "see [[$1]] not $1");
}

#[test]
fn inline_references_name_the_new_entity() {
    let env = Env::new();
    let out = batch(
        &env,
        r#"[["new", "ticket", "--title", "a"],
            ["new", "ticket", "--title", "b", "--body", "after [[$00]] for $0, not [[$9]] [[$x]]"]]"#,
    );
    assert_eq!(out[1]["body"], "after [[T-1]] for $0, not [[$9]] [[$x]]");
    assert_eq!(out[1]["links"][0]["dst"], "T-1");
}

#[test]
fn ref_fields_accept_back_references() {
    let env = Env::new();
    env.edit_config(
        "      tags: { type: list<string>, default: [] }",
        "      tags: { type: list<string>, default: [] }\n      parent: { type: ref }\n      deps: { type: list<ref> }",
    );
    env.ok(&["list", "--yes"]);
    let out = batch(
        &env,
        r#"[["new", "ticket", "--title", "a"],
            ["new", "ticket", "--title", "b", "--field", "parent=$0", "--field", "tags=$0"],
            ["new", "ticket", "--title", "c", "--field", "deps=$0, $1"],
            ["new", "ticket", "--title", "d", "--field", "parent=$99", "--field", "parent=$0"]]"#,
    );
    assert_eq!(out[1]["fields"]["parent"], "T-1");
    assert_eq!(out[1]["fields"]["tags"], json!(["$0"]));
    assert_eq!(out[2]["fields"]["deps"], json!(["T-1", "T-2"]));
    assert_eq!(out[3]["fields"]["parent"], "T-1");
}

#[test]
fn a_stale_version_rolls_everything_back() {
    let env = Env::new();
    env.ok(&["new", "ticket", "--title", "one"]);
    let v = version(&env, "T-1");
    let error = rejected(
        &env,
        r#"["new", "ticket", "--title", "two"]
["move", "--version", "0", "T-1", "ready/can_be_worked_on"]"#,
    );
    assert_error(&error, 1, "stale version");
    assert_eq!(error["expected_version"], 0);
    assert_eq!(error["current_version"].to_string(), v);
}

#[test]
fn any_failing_step_rolls_everything_back() {
    let env = Env::new();
    env.edit_config(
        "      tags: { type: list<string>, default: [] }",
        "      tags: { type: list<string>, default: [] }\n      key: { type: string, unique: true }",
    );
    env.ok(&["list", "--yes"]);
    env.ok(&["new", "ticket", "--title", "one"]);
    let v = version(&env, "T-1");
    let new = r#"["new", "ticket", "--title", "x", "--field", "key=k"]"#;
    for (step, expected) in [
        (
            format!(r#"["move", "--version", "{v}", "T-1", "done"]"#),
            "no transition",
        ),
        (new.to_string(), "must be unique"),
        (
            r#"["link", "T-1", "blocks", "T-9"]"#.into(),
            "no entity `T-9`",
        ),
        (r#"["link", "$1", "blocks", "T-1"]"#.into(), "earlier step"),
        (r#"["link", "$7", "blocks", "T-1"]"#.into(), "earlier step"),
    ] {
        assert_error(&rejected(&env, &format!("{new}\n{step}")), 1, expected);
    }
    let input = format!(
        r#"{new}
["comment", "$0", "hi"]
["comment", "$1", "hi"]"#
    );
    assert_error(&rejected(&env, &input), 2, "created no entity");
}

#[test]
fn only_write_commands_are_steps() {
    let env = Env::new();
    for step in [
        r#"["get", "T-1"]"#,
        r#"["batch"]"#,
        r#"["rebuild"]"#,
        r#"["embed", "sync"]"#,
        r#"["new", "ticket", "--title", "x", "--actor", "me"]"#,
        r#"["new", "ticket", "--title", "x", "--body-file", "-"]"#,
        r#"["new", 1]"#,
        r#"[]"#,
    ] {
        let input = format!("[[\"new\", \"ticket\", \"--title\", \"ok\"], {step}]");
        assert_eq!(rejected(&env, &input)["step"], 1, "{step}");
    }
    let (success, _, stderr) = env.run(&["batch"], "[\"new\"");
    assert!(!success && stderr.contains("not valid JSON"), "{stderr}");
}

#[test]
fn bad_later_steps_are_reported_by_index() {
    let env = Env::new();
    let new = r#"["new", "ticket", "--title", "ok"]"#;
    assert_eq!(rejected(&env, &format!("[{new}, null]"))["step"], 1);
    assert_error(
        &rejected(&env, &format!("{new}\n[\"new\"")),
        1,
        "not valid JSON",
    );
    assert!(rejected(&env, &format!("[{new}, nope]"))["step"].is_null());
}

#[test]
fn a_failed_batch_prints_no_warnings() {
    let env = Env::new();
    let new = r#"["new", "ticket", "--title", "a", "--body", "[[T-9]]"]"#;
    // `rejected` parses stderr as one JSON document.
    rejected(&env, &format!("{new}\n[\"comment\", \"T-9\", \"x\"]"));
    let (success, _, stderr) = env.run(&["batch"], new);
    assert!(success && stderr.contains("warning: [[T-9]]"), "{stderr}");
}

#[test]
fn empty_batches_and_text_output() {
    let env = Env::new();
    assert_eq!(batch(&env, ""), json!([]));
    assert_eq!(batch(&env, "[]"), json!([]));
    assert_eq!(env.run(&["batch"], "").1, "");

    let (success, stdout, stderr) = env.run(
        &["batch"],
        r#"[["new", "ticket", "--title", "a"], ["embed", "disable", "$0"]]"#,
    );
    assert!(success, "{stderr}");
    assert!(stdout.starts_with("T-1 v"), "{stdout}");
    assert!(stdout.ends_with("T-1: embedding disabled\n"), "{stdout}");

    let (_, _, stderr) = env.run(&["batch"], r#"["comment", "T-9", "x"]"#);
    assert!(stderr.starts_with("error: batch step 0: "), "{stderr}");
}

#[test]
fn a_failed_batch_does_not_apply_a_config_change() {
    let env = Env::new();
    env.ok(&["list"]);
    let before = env.json(&["log"]);
    env.edit_config("[low, med, high]", "[low, med]");
    let (success, _, _) = env.run(&["batch", "--yes"], r#"["comment", "T-9", "x"]"#);
    assert!(!success);
    env.edit_config("[low, med]", "[low, med, high]");
    assert_eq!(env.json(&["log"]), before);
}
