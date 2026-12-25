mod common;

use common::Env;
use rustracker::{db, event::Payload};
use serde_json::{Value, json};

/// Gives texts about cats and dogs their own directions, and records every call.
const FAKE: &str = r#"
text=$(cat)
echo x >> calls
a=0 b=0
case "$text" in *cat*|*feline*) a=1 ;; esac
case "$text" in *dog*|*canine*) b=1 ;; esac
echo "[$a, $b, 0.1]"
"#;

fn add(env: &Env, id: &str, type_name: &str, title: &str, body: &str, fields: Value) {
    let payload = Payload::EntityCreated {
        type_name: type_name.into(),
        title: title.into(),
        fields: fields.as_object().unwrap().clone(),
        body: body.into(),
        state: None,
        created_at: None,
    };
    env.append(id, payload);
}

fn seed() -> Env {
    let env = Env::new();
    add(&env, "ADR-1", "adr", "Pets", "We keep a cat.", json!({}));
    add(&env, "ADR-2", "adr", "Guard", "We keep a dog.", json!({}));
    add(
        &env,
        "T-1",
        "ticket",
        "Buy food",
        "for the cat, see [[ADR-2]]",
        json!({ "priority": "high", "tags": ["shopping"] }),
    );
    env
}

/// Use the fake provider, through a local config.
fn fake_provider(env: &Env, command: &str) {
    std::fs::write(env.dir.path().join("fake.sh"), FAKE).unwrap();
    let config = format!("embeddings: {{ provider: command, command: {command} }}\n");
    std::fs::write(env.dir.path().join("rustracker.yaml"), config).unwrap();
}

fn calls(env: &Env) -> usize {
    std::fs::read_to_string(env.dir.path().join("calls")).map_or(0, |calls| calls.lines().count())
}

fn ids(env: &Env, args: &[&str]) -> Vec<String> {
    let hits = env.json(&[&["search"], args].concat());
    let hits = hits.as_array().unwrap().iter();
    hits.map(|hit| hit["id"].as_str().unwrap().to_string())
        .collect()
}

#[test]
fn full_text_search_covers_title_body_and_fields() {
    let env = seed();
    assert_eq!(ids(&env, &["pets", "--mode", "fts"]), ["ADR-1"]);
    assert_eq!(ids(&env, &["shopping"]), ["T-1"]);
    assert_eq!(ids(&env, &["keep dog"]), ["ADR-2"]);
    assert_eq!(ids(&env, &["cat", "--type", "ticket"]), ["T-1"]);
    assert_eq!(ids(&env, &["cat", "--limit", "1"]).len(), 1);
    assert_eq!(
        env.json(&["search", "pets"]),
        json!([{ "id": "ADR-1", "type": "adr", "title": "Pets", "state": null }])
    );
    assert_eq!(env.ok(&["search", "pets"]), "ADR-1  Pets\n");
    assert_eq!(env.ok(&["search", "nothing"]), "no results\n");
    assert!(
        env.fail(&["search", "cat", "--type", "x"])
            .contains("unknown type")
    );
}

#[test]
fn punctuation_is_not_fts_syntax() {
    let env = seed();
    assert_eq!(ids(&env, &["ADR-2"]), ["T-1"]);
    assert_eq!(ids(&env, &["[[ADR-2]]"]), ["T-1"]);
    for query in [
        "T-1", "\"", "\"\"", "a \"b", "cat*", "NEAR(", "-", "title:x", "AND", "^", "'", "",
    ] {
        env.ok(&["search", query]);
    }
}

#[test]
fn index_follows_changes_and_rebuild() {
    let env = seed();
    env.append(
        "ADR-1",
        Payload::BodyUpdated {
            body: "We keep a parrot.".into(),
        },
    );
    assert_eq!(ids(&env, &["parrot"]), ["ADR-1"]);
    assert_eq!(ids(&env, &["cat"]), ["T-1"]);
    env.ok(&["rebuild"]);
    assert_eq!(ids(&env, &["parrot"]), ["ADR-1"]);
    assert_eq!(ids(&env, &["keep"]).len(), 2);
}

#[test]
fn an_index_without_fts_rows_is_migrated() {
    let env = seed();
    let conn = rusqlite::Connection::open(env.db()).unwrap();
    // As written by a version that had no `fts_rows`.
    conn.execute_batch("DROP TABLE fts_rows; UPDATE fts SET rowid = rowid + 100;")
        .unwrap();
    env.append(
        "ADR-1",
        Payload::BodyUpdated {
            body: "We keep a parrot.".into(),
        },
    );
    assert_eq!(ids(&env, &["parrot", "--mode", "fts"]), ["ADR-1"]);
    let count = |sql| conn.query_row(sql, [], |row| row.get::<_, i64>(0)).unwrap();
    assert_eq!(count("SELECT COUNT(*) FROM fts"), 3);
}

#[test]
fn compaction_and_rebuild_preserve_search_results() {
    let env = Env::new();
    fake_provider(&env, "[sh, fake.sh]");
    for _ in 0..2 {
        env.ok(&[
            "new",
            "adr",
            "--title",
            "Pets",
            "--body",
            "A cat lives here",
        ]);
    }
    env.ok(&["comment", "ADR-1", "An edit reindexes this record"]);
    env.ok(&["embed", "sync"]);

    let fts = || ids(&env, &["cat", "--mode", "fts"]);
    let comment_fts = || ids(&env, &["reindexes", "--mode", "fts"]);
    let vectors = || ids(&env, &["feline", "--mode", "vec"]);
    // ADR-1 has more indexed text because of its comment, so ADR-2 ranks first in FTS.
    assert_eq!(fts(), ["ADR-2", "ADR-1"]);
    assert_eq!(comment_fts(), ["ADR-1"]);
    assert_eq!(vectors(), ["ADR-1", "ADR-2"]);

    env.ok(&["compact", "--vacuum"]);
    env.ok(&["rebuild"]);
    assert_eq!(fts(), ["ADR-2", "ADR-1"]);
    assert_eq!(comment_fts(), ["ADR-1"]);
    assert_eq!(vectors(), ["ADR-1", "ADR-2"]);
    assert_eq!(env.json(&["embed", "sync"])["embedded"], 0);
}

#[test]
fn vector_search_returns_the_entity_version_it_ranked() {
    let env = seed();
    let rt = json!(env!("CARGO_BIN_EXE_rt"));
    fake_provider(&env, &format!("[sh, fake.sh, {rt}]"));
    env.ok(&["embed", "sync"]);

    // Let a second command edit the matched entity while the first is ranking it.
    std::fs::write(
        env.dir.path().join("fake.sh"),
        r#"
cat >/dev/null
"$1" edit ADR-1 --version VERSION --title Changed >/dev/null || exit 1
echo '[1, 0, 0.1]'
"#
        .replace(
            "VERSION",
            &env.json(&["get", "ADR-1"])["version"].to_string(),
        ),
    )
    .unwrap();
    let hits = env.json(&["search", "feline", "--mode", "vec"]);
    assert_eq!(hits[0]["id"], "ADR-1");
    assert_eq!(hits[0]["title"], "Pets");
    assert_eq!(env.json(&["get", "ADR-1"])["title"], "Changed");
}

#[test]
fn sync_is_incremental_and_follows_opt_in() {
    let env = seed();
    fake_provider(&env, "[sh, fake.sh]");
    let sync = || env.json(&["embed", "sync"]);
    let counts = |embedded, removed, unchanged| json!({ "embedded": embedded, "removed": removed, "unchanged": unchanged });

    // Tickets are not embedded unless enabled.
    assert_eq!(sync(), counts(2, 0, 0));
    assert_eq!(sync(), counts(0, 0, 2));
    env.ok(&["rebuild"]);
    assert_eq!(sync(), counts(0, 0, 2));
    assert_eq!(calls(&env), 2);

    env.ok(&["embed", "enable", "T-1"]);
    env.ok(&["embed", "disable", "ADR-2"]);
    env.ok(&["embed", "disable", "ADR-2"]);
    assert_eq!(sync(), counts(1, 1, 1));
    let conn = db::open(&env.db()).unwrap();
    assert_eq!(db::events(&conn, Some("ADR-2")).unwrap().len(), 2);
    assert!(env.fail(&["embed", "enable", "T-9"]).contains("T-9"));

    env.append(
        "ADR-1",
        Payload::BodyUpdated {
            body: (0..700).map(|i| format!("w{i} ")).collect(),
        },
    );
    assert_eq!(sync(), counts(3, 1, 1));
}

#[test]
fn vector_and_hybrid_search() {
    let env = seed();
    fake_provider(&env, "[sh, fake.sh]");
    env.ok(&["embed", "sync"]);

    // No word matches, only the vectors do. The ticket is not embedded.
    assert_eq!(ids(&env, &["feline", "--mode", "vec"]), ["ADR-1", "ADR-2"]);
    assert_eq!(ids(&env, &["canine", "--mode", "vec"]), ["ADR-2", "ADR-1"]);
    assert_eq!(ids(&env, &["feline", "--mode", "fts"]), [""; 0]);
    assert_eq!(ids(&env, &["feline"]), ["ADR-1", "ADR-2"]);
    // First in both rankings beats first in one.
    assert_eq!(ids(&env, &["dog"])[0], "ADR-2");

    env.ok(&["embed", "disable", "ADR-1"]);
    assert_eq!(ids(&env, &["feline", "--mode", "vec"]), ["ADR-2"]);
}

#[test]
fn hybrid_falls_back_to_full_text() {
    let env = seed();
    // No vectors yet, so the provider is not called.
    fake_provider(&env, "[sh, fake.sh]");
    assert_eq!(ids(&env, &["pets"]), ["ADR-1"]);
    assert!(
        env.fail(&["search", "pets", "--mode", "vec"])
            .contains("embed sync")
    );
    assert_eq!(calls(&env), 0);

    env.ok(&["embed", "sync"]);
    // The same model name keeps the stored vectors usable while the provider is broken.
    let config = "embeddings: { provider: command, command: [\"false\"], model: \"sh fake.sh\" }\n";
    std::fs::write(env.dir.path().join("rustracker.yaml"), config).unwrap();
    let (success, stdout, stderr) = env.run(&["search", "pets"], "");
    assert!(success && stdout.contains("ADR-1"), "{stdout}{stderr}");
    assert!(stderr.contains("full-text results only"), "{stderr}");
    assert!(
        env.fail(&["search", "pets", "--mode", "vec"])
            .contains("command failed")
    );
}

#[test]
fn sync_sends_nothing_that_was_opted_out_meanwhile() {
    let env = seed();
    let rt = json!(env!("CARGO_BIN_EXE_rt"));
    fake_provider(&env, &format!("[sh, fake.sh, {rt}]"));
    // The first call opts both entities out, including the one being embedded.
    std::fs::write(
        env.dir.path().join("fake.sh"),
        r#"
cat >/dev/null
echo x >> calls
"$1" embed disable ADR-1 >/dev/null || exit 1
"$1" embed disable ADR-2 >/dev/null || exit 1
echo '[1, 0, 0.1]'
"#,
    )
    .unwrap();
    assert_eq!(env.json(&["embed", "sync"])["embedded"], 0);
    assert_eq!(calls(&env), 1);
    let conn = rusqlite::Connection::open(env.db()).unwrap();
    let count = conn.query_row("SELECT COUNT(*) FROM vectors", [], |r| r.get::<_, i64>(0));
    assert_eq!(count.unwrap(), 0);
}

#[test]
fn switching_models_keeps_the_other_models_vectors() {
    let env = seed();
    fake_provider(&env, "[sh, fake.sh]");
    env.ok(&["embed", "sync"]);
    let local = env.dir.path().join("rustracker.yaml");
    let config = "embeddings: { provider: command, command: [\"false\"], model: other }\n";
    std::fs::write(&local, config).unwrap();
    env.fail(&["embed", "sync"]);

    fake_provider(&env, "[sh, fake.sh]");
    assert_eq!(ids(&env, &["feline", "--mode", "vec"]), ["ADR-1", "ADR-2"]);
    let out = env.json(&["embed", "sync"]);
    assert_eq!(
        (&out["embedded"], &out["unchanged"]),
        (&json!(0), &json!(2))
    );
    // Vectors of content that is gone are removed for every model.
    env.ok(&["embed", "disable", "ADR-2"]);
    std::fs::write(
        &local,
        "embeddings: { provider: command, command: [\"true\"], model: other }\n",
    )
    .unwrap();
    env.fail(&["embed", "sync"]);
    fake_provider(&env, "[sh, fake.sh]");
    assert_eq!(env.json(&["embed", "sync"])["embedded"], 0);
}

/// Returns two numbers for the body about a cat, three for the others.
const UNEVEN: &str = r#"
case "$(cat)" in *cat*) echo '[1, 0]' ;; *) echo '[0, 1, 0]' ;; esac
"#;

#[test]
fn vectors_of_different_sizes_are_never_kept() {
    let env = seed();
    fake_provider(&env, "[sh, fake.sh]");
    std::fs::write(env.dir.path().join("fake.sh"), UNEVEN).unwrap();
    let err = env.fail(&["embed", "sync"]);
    assert!(err.contains("dimensions instead of"), "{err}");
    fake_provider(&env, "[sh, fake.sh]");
    assert_eq!(env.json(&["embed", "sync"])["embedded"], 2);
}

#[test]
fn list_fields_are_indexed_as_their_items() {
    let env = Env::new();
    add(
        &env,
        "T-1",
        "ticket",
        "t",
        "",
        json!({ "tags": ["one\ntwo"] }),
    );
    assert_eq!(ids(&env, &["two", "--mode", "fts"]), ["T-1"]);
    assert_eq!(ids(&env, &["ntwo", "--mode", "fts"]), [""; 0]);
}

#[test]
fn full_text_search_covers_comments() {
    let env = Env::new();
    fake_provider(&env, "[sh, fake.sh]");
    env.ok(&["new", "ticket", "--title", "Investigate retry behavior"]);
    env.ok(&[
        "new",
        "adr",
        "--title",
        "Retry notes",
        "--body",
        "We keep a cat.",
    ]);
    env.ok(&["embed", "sync"]);
    assert_eq!(calls(&env), 1);

    env.ok(&["comment", "T-1", "Reproduced in build juniper742"]);
    env.ok(&["comment", "T-1", "Confirmed again in juniper742"]);
    env.ok(&["comment", "ADR-1", "See juniper742 for the dog incident"]);

    // Term occurring only in a comment matches once even with multiple matching comments.
    assert_eq!(
        ids(&env, &["juniper742", "--mode", "fts", "--type", "ticket"]),
        ["T-1"]
    );
    assert_eq!(
        ids(&env, &["juniper742", "--mode", "fts", "--type", "adr"]),
        ["ADR-1"]
    );
    let both = ids(&env, &["juniper742", "--mode", "fts"]);
    assert_eq!(both.len(), 2);
    assert!(both.contains(&"T-1".to_string()) && both.contains(&"ADR-1".to_string()));

    // Multi-word queries can span title and comments, and result format is unchanged.
    assert_eq!(
        env.json(&[
            "search",
            "retry juniper742",
            "--mode",
            "fts",
            "--type",
            "ticket"
        ]),
        json!([{
            "id": "T-1",
            "type": "ticket",
            "title": "Investigate retry behavior",
            "state": "ready/needs_decision",
        }])
    );

    // Comment text is not included in embeddings.
    assert_eq!(env.json(&["embed", "sync"])["embedded"], 0);
    assert_eq!(calls(&env), 1);
}

#[test]
fn comments_are_searchable_after_rebuild_and_migration() {
    let env = Env::new();
    env.ok(&["new", "ticket", "--title", "Investigate retry behavior"]);
    env.ok(&["comment", "T-1", "Reproduced in build juniper742"]);

    // Simulate a database written before `fts` had a `comments` column.
    let conn = rusqlite::Connection::open(env.db()).unwrap();
    conn.execute_batch(
        "DROP TABLE fts;
         CREATE VIRTUAL TABLE fts USING fts5(id UNINDEXED, title, body, fields);
         DELETE FROM fts_rows;
         INSERT INTO fts (id, title, body, fields) VALUES ('T-1', 'Investigate retry behavior', '', '');
         INSERT INTO fts_rows (row, id) SELECT rowid, id FROM fts;",
    )
    .unwrap();
    drop(conn);

    // Opening the database migrates `fts`, and `rebuild` also indexes comments.
    assert_eq!(ids(&env, &["juniper742", "--mode", "fts"]), ["T-1"]);
    env.ok(&["comment", "T-1", "Follow-up spruce901"]);
    assert_eq!(ids(&env, &["spruce901", "--mode", "fts"]), ["T-1"]);

    let conn = rusqlite::Connection::open(env.db()).unwrap();
    conn.execute_batch("DELETE FROM fts; DELETE FROM fts_rows;")
        .unwrap();
    drop(conn);
    env.ok(&["rebuild"]);
    assert_eq!(ids(&env, &["juniper742", "--mode", "fts"]), ["T-1"]);
    assert_eq!(ids(&env, &["spruce901", "--mode", "fts"]), ["T-1"]);
}
