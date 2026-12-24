# rustracker

A local tracker and docs store for solo developers and their AI agents. `rt` keeps tickets, documents, links, comments, and history in one SQLite file. YAML defines entity types, fields, workflows, and views. Search works offline with full-text search; embeddings are optional.

## Install

Download the latest [release](https://github.com/mortezaPRK/rustracker/releases) for Linux (`x86_64-unknown-linux-musl`, `aarch64-unknown-linux-musl`) or macOS (`aarch64-apple-darwin`, `x86_64-apple-darwin`):

```sh
target=aarch64-apple-darwin
url=https://github.com/mortezaPRK/rustracker/releases/latest/download
curl -fsSLO "$url/rt-$target.tar.gz" -O "$url/SHA256SUMS"
grep "rt-$target.tar.gz" SHA256SUMS | shasum -a 256 -c -
tar -xzf "rt-$target.tar.gz" rt
mkdir -p ~/.local/bin && mv rt ~/.local/bin/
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
