use anyhow::Result;
use rusqlite::Connection;

use super::refs_of;
use crate::config::{Config, state_matches};
use crate::event::Entity;

/// Why the entity cannot move to `to` right now, or `None` if it can.
pub fn problem(
    conn: &Connection,
    config: &Config,
    entity: &Entity,
    to: &str,
) -> Result<Option<String>> {
    let Some(workflow) = config.workflow_of(&entity.type_name) else {
        let name = &entity.type_name;
        return Ok(Some(format!("type `{name}` has no workflow")));
    };
    let states = workflow.states();
    if !states.iter().any(|s| s == to) {
        let known = states.join(", ");
        return Ok(Some(format!("unknown state (known: {known})")));
    }
    // The workflow may have been added or changed after the entity was created.
    let Some(from) = entity.state.as_ref().filter(|s| states.contains(s)) else {
        let initial = &workflow.initial;
        return Ok((to != initial)
            .then(|| format!("it has no valid state yet, so it can only move to `{initial}`")));
    };
    if from == to {
        return Ok(Some("it is already there".to_string()));
    }

    let transitions = |to: &str| {
        workflow
            .transitions
            .iter()
            .filter(|t| state_matches(&t.from, from) && t.to.iter().any(|p| state_matches(p, to)))
            .collect::<Vec<_>>()
    };
    let candidates = transitions(to);
    if candidates.is_empty() {
        let allowed: Vec<_> = states
            .iter()
            .filter(|s| *s != from && !transitions(s).is_empty())
            .map(String::as_str)
            .collect();
        return Ok(Some(format!(
            "no transition from `{from}` (allowed: {})",
            allowed.join(", ")
        )));
    }

    let refs = refs_of(conn, config, entity)?;
    let mut failures = Vec::new();
    for transition in candidates {
        let before = failures.len();
        for guard in &transition.guards {
            let rel = &guard.incoming_rel;
            for r in &refs {
                if r.rel != *rel || r.direction == "out" {
                    continue;
                }
                // A state the current workflow does not define satisfies nothing.
                let valid = r
                    .state
                    .as_deref()
                    .filter(|s| config.has_state(&r.type_name, s));
                if valid.is_some_and(|s| guard.must_be_in.iter().any(|p| state_matches(p, s))) {
                    continue;
                }
                let is = match (&r.state, valid) {
                    (Some(state), Some(_)) => format!("is in `{state}`"),
                    (Some(state), None) => {
                        format!("is in `{state}`, which its workflow does not define")
                    }
                    (None, _) => "has no state".to_string(),
                };
                failures.push(format!(
                    "guard `incoming_rel: {rel}` failed: {} must be in {}, but {is}",
                    r.id,
                    guard.must_be_in.join(" or ")
                ));
            }
        }
        if failures.len() == before {
            return Ok(None);
        }
    }
    Ok(Some(failures.join("; ")))
}

/// Whether the entity can move to any state matching the pattern.
pub fn can_move(
    conn: &Connection,
    config: &Config,
    entity: &Entity,
    pattern: &str,
) -> Result<bool> {
    let Some(workflow) = config.workflow_of(&entity.type_name) else {
        return Ok(false);
    };
    for state in workflow.states() {
        if state_matches(pattern, &state) && problem(conn, config, entity, &state)?.is_none() {
            return Ok(true);
        }
    }
    Ok(false)
}
