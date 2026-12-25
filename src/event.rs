use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

#[derive(Clone, Debug, Serialize)]
pub struct Event {
    pub seq: i64,
    pub event_id: String,
    pub entity_id: Option<String>,
    pub actor: String,
    pub ts: String,
    #[serde(flatten)]
    pub payload: Payload,
}

/// Serializes as `{"kind": ..., "payload": ...}`, the two columns of the events table.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "payload", rename_all = "snake_case")]
pub enum Payload {
    ConfigUpdated {
        hash: String,
        schema: Value,
    },
    EntityCreated {
        #[serde(rename = "type")]
        type_name: String,
        title: String,
        fields: Map<String, Value>,
        body: String,
        state: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        created_at: Option<String>,
    },
    /// Only the changed fields; `null` removes one.
    FieldsPatched {
        fields: Map<String, Value>,
    },
    TitleUpdated {
        title: String,
    },
    BodyUpdated {
        body: String,
    },
    StateTransitioned {
        from: Option<String>,
        to: String,
    },
    /// Links belong to their source entity.
    LinkAdded(Link),
    LinkRemoved(Link),
    CommentAdded {
        text: String,
    },
    EmbedSet {
        embed: bool,
    },
    Snapshot(Entity),
}

/// Current state of an entity, folded from its events. Also the payload of `snapshot`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Entity {
    pub id: String,
    /// Seq of the entity's last event.
    #[serde(default)]
    pub version: i64,
    #[serde(rename = "type")]
    pub type_name: String,
    pub title: String,
    pub state: Option<String>,
    pub fields: Map<String, Value>,
    pub body: String,
    /// Overrides the type's `embed` when set.
    pub embed: Option<bool>,
    pub created_at: String,
    pub links: BTreeSet<Link>,
    pub comments: Vec<Comment>,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Link {
    pub rel: String,
    pub dst: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Comment {
    pub actor: String,
    pub ts: String,
    pub text: String,
}

/// The only place that defines what an event does to an entity.
pub fn apply(current: Option<Entity>, event: &Event) -> Result<Entity> {
    let id = event.entity_id.as_deref().context("not an entity event")?;
    if let Payload::Snapshot(entity) = &event.payload {
        return Ok(Entity {
            version: event.seq,
            ..entity.clone()
        });
    }
    if let Payload::EntityCreated {
        type_name,
        title,
        fields,
        body,
        state,
        created_at,
    } = &event.payload
    {
        ensure!(current.is_none(), "{id} already exists");
        return Ok(Entity {
            id: id.to_string(),
            version: event.seq,
            type_name: type_name.clone(),
            title: title.clone(),
            state: state.clone(),
            fields: fields.clone(),
            body: body.clone(),
            embed: None,
            created_at: created_at.clone().unwrap_or_else(|| event.ts.clone()),
            links: BTreeSet::new(),
            comments: Vec::new(),
        });
    }

    let mut entity = current.with_context(|| format!("no entity `{id}`"))?;
    entity.version = event.seq;
    match event.payload.clone() {
        Payload::FieldsPatched { fields } => {
            for (key, value) in fields {
                if value.is_null() {
                    entity.fields.remove(&key);
                } else {
                    entity.fields.insert(key, value);
                }
            }
        }
        Payload::TitleUpdated { title } => entity.title = title,
        Payload::BodyUpdated { body } => entity.body = body,
        Payload::StateTransitioned { to, .. } => entity.state = Some(to),
        Payload::LinkAdded(link) => {
            entity.links.insert(link);
        }
        Payload::LinkRemoved(link) => {
            entity.links.remove(&link);
        }
        Payload::CommentAdded { text } => entity.comments.push(Comment {
            actor: event.actor.clone(),
            ts: event.ts.clone(),
            text,
        }),
        Payload::EmbedSet { embed } => entity.embed = Some(embed),
        Payload::ConfigUpdated { .. } | Payload::EntityCreated { .. } | Payload::Snapshot(_) => {
            bail!("unexpected event for {id}")
        }
    }
    Ok(entity)
}

/// Replay events, oldest first, into the entities they describe.
pub fn fold<'a>(events: impl IntoIterator<Item = &'a Event>) -> Result<BTreeMap<String, Entity>> {
    let mut entities = BTreeMap::new();
    for event in events {
        if let Some(id) = &event.entity_id {
            let entity = apply(entities.remove(id), event)
                .with_context(|| format!("cannot replay event {}", event.seq))?;
            entities.insert(id.clone(), entity);
        }
    }
    Ok(entities)
}
