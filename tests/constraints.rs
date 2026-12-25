mod common;

use common::Env;
use rustracker::db;
use serde_json::Value;

const AREA: &str = "area: { type: string }";
const UNIQUE_AREA: &str = "area: { type: string, unique: true }";

/// `type.field` of every field index.
fn indexes(env: &Env) -> Vec<String> {
    let conn = db::open(&env.db()).unwrap();
    let mut stmt = conn
        .prepare("SELECT sql FROM sqlite_schema WHERE name GLOB 'field:*' ORDER BY name")
        .unwrap();
    let names = stmt.query_map([], |row| row.get(0)).unwrap();
    names
        .map(|sql| {
            let sql: String = sql.unwrap();
            let field = sql
                .split("'$.\"")
                .nth(1)
                .unwrap()
                .split('"')
                .next()
                .unwrap();
            let type_name = sql.rsplit('\'').nth(1).unwrap();
            format!("{type_name}.{field}")
        })
        .collect()
}

fn ids(value: &Value) -> Vec<&str> {
    let items = value.as_array().unwrap();
    items.iter().map(|e| e["id"].as_str().unwrap()).collect()
}

fn rfc<'a>(title: &'a str, area: &'a str) -> [&'a str; 6] {
    ["new", "rfc", "--title", title, "--field", area]
}

#[test]
fn unique_values_are_enforced() {
    let env = Env::new();
    env.edit_config(AREA, UNIQUE_AREA);
    env.ok(&rfc("a", "area=cli"));
    env.ok(&rfc("b", "area=db"));
    // Unset values do not collide.
    env.ok(&["new", "rfc", "--title", "c"]);
    env.ok(&["new", "rfc", "--title", "d"]);

    let err = env.fail(&rfc("e", "area=cli"));
    assert!(err.contains("RFC-1 already has \"cli\""), "{err}");
    let err = env.fail(&env.current(&["edit", "RFC-2", "--field", "area=cli"]));
    assert!(err.contains("RFC-1 already has \"cli\""), "{err}");
    env.ok(&env.current(&["edit", "RFC-1", "--field", "area=cli"]));

    // A freed value can be taken, also after a rebuild.
    env.ok(&env.current(&["edit", "RFC-1", "--field", "area=old"]));
    env.ok(&env.current(&["edit", "RFC-2", "--field", "area=cli"]));
    env.ok(&["rebuild"]);
    assert_eq!(
        env.json(&["list", "--type", "rfc"])
            .as_array()
            .unwrap()
            .len(),
        4
    );
}

#[test]
fn indexes_follow_the_config() {
    let env = Env::new();
    env.ok(&["list"]);
    assert!(indexes(&env).is_empty());

    env.edit_config(AREA, "area: { type: string, index: true }");
    env.edit_config("default: med", "default: med, index: true");
    env.ok(&["list", "--yes"]);
    assert_eq!(indexes(&env), ["rfc.area", "ticket.priority"]);

    env.ok(&rfc("a", "area=cli"));
    env.ok(&rfc("b", "area=db"));
    let found = env.json(&["list", "--type", "rfc", "--where", "area=db"]);
    assert_eq!(ids(&found), ["RFC-2"]);
    // Entities without a stored value still match the default.
    env.ok(&["new", "ticket", "--title", "t"]);
    let found = env.json(&["list", "--type", "ticket", "--where", "priority=med"]);
    assert_eq!(ids(&found), ["T-1"]);

    env.edit_config("area: { type: string, index: true }", AREA);
    env.ok(&["list", "--yes"]);
    assert_eq!(indexes(&env), ["ticket.priority"]);
}

#[test]
fn duplicates_block_a_new_constraint() {
    let env = Env::new();
    env.ok(&rfc("a", "area=cli"));
    env.ok(&rfc("b", "area=cli"));

    env.edit_config(AREA, UNIQUE_AREA);
    let err = env.fail(&["list", "--yes"]);
    assert!(
        err.contains("`area` of `rfc` is \"cli\" in RFC-1, RFC-2"),
        "{err}"
    );
    assert!(indexes(&env).is_empty());

    env.edit_config(UNIQUE_AREA, AREA);
    env.ok(&env.current(&["edit", "RFC-2", "--field", "area=db"]));
    env.edit_config(AREA, UNIQUE_AREA);
    env.ok(&["list", "--yes"]);
    assert_eq!(indexes(&env), ["rfc.area"]);
}

#[test]
fn names_differing_only_in_case_can_both_be_indexed() {
    let env = Env::new();
    env.edit_config(
        AREA,
        &format!("{UNIQUE_AREA}, Area: {{ type: string, index: true }}"),
    );
    env.ok(&["list", "--yes"]);
    assert_eq!(indexes(&env).len(), 2);
}

#[test]
fn values_left_by_a_type_change_stay_distinct() {
    let env = Env::new();
    env.edit_config(AREA, "area: { type: bool }");
    env.ok(&rfc("a", "area=true"));
    env.edit_config("area: { type: bool }", "area: { type: int, unique: true }");
    env.ok(&["list", "--yes"]);
    env.ok(&rfc("b", "area=1"));
    let err = env.fail(&rfc("c", "area=1"));
    assert!(err.contains("RFC-2 already has 1"), "{err}");
}

#[test]
fn duplicates_are_found_the_way_the_index_compares() {
    let env = Env::new();
    env.edit_config(AREA, "area: { type: float }");
    env.ok(&rfc("a", "area=0.0"));
    env.ok(&rfc("b", "area=-0.0"));
    env.edit_config(
        "area: { type: float }",
        "area: { type: float, unique: true }",
    );
    let err = env.fail(&["list", "--yes"]);
    assert!(err.contains("in RFC-1, RFC-2"), "{err}");
}

#[test]
fn rebuild_restores_field_indexes() {
    let env = Env::new();
    env.edit_config(AREA, UNIQUE_AREA);
    env.edit_config("default: med", "default: med, index: true");
    env.ok(&["list", "--yes"]);
    env.ok(&rfc("a", "area=cli"));

    let conn = db::open(&env.db()).unwrap();
    conn.execute_batch("DROP TABLE entities;").unwrap();
    env.ok(&["rebuild"]);
    assert_eq!(indexes(&env), ["rfc.area", "ticket.priority"]);
}

#[test]
fn a_writer_that_replaces_rows_cannot_delete_another_entity() {
    let env = Env::new();
    env.edit_config(AREA, UNIQUE_AREA);
    env.ok(&rfc("a", "area=cli"));
    env.ok(&rfc("b", "area=db"));

    // How releases without `unique` save an entity.
    let conn = db::open(&env.db()).unwrap();
    let columns = "(id, type, title, fields, body, created_at, comments)";
    for sql in [
        format!(
            "INSERT OR REPLACE INTO entities {columns}
             VALUES ('RFC-3', 'rfc', 'c', '{{\"area\":\"cli\"}}', '', '', '[]')"
        ),
        "UPDATE OR REPLACE entities SET fields = '{\"area\":\"cli\"}' WHERE id = 'RFC-2'".into(),
    ] {
        let err = conn.execute(&sql, []).unwrap_err().to_string();
        assert_eq!(err, "field `area` of `rfc` must be unique");
    }
    assert_eq!(env.json(&["list"]).as_array().unwrap().len(), 2);
}

#[test]
fn indexes_are_reconciled_with_the_applied_schema() {
    let env = Env::new();
    env.edit_config(AREA, UNIQUE_AREA);
    env.ok(&["list"]);
    let conn = db::open(&env.db()).unwrap();
    let version = || -> i64 {
        conn.query_row("PRAGMA schema_version", [], |r| r.get(0))
            .unwrap()
    };
    let before = version();
    env.ok(&["list"]);
    assert_eq!(version(), before);

    // An older release can apply a schema without the option and leave the index behind.
    conn.execute_batch(
        "INSERT INTO events (event_id, kind, actor, ts, payload)
         SELECT 'copy', kind, actor, ts, payload FROM events WHERE kind = 'config_updated';
         CREATE INDEX \"field:9\" ON entities(title);
         DROP TRIGGER \"unique:0:insert\";",
    )
    .unwrap();
    env.ok(&["list"]);
    assert_eq!(indexes(&env), ["rfc.area"]);
    let count = "SELECT COUNT(*) FROM sqlite_schema WHERE type = 'trigger'";
    let triggers: i64 = conn.query_row(count, [], |r| r.get(0)).unwrap();
    assert_eq!(triggers, 2);
}

#[test]
fn constraints_are_checked_against_the_history() {
    let env = Env::new();
    env.ok(&rfc("a", "area=cli"));
    env.ok(&rfc("b", "area=cli"));
    let conn = db::open(&env.db()).unwrap();
    conn.execute_batch("DELETE FROM entities;").unwrap();

    env.edit_config(AREA, UNIQUE_AREA);
    let err = env.fail(&["rebuild", "--yes"]);
    assert!(err.contains("in RFC-1, RFC-2"), "{err}");
    assert!(indexes(&env).is_empty());

    env.edit_config(UNIQUE_AREA, AREA);
    env.ok(&["rebuild"]);
    env.ok(&env.current(&["edit", "RFC-2", "--field", "area=db"]));
    conn.execute_batch("DELETE FROM entities WHERE id = 'RFC-1';")
        .unwrap();

    // Applying a constraint restores the tables, and nothing unique is written without them.
    env.edit_config(AREA, UNIQUE_AREA);
    env.ok(&["list", "--yes"]);
    assert_eq!(ids(&env.json(&["list"])), ["RFC-1", "RFC-2"]);
    conn.execute_batch("DELETE FROM entities WHERE id = 'RFC-1';")
        .unwrap();
    let err = env.fail(&rfc("c", "area=cli"));
    assert!(err.contains("run `rt rebuild`"), "{err}");
    env.ok(&["rebuild"]);
    assert!(
        env.fail(&rfc("c", "area=cli"))
            .contains("RFC-1 already has")
    );
}

#[test]
fn any_field_name_can_be_unique() {
    let env = Env::new();
    let names = [
        "external.id",
        "a b",
        "it's",
        "a\"b",
        "a\\b",
        "é[0]",
        "nul\0",
    ];
    let fields: Vec<_> = names
        .iter()
        .map(|name| {
            let name = Value::from(*name);
            format!("{name}: {{ type: string, unique: true }}")
        })
        .collect();
    env.edit_config(AREA, &fields.join(", "));
    env.ok(&["list", "--yes"]);
    for (i, name) in names.iter().enumerate() {
        // A NUL cannot be passed on the command line.
        if name.contains('\0') {
            continue;
        }
        let field = format!("{name}=x");
        env.ok(&rfc("a", &field));
        let err = env.fail(&rfc("b", &field));
        assert!(err.contains("already has \"x\""), "{name}: {err}");
        let found = env.json(&["list", "--type", "rfc", "--where", &field]);
        assert_eq!(ids(&found), [format!("RFC-{}", i + 1)], "{name}");

        // The database itself enforces it too.
        let conn = db::open(&env.db()).unwrap();
        let copy = "INSERT INTO entities (id, type, title, fields, body, created_at, comments)
                    SELECT 'copy', type, title, fields, body, created_at, comments
                    FROM entities WHERE id = ?1";
        assert!(
            conn.execute(copy, [format!("RFC-{}", i + 1)]).is_err(),
            "{name}"
        );
    }
}
