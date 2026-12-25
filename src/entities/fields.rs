//! Converts and checks field values.

use anyhow::{Context, Result, bail, ensure};
use rusqlite::Connection;
use serde_json::{Map, Value};

use crate::config::{EntityType, Field, FieldType};
use crate::db;
use crate::event::Entity;

impl Field {
    /// Parse command line text. Empty text means "not set" and gives `null`.
    pub fn parse(&self, text: &str) -> Result<Value> {
        if text.is_empty() {
            return Ok(Value::Null);
        }
        self.check(&from_text(&self.ty, text))
    }

    /// Check a value against the field type. Numbers of float fields become floats.
    pub fn check(&self, value: &Value) -> Result<Value> {
        self.convert(&self.ty, value).with_context(|| {
            let hint = match self.values.join(", ") {
                values if values.is_empty() => values,
                values => format!(" ({values})"),
            };
            format!("{value} is not a valid {}{hint}", self.ty)
        })
    }

    fn convert(&self, ty: &FieldType, value: &Value) -> Option<Value> {
        let text = value.as_str();
        let valid = match ty {
            FieldType::String | FieldType::Ref => text.is_some(),
            FieldType::Int => value.is_i64(),
            FieldType::Float => return value.as_f64().map(Value::from),
            FieldType::Bool => value.is_boolean(),
            FieldType::Date => text.is_some_and(|s| {
                s.parse::<jiff::civil::Date>()
                    .is_ok_and(|d| d.to_string() == s)
            }),
            FieldType::Enum => text.is_some_and(|s| self.values.iter().any(|v| v == s)),
            FieldType::List(item) => {
                return value
                    .as_array()?
                    .iter()
                    .map(|v| self.convert(item, v))
                    .collect();
            }
        };
        valid.then(|| value.clone())
    }

    fn default_value(&self) -> Result<Value> {
        self.default
            .as_ref()
            .map_or(Ok(Value::Null), |v| self.check(v))
    }

    /// Whether an entity's value matches a filter. A missing value counts as the default,
    /// and a list matches when it contains every wanted item.
    pub fn matches(&self, value: Option<&Value>, wanted: &Value) -> Result<bool> {
        let value = match value {
            // Stored before the field's type changed, `3` of an int is `3.0` of a float.
            Some(value) => self.check(value).unwrap_or_else(|_| value.clone()),
            None => self.default_value()?,
        };
        let wanted = self.parse(&to_text(wanted))?;
        let empty = |v: &Value| v.is_null() || v.as_array().is_some_and(Vec::is_empty);
        if empty(&wanted) {
            return Ok(empty(&value));
        }
        Ok(match (&value, &wanted) {
            (Value::Array(have), Value::Array(want)) => want.iter().all(|w| have.contains(w)),
            _ => value == wanted,
        })
    }
}

/// Lists are comma separated or a JSON array.
fn from_text(ty: &FieldType, text: &str) -> Value {
    let json = || serde_json::from_str(text).unwrap_or_else(|_| text.into());
    match ty {
        FieldType::Int | FieldType::Float | FieldType::Bool => json(),
        FieldType::List(_) if text.trim_start().starts_with('[') => json(),
        FieldType::List(item) => text
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| from_text(item, s))
            .collect(),
        _ => text.into(),
    }
}

/// The text `Field::parse` turns back into this value.
pub fn to_text(value: &Value) -> String {
    match value {
        Value::Null => String::new(),
        Value::String(s) => s.clone(),
        value => value.to_string(),
    }
}

/// Values for a new entity: the given ones, and defaults for the rest.
pub fn initial(
    conn: &Connection,
    type_name: &str,
    ty: &EntityType,
    given: Vec<(String, String)>,
) -> Result<Map<String, Value>> {
    let unset = ty.fields.keys().map(|name| (name.clone(), String::new()));
    let mut fields = parse_all(conn, ty, unset.chain(given))?;
    fields.retain(|_, value| !value.is_null());
    check_unique(conn, type_name, ty, None, &fields)?;
    Ok(fields)
}

/// The given values that differ from the entity's current ones.
pub fn changes(
    conn: &Connection,
    ty: &EntityType,
    entity: &Entity,
    given: Vec<(String, String)>,
) -> Result<Map<String, Value>> {
    let mut fields = parse_all(conn, ty, given)?;
    fields.retain(|name, value| entity.fields.get(name).unwrap_or(&Value::Null) != value);
    check_unique(conn, &entity.type_name, ty, Some(&entity.id), &fields)?;
    Ok(fields)
}

/// The last value given for a field wins; an empty one resets it to the default.
fn parse_all(
    conn: &Connection,
    ty: &EntityType,
    given: impl IntoIterator<Item = (String, String)>,
) -> Result<Map<String, Value>> {
    let mut texts = std::collections::BTreeMap::new();
    texts.extend(given);
    let mut out = Map::new();
    for (name, text) in texts {
        let field = ty.fields.get(&name).with_context(|| {
            let known: Vec<_> = ty.fields.keys().map(String::as_str).collect();
            format!("unknown field `{name}` (known: {})", known.join(", "))
        })?;
        let at = || format!("field `{name}`");
        let mut value = field.parse(&text).with_context(at)?;
        if value.is_null() {
            value = field.default_value().with_context(at)?;
        }
        ensure!(
            !(field.required && value.is_null()),
            "field `{name}` is required"
        );
        check_refs(conn, &field.ty, &value).with_context(at)?;
        out.insert(name, value);
    }
    Ok(out)
}

/// The index enforces this too; checking first names the entity in the way.
fn check_unique(
    conn: &Connection,
    type_name: &str,
    ty: &EntityType,
    id: Option<&str>,
    fields: &Map<String, Value>,
) -> Result<()> {
    for (name, value) in fields {
        if value.is_null() || !ty.fields.get(name).is_some_and(|f| f.unique) {
            continue;
        }
        ensure!(
            db::complete(conn)?,
            "cannot check that `{name}` is unique: entities are missing from the read tables; \
             run `rt rebuild`"
        );
        if let Some(other) = db::holder(conn, type_name, name, value)?
            && id != Some(other.as_str())
        {
            bail!("field `{name}` must be unique: {other} already has {value}");
        }
    }
    Ok(())
}

/// Every entity ID that a value of this type points at.
pub fn referenced<'a>(ty: &FieldType, value: &'a Value) -> Vec<&'a str> {
    match (ty, value) {
        (FieldType::Ref, Value::String(id)) => vec![id],
        (FieldType::List(item), Value::Array(values)) => {
            values.iter().flat_map(|v| referenced(item, v)).collect()
        }
        _ => Vec::new(),
    }
}

fn check_refs(conn: &Connection, ty: &FieldType, value: &Value) -> Result<()> {
    referenced(ty, value)
        .into_iter()
        .try_for_each(|id| db::load(conn, id).map(drop))
}
