//! The remote store, end to end: one `nanoci serve` and two "machines", each a clone of the
//! repository with its own local store.

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

const BIN: &str = env!("CARGO_BIN_EXE_nanoci");
const COUNTING: &str = r#"echo run >> "$COUNTER"; echo out-line; echo err-line >&2"#;

struct Cluster {
    dir: PathBuf,
    server: Child,
    addr: String,
}

#[derive(Clone, Copy)]
enum Machine {
    A,
    B,
}

impl Cluster {
    fn new(name: &str, ttl_ms: u64) -> Cluster {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "nanoci-remote-{name}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        for sub in ["a", "b", "server", "outside"] {
            fs::create_dir_all(dir.join(sub)).unwrap();
        }
        let dir = fs::canonicalize(&dir).unwrap();
        let repo = dir.join("a/repo");
        fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        fs::write(repo.join("lib.txt"), "one\n").unwrap();
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-q", "-m", "init"]);
        git(
            &dir,
            &[
                "clone",
                "-q",
                repo.to_str().unwrap(),
                dir.join("b/repo").to_str().unwrap(),
            ],
        );
        let mut server = Command::new(BIN)
            .args([
                "serve",
                "--listen",
                "127.0.0.1:0",
                "--lease-ttl-ms",
                &ttl_ms.to_string(),
            ])
            .env("NANOCI_STORE", dir.join("server/store"))
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut line = String::new();
        BufReader::new(server.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        let addr = line
            .trim()
            .strip_prefix("listening ")
            .expect("serve prints its address")
            .to_string();
        Cluster { dir, server, addr }
    }

    fn root(&self, machine: Machine) -> PathBuf {
        self.dir.join(match machine {
            Machine::A => "a",
            Machine::B => "b",
        })
    }

    fn repo(&self, machine: Machine) -> PathBuf {
        self.root(machine).join("repo")
    }

    fn counter(&self) -> PathBuf {
        self.dir.join("outside/counter")
    }

    fn count(&self) -> usize {
        fs::read_to_string(self.counter()).map_or(0, |text| text.lines().count())
    }

    fn command(&self, machine: Machine, script: &str) -> Command {
        let mut command = Command::new(BIN);
        command
            .args(["run", "--runq", "off", "--", "sh", "-c", script])
            .current_dir(self.repo(machine))
            .env("NANOCI_STORE", self.root(machine).join("store"))
            .env("NANOCI_REMOTE", &self.addr)
            .env("COUNTER", self.counter())
            .env_remove("NANOCI_LEASE_HELD")
            .env_remove("NANOCI_QUIET")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command
    }

    fn run(&self, machine: Machine, script: &str) -> Output {
        self.command(machine, script).output().unwrap()
    }

    fn events(&self, machine: Machine) -> String {
        fs::read_to_string(self.root(machine).join("store/events.log")).unwrap_or_default()
    }

    fn stats(&self) -> String {
        let (status, body) = raw(&self.addr, "GET", "/v1/stats", b"");
        assert_eq!(status, 200);
        body
    }
}

impl Drop for Cluster {
    fn drop(&mut self) {
        let _ = self.server.kill();
        let _ = self.server.wait();
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn git(dir: &Path, args: &[&str]) {
    let status = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args([
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .status()
        .unwrap();
    assert!(status.success(), "git {args:?}");
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// One raw HTTP request; returns the status and body.
fn raw(addr: &str, method: &str, path: &str, body: &[u8]) -> (u16, String) {
    let mut stream = TcpStream::connect(addr).unwrap();
    write!(
        stream,
        "{method} {path} HTTP/1.1\r\nHost: t\r\nContent-Length: {}\r\n\r\n",
        body.len()
    )
    .unwrap();
    stream.write_all(body).unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).unwrap();
    let status = response[9..12].parse().unwrap();
    let body = response
        .split_once("\r\n\r\n")
        .map_or(String::new(), |(_, body)| body.to_string());
    (status, body)
}

#[test]
fn a_result_stored_on_one_machine_hits_on_another() {
    let cluster = Cluster::new("hit", 30_000);
    let first = cluster.run(Machine::A, COUNTING);
    assert!(first.status.success());
    assert!(
        text(&first.stderr).contains("stored, pushed"),
        "{}",
        text(&first.stderr)
    );

    let second = cluster.run(Machine::B, COUNTING);
    assert!(second.status.success(), "{}", text(&second.stderr));
    assert_eq!(text(&second.stdout), "out-line\n");
    assert!(text(&second.stderr).starts_with("err-line\n"));
    assert!(
        text(&second.stderr).contains("nanoci: remote-hit"),
        "{}",
        text(&second.stderr)
    );
    assert_eq!(cluster.count(), 1);

    // The remote result was copied into B's local store.
    let third = cluster.run(Machine::B, COUNTING);
    assert!(
        text(&third.stderr).contains("nanoci: hit"),
        "{}",
        text(&third.stderr)
    );
    assert_eq!(cluster.count(), 1);

    // A different tree on B misses everywhere.
    fs::write(cluster.repo(Machine::B).join("lib.txt"), "two\n").unwrap();
    cluster.run(Machine::B, COUNTING);
    assert_eq!(cluster.count(), 2);
}

#[test]
fn concurrent_runs_across_machines_execute_once() {
    let cluster = Cluster::new("flight", 30_000);
    let script = r#"echo run >> "$COUNTER"; sleep 1; echo done"#;
    let children: Vec<_> = (0..8)
        .map(|index| {
            let machine = if index % 2 == 0 {
                Machine::A
            } else {
                Machine::B
            };
            cluster.command(machine, script).spawn().unwrap()
        })
        .collect();
    for child in children {
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success(), "{}", text(&output.stderr));
        assert_eq!(text(&output.stdout), "done\n");
    }
    let events = format!(
        "{}{}",
        cluster.events(Machine::A),
        cluster.events(Machine::B)
    );
    assert_eq!(cluster.count(), 1, "events:\n{events}");
    assert_eq!(events.matches(" ran ").count(), 1, "events:\n{events}");
    // Only one process per machine claimed the remote lease; the others waited on the local one.
    // The second grant is the waiting machine claiming after the holder released, then finding
    // the result instead of running.
    let stats = cluster.stats();
    assert!(stats.contains("record_puts 1\n"), "{stats}");
    assert!(
        stats.contains("lease_granted 2\n") || stats.contains("lease_granted 1\n"),
        "{stats}"
    );
}

#[test]
fn waiters_on_another_machine_share_the_failure_they_waited_on() {
    let cluster = Cluster::new("failure", 30_000);
    let script = r#"echo run >> "$COUNTER"; sleep 1; echo broken >&2; exit 4"#;
    let holder = cluster.command(Machine::A, script).spawn().unwrap();
    while cluster.count() == 0 {
        std::thread::sleep(Duration::from_millis(20));
    }
    let waiter = cluster.run(Machine::B, script);
    assert_eq!(waiter.status.code(), Some(4), "{}", text(&waiter.stderr));
    assert!(
        text(&waiter.stderr).starts_with("broken\n"),
        "{}",
        text(&waiter.stderr)
    );
    assert!(text(&waiter.stderr).contains("failed in the run this one waited on"));
    assert_eq!(holder.wait_with_output().unwrap().status.code(), Some(4));
    assert_eq!(cluster.count(), 1);

    // A run that arrives afterwards retries, on either machine.
    cluster.run(Machine::B, script);
    assert_eq!(cluster.count(), 2);
}

#[test]
fn a_killed_holder_on_another_machine_frees_its_waiter() {
    let cluster = Cluster::new("crash", 600);
    let script = r#"echo run >> "$COUNTER"; if [ ! -f "$COUNTER.done" ]; then touch "$COUNTER.done"; sleep 30; fi; echo ok"#;
    let mut holder = cluster.command(Machine::A, script).spawn().unwrap();
    while cluster.count() == 0 {
        std::thread::sleep(Duration::from_millis(20));
    }
    let waiter = cluster.command(Machine::B, script).spawn().unwrap();
    std::thread::sleep(Duration::from_millis(500));
    holder.kill().unwrap();
    holder.wait().unwrap();
    // The holder's lease runs out 600 ms after its last renew; then B claims it and runs.
    let output = waiter.wait_with_output().unwrap();
    assert!(output.status.success(), "{}", text(&output.stderr));
    assert_eq!(text(&output.stdout), "ok\n");
    assert_eq!(cluster.count(), 2);
}

#[test]
fn an_unreachable_remote_falls_back_to_the_local_store() {
    let cluster = Cluster::new("down", 30_000);
    let run = || {
        cluster
            .command(Machine::A, COUNTING)
            .env("NANOCI_REMOTE", "127.0.0.1:1")
            .output()
            .unwrap()
    };
    let first = run();
    assert!(first.status.success());
    assert!(
        text(&first.stderr).contains("unreachable"),
        "{}",
        text(&first.stderr)
    );
    assert_eq!(
        text(&first.stderr).matches("unreachable").count(),
        1,
        "warns once"
    );
    let second = run();
    assert!(
        text(&second.stderr).contains("nanoci: hit"),
        "{}",
        text(&second.stderr)
    );
    assert_eq!(cluster.count(), 1);
}

#[test]
fn the_server_rejects_bad_uploads() {
    let cluster = Cluster::new("reject", 30_000);
    let addr = &cluster.addr;
    // sha256("") under a body of "x".
    let empty = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
    let (status, _) = raw(addr, "PUT", &format!("/v1/blobs/e3/{empty}"), b"x");
    assert_eq!(status, 400, "a blob must match its hash");
    let (status, _) = raw(addr, "PUT", &format!("/v1/blobs/e3/{empty}"), b"");
    assert_eq!(status, 204);

    let missing = "2d711642b726b04401627ca9fbac32f5c8530fb1903cc4db02258717921a4881";
    let record = format!(
        "nanoci-record 1\nexit 0\nduration_ms 1\nfinished_ms 1\nflight 1\nstdout {missing} 1\nstderr {empty} 0\n"
    );
    let key = "ca978112ca1bbdcafac231b39a23dc4da786eff8147c4e72b9807785afee48bb";
    let (status, body) = raw(
        addr,
        "PUT",
        &format!("/v1/results/ca/{key}"),
        record.as_bytes(),
    );
    assert_eq!(status, 409, "a record needs its blobs first");
    assert!(body.contains(missing));
    let (status, _) = raw(addr, "PUT", &format!("/v1/results/ca/{key}"), b"junk");
    assert_eq!(status, 400);
    let (status, _) = raw(addr, "GET", &format!("/v1/results/ca/{key}"), b"");
    assert_eq!(status, 404);
    let (status, _) = raw(addr, "GET", "/v1/results/../../etc/passwd", b"");
    assert_eq!(status, 404);
    let (status, _) = raw(addr, "DELETE", &format!("/v1/results/ca/{key}"), b"");
    assert_eq!(status, 405);
    let (status, _) = raw(addr, "POST", &format!("/v1/lease/{key}"), b"claim 0\n");
    assert_eq!(status, 400, "flight 0 is not a holder");
}
