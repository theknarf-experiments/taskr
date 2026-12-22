//! End-to-end tests of the networked commands: `serve` (and its relay), `peer`, `sync`,
//! `clone` and `whoami`, with real `taskr` processes, each store in its own directory.
//!
//! Nothing here touches the internet: Iroh runs with relays disabled on loopback, and Veilid
//! stays off (it needs the real network; its transport is tested in taskr-sync on the mock).

use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::process::{Child, Command as StdCommand, Stdio};
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::time::{Duration, Instant};

use assert_cmd::Command;
use serde_json::Value;
use tempfile::TempDir;

/// Generous: CI machines are slow, and nothing here should take long when it works.
const TIMEOUT: Duration = Duration::from_secs(60);

fn taskr_bin() -> PathBuf {
    assert_cmd::cargo::cargo_bin!("taskr").to_path_buf()
}

/// A private store, config and peers file.
struct Env {
    dir: TempDir,
}

impl Env {
    fn new(name: &str) -> Self {
        Self::with_config(name, "")
    }

    fn with_config(name: &str, extra: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let config = format!("name = \"{name}\"\n{extra}\n[iroh]\nrelay = \"disabled\"\n");
        std::fs::write(dir.path().join("config.toml"), config).unwrap();
        Self { dir }
    }

    fn data_dir(&self) -> PathBuf {
        self.dir.path().join("data")
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn envs(&self, cmd: &mut StdCommand) {
        cmd.env("TASKR_DATA_DIR", self.data_dir())
            .env("TASKR_CONFIG", self.path("config.toml"))
            .env("NO_COLOR", "1")
            .env_remove("TASKR_PROJECT")
            .env_remove("TASKR_AS")
            .env_remove("TASKR_LOG");
    }

    fn cmd(&self) -> Command {
        let mut std = StdCommand::new(taskr_bin());
        self.envs(&mut std);
        let mut cmd = Command::from_std(std);
        cmd.timeout(TIMEOUT * 2);
        cmd
    }

    /// `taskr --json args…`, which must succeed; its JSON output.
    fn ok(&self, args: &[&str]) -> Value {
        let out = self.cmd().arg("--json").args(args).output().unwrap();
        assert!(
            out.status.success(),
            "taskr {args:?} failed ({:?}):\n{}\n{}",
            out.status,
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        parse_one(&out.stdout)
    }

    /// `taskr --json args…`, which must fail with `code`; its `error` object.
    fn err(&self, args: &[&str], code: i32) -> Value {
        let out = self.cmd().arg("--json").args(args).output().unwrap();
        assert_eq!(
            out.status.code(),
            Some(code),
            "taskr {args:?}:\n{}\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        parse_one(&out.stdout)["error"].clone()
    }

    /// A new project; its URL.
    fn project(&self, name: &str, key: &str) -> String {
        self.ok(&["project", "new", name, "--key", key])["url"]
            .as_str()
            .unwrap()
            .to_owned()
    }

    fn add(&self, project: &str, title: &str) -> String {
        self.ok(&["-p", project, "add", title])["id"]
            .as_str()
            .unwrap()
            .to_owned()
    }

    /// The titles of the project's open tasks.
    fn titles(&self, project: &str) -> Vec<String> {
        let mut titles: Vec<String> = self.ok(&["-p", project, "list"])["tasks"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["title"].as_str().unwrap().to_owned())
            .collect();
        titles.sort();
        titles
    }

    /// Starts `taskr serve --json args…` and waits for its ready line.
    fn serve(&self, args: &[&str]) -> Serve {
        self.serve_with_stderr(args, Stdio::inherit())
    }

    /// [`Env::serve`] with its stderr (warnings and logs) going to `stderr`.
    fn serve_with_stderr(&self, args: &[&str], stderr: Stdio) -> Serve {
        let mut cmd = StdCommand::new(taskr_bin());
        self.envs(&mut cmd);
        cmd.args(["--json", "serve"])
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(stderr);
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
        let mut serve = Serve {
            child: Some(child),
            lines,
            ready: Value::Null,
        };
        serve.ready = serve.wait_event("ready");
        serve
    }
}

fn parse_one(out: &[u8]) -> Value {
    let text = String::from_utf8_lossy(out);
    serde_json::from_str(text.trim())
        .unwrap_or_else(|e| panic!("not one JSON value ({e}):\n{text}"))
}

/// A running `taskr serve`, stopped with SIGTERM on drop.
struct Serve {
    child: Option<Child>,
    lines: Receiver<String>,
    ready: Value,
}

impl Serve {
    /// Waits for the next event line of kind `event`, skipping others.
    fn wait_event(&mut self, event: &str) -> Value {
        let deadline = Instant::now() + TIMEOUT;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match self.lines.recv_timeout(left) {
                Ok(line) => {
                    let v: Value = serde_json::from_str(&line)
                        .unwrap_or_else(|e| panic!("serve printed a non-JSON line ({e}): {line}"));
                    if v["event"] == event {
                        return v;
                    }
                }
                Err(RecvTimeoutError::Timeout) => panic!("serve: no `{event}` event in time"),
                Err(RecvTimeoutError::Disconnected) => panic!("serve exited before `{event}`"),
            }
        }
    }

    fn field(&self, key: &str) -> String {
        self.ready[key]
            .as_str()
            .unwrap_or_else(|| panic!("no {key} in {}", self.ready))
            .to_owned()
    }

    /// Stops it with SIGTERM; returns its exit status.
    fn stop(&mut self) -> std::process::ExitStatus {
        let mut child = self.child.take().expect("running");
        let _ = StdCommand::new("kill")
            .args(["-TERM", &child.id().to_string()])
            .status();
        let deadline = Instant::now() + TIMEOUT;
        loop {
            if let Some(status) = child.try_wait().unwrap() {
                return status;
            }
            if Instant::now() > deadline {
                let _ = child.kill();
                panic!("serve did not stop on SIGTERM");
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for Serve {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// Retries `f` until it returns `Some`, or panics after [`TIMEOUT`].
fn eventually<T>(what: &str, mut f: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + TIMEOUT;
    loop {
        if let Some(v) = f() {
            return v;
        }
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn serve_relays_other_invocations() {
    let env = Env::new("alice");
    let project = env.project("Relay", "REL");
    let mut serve = env.serve(&["--no-iroh", "--no-veilid"]);
    assert_eq!(serve.ready["iroh"], Value::Null);
    let socket = PathBuf::from(serve.field("socket"));
    assert!(socket.exists());

    // Reads and writes go through the server instead of failing on the lock.
    env.add(&project, "Written through serve");
    assert_eq!(env.titles(&project), ["Written through serve"]);
    // The acting name is the client's (`--as`, `TASKR_AS`), not the server's.
    let id = env.add(&project, "Second");
    let started = env.ok(&["--as", "bob", "-p", &project, "start", &id]);
    let last = |t: &Value| t["history"].as_array().unwrap().last().unwrap()["by"].clone();
    assert_eq!(last(&started), "bob");
    assert_eq!(started["assignee"], "bob");
    let out = env
        .cmd()
        .args(["--json", "-p", &project, "start", &id])
        .env("TASKR_AS", "pool")
        .output()
        .unwrap();
    assert!(out.status.success());
    assert_eq!(parse_one(&out.stdout)["assignee"], "pool");
    let out = env
        .cmd()
        .args(["--json", "-p", &project, "done", &id])
        .env("TASKR_AS", "carol")
        .output()
        .unwrap();
    assert!(out.status.success());
    assert_eq!(last(&parse_one(&out.stdout)), "carol");
    // Human output comes back as printed.
    let out = env.cmd().args(["-p", &project, "list"]).output().unwrap();
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).contains("Written through serve"));
    // Errors keep their exit codes and JSON.
    let e = env.err(&["-p", &project, "show", "nope"], 1);
    assert_eq!(e["kind"], "not_found");
    let e = env.err(&["list"], 1);
    assert_eq!(e["kind"], "no_project");

    let me = env.ok(&["whoami"]);
    assert_eq!(me["serve"], true);
    assert_eq!(me["name"], "alice");
    assert_eq!(me["peer_id"], serve.ready["peer_id"]);

    // One server per store.
    let e = env.err(&["serve", "--no-iroh", "--no-veilid"], 3);
    assert_eq!(e["kind"], "already_serving");

    // SIGTERM: a clean exit that removes the socket and unlocks the store.
    let status = serve.stop();
    assert!(status.success(), "{status:?}");
    assert!(!socket.exists());
    assert_eq!(env.titles(&project), ["Written through serve"]);
    let me = env.ok(&["whoami"]);
    assert_eq!(me["serve"], false);
}

/// Checking whether a server runs (`taskr board` does, before joining) connects and hangs up
/// without a hello: the server says nothing about it. (On macOS that used to log `serving a
/// connection failed: Invalid argument`.)
#[test]
fn probes_of_the_socket_are_not_warnings() {
    let env = Env::new("alice");
    let project = env.project("Probe", "PRB");
    let log = env.dir.path().join("serve.log");
    let mut serve = env.serve_with_stderr(
        &["--no-iroh", "--no-veilid"],
        Stdio::from(std::fs::File::create(&log).unwrap()),
    );
    let socket = PathBuf::from(serve.field("socket"));
    for _ in 0..3 {
        drop(std::os::unix::net::UnixStream::connect(&socket).unwrap());
    }
    // Hung up halfway through the hello's length: also just a client going away.
    {
        use std::io::Write;
        let mut s = std::os::unix::net::UnixStream::connect(&socket).unwrap();
        s.write_all(&[0, 0]).unwrap();
    }
    // Still serving.
    env.add(&project, "After the probes");
    assert_eq!(env.titles(&project), ["After the probes"]);
    assert!(serve.stop().success());
    let stderr = std::fs::read_to_string(&log).unwrap();
    assert!(!stderr.contains("WARN"), "serve warned:\n{stderr}");
}

#[test]
fn peers_are_added_listed_and_removed() {
    let env = Env::new("alice");
    assert_eq!(env.ok(&["peer", "list"])["peers"], serde_json::json!([]));
    let id = "ae58ff8833241ac82d6ff7611046ed67b5072d142c588d0063e942d9a75502b6";
    let added = env.ok(&["peer", "add", "laptop", &format!("iroh:{id}")]);
    assert_eq!(added["address"], format!("iroh:{id}"));
    assert_eq!(added["expect"], Value::Null);
    env.ok(&[
        "peer",
        "add",
        "nas",
        "ssh://me@nas:2222/srv/taskr",
        "--expect",
        id,
    ]);
    env.ok(&["peer", "add", "local", "unix:/tmp/taskr-test.sock"]);

    let list = env.ok(&["peer", "list"]);
    let names: Vec<&str> = list["peers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["laptop", "local", "nas"]);
    assert_eq!(list["peers"][2]["expect"], id);
    let text = env.cmd().args(["peer", "list"]).output().unwrap();
    let text = String::from_utf8_lossy(&text.stdout);
    assert!(text.contains("ssh://me@nas:2222/srv/taskr") && text.contains("(first contact)"));
    assert!(env.path("peers.toml").exists());

    assert_eq!(
        env.err(&["peer", "add", "laptop", "unix:/x"], 1)["kind"],
        "peer_exists"
    );
    env.ok(&["peer", "add", "laptop", "unix:/x", "--force"]);
    assert_eq!(
        env.err(&["peer", "add", "bad", "http://x"], 1)["kind"],
        "invalid_address"
    );
    assert_eq!(
        env.err(&["peer", "add", "bad name", "unix:/x"], 1)["kind"],
        "invalid_name"
    );
    assert_eq!(
        env.err(&["peer", "add", "x", "unix:/x", "--expect", "abc"], 1)["kind"],
        "invalid_peer_id"
    );

    env.ok(&["peer", "remove", "laptop"]);
    assert_eq!(
        env.err(&["peer", "remove", "laptop"], 1)["kind"],
        "unknown_peer"
    );
    assert_eq!(
        env.ok(&["peer", "list"])["peers"].as_array().unwrap().len(),
        2
    );

    // Syncing needs reachable peers; an unknown name is neither a peer nor an address.
    assert_eq!(env.err(&["sync", "nobody"], 1)["kind"], "unknown_peer");
    let e = env.err(&["sync", "local", "--timeout", "5"], 1);
    assert_eq!(e["kind"], "sync_failed");
    assert_eq!(e["peers"][0]["status"], "failed");
}

#[test]
fn stores_sync_over_a_unix_socket() {
    let a = Env::new("alice");
    let b = Env::new("bob");
    let project = a.project("Shared", "SHR");
    a.add(&project, "First");
    let sock = a.path("sync.sock");
    let listen = format!("unix:{}", sock.display());
    let serve = a.serve(&["--no-iroh", "--no-veilid", "--listen", &listen]);
    assert_eq!(serve.ready["listen"][0], listen.as_str());
    let a_id = serve.field("peer_id");

    // B has no server: it opens its store, dials A's socket, fetches, and exits.
    b.ok(&["peer", "add", "a", &listen]);
    let e = b.err(
        &[
            "clone",
            "automerge:2j9nUXHMtPWE3THtNtZKHAJHnNBt",
            "--from",
            "a",
        ],
        1,
    );
    assert!(
        ["project_not_found", "invalid_url"].contains(&e["kind"].as_str().unwrap()),
        "{e}"
    );
    let cloned = b.ok(&["clone", &project, "--from", "a"]);
    assert_eq!(cloned["name"], "Shared");
    assert_eq!(cloned["peer_id"], a_id.as_str());
    assert_eq!(b.titles(&project), ["First"]);
    // The key seen on first contact is now expected.
    assert_eq!(b.ok(&["peer", "list"])["peers"][0]["expect"], a_id.as_str());

    // Both ways: A edits through its server, B too, then B syncs.
    a.add(&project, "From A");
    b.add(&project, "From B");
    let synced = b.ok(&["sync"]);
    assert_eq!(synced["peers"][0]["status"], "ok", "{synced}");
    assert_eq!(b.titles(&project), ["First", "From A", "From B"]);
    assert_eq!(a.titles(&project), ["First", "From A", "From B"]);
}

/// `ssh://` peers run `ssh host taskr serve --stdio`; a stand-in `ssh` runs it locally.
#[test]
fn stores_sync_over_stdio_like_ssh() {
    let scripts = tempfile::tempdir().unwrap();
    let fake_ssh = scripts.path().join("fake-ssh");
    // Drops the options and the host, then runs the remote command with this taskr.
    std::fs::write(
        &fake_ssh,
        format!(
            "#!/bin/sh\nwhile [ $# -gt 0 ]; do case \"$1\" in -o|-p) shift 2;; -*) shift;; *) shift; break;; esac; done\nPATH={}:$PATH\nexport PATH\nexec sh -c \"$*\"\n",
            taskr_bin().parent().unwrap().display()
        ),
    )
    .unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&fake_ssh, std::fs::Permissions::from_mode(0o755)).unwrap();

    let remote = Env::new("remote");
    let local = Env::with_config(
        "local",
        &format!("[ssh]\nprogram = \"{}\"\n", fake_ssh.display()),
    );
    let project = local.project("Over ssh", "SSH");
    local.add(&project, "Pushed");
    let remote_dir = remote.data_dir();
    let url = format!(
        "ssh://somebody@example.invalid:2222{}",
        remote_dir.display()
    );
    local.ok(&["peer", "add", "remote", &url]);

    // The remote store has no server: `serve --stdio` opens it for the one connection.
    let synced = local.ok(&["sync", "remote"]);
    assert_eq!(synced["peers"][0]["status"], "ok", "{synced}");
    // The remote's `serve --stdio` exits with the connection, so its store opens again.
    let titles = eventually("the remote store to be free", || {
        let out = remote
            .cmd()
            .args(["--json", "-p", &project, "list"])
            .output()
            .unwrap();
        out.status.success().then(|| parse_one(&out.stdout))
    });
    assert_eq!(titles["tasks"][0]["title"], "Pushed");

    // With a server running on the remote, `serve --stdio` hands the connection to it.
    let mut serve = remote.serve(&["--no-iroh", "--no-veilid"]);
    remote.add(&project, "Remote edit");
    local.ok(&["sync"]);
    assert_eq!(local.titles(&project), ["Pushed", "Remote edit"]);
    assert!(serve.stop().success());
}

#[cfg(feature = "iroh")]
#[test]
fn servers_sync_over_iroh_on_loopback() {
    let iroh_args = [
        "--iroh",
        "--iroh-relay",
        "disabled",
        "--iroh-bind",
        "127.0.0.1:0",
        "--no-veilid",
    ];
    let a = Env::new("alice");
    let b = Env::new("bob");
    let project = a.project("Iroh", "IRH");
    a.add(&project, "Over QUIC");
    let sa = a.serve(&iroh_args);
    let mut sb = b.serve(&iroh_args);
    let a_direct = sa.field("iroh_direct");
    assert!(a_direct.contains("@127.0.0.1:"), "{a_direct}");
    // whoami sees the running endpoint.
    let me = a.ok(&["whoami"]);
    assert_eq!(me["iroh"], sa.ready["iroh"]);
    // Direct addresses can grow (e.g. a mapped public one), but loopback stays.
    let port = a_direct.rsplit_once("127.0.0.1:").unwrap().1;
    assert!(
        me["iroh_direct"]
            .as_str()
            .unwrap()
            .contains(&format!("127.0.0.1:{port}"))
    );

    // B's server keeps the configured peer connected (it re-reads the peers file).
    b.ok(&[
        "peer",
        "add",
        "a",
        &a_direct,
        "--expect",
        &sa.field("peer_id"),
    ]);
    let connected = sb.wait_event("peer_connected");
    assert_eq!(connected["peer_id"], sa.ready["peer_id"]);

    let cloned = b.ok(&["clone", &project, "--from", "a"]);
    assert_eq!(cloned["name"], "Iroh");
    assert_eq!(b.titles(&project), ["Over QUIC"]);

    a.add(&project, "Later");
    let synced = b.ok(&["sync", "a"]);
    assert_eq!(synced["peers"][0]["status"], "ok", "{synced}");
    assert_eq!(b.titles(&project), ["Later", "Over QUIC"]);

    // Without a server, a command starts its own Iroh endpoint for the one sync.
    let c = Env::new("carol");
    let cloned = c.ok(&["clone", &project, "--from", &a_direct]);
    assert_eq!(cloned["peer_id"], sa.ready["peer_id"]);
    assert_eq!(c.titles(&project), ["Later", "Over QUIC"]);
}

#[cfg(feature = "iroh")]
#[test]
fn whoami_without_serve_derives_the_iroh_id() {
    let env = Env::new("alice");
    let me = env.ok(&["whoami"]);
    assert_eq!(me["serve"], false);
    let iroh = me["iroh"].as_str().unwrap();
    assert!(iroh.starts_with("iroh:") && iroh.len() == 5 + 64, "{iroh}");
    // Stable: it is the key in the store.
    assert_eq!(env.ok(&["whoami"])["iroh"], iroh);
    #[cfg(feature = "veilid")]
    assert_eq!(me["veilid_status"], "unknown (serve not running)");
}

/// Claims race across peers (design §8): each claim syncs the task with the peers within reach
/// and re-reads it; concurrent claims resolve to the lowest holder name on every peer, and the
/// loser backs off.
#[test]
fn concurrent_claims_on_two_peers_resolve_the_same_way() {
    let a = Env::new("store-a");
    let b = Env::new("store-b");
    let project = a.project("Shared", "SHR");
    let t1 = a.add(&project, "One");
    let t2 = a.add(&project, "Two");
    let added = |title: &str, priority: &str| {
        a.ok(&["-p", &project, "add", title, "--priority", priority])["id"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let t3 = added("Three", "9");
    let t4 = added("Four", "1");
    let listen = format!("unix:{}", a.path("sync.sock").display());
    let _serve = a.serve(&["--no-iroh", "--no-veilid", "--listen", &listen]);
    b.ok(&["peer", "add", "a", &listen]);
    b.ok(&["clone", &project, "--from", "a"]);
    let on = |env: &Env, args: &[&str]| {
        let mut all = vec!["-p", project.as_str()];
        all.extend_from_slice(args);
        env.ok(&all)
    };
    let holder = |env: &Env, id: &str| on(env, &["show", id])["claim"]["by"].clone();

    // t1: bob claims on A (B doesn't see it); alice claims on B, syncs with A and wins.
    assert_eq!(on(&a, &["--as", "bob", "claim", &t1])["claim"]["by"], "bob");
    assert_eq!(
        on(&b, &["--as", "alice", "claim", &t1])["claim"]["by"],
        "alice"
    );
    // t2: alice claims on A; bob claims on B, syncs, sees alice's claim win and backs off.
    on(&a, &["--as", "alice", "claim", &t2]);
    let e = b.err(&["-p", &project, "--as", "bob", "claim", &t2], 1);
    assert_eq!(e["kind"], "claim_lost", "{e}");
    assert_eq!(e["by"], "alice");
    // Both peers agree.
    for env in [&a, &b] {
        assert_eq!(holder(env, &t1), "alice");
        assert_eq!(holder(env, &t2), "alice");
    }
    let e = a.err(&["-p", &project, "--as", "bob", "claim", &t1], 1);
    assert_eq!(e["kind"], "claimed");

    // `claim --next`: the best candidate is lost to a concurrent claim, the next one is taken.
    on(&a, &["--as", "alice", "claim", &t3]);
    let t = on(&b, &["--as", "bob", "claim", "--next"]);
    assert_eq!(t["id"], t4.as_str());
    assert_eq!(t["claim"]["by"], "bob");
    assert_eq!(holder(&a, &t3), "alice");
    assert_eq!(holder(&b, &t3), "alice");
}

/// Workers going through one `taskr serve` (commands run one at a time there) never get the
/// same task.
#[test]
fn workers_racing_through_serve_get_different_tasks() {
    let env = Env::new("server");
    let project = env.project("Queue", "QUE");
    let mut tasks: Vec<String> = (0..5)
        .map(|i| env.add(&project, &format!("Job {i}")))
        .collect();
    let _serve = env.serve(&["--no-iroh", "--no-veilid"]);
    let mut got: Vec<String> = std::thread::scope(|s| {
        let handles: Vec<_> = (0..5)
            .map(|i| {
                let (env, project) = (&env, &project);
                s.spawn(move || {
                    let worker = format!("worker-{i}");
                    let t = env.ok(&["-p", project, "--as", &worker, "claim", "--next"]);
                    assert_eq!(t["claim"]["by"], worker.as_str());
                    t["id"].as_str().unwrap().to_owned()
                })
            })
            .collect();
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    });
    got.sort();
    tasks.sort();
    assert_eq!(got, tasks);
    let e = env.err(&["-p", &project, "claim", "--next"], 1);
    assert_eq!(e["kind"], "nothing_ready");
}
