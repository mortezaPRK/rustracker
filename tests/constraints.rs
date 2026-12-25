mod common;

use common::Env;
use rustracker::db;
use serde_json::Value;

const AREA: &str = "area: { type: string }";
const UNIQUE_AREA: &str = "area: { type: string, unique: true }";

fn indexes(env: &Env) -> Vec<String> {
    let conn = db::open(&env.db()).unwrap();
    let mut stmt = conn
        .prepare("SELECT name FROM sqlite_schema WHERE name GLOB 'field:*' ORDER BY name")
        .unwrap();
    let names = stmt.query_map([], |row| row.get(0)).unwrap();
    names.map(Result::unwrap).collect()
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
    assert_eq!(indexes(&env), ["field:rfc.area", "field:ticket.priority"]);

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
    assert_eq!(indexes(&env), ["field:ticket.priority"]);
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
    assert_eq!(indexes(&env), ["field:rfc.area"]);
}
