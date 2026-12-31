# rustracker (`rt`) specification

A serverless, CLI-only tracker and docs store for a solo developer and their AI agents.
One SQLite file, config-driven schema, append-only history.

Keep it simple: implement what is written here, nothing speculative.

## Principles
- No server, no TUI, no GUI. No "project" concept: one database is one tracker.
- Nothing is hardcoded about types, relations, states or views. All come from config.
- The `events` table is the source of truth. Events are never updated; only compaction removes them.
- Every command supports `--json`, `--config <path>`, `--db <path>`, `--actor <name>`, `--yes`.

## Config
Global: `~/.config/rustracker/config.yaml` (override: `--config` or `RUSTRACKER_CONFIG`).
Optional local `rustracker.yaml`, the nearest one searching upward from cwd. Its top-level keys replace
the global ones. A local file that defines `relations`, `workflows`, `types` or `views` must also set
`db`, so two schemas never fight over one database. Relative `db` paths resolve against the file's
directory; `~` is expanded. A missing global config is an error that suggests `rt init`,
which writes the example config below.

```yaml
db: ~/.local/share/rustracker/tracker.db
actor: mortz
inline_refs: relates_to        # optional; [[ID]] in a body creates this link

embeddings:                    # optional; not part of the schema hash
  provider: openai-compat      # or: command
  endpoint: http://localhost:11434/v1/embeddings
  model: nomic-embed-text
  api_key_env: OPENAI_API_KEY  # optional
  # command: ["my-embedder"]   # provider: command -> text on stdin, JSON float array on stdout

relations:
  blocks:
    from: [ticket]
    to: [ticket]
  relates_to:
    from: [ticket, rfc, prd, adr, retro, inbox]
    to: [ticket, rfc, prd, adr, retro, inbox]
    symmetric: true

workflows:
  ticket_flow:
    initial: ready/needs_decision
    states:
      ready: { substates: [can_be_worked_on, needs_decision, blocked] }
      in_progress: {}
      done: {}
    transitions:
      - { from: ready/*, to: ready/* }
      - from: ready/can_be_worked_on
        to: in_progress
        guards:
          - { incoming_rel: blocks, must_be_in: [done] }
      - { from: in_progress, to: [done, ready/blocked, ready/needs_decision] }
      - { from: done, to: ready/can_be_worked_on }
  doc_review:
    initial: draft
    states: { draft: {}, accepted: {}, deprecated: {} }
    transitions:
      - { from: draft, to: [accepted, deprecated] }
      - { from: accepted, to: deprecated }

types:
  ticket:
    kind: tracker            # tracker | doc
    prefix: T                # IDs: T-1, T-2 ... default: uppercased type name
    workflow: ticket_flow    # optional
    embed: false
    fields:
      priority: { type: enum, values: [low, med, high], default: med }
      tags: { type: list<string>, default: [] }
  inbox:
    kind: tracker
    prefix: INB
    fields:
      archived: { type: bool, default: false }
  rfc:   { kind: doc, prefix: RFC, workflow: doc_review, embed: true, fields: { area: { type: string } } }
  prd:   { kind: doc, prefix: PRD, workflow: doc_review, embed: true, fields: { target_release: { type: string } } }
  adr:   { kind: doc, prefix: ADR, workflow: doc_review, embed: true, fields: { decided_at: { type: date } } }
  retro: { kind: doc, prefix: RET, embed: true, fields: { period: { type: string, required: true } } }

views:
  workable: { type: ticket, state: ready/can_be_worked_on, can_transition_to: in_progress }
  open_inbox: { type: inbox, where: { archived: false } }
```

Field types: `string`, `int`, `float`, `bool`, `date` (YYYY-MM-DD), `enum` (with `values`), `list<T>`,
`ref` (an existing entity ID). Options: `required`, `default`, `unique`, `index`.
`unique: true` allows a value only once among entities of the type; unset values do not collide, and it
cannot be combined with `default`. `index: true` speeds up `--where` and view filters on the field when
the type is given (`unique` implies it). Neither applies to lists. A config change that makes existing
values collide is refused.
The config is validated on load (unknown type/state/workflow names, duplicate prefixes, unknown keys).

## Config change detection
On every command that opens the database, hash the canonical form of `relations`, `workflows`, `types`,
`views` and compare with the latest `config_updated` event. A fresh database is initialised silently.
If different: print what was added/removed/changed, warn about existing entities that are now
incompatible (removed type, state or field), then ask `Apply to database? [y/N]`.
`--yes` applies without asking. With `--json` or non-TTY stdin and no `--yes`, exit non-zero with a
clear message; never hang. Declining aborts the command.

## Events
`events(seq INTEGER PRIMARY KEY AUTOINCREMENT, event_id TEXT UNIQUE /* ULID */, entity_id TEXT NULL,
kind TEXT, actor TEXT, ts TEXT /* RFC 3339 */, payload TEXT /* JSON */)`

Kinds: `config_updated`, `entity_created`, `fields_patched`, `title_updated`, `body_updated`,
`state_transitioned`, `link_added`, `link_removed`, `comment_added`, `embed_set`, `snapshot`.

Each event is appended and projected into read tables in one transaction (`BEGIN IMMEDIATE`, WAL,
busy_timeout), so several agents can share the file and IDs never collide. Projections must be fully
rebuildable from events. There is no delete: use a field or a state.

An entity's `version` is the seq of its last event. `get`, `list`, `new`, `edit`, `move` and `comment`
show it (`v12` in text), and it survives compaction and rebuild. `edit` and `move` require the version the caller read and check
it in the transaction that writes; if it is stale they change nothing and report both versions, with
`--json` as `{"error", "expected_version", "current_version"}` on stderr. The other write commands are
additive or idempotent and need no version, but their events change it. A link's events belong to the
entity that stores it: the source, or for a symmetric relation the end that was linked first.

A conflict exits with code 3 (other failures exit 1, usage errors 2), and `--json` adds
`"code": "conflict"` to the error, with `expected_states` and, for `move`, `current_state`, or for
`kv set`, `key` and `current_value`.

## Commands
- `rt init` - write the example global config if absent.
- `rt new <type> --title T [--field k=v]... [--body S | --body-file P] [--created-at TIME]` (`-` reads stdin)
- `rt get <id> [--context N]` - entity with fields, body, links, comments; N hops of linked entities.
- `rt list [--type X] [--kind tracker|doc] [--state S] [--where k=v]... [--view V]`
  `--state ready` matches all `ready/*`.
- `rt edit <id> --version N [--title T] [--field k=v]... [--body S | --body-file P]`
- `rt move <id> <state> --version N` - checks transition and guards; errors say exactly which guard failed.
  With `--idempotent`, `--version` is optional, and an entity already in `<state>` is returned
  unchanged without an event. A given `--version` is still checked.
  With `--from S[,S...]`, `--version` is optional, and the move happens only if the current state
  matches one of them; otherwise it is a conflict. This also holds with `--idempotent`, so include
  `<state>` in `--from` to let a retry succeed.
- `rt claim --from S[,S...] --to S [--type X] [--where k=v]...` - in one transaction, move the oldest
  entity that matches and can make the transition, guards included. If there is none, it is a conflict.
- `rt link <src> <rel> <dst>`, `rt unlink <src> <rel> <dst>`, `rt refs <id>` - relation from/to types enforced;
  symmetric relations are visible from both ends.
- `rt comment <id> <text>`
- `rt batch` - write commands from stdin in one transaction (see Batch).
- `rt search <query> [--mode fts|vec|hybrid] [--type X] [--limit N]`
- `rt embed sync | enable <id> | disable <id>`
- `rt kv set <key> <json> [--ttl D] [--if-absent | --if-value JSON]`, `rt kv get <key>`,
  `rt kv delete <key>`, `rt kv list [--prefix P]` (see Keys).
- `rt summary [--type X] [--group NAME=S[,S...]]... [--db-glob P]...` (see Summary).
- `rt log [id]`, `rt diff <id> <seq1> <seq2>`
- `rt compact [--before <seq|date>] [--vacuum]`, `rt rebuild`

Views: `can_transition_to` keeps only entities whose transition and guards would succeed now.
Entities of a type without a workflow have no state. A guard is only satisfied by a state that the
linking entity's current workflow defines.

## Batch
`rt batch` reads steps from stdin, each a JSON array of the arguments of one command without global
flags, given one after another or inside one array. Steps may be `new`, `edit`, `move`, `link`,
`unlink`, `comment`, `embed enable` and `embed disable`. `--body-file -` is refused.
All steps run in one `BEGIN IMMEDIATE` transaction: if one fails, nothing is written, including a
config change.

```sh
rt --json batch <<'EOF'
["move", "--version", "12", "T-1", "in_progress"]
["new", "ticket", "--title", "Follow-up"]
["link", "$1", "blocks", "T-1"]
EOF
```

`$N` is the ID created by step N, counted from 0. It is replaced only where an entity ID is expected:
ID arguments, `ref` and `list<ref>` field values, and `[[$N]]` in a body when `inline_refs` is set.

With `--json`, success prints an array with each step's usual result. Failure prints
`{"error", "step"}` on stderr, plus `expected_version` and `current_version` for a stale version.

## Keys
`rt kv` holds operational metadata such as heartbeats and leases, in the same database but outside the
events: there is no history, and rebuild and compaction leave it alone. It does not apply the config
to the database. Values must be valid JSON. `--ttl` takes a duration such as `30s` or `1h30m`; an
expired key is treated as absent. Setting a key without `--ttl` removes its expiry. `--if-absent` and
`--if-value` check and write in one transaction, comparing values as JSON; failing is a conflict.
With `--json`, `set` and `get` print `{"key", "value", "updated_at", "expires_at"}` and `list` an
array of them. `get` of a missing key fails with exit code 1.

## Summary
`rt summary` counts entities by state: `{"db", "total", "counts", "stateless"}`. Each `--group` adds
`groups.NAME`, the `{id, type, title, state}` of the entities in any of its states. A group state
matches as in `--state`, and `*/sub` matches that substate of any state. No state names are built in,
and group states are not checked against the config, as databases may differ. Which types have states,
and which types exist for `--type`, come from the config applied to each database, not the caller's.
A database named more than once is counted once.

Several `--db` (all before or all after `summary`) or any `--db-glob` print the combined `total`,
`counts` and `stateless`, and a `databases` array with each result. Databases are opened read-only:
nothing is created or migrated, and the config is not applied to them.

## Search
FTS5 over title, body, fields, comments. Vectors are opt-in per type (`embed: true`) or per entity (`embed_set`).
Store vectors as BLOBs in SQLite and do brute-force cosine similarity in Rust (no extension needed at this
scale). Chunk bodies; key by content hash + model so `embed sync` is incremental. `embed sync` is the only
write-side step that calls the provider; normal writes never touch the network. Hybrid = reciprocal rank
fusion, falling back to FTS when no vectors or provider exist. Vectors are derived data, not events.

## Compaction
`rt compact` folds each entity's events up to the cutoff (default: all) into one `snapshot` event holding
title, type, fields, body, state, outgoing links, comments, embed flag and created_at. Older
`config_updated` events collapse to the latest one. State after compact + rebuild must equal state before.
ID counters must survive.

## Engineering
Rust stable, edition 2024. `rusqlite` (bundled), `clap` derive, `serde`. Errors are clear and actionable.
CI: `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test` on Linux only (not macOS).
Tests are mostly CLI integration tests against temp dirs; no network in tests.
