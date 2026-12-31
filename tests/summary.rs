mod common;

use common::Env;
use serde_json::{Value, json};

#[test]
fn counts_and_groups_one_database() {
    let env = Env::new();
    env.ok(&["new", "ticket", "--title", "a"]);
    env.ok(&["new", "rfc", "--title", "b"]);
    env.ok(&["new", "inbox", "--title", "c"]);
    let all = env.json(&["summary"]);
    assert_eq!(all["total"], 3);
    assert_eq!(all["stateless"], 1);
    assert_eq!(
        all["counts"],
        json!({ "draft": 1, "ready/needs_decision": 1 })
    );
    assert_eq!(all["groups"], Value::Null);

    let group = "waiting=*/needs_decision";
    let tickets = env.json(&["summary", "--type", "ticket", "--group", group]);
    assert_eq!(tickets["total"], 1);
    assert_eq!(
        tickets["groups"]["waiting"],
        json!([{ "id": "T-1", "type": "ticket", "title": "a", "state": "ready/needs_decision" }])
    );
}

#[test]
fn combines_databases_without_writing() {
    let env = Env::new();
    for db in ["a.db", "b.db"] {
        env.ok(&["--db", db, "new", "ticket", "--title", db]);
    }
    let read = |name: &str| std::fs::read(env.dir.path().join(name)).unwrap();
    let before = (read("a.db"), read("b.db"));
    // A config change must not be applied, or ask to be.
    env.edit_config("values: [low, med, high]", "values: [low, med]");

    for args in [
        &["summary", "--db", "a.db", "--db", "b.db"][..],
        &["summary", "--db-glob", "?.db"],
    ] {
        let both = env.json(args);
        assert_eq!(both["total"], 2);
        assert_eq!(both["counts"]["ready/needs_decision"], 2);
        assert_eq!(both["databases"].as_array().unwrap().len(), 2);
    }
    assert!((read("a.db"), read("b.db")) == before);

    env.fail(&["summary", "--db", "missing.db"]);
    assert!(!env.dir.path().join("missing.db").exists());
    env.fail(&["summary", "--db-glob", "*.none"]);
    let err = env.fail(&["list", "--db", "a.db", "--db", "b.db"]);
    assert!(err.contains("several --db"), "{err}");
}

#[test]
fn uses_the_config_of_each_database() {
    let env = Env::new();
    env.ok(&["--db", "a.db", "new", "rfc", "--title", "a"]);
    // The caller's config now knows neither the workflow nor, under this name, the type.
    env.edit_config("prefix: RFC, workflow: doc_review,", "prefix: RFC,");
    let kept = env.json(&["summary", "--db", "a.db"]);
    assert_eq!(kept["counts"]["draft"], 1);
    env.edit_config("  inbox:\n    kind", "  note:\n    kind");
    env.edit_config(
        "from: [ticket, rfc, prd, adr, retro, inbox]",
        "from: [ticket]",
    );
    env.edit_config("to: [ticket, rfc, prd, adr, retro, inbox]", "to: [ticket]");
    env.edit_config(
        "  open_inbox: { type: inbox, where: { archived: false } }\n",
        "",
    );
    assert_eq!(
        env.json(&["summary", "--db", "a.db", "--type", "inbox"])["total"],
        0
    );
    env.fail(&["summary", "--db", "a.db", "--type", "nope"]);
}

#[test]
fn counts_a_database_once() {
    let env = Env::new();
    env.ok(&["--db", "a.db", "new", "ticket", "--title", "a"]);
    let full = env.dir.path().join("a.db");
    let full = full.to_str().unwrap();
    let both = env.json(&["summary", "--db", full, "--db-glob", "*.db"]);
    assert_eq!(both["total"], 1);
}
