mod common;

use common::Env;
use serde_json::{Value, json};

#[test]
fn stores_only_json() {
    let env = Env::new();
    env.ok(&["kv", "set", "director", r#"{"session_id": "a", "n": 1}"#]);
    let got = env.json(&["kv", "get", "director"]);
    assert_eq!(got["value"], json!({ "session_id": "a", "n": 1 }));
    assert_eq!(got["expires_at"], Value::Null);
    env.ok(&["kv", "set", "number", "-1"]);
    assert_eq!(env.ok(&["kv", "get", "number"]), "-1\n");

    let err = env.fail(&["kv", "set", "director", "plain"]);
    assert!(err.contains("expected JSON"), "{err}");
    env.ok(&["rebuild"]);
    let keys = env.json(&["kv", "list", "--prefix", "dir"]);
    assert_eq!(keys.as_array().unwrap().len(), 1);
    assert_eq!(env.json(&["kv", "delete", "director"])["deleted"], true);
    assert_eq!(env.json(&["kv", "delete", "director"])["deleted"], false);
    env.fail(&["kv", "get", "director"]);
}

#[test]
fn conditional_sets_conflict() {
    let env = Env::new();
    env.ok(&["kv", "set", "lease", r#"{"a":1,"b":2}"#, "--if-absent"]);
    let (ok, _, stderr) = env.run(&["kv", "set", "lease", "2", "--if-absent", "--json"], "");
    assert!(!ok);
    let error: Value = serde_json::from_str(&stderr).unwrap();
    assert_eq!(error["code"], "conflict");
    assert_eq!(error["current_value"], json!({ "a": 1, "b": 2 }));

    env.ok(&[
        "kv",
        "set",
        "lease",
        "2",
        "--if-value",
        r#"{ "b": 2, "a": 1 }"#,
    ]);
    env.fail(&["kv", "set", "lease", "3", "--if-value", "1"]);
    env.fail(&["kv", "set", "other", "3", "--if-value", "1"]);
    assert_eq!(env.json(&["kv", "get", "lease"])["value"], 2);
}

#[test]
fn expired_keys_are_absent() {
    let env = Env::new();
    // A later `set` would delete the expired row, hiding a filter that does not work.
    env.ok(&["kv", "set", "held", "1", "--ttl", "1h"]);
    env.ok(&["kv", "set", "beat", "1", "--ttl", "1ms"]);
    std::thread::sleep(std::time::Duration::from_millis(20));
    env.fail(&["kv", "get", "beat"]);
    let keys = env.json(&["kv", "list"]);
    assert_eq!(keys.as_array().unwrap().len(), 1);
    assert_eq!(keys[0]["key"], "held");
    env.ok(&["kv", "set", "beat", "2", "--if-absent"]);
    env.fail(&["kv", "set", "beat", "1", "--ttl", "0s"]);
}
