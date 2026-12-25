mod common;

use std::collections::BTreeMap;

use common::Env;
use rusqlite::Connection;
use rustracker::{
    db,
    event::{Entity, Event, Link, Payload},
};
use serde_json::{Map, Value, json};

fn map(value: Value) -> Map<String, Value> {
    value.as_object().unwrap().clone()
}

fn created(type_name: &str, title: &str) -> Payload {
    Payload::EntityCreated {
        type_name: type_name.into(),
        title: title.into(),
        fields: map(json!({ "priority": "med", "tags": [] })),
        body: "line one\nline two\n".into(),
        state: Some("ready/needs_decision".into()),
        created_at: None,
    }
}

fn link(dst: &str) -> Link {
    Link {
        rel: "blocks".into(),
        dst: dst.into(),
    }
}

fn comment(text: &str) -> Payload {
    Payload::CommentAdded { text: text.into() }
}

fn title(title: &str) -> Payload {
    Payload::TitleUpdated {
        title: title.into(),
    }
}

/// An `Env` whose config is already applied, so that later commands add no events.
fn env() -> Env {
    let env = Env::new();
    env.ok(&["log"]);
    env
}

/// Every kind of entity event, on two tickets and a type without a state.
fn seed(env: &Env) {
    env.append("T-1", created("ticket", "one"));
    env.append("T-2", created("ticket", "two"));
    env.append(
        "INB-1",
        Payload::EntityCreated {
            type_name: "inbox".into(),
            title: "untouched".into(),
            fields: Map::new(),
            body: String::new(),
            state: None,
            created_at: None,
        },
    );
    env.append(
        "T-1",
        Payload::FieldsPatched {
            fields: map(json!({ "priority": "high", "tags": null, "score": 0.1 })),
        },
    );
    env.append("T-1", title("uno"));
    env.append(
        "T-1",
        Payload::BodyUpdated {
            body: "line one\nline 2\n".into(),
        },
    );
    env.append(
        "T-1",
        Payload::StateTransitioned {
            from: Some("ready/needs_decision".into()),
            to: "done".into(),
        },
    );
    env.append("T-1", Payload::LinkAdded(link("T-2")));
    env.append("T-1", Payload::LinkAdded(link("T-3")));
    env.append("T-1", Payload::LinkRemoved(link("T-3")));
    env.append("T-1", comment("first"));
    env.append("T-2", Payload::LinkAdded(link("T-1")));
    env.append("T-1", comment("second"));
    env.append("T-1", Payload::EmbedSet { embed: true });
    env.append("T-2", Payload::EmbedSet { embed: false });
}

fn conn(env: &Env) -> Connection {
    db::open(&env.db()).unwrap()
}

fn events(env: &Env) -> Vec<Event> {
    db::events(&conn(env), None).unwrap()
}

/// Everything a user can see of the current state, as stored in the read tables.
#[derive(Debug, PartialEq)]
struct State {
    entities: Vec<Entity>,
    incoming: BTreeMap<String, Vec<(String, String)>>,
    next_id: String,
    config: Payload,
}

fn state(env: &Env) -> State {
    let mut conn = conn(env);
    let entities = db::all(&conn).unwrap();
    let incoming = entities
        .iter()
        .map(|e| (e.id.clone(), db::incoming(&conn, &e.id).unwrap()))
        .collect();
    let config = events(env)
        .into_iter()
        .rev()
        .find(|e| matches!(e.payload, Payload::ConfigUpdated { .. }))
        .unwrap()
        .payload;
    let tx = conn.transaction().unwrap();
    let next_id = db::next_id(&tx, "T").unwrap();
    State {
        entities,
        incoming,
        next_id,
        config,
    }
}

/// Compact, then check that neither the live tables nor a rebuild changed anything.
fn compact(env: &Env, args: &[&str]) -> Value {
    let before = state(env);
    let out = env.json(&[&["compact"], args].concat());
    assert_eq!(state(env), before, "after compact {args:?}");
    env.ok(&["rebuild"]);
    assert_eq!(state(env), before, "after rebuild {args:?}");
    out
}

fn kinds(env: &Env) -> Vec<(i64, String)> {
    events(env)
        .iter()
        .map(|e| {
            let kind = serde_json::to_value(&e.payload).unwrap()["kind"].clone();
            (e.seq, kind.as_str().unwrap().to_string())
        })
        .collect()
}

fn change_config(env: &Env, from: &str, to: &str) {
    env.edit_config(from, to);
    env.ok(&["log", "--yes"]);
}

#[test]
fn log_shows_events_in_order() {
    let env = env();
    seed(&env);

    let all = env.json(&["log"]);
    assert_eq!(all.as_array().unwrap().len(), 16);
    assert_eq!(all[0]["kind"], "config_updated");

    let one = env.json(&["log", "T-2"]);
    let seqs: Vec<_> = one.as_array().unwrap().iter().map(|e| &e["seq"]).collect();
    assert_eq!(seqs, [3, 13, 16]);
    assert_eq!(one[1]["payload"]["dst"], "T-1");

    env.append("T-2", comment("multi\nline"));
    let text = env.ok(&["log", "T-2"]);
    assert_eq!(text.lines().count(), 4, "{text}");
    assert!(
        text.contains("tester T-2 entity_created ticket: two"),
        "{text}"
    );
    assert!(text.contains("link_added blocks T-1"), "{text}");
    assert!(text.contains("comment_added multi line"), "{text}");

    assert!(env.fail(&["log", "T-9"]).contains("no entity `T-9`"));
}

#[test]
fn diff_compares_two_points() {
    let env = env();
    seed(&env);

    let d = env.json(&["diff", "T-1", "2", "15"]);
    assert_eq!(
        d["changes"],
        json!({
            "embed": { "old": null, "new": true },
            "fields.priority": { "old": "med", "new": "high" },
            "fields.score": { "old": null, "new": 0.1 },
            "fields.tags": { "old": [], "new": null },
            "state": { "old": "ready/needs_decision", "new": "done" },
            "title": { "old": "one", "new": "uno" },
        })
    );
    assert_eq!(
        d["links"],
        json!({ "added": [{ "rel": "blocks", "dst": "T-2" }], "removed": [] })
    );
    assert_eq!(d["comments"]["added"][1]["text"], "second");
    let body = d["body"].as_str().unwrap();
    assert!(body.contains("-line two\n+line 2\n"), "{body}");

    let back = env.ok(&["diff", "T-1", "15", "2"]);
    assert!(back.contains("title: \"uno\" -> \"one\""), "{back}");
    assert!(back.contains("fields.score: 0.1 -> (unset)"), "{back}");
    assert!(back.contains("- link blocks T-2"), "{back}");
    assert!(back.contains("- comment tester: first"), "{back}");
    assert!(back.contains("--- body@15\n+++ body@2\n"), "{back}");

    let err = env.fail(&["diff", "T-1", "2", "17"]);
    assert!(err.contains("no seq 17 yet; the latest is 16"), "{err}");
    env.fail(&["diff", "T-1", "17", "2"]);

    // A seq of another entity is a valid point in time.
    assert!(env.ok(&["diff", "T-1", "3", "4"]).contains("no changes"));

    let err = env.fail(&["diff", "T-2", "2", "15"]);
    assert!(
        err.contains("T-2 did not exist at seq 2; it was created at seq 3"),
        "{err}"
    );
    assert!(
        env.fail(&["diff", "T-9", "1", "2"])
            .contains("no entity `T-9`")
    );
}

#[test]
fn compact_folds_everything() {
    let env = env();
    seed(&env);
    change_config(
        &env,
        "values: [low, med, high]",
        "values: [low, med, high, max]",
    );
    change_config(
        &env,
        "values: [low, med, high, max]",
        "values: [low, med, high]",
    );

    let out = compact(&env, &[]);
    assert_eq!(
        out,
        json!({ "folded_events": 14, "snapshots": 2, "removed_config_events": 2 })
    );
    // Snapshots take the place of the last event they folded; single events stay.
    assert_eq!(
        kinds(&env),
        [
            (4, "entity_created".to_string()),
            (15, "snapshot".to_string()),
            (16, "snapshot".to_string()),
            (18, "config_updated".to_string()),
        ]
    );

    let out = compact(&env, &["--vacuum"]);
    assert_eq!(
        out,
        json!({ "folded_events": 0, "snapshots": 0, "removed_config_events": 0 })
    );

    // Seqs are not reused, and new events fold into the old snapshot.
    assert_eq!(env.append("T-1", comment("third")), 19);
    env.append("T-1", Payload::LinkRemoved(link("T-2")));
    let out = compact(&env, &[]);
    assert_eq!(out["folded_events"], 3);
    assert_eq!(out["snapshots"], 1);
    assert_eq!(env.json(&["log", "T-1"]).as_array().unwrap().len(), 1);
    assert!(
        env.ok(&["log"])
            .contains("T-1 snapshot (earlier history compacted) ticket: uno")
    );
}

#[test]
fn compact_before_a_seq() {
    let env = env();
    seed(&env);
    change_config(
        &env,
        "values: [low, med, high]",
        "values: [low, med, high, max]",
    );
    env.append("T-1", title("eins"));
    let full = env.json(&["diff", "T-1", "8", "18"]);

    // Events 2..=7 are older than seq 8.
    let out = compact(&env, &["--before", "8"]);
    assert_eq!(
        out,
        json!({ "folded_events": 4, "snapshots": 1, "removed_config_events": 0 })
    );
    assert_eq!(
        kinds(&env)[3..6],
        [
            (7, "snapshot".to_string()),
            (8, "state_transitioned".to_string()),
            (9, "link_added".to_string()),
        ]
    );

    // Still exact from the snapshot on.
    assert_eq!(env.json(&["diff", "T-1", "8", "18"]), full);
    assert!(env.ok(&["diff", "T-1", "7", "8"]).contains("state:"));
    let err = env.fail(&["diff", "T-1", "6", "18"]);
    assert!(err.contains("before seq 7 was compacted"), "{err}");
    assert!(err.contains("use seq 7 or later"), "{err}");
    // T-2 had one event before the cutoff, so nothing of it was lost.
    env.ok(&["diff", "T-2", "3", "18"]);

    // The cutoff itself is kept, including the latest config event before it.
    let out = compact(&env, &["--before", "18"]);
    assert_eq!(out["removed_config_events"], 1);
    assert!(kinds(&env).contains(&(18, "title_updated".to_string())));
    assert!(kinds(&env).contains(&(17, "config_updated".to_string())));
    assert!(!kinds(&env).contains(&(1, "config_updated".to_string())));

    compact(&env, &["--before", "0"]);
    compact(&env, &[]);
    assert_eq!(env.json(&["log", "T-1"]).as_array().unwrap().len(), 1);
}

#[test]
fn compact_before_a_date() {
    let env = env();
    seed(&env);
    // Seqs 1..=8 are from January, 9 from March, and the clock went back for the rest.
    conn(&env)
        .execute_batch(
            "UPDATE events SET ts = '2026-01-10T12:00:00.000Z';
             UPDATE events SET ts = '2026-03-01T00:00:00.000Z' WHERE seq = 9;",
        )
        .unwrap();
    env.ok(&["rebuild"]);

    let before = kinds(&env);
    assert_eq!(compact(&env, &["--before", "2026-01-10"])["snapshots"], 0);
    assert_eq!(kinds(&env), before);

    // Nothing from seq 9 on is touched.
    let out = compact(&env, &["--before", "2026-03-01"]);
    assert_eq!(out["folded_events"], 5);
    assert_eq!(
        kinds(&env)[3..5],
        [(8, "snapshot".to_string()), (9, "link_added".to_string()),]
    );
    assert_eq!(events(&env)[3].ts, "2026-01-10T12:00:00.000Z");

    let out = compact(&env, &["--before", "2026-03-01T00:00:01Z"]);
    assert_eq!(out["snapshots"], 2);

    let err = env.fail(&["compact", "--before", "yesterday"]);
    assert!(err.contains("invalid --before `yesterday`"), "{err}");
    env.fail(&["compact", "--before", "2026-13-01"]);
}

#[test]
fn compact_keeps_floats_exact() {
    // Values that serde_json misreads without its `float_roundtrip` feature.
    let floats = [386.61843971708083, 0.9248640249724619, 9.248640249724619e29];
    let env = env();
    env.append("T-1", created("ticket", "one"));
    let fields = json!({ "a": floats[0], "b": floats[1], "c": floats[2] });
    env.append(
        "T-1",
        Payload::FieldsPatched {
            fields: map(fields),
        },
    );

    compact(&env, &[]);
    env.append("T-1", comment("again"));
    compact(&env, &[]);

    let fields = &state(&env).entities[0].fields;
    for (key, value) in ["a", "b", "c"].into_iter().zip(floats) {
        assert_eq!(fields[key].as_f64(), Some(value), "{key}");
    }
}

#[test]
fn compact_empty_database() {
    let env = env();
    assert_eq!(
        env.json(&["compact", "--vacuum"]),
        json!({ "folded_events": 0, "snapshots": 0, "removed_config_events": 0 })
    );
}

#[test]
fn diff_keeps_meaningful_whitespace() {
    let env = env();
    env.append("T-1", created("ticket", "one"));
    let body = |body: &str| env.append("T-1", Payload::BodyUpdated { body: body.into() });
    let diff = |a: i64, b: i64| env.ok(&["diff", "T-1", &a.to_string(), &b.to_string()]);

    let (a, b) = (body("hi\n"), body("hi  \n"));
    assert!(diff(a, b).ends_with("-hi\n+hi  \n"), "{:?}", diff(a, b));
    let (a, b) = (body("old\n\n"), body("new\n\n"));
    assert!(diff(a, b).ends_with("-old\n+new\n \n"), "{:?}", diff(a, b));
    let (a, b) = (body("x\n"), body("x\r\n"));
    assert!(diff(a, b).ends_with("-x\n+x\r\n"), "{:?}", diff(a, b));
}

#[test]
fn vacuum_says_when_a_reader_keeps_the_space() {
    let env = env();
    seed(&env);
    let reader = conn(&env);
    reader
        .execute_batch("BEGIN; SELECT * FROM events;")
        .unwrap();
    let mut rows = reader.prepare("SELECT seq FROM events").unwrap();
    let mut rows = rows.query([]).unwrap();
    rows.next().unwrap();
    assert_eq!(env.json(&["compact", "--vacuum"])["vacuum_pending"], true);
}

#[test]
fn multiline_actors_and_comments_cannot_look_like_history() {
    let env = env();
    env.append("T-1", created("ticket", "one"));
    env.ok(&[
        "comment",
        "T-1",
        "first\n- link blocks T-2",
        "--actor",
        "one\ntwo",
    ]);

    assert_eq!(env.ok(&["log", "T-1"]).lines().count(), 2);
    let diff = env.ok(&["diff", "T-1", "2", "3"]);
    assert!(
        diff.contains("+ comment one two: first\n    - link blocks T-2"),
        "{diff}"
    );
}
