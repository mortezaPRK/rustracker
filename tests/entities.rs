mod common;

use common::Env;
use rustracker::{db, event::Payload};
use serde_json::{Value, json};

fn new(env: &Env, type_name: &str, title: &str) -> String {
    let e = env.json(&["new", type_name, "--title", title]);
    e["id"].as_str().unwrap().to_string()
}

fn ids(value: &Value) -> Vec<&str> {
    let items = value.as_array().unwrap();
    items.iter().map(|e| e["id"].as_str().unwrap()).collect()
}

fn event_count(env: &Env, id: &str) -> usize {
    let conn = db::open(&env.db()).unwrap();
    db::events(&conn, Some(id)).unwrap().len()
}

const WORKABLE: &str = "ready/can_be_worked_on";

/// The workflow of the example config in SPEC.md, from inbox to done.
#[test]
fn example_workflow() {
    let env = Env::new();

    // An idea lands in the inbox and becomes a PRD, an RFC and tickets.
    assert_eq!(new(&env, "inbox", "Export to CSV"), "INB-1");
    assert_eq!(ids(&env.json(&["list", "--view", "open_inbox"])), ["INB-1"]);
    let prd = env.json(&[
        "new",
        "prd",
        "--title",
        "Export",
        "--body",
        "From [[INB-1]]",
    ]);
    assert_eq!(prd["id"], "PRD-1");
    assert_eq!(prd["state"], "draft");
    assert_eq!(
        prd["links"],
        json!([{ "rel": "relates_to", "dst": "INB-1" }])
    );
    env.ok(&env.current(&["edit", "INB-1", "--field", "archived=true"]));
    assert_eq!(env.json(&["list", "--view", "open_inbox"]), json!([]));

    env.ok(&[
        "new",
        "rfc",
        "--title",
        "CSV format",
        "--field",
        "area=export",
    ]);
    env.ok(&["link", "RFC-1", "relates_to", "PRD-1"]);
    env.ok(&env.current(&["move", "RFC-1", "accepted"]));
    let err = env.fail(&env.current(&["move", "RFC-1", "draft"]));
    assert!(
        err.contains("no transition from `accepted` (allowed: deprecated)"),
        "{err}"
    );

    let writer = env.json(&[
        "new",
        "ticket",
        "--title",
        "Writer",
        "--field",
        "tags=csv, io",
    ]);
    assert_eq!(writer["id"], "T-1");
    assert_eq!(writer["state"], "ready/needs_decision");
    assert_eq!(
        writer["fields"],
        json!({ "priority": "med", "tags": ["csv", "io"] })
    );
    env.ok(&[
        "new",
        "ticket",
        "--title",
        "Command",
        "--body",
        "See [[RFC-1]]",
    ]);
    env.ok(&["link", "T-1", "blocks", "T-2"]);

    // Only the unblocked ticket is workable.
    assert_eq!(env.json(&["list", "--view", "workable"]), json!([]));
    env.ok(&env.current(&["move", "T-1", WORKABLE]));
    env.ok(&env.current(&["move", "T-2", WORKABLE]));
    assert_eq!(ids(&env.json(&["list", "--view", "workable"])), ["T-1"]);
    let err = env.fail(&env.current(&["move", "T-2", "in_progress"]));
    let guard = "guard `incoming_rel: blocks` failed: T-1 must be in done, \
                 but is in `ready/can_be_worked_on`";
    assert!(err.contains(guard), "{err}");
    assert_eq!(env.json(&["get", "T-2"])["state"], WORKABLE);

    env.ok(&env.current(&["move", "T-1", "in_progress"]));
    env.ok(&["comment", "T-1", "- half way", "--actor", "agent"]);
    env.ok(&env.current(&["move", "T-1", "done"]));
    assert_eq!(ids(&env.json(&["list", "--view", "workable"])), ["T-2"]);
    env.ok(&env.current(&["move", "T-2", "in_progress"]));

    // The next agent reads the ticket with its context.
    let got = env.json(&["get", "T-2", "--context", "1"]);
    assert_eq!(ids(&got["context"]), ["T-1", "RFC-1"]);
    assert_eq!(got["context"][0]["comments"][0]["text"], "- half way");
    assert_eq!(got["context"][0]["comments"][0]["actor"], "agent");

    let err = env.fail(&["new", "retro", "--title", "Week 1"]);
    assert!(err.contains("field `period` is required"), "{err}");
    env.ok(&[
        "new",
        "retro",
        "--title",
        "Week 1",
        "--field",
        "period=2026-W01",
    ]);

    let before = env.json(&["list"]);
    env.ok(&["rebuild"]);
    assert_eq!(env.json(&["list"]), before);
}

#[test]
fn new_rejects_bad_input() {
    let env = Env::new();
    let bad = |args: &[&str], error: &str| {
        let err = env.fail(&[&["new"], args].concat());
        assert!(err.contains(error), "{err}");
    };
    bad(&["epic", "--title", "x"], "unknown type `epic`");
    bad(&["ticket", "--title", " "], "title is empty");
    bad(
        &["ticket", "--title", "x", "--field", "size=1"],
        "unknown field `size` (known: priority, tags)",
    );
    bad(
        &["ticket", "--title", "x", "--field", "priority=urgent"],
        "\"urgent\" is not a valid enum (low, med, high)",
    );
    assert_eq!(env.json(&["list"]), json!([]));
}

#[test]
fn field_types_are_checked() {
    let env = Env::new();
    env.edit_config(
        "area: { type: string }",
        "n: { type: int }, f: { type: float, default: 1 }, b: { type: bool }, d: { type: date }, \
         parent: { type: ref }, nums: { type: list<int> }, needs: { type: list<ref> }",
    );
    let created = env.json(&["new", "rfc", "--title", "x"]);
    assert_eq!(created["fields"], json!({ "f": 1.0 }));

    for (given, stored) in [
        ("n=-3", json!(-3)),
        ("f=2", json!(2.0)),
        ("b=true", json!(true)),
        ("d=2026-02-28", json!("2026-02-28")),
        ("parent=RFC-1", json!("RFC-1")),
        ("nums=1, 2", json!([1, 2])),
        ("nums=[3]", json!([3])),
        ("nums= [4, 5] ", json!([4, 5])),
        ("needs=RFC-1", json!(["RFC-1"])),
    ] {
        let name = given.split('=').next().unwrap();
        let e = env.json(&env.current(&["edit", "RFC-1", "--field", given]));
        assert_eq!(e["fields"][name], stored, "{given}");
        assert_eq!(
            ids(&env.json(&["list", "--where", given])),
            ["RFC-1"],
            "{given}"
        );
    }
    for given in [
        "n=1.5",
        "n=x",
        "f=NaN",
        "b=yes",
        "d=2026-02-30",
        "d=20260228",
        "parent=RFC-9",
        "nums=1,x",
        "nums=[1",
        "needs=RFC-1,RFC-9",
    ] {
        let err = env.fail(&env.current(&["edit", "RFC-1", "--field", given]));
        let name = given.split('=').next().unwrap();
        assert!(err.contains(&format!("field `{name}`")), "{err}");
    }
}

#[test]
fn edit_records_only_changes() {
    let env = Env::new();
    new(&env, "ticket", "one");
    assert!(
        env.fail(&env.current(&["edit", "T-1"]))
            .contains("nothing to edit")
    );
    assert!(
        env.fail(&env.current(&["edit", "T-9", "--title", "x"]))
            .contains("no entity `T-9`")
    );

    env.ok(&env.current(&[
        "edit",
        "T-1",
        "--title",
        "one",
        "--field",
        "priority=med",
        "--body",
        "",
    ]));
    assert_eq!(event_count(&env, "T-1"), 1);

    let (success, out, _) = env.run(
        &env.current(&[
            "edit",
            "T-1",
            "--title",
            "uno",
            "--field",
            "priority=low",
            "--body-file",
            "-",
        ]),
        "from stdin",
    );
    assert!(success);
    assert_eq!(out, "T-1 v5 [ready/needs_decision] uno\n");
    let e = env.json(&["get", "T-1"]);
    assert_eq!(e["body"], "from stdin");
    assert_eq!(e["fields"], json!({ "priority": "low", "tags": [] }));
    assert_eq!(event_count(&env, "T-1"), 4);

    // An invalid part leaves everything unchanged.
    env.fail(&env.current(&["edit", "T-1", "--title", "x", "--field", "priority=x"]));
    env.fail(&env.current(&["edit", "T-1", "--title", "", "--field", "priority=high"]));
    assert_eq!(event_count(&env, "T-1"), 4);

    // An empty value resets the field.
    let e = env.json(&env.current(&["edit", "T-1", "--field", "priority="]));
    assert_eq!(e["fields"]["priority"], "med");
    env.ok(&["new", "retro", "--title", "r", "--field", "period=w1"]);
    assert!(
        env.fail(&env.current(&["edit", "RET-1", "--field", "period="]))
            .contains("is required")
    );
}

#[test]
fn entities_survive_config_changes() {
    let env = Env::new();
    new(&env, "inbox", "old");
    env.edit_config(
        "archived: { type: bool, default: false }",
        "archived: { type: bool, default: false }\n      seen: { type: bool, default: false }\n      \
         owner: { type: string, required: true }",
    );
    env.edit_config("prefix: INB", "prefix: INB\n    workflow: doc_review");
    env.ok(&["list", "--yes"]);

    // Missing fields count as their default and are only required once they are set.
    assert_eq!(
        ids(&env.json(&["list", "--where", "seen=false"])),
        ["INB-1"]
    );
    assert_eq!(ids(&env.json(&["list", "--where", "owner="])), ["INB-1"]);
    env.ok(&env.current(&[
        "edit",
        "INB-1",
        "--title",
        "new",
        "--field",
        "archived=true",
    ]));
    assert!(
        env.fail(&env.current(&["edit", "INB-1", "--field", "owner="]))
            .contains("is required")
    );

    // An entity without a state can only enter the workflow at its start.
    assert_eq!(env.json(&["get", "INB-1"])["state"], Value::Null);
    let err = env.fail(&env.current(&["move", "INB-1", "accepted"]));
    assert!(err.contains("can only move to `draft`"), "{err}");
    env.ok(&env.current(&["move", "INB-1", "draft"]));
    env.ok(&env.current(&["move", "INB-1", "accepted"]));

    // The same goes for one whose state was removed.
    env.append(
        "INB-1",
        Payload::StateTransitioned {
            from: None,
            to: "gone".into(),
        },
    );
    env.ok(&env.current(&["move", "INB-1", "draft"]));
}

#[test]
fn move_errors() {
    let env = Env::new();
    new(&env, "ticket", "one");
    new(&env, "inbox", "idea");
    let bad = |id: &str, state: &str, error: &str| {
        let err = env.fail(&env.current(&["move", id, state]));
        assert!(err.contains(error), "{err}");
    };
    bad(
        "T-1",
        "ready",
        "unknown state (known: done, in_progress, ready/",
    );
    bad("T-1", "ready/needs_decision", "already there");
    bad("T-1", "done", "no transition from `ready/needs_decision`");
    bad("INB-1", "done", "type `inbox` has no workflow");
    bad("T-9", "done", "no entity `T-9`");
}

#[test]
fn links_are_checked() {
    let env = Env::new();
    new(&env, "ticket", "one");
    new(&env, "ticket", "two");
    new(&env, "rfc", "doc");
    let bad = |args: &[&str], error: &str| {
        let err = env.fail(args);
        assert!(err.contains(error), "{err}");
    };
    bad(
        &["link", "RFC-1", "blocks", "T-1"],
        "`blocks` cannot link rfc to ticket",
    );
    bad(
        &["link", "T-1", "blocks", "RFC-1"],
        "`blocks` cannot link ticket to rfc",
    );
    bad(&["link", "T-1", "likes", "T-2"], "unknown relation `likes`");
    bad(&["link", "T-1", "blocks", "T-9"], "no entity `T-9`");
    bad(&["link", "T-1", "blocks", "T-1"], "to itself");

    env.ok(&["link", "T-1", "blocks", "T-2"]);
    env.ok(&["link", "T-1", "blocks", "T-2"]);
    assert_eq!(event_count(&env, "T-1"), 2);
    let state = "[ready/needs_decision]";
    assert_eq!(
        env.ok(&["refs", "T-1"]),
        format!("blocks -> T-2 {state} two\n")
    );
    assert_eq!(
        env.ok(&["refs", "T-2"]),
        format!("blocks <- T-1 {state} one\n")
    );
    bad(
        &["unlink", "T-2", "blocks", "T-1"],
        "no link `T-2 blocks T-1`",
    );
    env.ok(&["unlink", "T-1", "blocks", "T-2"]);
    assert_eq!(env.json(&["refs", "T-2"]), json!([]));
}

#[test]
fn symmetric_links_work_from_both_ends() {
    let env = Env::new();
    new(&env, "ticket", "one");
    new(&env, "rfc", "doc");
    env.ok(&["link", "T-1", "relates_to", "RFC-1"]);
    env.ok(&["link", "RFC-1", "relates_to", "T-1"]);
    for (id, other) in [("T-1", "RFC-1"), ("RFC-1", "T-1")] {
        let refs = env.json(&["refs", id]);
        assert_eq!(ids(&refs), [other]);
        assert_eq!(refs[0]["direction"], "both");
    }
    env.ok(&["unlink", "RFC-1", "relates_to", "T-1"]);
    assert_eq!(env.json(&["refs", "T-1"]), json!([]));
}

#[test]
fn inline_refs() {
    let env = Env::new();
    new(&env, "ticket", "one");
    let body = "[[T-1]] [[T-1]] [[T-9]] [[ -f x ]] [[";
    let (success, out, err) = env.run(
        &["new", "rfc", "--title", "d", "--body", body, "--json"],
        "",
    );
    assert!(success);
    let e: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(e["links"], json!([{ "rel": "relates_to", "dst": "T-1" }]));
    assert_eq!(err, "warning: [[T-9]] not linked: no entity `T-9`\n");

    // Already linked from the other end.
    let e = env.json(&env.current(&["edit", "T-1", "--body", "[[RFC-1]]"]));
    assert_eq!(e["links"], json!([]));

    env.edit_config("inline_refs: relates_to", "");
    env.ok(&env.current(&["edit", "RFC-1", "--body", "none"]));
    env.ok(&["unlink", "T-1", "relates_to", "RFC-1"]);
    env.ok(&env.current(&["edit", "RFC-1", "--body", "[[T-1]]"]));
    assert_eq!(env.json(&["refs", "T-1"]), json!([]));
}

#[test]
fn list_filters() {
    let env = Env::new();
    env.ok(&["new", "ticket", "--title", "one", "--field", "tags=a,b"]);
    env.ok(&[
        "new",
        "ticket",
        "--title",
        "two",
        "--field",
        "priority=high",
    ]);
    env.ok(&["new", "rfc", "--title", "doc"]);
    env.ok(&env.current(&["move", "T-2", WORKABLE]));
    let list = |args: &[&str], expected: &[&str]| {
        let out = env.json(&[&["list"], args].concat());
        assert_eq!(ids(&out), expected, "{args:?}");
    };
    list(&[], &["T-1", "T-2", "RFC-1"]);
    list(&["--type", "ticket"], &["T-1", "T-2"]);
    list(&["--kind", "doc"], &["RFC-1"]);
    list(&["--state", "ready"], &["T-1", "T-2"]);
    list(&["--state", "ready/*"], &["T-1", "T-2"]);
    list(&["--state", WORKABLE], &["T-2"]);
    list(&["--where", "tags=b"], &["T-1"]);
    list(&["--where", "tags=a,c"], &[]);
    list(&["--where", "tags="], &["T-2"]);
    list(&["--where", "priority=high", "--where", "tags=a"], &[]);
    list(&["--where", "tags=a", "--where", "tags=b"], &["T-1"]);
    list(&["--where", "tags=a", "--where", "tags=c"], &[]);
    list(
        &["--where", "priority=med", "--where", "priority=high"],
        &[],
    );
    env.fail(&["list", "--where", "priority=x", "--where", "priority=med"]);
    list(
        &["--view", "workable", "--where", "priority=high"],
        &["T-2"],
    );
    list(&["--view", "workable", "--where", "priority=low"], &[]);

    for args in [
        ["--type", "epic"],
        ["--state", "redy"],
        ["--where", "size=1"],
        ["--where", "priority=urgent"],
        ["--view", "mine"],
    ] {
        env.fail(&["list", args[0], args[1]]);
    }
}

#[test]
fn get_shows_everything() {
    let env = Env::new();
    for title in ["one", "two", "three"] {
        new(&env, "ticket", title);
    }
    env.ok(&["link", "T-1", "blocks", "T-2"]);
    env.ok(&["link", "T-3", "blocks", "T-2"]);
    env.ok(&env.current(&["edit", "T-1", "--body", "Some text"]));
    env.ok(&["comment", "T-1", "noted"]);

    let text = env.ok(&["get", "T-1"]);
    for part in [
        "T-1 v8 [ready",
        "priority: med",
        "Some text",
        "blocks -> T-2",
        "mortz: noted",
    ] {
        assert!(text.contains(part), "{part}: {text}");
    }
    assert!(env.json(&["get", "T-1"]).get("context").is_none());
    let context = |n: &str| env.json(&["get", "T-1", "--context", n])["context"].clone();
    assert_eq!(ids(&context("1")), ["T-2"]);
    assert_eq!(ids(&context("2")), ["T-2", "T-3"]);
    assert_eq!(ids(&context("99")), ["T-2", "T-3"]);
    assert!(env.fail(&["get", "T-9"]).contains("no entity `T-9`"));
    assert!(
        env.fail(&["comment", "T-9", "x"])
            .contains("no entity `T-9`")
    );
}

#[test]
fn parallel_writers_get_their_own_ids() {
    let env = Env::new();
    std::thread::scope(|s| {
        for _ in 0..8 {
            s.spawn(|| new(&env, "ticket", "x"));
        }
    });
    let mut found = env.json(&["list"]);
    let found = found.as_array_mut().unwrap();
    found.sort_by_key(|e| e["id"].as_str().unwrap().to_string());
    let expected: Vec<_> = (1..=8).map(|n| format!("T-{n}")).collect();
    assert_eq!(ids(&json!(found)), expected);
}

#[test]
fn id_counters_use_the_entire_prefix() {
    let env = Env::new();
    env.edit_config("prefix: INB", "prefix: T-2026");
    assert_eq!(new(&env, "inbox", "one"), "T-2026-1");
    assert_eq!(new(&env, "ticket", "one"), "T-1");
    env.ok(&["comment", "T-1", "snapshot me"]);
    env.ok(&["compact"]);
    env.ok(&["rebuild"]);
    assert_eq!(new(&env, "ticket", "two"), "T-2");
    assert_eq!(new(&env, "inbox", "two"), "T-2026-2");
}

#[test]
fn stale_versions_are_rejected() {
    let env = Env::new();
    new(&env, "ticket", "one");
    let writes = [["edit", "T-1", "--title=x"], ["move", "T-1", WORKABLE]];
    for args in writes {
        let err = env.fail(&args);
        assert!(err.contains("--version <N>"), "{err}");
    }

    let edited = env.json(&["edit", "T-1", "--version", "2", "--title", "mine"]);
    assert_eq!(edited["version"], 3);
    for args in writes {
        let args = [&args[..], &["--version", "2"]].concat();
        let err = env.fail(&args);
        let stale = "expected T-1 at version 2, but it is at version 3";
        assert!(err.contains(stale) && err.contains("rt get T-1"), "{err}");

        let err = env.fail(&[&args[..], &["--json"]].concat());
        let err: Value = serde_json::from_str(&err).unwrap();
        assert_eq!(err["expected_version"], 2);
        assert_eq!(err["current_version"], 3);
    }
    assert_eq!(event_count(&env, "T-1"), 2);

    let moved = env.json(&["move", "T-1", WORKABLE, "--version", "3"]);
    assert_eq!(moved["title"], "mine");
}

#[test]
fn version_is_the_seq_of_the_last_event() {
    let env = Env::new();
    new(&env, "ticket", "one");
    new(&env, "rfc", "doc");
    let versions = || {
        let log = env.json(&["log"]);
        ["T-1", "RFC-1"].map(|id| {
            let version = env.json(&["get", id])["version"].as_i64().unwrap();
            let mut events = log.as_array().unwrap().iter();
            let last = events.rfind(|e| e["entity_id"] == id).unwrap();
            assert_eq!(last["seq"], version);
            version
        })
    };
    assert_eq!(versions(), [2, 3]);

    // A link belongs to the end that stores it, even if it is used from the other one.
    env.ok(&["link", "T-1", "relates_to", "RFC-1"]);
    assert_eq!(versions(), [4, 3]);
    env.ok(&["link", "RFC-1", "relates_to", "T-1"]);
    assert_eq!(versions(), [4, 3]);
    env.ok(&["unlink", "RFC-1", "relates_to", "T-1"]);
    assert_eq!(versions(), [5, 3]);

    env.ok(&["embed", "disable", "RFC-1"]);
    env.ok(&["embed", "disable", "RFC-1"]);
    assert_eq!(versions(), [5, 6]);
    env.ok(&["embed", "enable", "RFC-1"]);
    assert_eq!(versions(), [5, 7]);

    assert_eq!(env.json(&["comment", "T-1", "hi"])["version"], 8);
    env.ok(&["edit", "T-1", "--version", "8", "--title", "one"]);
    assert_eq!(versions(), [8, 7]);

    for args in [
        &["compact", "--before", "5"][..],
        &["compact"],
        &["rebuild"],
    ] {
        env.ok(args);
        assert_eq!(versions(), [8, 7]);
    }
    let listed = env.json(&["list"]);
    assert_eq!([&listed[0]["version"], &listed[1]["version"]], [8, 7]);
    assert!(env.ok(&["list"]).starts_with("T-1 v8 [ready"));
    env.ok(&["edit", "T-1", "--version", "8", "--title", "uno"]);
}

#[test]
fn one_of_several_concurrent_edits_wins() {
    let env = Env::new();
    new(&env, "ticket", "one");
    let titles: Vec<_> = (0..8).map(|n| format!("writer {n}")).collect();
    let results: Vec<_> = std::thread::scope(|s| {
        let edit = |title| env.run(&["edit", "T-1", "--version", "2", "--title", title], "");
        let threads: Vec<_> = titles.iter().map(|t| s.spawn(move || edit(t))).collect();
        threads.into_iter().map(|t| t.join().unwrap()).collect()
    });

    let winners: Vec<_> = (0..8).filter(|&i| results[i].0).collect();
    assert_eq!(winners.len(), 1, "{results:?}");
    for (success, _, err) in &results {
        assert!(*success || err.contains("stale version"), "{err}");
    }
    assert_eq!(env.json(&["get", "T-1"])["title"], titles[winners[0]]);
    assert_eq!(event_count(&env, "T-1"), 2);
}

#[test]
fn ids_are_not_reused_while_the_tables_are_incomplete() {
    let env = Env::new();
    new(&env, "ticket", "one");
    let conn = db::open(&env.db()).unwrap();
    conn.execute_batch("DELETE FROM entities;").unwrap();
    assert_eq!(new(&env, "ticket", "two"), "T-2");
    env.ok(&["rebuild"]);
    assert_eq!(ids(&env.json(&["list"])), ["T-1", "T-2"]);
    env.ok(&["comment", "T-1", "snapshot me"]);
    env.ok(&["compact"]);
    conn.execute_batch("DELETE FROM entities;").unwrap();
    assert_eq!(new(&env, "ticket", "three"), "T-3");
}

#[test]
fn guards_need_a_state_the_current_workflow_defines() {
    let env = Env::new();
    env.edit_config(
        "from: [ticket]\n    to: [ticket]",
        "from: [ticket, rfc]\n    to: [ticket]",
    );
    new(&env, "rfc", "spec");
    new(&env, "ticket", "work");
    env.ok(&["link", "RFC-1", "blocks", "T-1"]);
    env.ok(&env.current(&["move", "RFC-1", "accepted"]));
    env.ok(&env.current(&["move", "T-1", WORKABLE]));
    env.edit_config("must_be_in: [done]", "must_be_in: [accepted]");

    // The state was removed from the workflow.
    env.edit_config(
        "accepted: {}, deprecated",
        "approved: {}, accepted2: {}, deprecated",
    );
    env.edit_config("to: [accepted, deprecated]", "to: [approved, deprecated]");
    env.edit_config("from: accepted, to", "from: approved, to");
    env.edit_config("must_be_in: [accepted]", "must_be_in: [done, approved]");
    env.ok(&["list", "--yes"]);
    let err = env.fail(&env.current(&["move", "T-1", "in_progress"]));
    assert!(err.contains("which its workflow does not define"), "{err}");

    // The type lost its workflow, so it has no state at all.
    env.edit_config("prefix: RFC, workflow: doc_review,", "prefix: RFC,");
    env.edit_config("must_be_in: [done, approved]", "must_be_in: [done]");
    env.ok(&["list", "--yes"]);
    assert_eq!(env.json(&["get", "RFC-1"])["state"], Value::Null);
    assert_eq!(env.json(&["refs", "T-1"])[0]["state"], Value::Null);
    assert_eq!(env.json(&["list", "--state", "approved"]), json!([]));
    assert_eq!(env.json(&["list", "--view", "workable"]), json!([]));
    let err = env.fail(&env.current(&["move", "T-1", "in_progress"]));
    assert!(
        err.contains("RFC-1 must be in done, but has no state"),
        "{err}"
    );
}

#[test]
fn a_stale_write_does_not_apply_a_config_change() {
    let env = Env::new();
    new(&env, "ticket", "one");
    env.ok(&["comment", "T-1", "advance"]);
    env.edit_config("default: med", "default: low");

    for args in [["edit", "T-1", "--title=x"], ["move", "T-1", WORKABLE]] {
        let args = [&args[..], &["--version", "2", "--yes", "--json"]].concat();
        let err: Value = serde_json::from_str(&env.fail(&args)).unwrap();
        assert_eq!(err["current_version"], 3);
    }
    let conn = db::open(&env.db()).unwrap();
    assert_eq!(db::events(&conn, None).unwrap().len(), 3);

    // A current version applies both, and only the result is printed.
    let args = [
        "edit",
        "T-1",
        "--title=x",
        "--version",
        "3",
        "--yes",
        "--json",
    ];
    let (success, _, err) = env.run(&args, "");
    assert!(success && err.is_empty(), "{err}");
    assert_eq!(db::events(&conn, None).unwrap().len(), 5);
}

#[test]
fn filters_match_values_stored_before_a_field_became_a_float() {
    let env = Env::new();
    env.edit_config(
        "area: { type: string }",
        "n: { type: int }, ns: { type: list<int> }",
    );
    env.ok(&[
        "new", "rfc", "--title", "x", "--field", "n=3", "--field", "ns=3",
    ]);
    env.edit_config(
        "n: { type: int }, ns: { type: list<int> }",
        "n: { type: float }, ns: { type: list<float> }",
    );
    env.ok(&["list", "--yes"]);
    for filter in ["n=3", "ns=3"] {
        assert_eq!(
            ids(&env.json(&["list", "--where", filter])),
            ["RFC-1"],
            "{filter}"
        );
    }
}

#[test]
fn state_names_with_a_nul_are_matched_whole() {
    let env = Env::new();
    env.edit_config(
        "initial: draft\n    states: { draft: {},",
        "initial: \"queue\\0a/now\"\n    states: { \"queue\\0a\": { substates: [now] }, draft: {},",
    );
    new(&env, "rfc", "x");
    let conn = db::open(&env.db()).unwrap();
    let found = db::matching(&conn, None, &["queue\0a"], &[]).unwrap();
    assert_eq!(found.len(), 1);
    assert!(
        db::matching(&conn, None, &["queue\0b"], &[])
            .unwrap()
            .is_empty()
    );
}

#[test]
fn inline_refs_to_ids_with_spaces() {
    let env = Env::new();
    env.edit_config("prefix: INB", "prefix: My ID");
    assert_eq!(new(&env, "inbox", "one"), "My ID-1");
    let body = "[[My ID-1]] [[My ID-x]] [[ -f x ]]";
    let args = ["new", "rfc", "--title", "d", "--body", body, "--json"];
    let (success, out, err) = env.run(&args, "");
    assert!(success && err.is_empty(), "{err}");
    let e: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(
        e["links"],
        json!([{ "rel": "relates_to", "dst": "My ID-1" }])
    );
}

#[test]
fn new_with_created_at_preserves_original_instant() {
    let env = Env::new();
    let current = env.json(&["new", "ticket", "--title", "Current"]);
    let imported = env.json(&[
        "new",
        "ticket",
        "--title",
        "Imported",
        "--created-at",
        "2026-01-15T10:30:00Z",
    ]);
    let offset = env.json(&[
        "new",
        "rfc",
        "--title",
        "Offset",
        "--created-at",
        "2026-01-15T11:30:00+02:00",
    ]);

    assert_eq!(imported["id"], "T-2");
    assert_eq!(imported["version"], 3);
    assert_eq!(imported["created_at"], "2026-01-15T10:30:00.000Z");
    assert_eq!(offset["created_at"], "2026-01-15T09:30:00.000Z");

    // Text and JSON output show the supplied instant.
    let text = env.ok(&["get", "T-2"]);
    assert!(
        text.contains("created: 2026-01-15T10:30:00.000Z\n"),
        "{text}"
    );
    assert_eq!(
        env.json(&["get", "T-2"])["created_at"],
        "2026-01-15T10:30:00.000Z"
    );

    // `list` orders by `created_at`, so the older imported entities come first.
    assert_eq!(ids(&env.json(&["list"])), ["RFC-1", "T-2", "T-1"]);

    // Event timestamps stay at the actual recording time and preserve event ordering.
    let log = env.json(&["log"]);
    let events = log.as_array().unwrap();
    let t1_ev = events.iter().find(|e| e["entity_id"] == "T-1").unwrap();
    let t2_ev = events.iter().find(|e| e["entity_id"] == "T-2").unwrap();
    assert_eq!(current["created_at"], t1_ev["ts"]);
    assert!(t1_ev["payload"].get("created_at").is_none());
    assert_eq!(t2_ev["seq"], 3);
    assert_ne!(t2_ev["ts"], "2026-01-15T10:30:00.000Z");
    assert!(t2_ev["ts"].as_str().unwrap() >= t1_ev["ts"].as_str().unwrap());
    assert_eq!(t2_ev["payload"]["created_at"], "2026-01-15T10:30:00.000Z");

    // Edits, rebuild, and compaction preserve `created_at` and version semantics.
    env.ok(&["comment", "T-2", "imported from old tracker"]);
    assert_eq!(env.json(&["get", "T-2"])["version"], 5);
    assert_eq!(
        env.json(&["get", "T-2"])["created_at"],
        "2026-01-15T10:30:00.000Z"
    );

    for cmd in [&["rebuild"][..], &["compact"], &["rebuild"]] {
        env.ok(cmd);
        assert_eq!(
            env.json(&["get", "T-2"])["created_at"],
            "2026-01-15T10:30:00.000Z"
        );
        assert_eq!(env.json(&["get", "T-2"])["version"], 5);
        assert_eq!(
            env.json(&["get", "RFC-1"])["created_at"],
            "2026-01-15T09:30:00.000Z"
        );
        assert_eq!(
            env.json(&["get", "T-1"])["created_at"],
            current["created_at"]
        );
    }
}

#[test]
fn new_rejects_invalid_created_at_without_creating_a_record() {
    let env = Env::new();
    env.ok(&["log"]);

    for bad in [
        "yesterday",
        "2026-01-15",
        "2026-01-15T10:30:00",
        "2026-02-30T10:30:00Z",
        "",
    ] {
        let err = env.fail(&["new", "ticket", "--title", "Bad", "--created-at", bad]);
        assert!(err.contains("--created-at"), "{bad:?}: {err}");
        let json_err: Value = serde_json::from_str(&env.fail(&[
            "new",
            "ticket",
            "--title",
            "Bad",
            "--created-at",
            bad,
            "--json",
        ]))
        .unwrap();
        assert!(
            json_err["error"].as_str().unwrap().contains("--created-at"),
            "{bad:?}: {json_err}"
        );
    }

    assert_eq!(env.json(&["list"]), json!([]));
    assert_eq!(env.json(&["log"]).as_array().unwrap().len(), 1);
}

#[test]
fn idempotent_move_can_be_repeated() {
    let env = common::Env::new();
    env.ok(&["new", "rfc", "--title", "a"]);
    let moved = env.json(&["move", "RFC-1", "accepted", "--idempotent"]);
    assert_eq!(moved["state"], "accepted");
    let events = env.json(&["log", "RFC-1"]);
    let again = env.json(&["move", "RFC-1", "accepted", "--idempotent"]);
    assert_eq!(again, moved);
    assert_eq!(env.json(&["log", "RFC-1"]), events);

    let err = env.fail(&["move", "RFC-1", "draft", "--idempotent"]);
    assert!(err.contains("no transition"), "{err}");
    let err = env.fail(&["move", "RFC-1", "nope", "--idempotent"]);
    assert!(err.contains("unknown state"), "{err}");
    let err = env.fail(&[
        "move",
        "RFC-1",
        "accepted",
        "--idempotent",
        "--version",
        "1",
    ]);
    assert!(err.contains("stale version"), "{err}");
    env.fail(&["move", "RFC-1", "deprecated"]);
}

#[test]
fn move_from_is_a_compare_and_swap() {
    let env = Env::new();
    new(&env, "rfc", "a");
    let args = ["move", "RFC-1", "accepted", "--from", "draft", "--json"];
    let results: Vec<_> = std::thread::scope(|s| {
        let spawned: Vec<_> = (0..4).map(|_| s.spawn(|| env.run(&args, ""))).collect();
        spawned.into_iter().map(|t| t.join().unwrap()).collect()
    });
    assert_eq!(results.iter().filter(|r| r.0).count(), 1, "{results:?}");
    for (_, _, stderr) in results.iter().filter(|r| !r.0) {
        let error: Value = serde_json::from_str(stderr).unwrap();
        assert_eq!(error["code"], "conflict");
        assert_eq!(error["current_state"], "accepted");
        assert_eq!(error["expected_states"], json!(["draft"]));
    }
    assert_eq!(exit_code(&env, &args), 3);
    env.ok(&["move", "RFC-1", "deprecated", "--from", "draft,accepted"]);
    let err = env.fail(&["move", "RFC-1", "draft", "--from", "nope"]);
    assert!(err.contains("unknown state"), "{err}");
}

#[test]
fn claim_hands_out_each_entity_once() {
    let env = Env::new();
    for title in ["blocked", "blocker", "free"] {
        new(&env, "ticket", title);
    }
    for id in ["T-1", "T-2", "T-3"] {
        env.ok(&["move", id, WORKABLE, "--from", "ready"]);
    }
    env.ok(&["link", "T-2", "blocks", "T-1"]);

    let args = [
        "claim",
        "--type",
        "ticket",
        "--from",
        WORKABLE,
        "--to",
        "in_progress",
        "--json",
    ];
    let results: Vec<_> = std::thread::scope(|s| {
        let spawned: Vec<_> = (0..4).map(|_| s.spawn(|| env.run(&args, ""))).collect();
        spawned.into_iter().map(|t| t.join().unwrap()).collect()
    });
    let mut claimed: Vec<String> = results
        .iter()
        .filter(|r| r.0)
        .map(|r| serde_json::from_str::<Value>(&r.1).unwrap()["id"].to_string())
        .collect();
    claimed.sort();
    assert_eq!(claimed, ["\"T-2\"", "\"T-3\""], "{results:?}");
    assert_eq!(exit_code(&env, &args), 3);
    let err = env.fail(&["claim", "--from", WORKABLE, "--to", "nope"]);
    assert!(err.contains("unknown state"), "{err}");
}

fn exit_code(env: &Env, args: &[&str]) -> i32 {
    std::process::Command::new(env!("CARGO_BIN_EXE_rt"))
        .args(args)
        .current_dir(env.dir.path())
        .env("HOME", env.dir.path())
        .env_remove("RUSTRACKER_CONFIG")
        .output()
        .unwrap()
        .status
        .code()
        .unwrap()
}

#[test]
fn from_is_enforced_on_idempotent_moves() {
    let env = Env::new();
    new(&env, "rfc", "a");
    env.ok(&[
        "move",
        "RFC-1",
        "accepted",
        "--from",
        "draft",
        "--idempotent",
    ]);
    let again = ["move", "RFC-1", "accepted", "--idempotent", "--from"];
    assert_eq!(exit_code(&env, &[&again[..], &["draft"]].concat()), 3);
    env.ok(&[&again[..], &["draft,accepted"]].concat());
    let err = env.fail(&[&again[..], &["nope"]].concat());
    assert!(err.contains("unknown state"), "{err}");
}
