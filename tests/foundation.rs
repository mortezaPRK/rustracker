mod common;

use common::Env;
use rustracker::{
    config, db,
    event::{Link, Payload},
    schema,
};
use serde_json::{Map, Value, json};

fn map(value: Value) -> Map<String, Value> {
    value.as_object().unwrap().clone()
}

fn created(title: &str) -> Payload {
    Payload::EntityCreated {
        type_name: "ticket".into(),
        title: title.into(),
        fields: map(json!({ "priority": "med", "tags": [] })),
        body: String::new(),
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

/// Two tickets touched by every kind of entity event except `snapshot`.
fn seed(env: &Env) {
    env.append("T-1", created("one"));
    env.append("T-2", created("two"));
    env.append(
        "T-1",
        Payload::FieldsPatched {
            fields: map(json!({ "priority": "high", "tags": null })),
        },
    );
    env.append(
        "T-1",
        Payload::TitleUpdated {
            title: "uno".into(),
        },
    );
    env.append(
        "T-1",
        Payload::BodyUpdated {
            body: "text".into(),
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
    env.append(
        "T-1",
        Payload::CommentAdded {
            text: "first".into(),
        },
    );
    env.append(
        "T-1",
        Payload::CommentAdded {
            text: "second".into(),
        },
    );
    env.append("T-1", Payload::EmbedSet { embed: true });
}

#[test]
fn init_writes_config_once() {
    let env = Env::new();
    env.edit_config("actor: mortz", "actor: someone");
    assert_eq!(env.json(&["init"])["created"], false);
    let text = std::fs::read_to_string(env.config()).unwrap();
    assert!(text.contains("actor: someone"));
}

#[test]
fn missing_config_suggests_init() {
    let env = Env::new();
    std::fs::remove_file(env.config()).unwrap();
    assert!(env.fail(&["rebuild"]).contains("rt init"));
    let err: Value = serde_json::from_str(&env.fail(&["rebuild", "--json"])).unwrap();
    assert!(err["error"].as_str().unwrap().contains("rt init"));
}

#[test]
fn config_errors_name_the_file() {
    let env = Env::new();
    env.edit_config("actor:", "actr:");
    let err = env.fail(&["rebuild"]);
    assert!(err.contains("config.yaml") && err.contains("actr"), "{err}");
}

#[test]
fn local_config_overrides_global() {
    let env = Env::new();
    let local = env.dir.path().join("rustracker.yaml");
    std::fs::write(&local, "views: {}\n").unwrap();
    assert!(env.fail(&["rebuild"]).contains("must also set `db`"));

    std::fs::write(&local, "db: data/local.db\nviews: {}\nactor: me\n").unwrap();
    env.ok(&["rebuild"]);
    assert!(!env.db().exists());
    let conn = db::open(&env.dir.path().join("data/local.db")).unwrap();
    let events = db::events(&conn, None).unwrap();
    assert_eq!(events[0].actor, "me");
    let Payload::ConfigUpdated { schema, .. } = &events[0].payload else {
        panic!()
    };
    assert_eq!(schema["views"], json!({}));
    assert!(schema["types"]["ticket"].is_object());
}

#[test]
fn global_flags_override_config() {
    let env = Env::new();
    env.ok(&["rebuild", "--db", "other.db", "--actor", "agent"]);
    let conn = db::open(&env.dir.path().join("other.db")).unwrap();
    assert_eq!(db::events(&conn, None).unwrap()[0].actor, "agent");
}

#[test]
fn events_are_projected() {
    let env = Env::new();
    seed(&env);
    let conn = db::open(&env.db()).unwrap();
    let e = db::load(&conn, "T-1").unwrap();
    assert_eq!(e.title, "uno");
    assert_eq!(e.body, "text");
    assert_eq!(e.state.as_deref(), Some("done"));
    assert_eq!(e.fields, map(json!({ "priority": "high" })));
    assert_eq!(e.links.into_iter().collect::<Vec<_>>(), [link("T-2")]);
    assert_eq!(e.embed, Some(true));
    let comments: Vec<_> = e.comments.iter().map(|c| c.text.as_str()).collect();
    assert_eq!(comments, ["first", "second"]);
    assert_eq!(
        db::incoming(&conn, "T-2").unwrap(),
        [("blocks".to_string(), "T-1".to_string())]
    );
}

#[test]
fn failed_events_are_not_stored() {
    let env = Env::new();
    let mut conn = db::open(&env.db()).unwrap();
    let tx = conn.transaction().unwrap();
    let payload = Payload::EmbedSet { embed: true };
    let err = db::append(&tx, "tester", Some("T-9"), payload).unwrap_err();
    assert!(err.to_string().contains("T-9"));
    drop(tx);
    assert!(db::events(&conn, None).unwrap().is_empty());
}

#[test]
fn rebuild_restores_projections() {
    let env = Env::new();
    seed(&env);
    let conn = db::open(&env.db()).unwrap();
    let before = db::all(&conn).unwrap();
    conn.execute_batch("UPDATE entities SET title = 'x'; DELETE FROM links;")
        .unwrap();
    let out = env.json(&["rebuild"]);
    assert_eq!(out["entities"], 2);
    assert_eq!(db::all(&conn).unwrap(), before);
}

#[test]
fn snapshot_replays_to_the_same_state() {
    let env = Env::new();
    seed(&env);
    let mut conn = db::open(&env.db()).unwrap();
    let before = db::all(&conn).unwrap();
    let mut last = db::events(&conn, Some("T-1")).unwrap().pop().unwrap();
    last.payload = Payload::Snapshot(db::load(&conn, "T-1").unwrap());
    let tx = conn.transaction().unwrap();
    tx.execute("DELETE FROM events WHERE entity_id = 'T-1'", [])
        .unwrap();
    db::insert_event(&tx, Some(last.seq), &last).unwrap();
    tx.commit().unwrap();
    let tx = conn.transaction().unwrap();
    db::rebuild(&tx).unwrap();
    tx.commit().unwrap();
    assert_eq!(db::all(&conn).unwrap(), before);
}

#[test]
fn a_new_database_can_be_initialized_concurrently() {
    let env = Env::new();
    let config = config::load(Some(&env.config())).unwrap();
    for i in 0..20 {
        let path = env.dir.path().join(format!("{i}.db"));
        std::thread::scope(|s| {
            for _ in 0..8 {
                s.spawn(|| {
                    let mut conn = db::open(&path).unwrap();
                    schema::sync(&mut conn, &config, "tester", false, false).unwrap();
                });
            }
        });
        assert_eq!(
            db::events(&db::open(&path).unwrap(), None).unwrap().len(),
            1
        );
    }
}

#[test]
fn concurrent_writers_get_unique_ids() {
    let env = Env::new();
    let path = env.db();
    std::thread::scope(|s| {
        for _ in 0..8 {
            s.spawn(|| {
                let mut conn = db::open(&path).unwrap();
                for _ in 0..10 {
                    let tx = conn.transaction().unwrap();
                    let id = db::next_id(&tx, "T").unwrap();
                    db::append(&tx, "tester", Some(&id), created("t")).unwrap();
                    tx.commit().unwrap();
                }
            });
        }
    });
    let conn = db::open(&path).unwrap();
    assert_eq!(db::all(&conn).unwrap().len(), 80);
    db::load(&conn, "T-80").unwrap();
}

#[test]
fn config_change_needs_confirmation() {
    let env = Env::new();
    seed(&env);
    env.ok(&["rebuild"]);
    env.edit_config(
        "tags: { type: list<string>, default: [] }",
        "size: { type: int }",
    );
    env.edit_config("priority:", "prio:");
    env.edit_config("prefix: INB", "prefix: IN");

    let err = env.fail(&["rebuild"]);
    for expected in [
        "+ types.ticket.fields.size",
        "- types.ticket.fields.tags",
        "~ types.inbox.prefix: \"INB\" -> \"IN\"",
        "warning: field `priority` of `ticket` no longer exists, used by T-1, T-2",
        "--yes",
    ] {
        assert!(err.contains(expected), "{expected} missing in {err}");
    }
    assert!(env.fail(&["rebuild", "--json"]).contains("--yes"));

    env.ok(&["rebuild", "--yes"]);
    env.ok(&["rebuild"]);
}

#[test]
fn writes_cannot_use_a_schema_replaced_by_another_command() {
    let env = Env::new();
    let config = config::load(Some(&env.config())).unwrap();
    let mut conn = db::open(&env.db()).unwrap();
    let hash = schema::sync(&mut conn, &config, "tester", false, false).unwrap();

    env.edit_config("prefix: INB", "prefix: IN");
    env.ok(&["list", "--yes"]);

    let err = schema::write(&mut conn, &hash).unwrap_err();
    assert!(
        err.to_string().contains("config changed concurrently"),
        "{err}"
    );
}

#[test]
fn schema_changes_report_incompatible_field_values() {
    let env = Env::new();
    env.ok(&[
        "new",
        "ticket",
        "--title",
        "original",
        "--field",
        "priority=high",
    ]);
    env.edit_config("low, med, high", "low, med, urgent");
    env.edit_config(
        "tags: { type: list<string>, default: [] }",
        "tags: { type: list<string>, default: [] }\n      owner: { type: string, required: true }",
    );

    let (success, stdout, stderr) = env.run(&["list", "--json"], "");
    assert!(!success);
    assert!(stdout.is_empty());
    let error = serde_json::from_str::<Value>(&stderr).unwrap();
    let error = error["error"].as_str().unwrap();
    assert!(error.contains("field `priority` of `ticket` has an invalid value, used by T-1"));
    assert!(error.contains("required field `owner` of `ticket` is missing, used by T-1"));
    assert!(error.contains("--yes"));

    env.ok(&["list", "--yes"]);
    assert_eq!(env.json(&["get", "T-1"])["fields"]["priority"], "high");
}

#[test]
fn removed_types_and_states_are_reported() {
    let env = Env::new();
    for (id, type_name, state) in [("RET-1", "retro", None), ("ADR-1", "adr", Some("draft"))] {
        let payload = Payload::EntityCreated {
            type_name: type_name.into(),
            title: "t".into(),
            fields: Map::new(),
            body: String::new(),
            state: state.map(String::from),
            created_at: None,
        };
        env.append(id, payload);
    }
    env.ok(&["rebuild"]);
    let text = std::fs::read_to_string(env.config()).unwrap();
    let text = text.replace("retro", "review").replace("draft", "open");
    std::fs::write(env.config(), text).unwrap();
    let err = env.fail(&["rebuild"]);
    assert!(
        err.contains("type `retro` no longer exists, used by RET-1"),
        "{err}"
    );
    assert!(
        err.contains("state `draft` of `adr` no longer exists, used by ADR-1"),
        "{err}"
    );
}
#[test]
fn embeddings_are_not_part_of_the_schema() {
    let env = Env::new();
    env.ok(&["rebuild"]);
    env.edit_config("model: nomic-embed-text", "model: other");
    env.ok(&["rebuild"]);
}

/// Writing past the file size limit fails like writing to a full disk.
#[cfg(unix)]
#[test]
fn output_that_cannot_be_written_is_an_error() {
    let env = Env::new();
    env.append("T-1", created("one"));
    let text = "x".repeat(200_000);
    env.append("T-1", Payload::CommentAdded { text });
    env.ok(&["list", "--yes"]);
    // Room for SQLite's shared memory file, but not for the export.
    let out = std::process::Command::new("sh")
        .args([
            "-c",
            "trap '' XFSZ; ulimit -f 128; \"$1\" log --json >export.json",
            "sh",
        ])
        .arg(env!("CARGO_BIN_EXE_rt"))
        .current_dir(env.dir.path())
        .env("HOME", env.dir.path())
        .env_remove("RUSTRACKER_CONFIG")
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "{err}");
    assert!(err.contains("cannot write the output"), "{err}");
}

#[test]
fn a_closed_pipe_is_not_an_error() {
    let env = Env::new();
    let mut child = std::process::Command::new(env!("CARGO_BIN_EXE_rt"))
        .args(["log", "--json"])
        .current_dir(env.dir.path())
        .env("HOME", env.dir.path())
        .env_remove("RUSTRACKER_CONFIG")
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    drop(child.stdout.take());
    let out = child.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn schema_changes_report_dangling_references() {
    let env = Env::new();
    env.ok(&["new", "rfc", "--title", "a", "--field", "area=T-500"]);
    env.ok(&[
        "new",
        "ticket",
        "--title",
        "t",
        "--field",
        "tags=RFC-1,T-501",
    ]);
    env.edit_config("area: { type: string }", "area: { type: ref }");
    env.edit_config("type: list<string>", "type: list<ref>");
    let err = env.fail(&["list"]);
    for expected in [
        "field `area` of `rfc` refers to a missing entity, used by RFC-1",
        "field `tags` of `ticket` refers to a missing entity, used by T-1",
    ] {
        assert!(err.contains(expected), "{expected} missing in {err}");
    }
}

#[test]
fn usage_errors_are_json_too() {
    let env = Env::new();
    for args in [
        &["--json", "list", "--where", "wrong"][..],
        &["nonsense", "--json"],
        &["get", "--json"],
    ] {
        let err: Value = serde_json::from_str(&env.fail(args)).unwrap();
        assert!(!err["error"].as_str().unwrap().is_empty(), "{args:?}");
    }
    assert!(env.fail(&["get"]).starts_with("error: "));
    assert!(env.ok(&["list", "--json", "--help"]).contains("Usage:"));
}
