# rustracker

A local tracker and docs store for solo developers and their AI agents. `rt` keeps tickets, documents, links, comments, and history in one SQLite file. YAML defines entity types, fields, workflows, and views. Search works offline with full-text search; embeddings are optional.

## Install

Download the latest [release](https://github.com/mortezaPRK/rustracker/releases) for Linux (`x86_64-unknown-linux-musl`, `aarch64-unknown-linux-musl`) or macOS (`aarch64-apple-darwin`, `x86_64-apple-darwin`):

```sh
(
  set -eu # stop before installing if anything fails
  target=aarch64-apple-darwin
  url=https://github.com/mortezaPRK/rustracker/releases/latest/download
  dir=$(mktemp -d) # so that no file of yours is overwritten
  trap 'rm -rf "$dir"' EXIT
  cd "$dir"
  curl --fail-early -fsSLO "$url/rt-$target.tar.gz" -O "$url/SHA256SUMS"
  sum=$(grep "  rt-$target.tar.gz\$" SHA256SUMS)
  echo "$sum" | shasum -a 256 -c -
  tar -xzf "rt-$target.tar.gz" rt
  mkdir -p ~/.local/bin && mv rt ~/.local/bin/
)
```

Or, with stable Rust, run this from the repository:

```sh
cargo install --path .
```

## Quickstart

Try the example config with a disposable database:

```sh
demo=$(mktemp -d)
cd "$demo"
rt --config config.yaml init
rt --config config.yaml --db tracker.db new ticket --title 'Investigate retries'
rt --config config.yaml --db tracker.db new adr --title 'Retry policy' \
  --body 'Use exponential backoff. See [[T-1]].'
rt --config config.yaml --db tracker.db get T-1 --context 1
rt --config config.yaml --db tracker.db search backoff --mode fts
```

For everyday use, `rt init` writes `~/.config/rustracker/config.yaml` if it is absent. Edit that file to customize the schema or database path. See [SPEC.md](SPEC.md) for the config and command reference.

## For AI agents

Use `--json` for machine-readable results on stdout and check the exit code and stderr for errors. Set `--actor` to a stable name so edits are attributable in `rt log`. If a schema change is expected and approved, use `--yes` to apply it without a prompt; otherwise leave it off so the command fails if the schema has changed.

```sh
rt --config config.yaml --db tracker.db list --json --yes --actor review-agent
```

Several agents can share a tracker without overwriting each other. Every entity has a `version`, shown by `get`, `list`, `new`, `edit` and `move` (`v2` in text output). Pass the one you read to `edit` and `move`:

```sh
rt --config config.yaml --db tracker.db get T-1 --json   # "version": 2
rt --config config.yaml --db tracker.db edit T-1 --version 2 --title 'Investigate retry limits' --json
```

If the entity has changed since, the command fails without writing anything, and `--json` adds `expected_version` and `current_version` to the error. Read the entity again, reconsider the change, and retry with the new version; do not just resend the old edit. For consecutive edits, use the version each one returns. Comments, links and embed settings need no version, but they can change it. A step that may be retried can use `rt move <id> <state> --idempotent`, which needs no version and does nothing if the entity is already there.

When several dispatchers pick up work, let `rt` choose and move it in one step, with state names from your own workflows:

```sh
rt --config config.yaml --db tracker.db claim --type ticket \
  --from ready/can_be_worked_on --to in_progress --json
```

`rt move <id> <state> --from <states>` does the same for a known entity. Both exit with code 3 if another process got there first or nothing is eligible.

For leases and heartbeats, `rt kv` stores JSON values that can expire:

```sh
rt --config config.yaml --db tracker.db kv set director '{"session":"abc"}' --ttl 5m --if-absent
rt --config config.yaml --db tracker.db kv get director --json
```

For dashboards, `rt summary` counts entities by state across one or more databases without writing to them. Name your own groups of states to list their entities:

```sh
rt --config config.yaml summary --db-glob '*.db' \
  --group 'active=in_progress' --group 'attention=*/blocked,*/needs_decision' --json
```

To make several writes that succeed or fail together, pass them to `rt batch` on stdin, one JSON array of arguments per step. `$N` stands for the ID created by step `N`, counted from 0:

```sh
rt --config config.yaml --db tracker.db batch --json <<'EOF'
["new", "ticket", "--title", "Add retry backoff"]
["link", "$0", "blocks", "T-1"]
EOF
```

## Performance

Measured 2026-12-25 on an Apple M2 Max (12 cores, 32 GB), macOS 27.2.1, Rust 1.100.1, release build. A time is one whole `rt --json` process, from start to exit, with the database already in the OS cache. Other builds ran on the machine for part of the time, so treat differences of a few milliseconds as noise; the 100k × 10 `rebuild` varied from 20 to 36 s between runs.

Median milliseconds. Columns are entries × events per entry (about 1.75 in the "× 1" columns, which include some links and comments).

| Command | 1k × 1 | 1k × 10 | 1k × 100 | 10k × 1 | 10k × 10 | 10k × 100 | 100k × 1 | 100k × 10 |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `get` | 4.5 | 4.4 | 4.3 | 4.2 | 4.2 | 4.5 | 4.4 | 5.6 |
| `get --context 1` | 4.5 | 4.5 | 4.3 | 4.7 | 4.3 | 4.5 | 4.6 | 6.1 |
| `list` (type, state, field) | 5.8 | 5.5 | 6.6 | 11 | 13 | 38 | 76 | 136 |
| `list --view workable` (guards) | 7.5 | 8.7 | 15 | 30 | 52 | 136 | 320 | 673 |
| `new` | 7.8 | 5.3 | 5.1 | 6.5 | 7.6 | 7.3 | 19 | 20 |
| `edit` | 7.8 | 5.4 | 5.4 | 5.4 | 6.7 | 6.5 | 5.5 | 6.6 |
| `move` | 7.9 | 5.7 | 5.4 | 5.3 | 6.6 | 6.5 | 5.7 | 6.9 |
| `search` full text, rare word | 5.3 | 4.5 | 4.8 | 5.2 | 4.9 | 5.4 | 8.6 | 10 |
| `search` full text, common word | 6.2 | 5.7 | 5.9 | 17 | 17 | 18 | 139 | 150 |
| `search` vector | 10 | 8.7 | 9.0 | 28 | 28 | 30 | 283 | 321 |
| `log <id>` | 4.7 | 4.2 | 4.8 | 4.1 | 4.2 | 5.0 | 4.2 | 4.6 |
| `log` (everything) | 14 | 21 | 147 | 51 | 168 | 1478 | 452 | 1701 |
| `rebuild` | 74 | 81 | 254 | 626 | 842 | 2567 | 7272 | 22704 |
| `compact --vacuum` | 63 | 131 | 1053 | 591 | 1286 | 13590 | 6377 | 16359 |
| File size, MB | 6.4 | 10.5 | 56.5 | 62.5 | 105.6 | 567.2 | 634.5 | 1062.8 |
| File size after compaction, MB | 6.4 | 8.0 | 23.4 | 62.4 | 80.1 | 231.4 | 630.9 | 803.1 |

- **Single entries stay fast.** `get`, `edit`, `move` and `log <id>` use indexes, so size and history barely matter.
- **`list` and views grow with the matches.** Every entry of the requested type and state is read and parsed, then `--where` is applied. A list without type or state reads everything, and a guarded view also reads each candidate's linked entries.
- **`log` without an ID, `compact` and `rebuild` grow with total history.** They load every event into memory. `compact --vacuum` also rewrites the whole file.
- **Common words make full-text search slower**, because every match is ranked before the best 10 are returned.
- **Vector search compares the query with every stored vector.** There is no vector index.
- **`new` slows down slightly** at 100k because finding the next ID scans the existing ones.
- **Compaction only helps if there is history.** It shrinks files with many events per entry, and does next to nothing at about 1.

The data is synthetic: 80% tickets, 10% inbox items, 10% documents, with bodies of 30–150 words (documents 300–900), links and comments. Only documents have vectors (random, 768 dimensions: about 360, 3,600 and 36,000 of them), and the query vector comes from `cat`, so the time your embedding provider takes is not included. 100k × 100 is left out: ten million events make a file of several GB, and `compact` would hold all of them in memory.

To reproduce (a few minutes on the machine above; everything goes into temporary directories):

```sh
cargo build --release && cargo run --release --example bench
cargo build --release && cargo run --release --example bench -- 10000x10   # one size
```

The script also prints p95, usually close to the median.
