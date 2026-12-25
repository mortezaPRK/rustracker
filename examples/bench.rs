//! End-to-end benchmark of the release `rt` binary on seeded temporary databases.
//!
//! ```sh
//! cargo build --release && cargo run --release --example bench
//! cargo build --release && cargo run --release --example bench -- 1000x10 10000x1   # some sizes
//! ```
//!
//! Set `RT_BIN` to measure another binary. Everything is written to a temporary directory.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, params};
use rustracker::config::{self, Config};
use rustracker::event::{Event, Link, Payload};
use rustracker::{db, schema};
use serde_json::json;
use ulid::Ulid;

/// Entries x average events per entry. 100k x 100 (10M events, several GB) is left out.
const SIZES: [(usize, usize); 8] = [
    (1_000, 1),
    (1_000, 10),
    (1_000, 100),
    (10_000, 1),
    (10_000, 10),
    (10_000, 100),
    (100_000, 1),
    (100_000, 10),
];
const DIMENSIONS: usize = 768;
/// Runs per command; slow ones stop early, after `MIN_RUNS` and `BUDGET`.
const RUNS: usize = 30;
const MIN_RUNS: usize = 3;
const BUDGET: Duration = Duration::from_secs(5);
const RARE: usize = 1500;
const COMMON: usize = 8;
const WORDS: usize = 2000;

/// Xorshift, so that every run seeds the same data.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }

    fn between(&mut self, low: usize, high: usize) -> usize {
        low + self.below(high - low)
    }

    fn unit(&mut self) -> f64 {
        (self.next() >> 11) as f64 / (1u64 << 53) as f64
    }

    /// Words follow a Zipf-like distribution: low numbers are far more common.
    fn text(&mut self, words: usize) -> String {
        let mut out = String::new();
        for i in 0..words {
            out += match i {
                0 => "",
                _ if i % 60 == 0 => ".\n\n",
                _ => " ",
            };
            out += &word((WORDS as f64).powf(self.unit()) as usize - 1);
        }
        out
    }
}

fn word(mut n: usize) -> String {
    const SYLLABLES: [&str; 16] = [
        "ka", "lo", "mi", "nu", "pe", "ra", "si", "to", "ve", "zu", "ba", "de", "fi", "go", "hu",
        "ja",
    ];
    let mut out = String::new();
    for _ in 0..3 {
        out += SYLLABLES[n % 16];
        n /= 16;
    }
    out
}

struct Entry {
    id: String,
    type_name: &'static str,
}

/// 80% tickets, 10% inbox items, 10% documents.
fn entries(count: usize) -> Vec<Entry> {
    let mut numbers = [0; 4];
    (0..count)
        .map(|i| {
            let (kind, type_name, prefix) = match i % 20 {
                0..16 => (0, "ticket", "T"),
                16 | 17 => (1, "inbox", "INB"),
                18 => (2, "adr", "ADR"),
                _ => (3, "rfc", "RFC"),
            };
            numbers[kind] += 1;
            Entry {
                id: format!("{prefix}-{}", numbers[kind]),
                type_name,
            }
        })
        .collect()
}

fn body(rng: &mut Rng, type_name: &str) -> String {
    let words = match type_name {
        "adr" | "rfc" => rng.between(300, 900),
        _ => rng.between(30, 150),
    };
    rng.text(words)
}

fn ticket_state(rng: &mut Rng) -> String {
    match rng.below(100) {
        0..55 => "done",
        55..75 => "ready/can_be_worked_on",
        75..85 => "ready/needs_decision",
        85..95 => "ready/blocked",
        _ => "in_progress",
    }
    .to_string()
}

fn state(rng: &mut Rng, type_name: &str) -> Option<String> {
    match type_name {
        "ticket" => Some(ticket_state(rng)),
        "adr" | "rfc" => Some(["draft", "accepted"][rng.below(2)].to_string()),
        _ => None,
    }
}

/// A link to an earlier entry that the example config allows.
fn link(rng: &mut Rng, entries: &[Entry], i: usize) -> Option<Payload> {
    if i == 0 {
        return None;
    }
    let target = &entries[rng.below(i)];
    let blocks = entries[i].type_name == "ticket" && target.type_name == "ticket";
    let rel = match blocks && rng.below(2) == 0 {
        true => "blocks",
        false => "relates_to",
    };
    Some(Payload::LinkAdded(Link {
        rel: rel.to_string(),
        dst: target.id.clone(),
    }))
}

fn comment(rng: &mut Rng) -> Payload {
    let words = rng.between(5, 40);
    Payload::CommentAdded {
        text: rng.text(words),
    }
}

fn priority(rng: &mut Rng) -> &'static str {
    ["low", "med", "high"][rng.below(3)]
}

fn created(rng: &mut Rng, entry: &Entry, i: usize) -> Payload {
    let fields = match entry.type_name {
        "ticket" => {
            json!({ "priority": priority(rng), "tags": [word(rng.below(20))] })
        }
        "inbox" => json!({ "archived": rng.below(2) == 0 }),
        _ => json!({}),
    };
    Payload::EntityCreated {
        type_name: entry.type_name.to_string(),
        title: format!("{} {i}", rng.text(6)),
        fields: fields.as_object().cloned().unwrap_or_default(),
        body: body(rng, entry.type_name),
        state: state(rng, entry.type_name),
        created_at: None,
    }
}

/// A later event: comments, field patches, state changes and some body rewrites.
fn change(rng: &mut Rng, entry: &Entry) -> Payload {
    match rng.below(100) {
        0..30 => comment(rng),
        30..55 if entry.type_name == "ticket" => {
            let fields = json!({ "priority": priority(rng) });
            Payload::FieldsPatched {
                fields: fields.as_object().cloned().unwrap_or_default(),
            }
        }
        55..80 if entry.type_name != "inbox" => Payload::StateTransitioned {
            from: None,
            to: state(rng, entry.type_name).unwrap_or_default(),
        },
        80..95 => Payload::BodyUpdated {
            body: body(rng, entry.type_name),
        },
        95.. => Payload::TitleUpdated { title: rng.text(6) },
        _ => comment(rng),
    }
}

/// Write the events in one transaction, interleaved like a history that grew over time,
/// then let `rebuild` project them.
fn seed(path: &Path, config: &Config, count: usize, per_entry: usize) -> Result<()> {
    let mut rng = Rng(0x2545_f491_4f6c_dd1d);
    let entries = entries(count);
    let mut conn = db::open(path)?;
    schema::sync(&mut conn, config, "bench", true, false)?;
    let tx = conn.transaction()?;
    let mut time = 1_750_000_000;
    let mut add = |id: &str, payload: Payload| -> Result<()> {
        time += 1;
        let event = Event {
            seq: 0,
            event_id: Ulid::generate().to_string(),
            entity_id: Some(id.to_string()),
            actor: "bench".to_string(),
            ts: format!("{:.3}", jiff::Timestamp::from_second(time)?),
            payload,
        };
        db::insert_event(&tx, None, &event).map(drop)
    };
    for round in 0..per_entry {
        for (i, entry) in entries.iter().enumerate() {
            let payload = match round {
                0 => Some(created(&mut rng, entry, i)),
                1 => link(&mut rng, &entries, i),
                _ => Some(change(&mut rng, entry)),
            };
            if let Some(payload) = payload {
                add(&entry.id, payload)?;
            }
        }
    }
    // With one event per entry, still give some of them links and comments.
    if per_entry == 1 {
        for (i, entry) in entries.iter().enumerate() {
            if i % 2 == 1
                && let Some(payload) = link(&mut rng, &entries, i)
            {
                add(&entry.id, payload)?;
            }
            if i % 4 == 0 {
                add(&entry.id, comment(&mut rng))?;
            }
        }
    }
    tx.commit()?;
    let tx = conn.transaction()?;
    db::rebuild(&tx)?;
    tx.commit()?;
    Ok(())
}

fn floats(rng: &mut Rng) -> Vec<f32> {
    (0..DIMENSIONS).map(|_| rng.unit() as f32 - 0.5).collect()
}

/// Random vectors for every chunk of the types with `embed: true`.
fn seed_vectors(path: &Path, query: &Path) -> Result<usize> {
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    std::fs::write(query, serde_json::to_string(&floats(&mut rng))?)?;
    let mut conn = Connection::open(path)?;
    let tx = conn.transaction()?;
    let hashes: Vec<String> = tx
        .prepare(
            "SELECT DISTINCT c.hash FROM chunks c JOIN entities e ON e.id = c.entity_id
             WHERE e.type IN ('adr', 'rfc')",
        )?
        .query_map([], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    for hash in &hashes {
        let blob: Vec<u8> = floats(&mut rng)
            .iter()
            .flat_map(|x| x.to_le_bytes())
            .collect();
        tx.execute(
            "INSERT INTO vectors (model, hash, vector) VALUES ('bench', ?1, ?2)",
            params![hash, blob],
        )?;
    }
    tx.commit()?;
    Ok(hashes.len())
}

struct Bench {
    binary: PathBuf,
    dir: PathBuf,
}

impl Bench {
    /// Wall time of one `rt` process.
    fn time(&self, db: &Path, args: &[String]) -> Result<Duration> {
        let mut command = Command::new(&self.binary);
        command
            .current_dir(&self.dir)
            .env("HOME", &self.dir)
            .arg("--config")
            .arg(self.dir.join("config.yaml"))
            .arg("--db")
            .arg(db)
            .args(args)
            .stdout(Stdio::null());
        let start = Instant::now();
        let out = command.output().context("cannot run rt")?;
        let time = start.elapsed();
        ensure!(
            out.status.success(),
            "rt {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        Ok(time)
    }

    /// Median and p95 in milliseconds. `args` prepares each run and is not timed.
    fn measure(
        &self,
        db: &Path,
        mut args: impl FnMut(usize) -> Result<Vec<String>>,
    ) -> Result<(f64, f64)> {
        let mut times = Vec::new();
        let start = Instant::now();
        while times.len() < RUNS && (times.len() < MIN_RUNS || start.elapsed() < BUDGET) {
            times.push(self.time(db, &args(times.len())?)?);
        }
        times.sort();
        let ms = |i: usize| times[i].as_secs_f64() * 1000.0;
        let median = (ms((times.len() - 1) / 2) + ms(times.len() / 2)) / 2.0;
        Ok((median, ms((times.len() * 95).div_ceil(100) - 1)))
    }
}

fn strings(args: &[&str]) -> Vec<String> {
    args.iter().map(|a| a.to_string()).collect()
}

/// The current version, read with the database closed again before `rt` runs.
fn version(path: &Path, id: &str) -> Result<(String, Option<String>)> {
    let entity = db::load(&db::open(path)?, id)?;
    Ok((entity.version.to_string(), entity.state))
}

/// Database size in MB, including the write-ahead log.
fn size(path: &Path) -> f64 {
    let wal = path.with_extension("db-wal");
    let bytes: u64 = [path, &wal]
        .iter()
        .filter_map(|p| Some(std::fs::metadata(p).ok()?.len()))
        .sum();
    bytes as f64 / 1e6
}

/// Run every measurement for one size. Returns `(row, cell)` pairs.
fn run(count: usize, per_entry: usize) -> Result<Vec<(&'static str, String)>> {
    let dir = tempfile::tempdir()?;
    let dir = dir.path().canonicalize()?;
    let binary = match std::env::var_os("RT_BIN") {
        Some(path) => std::path::absolute(path)?,
        // This program is target/release/examples/bench.
        None => std::env::current_exe()?.with_file_name("../rt"),
    };
    let (_, schema_keys) = config::EXAMPLE
        .split_once("\nrelations:")
        .context("the example config has no relations")?;
    let query = dir.join("query.json");
    let config_path = dir.join("config.yaml");
    std::fs::write(
        &config_path,
        format!(
            "db: unused.db\nactor: bench\ninline_refs: relates_to\n\
             embeddings: {{ provider: command, command: [cat, {}], model: bench }}\n\
             relations:{schema_keys}",
            json!(query)
        ),
    )?;
    // A local `rustracker.yaml` is found from the current directory. Load from where `rt` will run,
    // so that both see the same config.
    let cwd = std::env::current_dir()?;
    std::env::set_current_dir(&dir)?;
    let config = config::load(Some(&config_path));
    std::env::set_current_dir(cwd)?;
    let config = config?;

    let bench = Bench {
        binary,
        dir: dir.clone(),
    };
    let path = dir.join("tracker.db");
    let start = Instant::now();
    seed(&path, &config, count, per_entry)?;
    let events: i64 =
        Connection::open(&path)?.query_row("SELECT COUNT(*) FROM events", [], |r| r.get(0))?;
    eprintln!(
        "{count} x {per_entry}: seeded {events} events in {:.1?}",
        start.elapsed()
    );
    let mut rows = vec![("events", events.to_string())];
    let mut add = |name, (median, p95): (f64, f64)| {
        let cell = format!("{} / {}", ms(median), ms(p95));
        eprintln!("  {name}: {cell} ms");
        rows.push((name, cell));
    };

    // Compaction is destructive, so each run gets a fresh copy.
    let copy = dir.join("compact.db");
    let compacted = bench.measure(&copy, |_| {
        std::fs::copy(&path, &copy)?;
        Ok(strings(&["compact", "--vacuum", "--json"]))
    })?;
    let sizes = (size(&path), size(&copy));
    add("compact --vacuum", compacted);
    let chunks = seed_vectors(&path, &query)?;

    let mut rng = Rng(42);
    let entries = entries(count);
    let tickets: Vec<&str> = entries
        .iter()
        .filter(|e| e.type_name == "ticket")
        .map(|e| e.id.as_str())
        .collect();
    let mut random = || tickets[rng.below(tickets.len())].to_string();
    let rare = word(RARE);
    let common = word(COMMON);

    let read = |args: &[&str]| bench.measure(&path, |_| Ok(strings(args)));
    add(
        "get",
        bench.measure(&path, |_| Ok(strings(&["get", &random(), "--json"])))?,
    );
    add(
        "get --context 1",
        bench.measure(&path, |_| {
            Ok(strings(&["get", &random(), "--context", "1", "--json"]))
        })?,
    );
    add(
        "list (type, state, field)",
        read(&[
            "list",
            "--type",
            "ticket",
            "--state",
            "ready/blocked",
            "--where",
            "priority=high",
            "--json",
        ])?,
    );
    add(
        "list --view workable (guards)",
        read(&["list", "--view", "workable", "--json"])?,
    );
    add(
        "search fts, rare word",
        read(&["search", &rare, "--mode", "fts", "--json"])?,
    );
    add(
        "search fts, common word",
        read(&["search", &common, "--mode", "fts", "--json"])?,
    );
    add(
        "search vec",
        read(&["search", &rare, "--mode", "vec", "--json"])?,
    );
    add(
        "log <id>",
        bench.measure(&path, |_| Ok(strings(&["log", &random(), "--json"])))?,
    );
    add("log (everything)", read(&["log", "--json"])?);
    add(
        "new",
        bench.measure(&path, |i| {
            let title = format!("Benchmark {i}");
            let body = Rng(i as u64 + 1).text(80);
            Ok(strings(&[
                "new", "ticket", "--title", &title, "--body", &body, "--json",
            ]))
        })?,
    );
    add(
        "edit",
        bench.measure(&path, |i| {
            let id = random();
            let (version, _) = version(&path, &id)?;
            let title = format!("Retitled {i}");
            Ok(strings(&[
                "edit",
                &id,
                "--version",
                &version,
                "--title",
                &title,
                "--json",
            ]))
        })?,
    );
    // Alternate one ticket between two substates, which is always allowed.
    let id = random();
    add(
        "move",
        bench.measure(&path, |_| {
            let (version, state) = version(&path, &id)?;
            let to = match state.as_deref() {
                Some("ready/blocked") => "ready/needs_decision",
                Some(s) if s.starts_with("ready/") => "ready/blocked",
                Some("done") => "ready/can_be_worked_on",
                _ => "ready/blocked",
            };
            Ok(strings(&["move", &id, to, "--version", &version, "--json"]))
        })?,
    );
    add("rebuild", read(&["rebuild", "--json"])?);

    rows.push(("vectors searched", chunks.to_string()));
    rows.push(("DB size, MB", format!("{:.1}", sizes.0)));
    rows.push(("after compact --vacuum, MB", format!("{:.1}", sizes.1)));
    Ok(rows)
}

fn ms(value: f64) -> String {
    match value {
        v if v < 10.0 => format!("{v:.1}"),
        v => format!("{v:.0}"),
    }
}

fn main() -> Result<()> {
    let mut sizes = Vec::new();
    for arg in std::env::args().skip(1) {
        let (count, per_entry) = arg.split_once('x').context("expected ENTRIESxEVENTS")?;
        let (count, per_entry): (usize, usize) = (count.parse()?, per_entry.parse()?);
        // Entries 19 on are the first to include both kinds of document, which have the vectors.
        ensure!(
            count >= 19 && per_entry >= 1,
            "{arg}: need at least 19 entries and 1 event per entry"
        );
        sizes.push((count, per_entry));
    }
    if sizes.is_empty() {
        sizes = SIZES.to_vec();
    }

    let columns: Vec<_> = sizes
        .iter()
        .map(|&(count, per_entry)| Ok((count, per_entry, run(count, per_entry)?)))
        .collect::<Result<_>>()?;

    let mut table = "| ms: median / p95 |".to_string();
    for (count, per_entry, _) in &columns {
        write!(table, " {count} x {per_entry} |")?;
    }
    writeln!(table, "\n|---|{}", "---:|".repeat(columns.len()))?;
    for (i, (name, _)) in columns[0].2.iter().enumerate() {
        write!(table, "| {name} |")?;
        for (_, _, rows) in &columns {
            write!(table, " {} |", rows[i].1)?;
        }
        writeln!(table)?;
    }
    println!("{table}");
    Ok(())
}
