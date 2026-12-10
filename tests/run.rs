//! End-to-end checks against real git repositories, worktrees and concurrent processes.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};

const BIN: &str = env!("CARGO_BIN_EXE_nanoci");

struct Sandbox {
    dir: PathBuf,
}

impl Sandbox {
    fn new(name: &str) -> Sandbox {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "nanoci-test-{name}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("repo")).unwrap();
        fs::create_dir_all(dir.join("store")).unwrap();
        fs::create_dir_all(dir.join("outside")).unwrap();
        let sandbox = Sandbox {
            dir: fs::canonicalize(&dir).unwrap(),
        };
        let repo = sandbox.repo();
        git(&repo, &["init", "-q", "-b", "main"]);
        fs::write(repo.join("lib.txt"), "one\n").unwrap();
        fs::create_dir_all(repo.join("docs")).unwrap();
        fs::write(repo.join("docs/readme.txt"), "docs\n").unwrap();
        fs::write(repo.join(".gitignore"), "target/\n").unwrap();
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-q", "-m", "init"]);
        sandbox
    }

    fn repo(&self) -> PathBuf {
        self.dir.join("repo")
    }

    fn counter(&self) -> PathBuf {
        self.dir.join("outside").join("counter")
    }

    fn count(&self) -> usize {
        fs::read_to_string(self.counter()).map_or(0, |text| text.lines().count())
    }

    /// `nanoci run` of a shell script in `cwd`. The script can use $COUNTER.
    fn run(&self, cwd: &Path, extra: &[&str], script: &str) -> Output {
        self.command(cwd, extra, script).output().unwrap()
    }

    fn command(&self, cwd: &Path, extra: &[&str], script: &str) -> Command {
        let mut command = Command::new(BIN);
        command
            .arg("run")
            .args(["--runq", "off"])
            .args(extra)
            .args(["--", "sh", "-c", script])
            .current_dir(cwd)
            .env("NANOCI_STORE", self.dir.join("store"))
            .env("COUNTER", self.counter())
            .env_remove("NANOCI_LEASE_HELD")
            .env_remove("NANOCI_QUIET");
        command
    }

    fn events(&self) -> String {
        fs::read_to_string(self.dir.join("store/events.log")).unwrap_or_default()
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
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

const COUNTING: &str = r#"echo run >> "$COUNTER"; echo out-line; echo err-line >&2"#;

#[test]
fn second_run_replays_output_and_status() {
    let sandbox = Sandbox::new("replay");
    let repo = sandbox.repo();
    let first = sandbox.run(&repo, &[], COUNTING);
    assert!(first.status.success());
    assert_eq!(text(&first.stdout), "out-line\n");
    assert!(text(&first.stderr).contains("err-line"));
    assert!(
        text(&first.stderr).contains("nanoci: ran"),
        "{}",
        text(&first.stderr)
    );

    let second = sandbox.run(&repo, &[], COUNTING);
    assert!(second.status.success());
    assert_eq!(text(&second.stdout), "out-line\n");
    assert!(text(&second.stderr).starts_with("err-line\n"));
    assert!(
        text(&second.stderr).contains("nanoci: hit"),
        "{}",
        text(&second.stderr)
    );
    assert_eq!(sandbox.count(), 1);
}

#[test]
fn content_changes_miss_ignored_files_do_not() {
    let sandbox = Sandbox::new("content");
    let repo = sandbox.repo();
    sandbox.run(&repo, &[], COUNTING);
    assert_eq!(sandbox.count(), 1);

    // An ignored build directory does not change the key.
    fs::create_dir_all(repo.join("target")).unwrap();
    fs::write(repo.join("target/junk"), "x").unwrap();
    sandbox.run(&repo, &[], COUNTING);
    assert_eq!(sandbox.count(), 1);

    // An uncommitted edit does.
    fs::write(repo.join("lib.txt"), "two\n").unwrap();
    sandbox.run(&repo, &[], COUNTING);
    assert_eq!(sandbox.count(), 2);

    // So does a new untracked file.
    fs::write(repo.join("new.txt"), "new\n").unwrap();
    sandbox.run(&repo, &[], COUNTING);
    assert_eq!(sandbox.count(), 3);

    // Reverting both returns to the first key.
    fs::write(repo.join("lib.txt"), "one\n").unwrap();
    fs::remove_file(repo.join("new.txt")).unwrap();
    sandbox.run(&repo, &[], COUNTING);
    assert_eq!(sandbox.count(), 3);

    // The real index is untouched.
    let status = Command::new("git")
        .arg("-C")
        .arg(&repo)
        .args(["status", "--porcelain"])
        .output()
        .unwrap();
    assert_eq!(text(&status.stdout), "");
}

#[test]
fn another_worktree_with_the_same_content_hits() {
    let sandbox = Sandbox::new("worktree");
    let repo = sandbox.repo();
    sandbox.run(&repo, &[], COUNTING);
    let other = sandbox.dir.join("other");
    git(
        &repo,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "agent-2",
            other.to_str().unwrap(),
        ],
    );
    let hit = sandbox.run(&other, &[], COUNTING);
    assert!(
        text(&hit.stderr).contains("nanoci: hit"),
        "{}",
        text(&hit.stderr)
    );
    assert_eq!(sandbox.count(), 1);

    // A commit with the same tree does not change the key either.
    git(&other, &["commit", "-q", "--allow-empty", "-m", "empty"]);
    sandbox.run(&other, &[], COUNTING);
    assert_eq!(sandbox.count(), 1);
}

#[test]
fn inputs_narrow_the_key() {
    let sandbox = Sandbox::new("inputs");
    let repo = sandbox.repo();
    let narrow = ["--input", "lib.txt"];
    sandbox.run(&repo, &narrow, COUNTING);
    fs::write(repo.join("docs/readme.txt"), "changed\n").unwrap();
    sandbox.run(&repo, &narrow, COUNTING);
    assert_eq!(sandbox.count(), 1, "a change outside the inputs still hits");
    fs::write(repo.join("lib.txt"), "changed\n").unwrap();
    sandbox.run(&repo, &narrow, COUNTING);
    assert_eq!(sandbox.count(), 2);
}

#[test]
fn command_cwd_and_env_are_part_of_the_key() {
    let sandbox = Sandbox::new("key");
    let repo = sandbox.repo();
    sandbox.run(&repo, &[], COUNTING);
    sandbox.run(&repo, &[], &format!("{COUNTING}; true"));
    assert_eq!(sandbox.count(), 2, "a different command misses");
    sandbox.run(&repo.join("docs"), &[], COUNTING);
    assert_eq!(sandbox.count(), 3, "a different directory misses");
    let mut command = sandbox.command(&repo, &["--env", "NANOCI_TEST_MODE"], COUNTING);
    command.env("NANOCI_TEST_MODE", "a").output().unwrap();
    let mut command = sandbox.command(&repo, &["--env", "NANOCI_TEST_MODE"], COUNTING);
    command.env("NANOCI_TEST_MODE", "b").output().unwrap();
    assert_eq!(
        sandbox.count(),
        5,
        "a keyed variable with two values misses twice"
    );
}

#[test]
fn failures_are_not_reused_by_later_runs() {
    let sandbox = Sandbox::new("failure");
    let repo = sandbox.repo();
    let script = r#"echo run >> "$COUNTER"; echo broken >&2; exit 3"#;
    let first = sandbox.run(&repo, &[], script);
    assert_eq!(first.status.code(), Some(3));
    let second = sandbox.run(&repo, &[], script);
    assert_eq!(second.status.code(), Some(3));
    assert_eq!(sandbox.count(), 2);
}

#[test]
fn concurrent_runs_execute_once() {
    let sandbox = Sandbox::new("flight");
    let repo = sandbox.repo();
    let script = r#"echo run >> "$COUNTER"; sleep 1; echo done"#;
    let children: Vec<_> = (0..8)
        .map(|_| {
            sandbox
                .command(&repo, &[], script)
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .unwrap()
        })
        .collect();
    for child in children {
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success());
        assert_eq!(text(&output.stdout), "done\n");
    }
    assert_eq!(sandbox.count(), 1, "events:\n{}", sandbox.events());
    let events = sandbox.events();
    assert_eq!(events.matches(" ran ").count(), 1);
    assert_eq!(
        events.matches(" coalesced ").count() + events.matches(" hit ").count(),
        7
    );
}

#[test]
fn concurrent_waiters_share_the_failure_they_waited_on() {
    let sandbox = Sandbox::new("shared-failure");
    let repo = sandbox.repo();
    let script = r#"echo run >> "$COUNTER"; sleep 1; echo broken >&2; exit 4"#;
    let children: Vec<_> = (0..4)
        .map(|_| {
            sandbox
                .command(&repo, &[], script)
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .unwrap()
        })
        .collect();
    for child in children {
        let output = child.wait_with_output().unwrap();
        assert_eq!(output.status.code(), Some(4));
        assert!(text(&output.stderr).starts_with("broken\n"));
    }
    assert_eq!(sandbox.count(), 1, "events:\n{}", sandbox.events());
    // A run that arrives afterwards retries.
    sandbox.run(&repo, &[], script);
    assert_eq!(sandbox.count(), 2);
}

#[test]
fn a_killed_holder_frees_its_waiters() {
    let sandbox = Sandbox::new("crash");
    let repo = sandbox.repo();
    // The first holder is killed mid-run; the waiter must take over and run it.
    let script = r#"echo run >> "$COUNTER"; if [ ! -f "$COUNTER.done" ]; then touch "$COUNTER.done"; sleep 30; fi; echo ok"#;
    let mut holder = sandbox
        .command(&repo, &[], script)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    while sandbox.count() == 0 {
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let waiter = sandbox
        .command(&repo, &[], script)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    std::thread::sleep(std::time::Duration::from_millis(300));
    holder.kill().unwrap();
    holder.wait().unwrap();
    let output = waiter.wait_with_output().unwrap();
    assert!(output.status.success(), "{}", text(&output.stderr));
    assert_eq!(text(&output.stdout), "ok\n");
    assert_eq!(sandbox.count(), 2);
}

#[test]
fn key_command_prints_material() {
    let sandbox = Sandbox::new("print");
    let output = Command::new(BIN)
        .args(["key", "--", "cargo", "test"])
        .current_dir(sandbox.repo())
        .env("NANOCI_STORE", sandbox.dir.join("store"))
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", text(&output.stderr));
    let printed = text(&output.stdout);
    assert!(printed.lines().next().unwrap().len() == 64);
    assert!(printed.contains("arg 5:cargo"));
    assert!(printed.contains("rustc "), "cargo keys the toolchain");
    assert!(printed.contains("# not stored"));
}

#[test]
fn outside_a_repository_runs_uncached() {
    let sandbox = Sandbox::new("norepo");
    let outside = sandbox.dir.join("outside");
    let output = sandbox.run(&outside, &[], "echo hi; exit 5");
    assert_eq!(output.status.code(), Some(5));
    assert_eq!(text(&output.stdout), "hi\n");
    assert!(text(&output.stderr).contains("running uncached"));
}
