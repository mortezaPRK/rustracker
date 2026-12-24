#![allow(dead_code)]

use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};

use rustracker::{db, event::Payload};
use serde_json::Value;
use tempfile::TempDir;

/// A temp home directory holding the example config and its database.
pub struct Env {
    pub dir: TempDir,
}

impl Env {
    pub fn new() -> Self {
        let env = Env {
            dir: tempfile::tempdir().unwrap(),
        };
        env.ok(&["init"]);
        env
    }

    pub fn config(&self) -> PathBuf {
        self.dir.path().join(".config/rustracker/config.yaml")
    }

    pub fn db(&self) -> PathBuf {
        self.dir.path().join(".local/share/rustracker/tracker.db")
    }

    /// Replace text in the global config.
    pub fn edit_config(&self, from: &str, to: &str) {
        let text = std::fs::read_to_string(self.config()).unwrap();
        assert!(text.contains(from), "{from}");
        std::fs::write(self.config(), text.replacen(from, to, 1)).unwrap();
    }

    /// Append an event directly, for tests that should not depend on other commands.
    pub fn append(&self, id: &str, payload: Payload) -> i64 {
        let mut conn = db::open(&self.db()).unwrap();
        let tx = conn.transaction().unwrap();
        let seq = db::append(&tx, "tester", Some(id), payload).unwrap();
        tx.commit().unwrap();
        seq
    }

    /// Run `rt` with stdin; returns (success, stdout, stderr).
    pub fn run(&self, args: &[&str], stdin: &str) -> (bool, String, String) {
        let mut child = Command::new(env!("CARGO_BIN_EXE_rt"))
            .args(args)
            .current_dir(self.dir.path())
            .env("HOME", self.dir.path())
            .env_remove("RUSTRACKER_CONFIG")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        // The command may exit without reading its stdin.
        let _ = child.stdin.take().unwrap().write_all(stdin.as_bytes());
        let out = child.wait_with_output().unwrap();
        (
            out.status.success(),
            String::from_utf8(out.stdout).unwrap(),
            String::from_utf8(out.stderr).unwrap(),
        )
    }

    /// Add the entity's current `--version` to the arguments of `edit` or `move`.
    pub fn current<'a>(&self, args: &[&'a str]) -> Vec<&'a str> {
        let (_, stdout, _) = self.run(&["get", args[1], "--json"], "");
        let entity: Value = serde_json::from_str(&stdout).unwrap_or_default();
        let version = entity["version"].as_i64().unwrap_or(0).to_string();
        [args, &["--version", version.leak()]].concat()
    }

    /// Expect success; returns stdout.
    pub fn ok(&self, args: &[&str]) -> String {
        let (success, stdout, stderr) = self.run(args, "");
        assert!(success, "{args:?}: {stderr}");
        stdout
    }

    /// Expect success with `--json`; returns the parsed stdout.
    pub fn json(&self, args: &[&str]) -> Value {
        serde_json::from_str(&self.ok(&[args, &["--json"]].concat())).unwrap()
    }

    /// Expect failure; returns stderr.
    pub fn fail(&self, args: &[&str]) -> String {
        let (success, stdout, stderr) = self.run(args, "");
        assert!(!success, "{args:?} succeeded: {stdout}");
        stderr
    }
}
