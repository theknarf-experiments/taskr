//! `taskr board --dump`: the board TUI's frame as text, from the real binary, with the store
//! opened directly and through a running `taskr serve` (as its sync peer).

use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::process::{Child, Command as StdCommand, Stdio};
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::time::{Duration, Instant};

use assert_cmd::Command;
use serde_json::Value;
use tempfile::TempDir;

const TIMEOUT: Duration = Duration::from_secs(60);

struct Env {
    dir: TempDir,
}

impl Env {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("config.toml"),
            "name = \"tester\"\n[iroh]\nrelay = \"disabled\"\n",
        )
        .unwrap();
        Self { dir }
    }

    fn envs(&self, cmd: &mut StdCommand) {
        cmd.env("TASKR_DATA_DIR", self.dir.path().join("data"))
            .env("TASKR_CONFIG", self.dir.path().join("config.toml"))
            .env("NO_COLOR", "1")
            .env_remove("TASKR_PROJECT")
            .env_remove("TASKR_AS")
            .env_remove("TASKR_LOG");
    }

    fn cmd(&self) -> Command {
        let mut std = StdCommand::new(assert_cmd::cargo::cargo_bin!("taskr"));
        self.envs(&mut std);
        let mut cmd = Command::from_std(std);
        cmd.timeout(TIMEOUT * 2);
        cmd
    }

    fn ok(&self, args: &[&str]) -> Value {
        let out = self.cmd().arg("--json").args(args).output().unwrap();
        assert!(
            out.status.success(),
            "taskr {args:?} failed:\n{}\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice(&out.stdout).unwrap()
    }

    fn project(&self) -> String {
        self.ok(&["project", "new", "Demo", "--key", "TSK"])["url"]
            .as_str()
            .unwrap()
            .to_owned()
    }

    fn add(&self, p: &str, args: &[&str]) -> String {
        let mut all = vec!["-p", p, "add"];
        all.extend(args);
        self.ok(&all)["id"].as_str().unwrap().to_owned()
    }

    /// `taskr -p <p> board --dump …`'s stdout; it must succeed.
    fn dump(&self, p: &str, args: &[&str]) -> String {
        let out = self
            .cmd()
            .args([
                "-p", p, "board", "--dump", "--width", "100", "--height", "16",
            ])
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "board --dump failed:\n{}\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    }

    fn serve(&self) -> Serve {
        let mut cmd = StdCommand::new(assert_cmd::cargo::cargo_bin!("taskr"));
        self.envs(&mut cmd);
        cmd.args(["--json", "serve", "--no-iroh", "--no-veilid"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
        let mut child = cmd.spawn().unwrap();
        let stdout = child.stdout.take().unwrap();
        let (tx, lines) = channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        let serve = Serve { child, lines };
        serve.wait_ready();
        serve
    }
}

struct Serve {
    child: Child,
    lines: Receiver<String>,
}

impl Serve {
    fn wait_ready(&self) {
        let deadline = Instant::now() + TIMEOUT;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match self.lines.recv_timeout(left) {
                Ok(line) if line.contains("\"ready\"") => return,
                Ok(_) => {}
                Err(RecvTimeoutError::Timeout) => panic!("serve: not ready in time"),
                Err(RecvTimeoutError::Disconnected) => panic!("serve exited"),
            }
        }
    }
}

impl Drop for Serve {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn data_dir_of(env: &Env) -> PathBuf {
    env.dir.path().join("data")
}

#[test]
fn board_dump_renders_the_workflow_board() {
    let env = Env::new();
    let p = env.project();
    let a = env.add(
        &p,
        &["Write the parser", "--priority", "5", "--tag", "backend"],
    );
    let b = env.add(&p, &["Ship it"]);
    env.ok(&["-p", &p, "start", &b]);

    let text = env.dump(&p, &[]);
    assert!(text.contains("Demo · Workflow"), "{text}");
    assert!(text.contains("Todo (1)"), "{text}");
    assert!(text.contains("Doing (1)"), "{text}");
    assert!(text.contains("Done (0)"), "{text}");
    assert!(text.contains(&format!("{a} Write the parser")), "{text}");
    assert!(text.contains("p5 #backend"), "{text}");
    let line = text
        .lines()
        .find(|l| l.contains("Write the parser"))
        .unwrap();
    assert!(line.contains("Ship it"), "lanes side by side: {line}");
    assert_eq!(text.lines().count(), 16);

    // A board made with `board new` has no components yet: it shows the workflow too, and
    // can be chosen by name.
    env.ok(&["-p", &p, "board", "new", "Sprint"]);
    let text = env.dump(&p, &["sprint"]);
    assert!(text.contains("Demo · Sprint"), "{text}");
    assert!(text.contains("Todo (1)"), "{text}");
    // The management subcommands still work.
    let list = env.ok(&["-p", &p, "board", "list"]);
    assert_eq!(list["boards"][0]["name"], "Sprint");

    let out = env
        .cmd()
        .args(["-p", &p, "board", "--dump", "nope"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stderr).contains("no board `nope`"));
}

#[test]
fn board_dump_joins_a_running_serve() {
    let env = Env::new();
    let p = env.project();
    let _serve = env.serve();
    assert!(data_dir_of(&env).exists());
    // Written through the relay while serve owns the store…
    env.add(&p, &["Through serve", "--priority", "3"]);
    // …and the board, which can't open the store, joins serve as a peer and sees it.
    let text = env.dump(&p, &[]);
    assert!(text.contains("(via taskr serve)"), "{text}");
    assert!(text.contains("Through serve"), "{text}");
    assert!(text.contains("Todo (1)"), "{text}");
}
