mod exec;
mod flight;
mod key;
mod sha256;
mod store;

use flight::Outcome;
use key::{Spec, Toolchain};
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs;
use std::io;
use std::path::PathBuf;
use store::{Kind, Record, Store};

const USAGE: &str = "\
nanoci: content-addressed command results for agent swarms, run through runq

usage:
  nanoci run [OPTIONS] -- COMMAND [ARG...]   reuse a stored result, or run the command once
  nanoci key [OPTIONS] -- COMMAND [ARG...]   print the cache key and what went into it
  nanoci stats                               count hits, misses and time saved

options:
  --input PATH        content the command reads (repeatable; default: the whole repository)
  --env NAME          an environment variable that affects the result (repeatable)
  --extra TEXT        anything else to key on (repeatable)
  --toolchain MODE    auto (rustc -vV for cargo and rustc), rust, or none   [auto]
  --refresh           run even when a result is stored, then replace it
  --runq PATH|off     run misses through this runq; default: runq on PATH if its broker is up
  --memory SIZE       runq memory reservation
  --cpu-slots N       runq CPU slots
  --timeout SECONDS   runq deadline

A run that exits 0 is stored under its key and reused by every later run with the key, from
any worktree that shares the store (NANOCI_STORE, default ~/.nanoci/store). Concurrent runs of
one key run the command once; the others wait and replay its output and exit status.
Failures are shared only with the runs that waited on them.
";

struct Options {
    spec: Spec,
    refresh: bool,
    runq_choice: Option<OsString>,
    runq: exec::Runq,
}

fn main() {
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    let code = match args.first().and_then(|arg| arg.to_str()) {
        Some("run") => parse(&args[1..]).map_or_else(usage_error, run),
        Some("key") => parse(&args[1..]).map_or_else(usage_error, print_key),
        Some("stats") => stats(),
        Some("-h" | "--help" | "help") => {
            print!("{USAGE}");
            0
        }
        _ => usage_error("expected run, key or stats".into()),
    };
    std::process::exit(code);
}

fn usage_error(message: String) -> i32 {
    eprintln!("nanoci: {message}\n\n{USAGE}");
    2
}

fn parse(args: &[OsString]) -> Result<Options, String> {
    let mut options = Options {
        spec: Spec {
            argv: Vec::new(),
            inputs: Vec::new(),
            env: Vec::new(),
            extra: Vec::new(),
            toolchain: Toolchain::Auto,
        },
        refresh: false,
        runq_choice: None,
        runq: exec::Runq::default(),
    };
    let mut index = 0;
    while index < args.len() {
        let arg = args[index].to_str().ok_or("options must be UTF-8")?;
        if arg == "--" {
            options.spec.argv = args[index + 1..].to_vec();
            break;
        }
        if arg == "--refresh" {
            options.refresh = true;
            index += 1;
            continue;
        }
        let value = args
            .get(index + 1)
            .ok_or_else(|| format!("{arg} needs a value"))?;
        let text = || {
            value
                .to_str()
                .map(str::to_string)
                .ok_or(format!("{arg} must be UTF-8"))
        };
        match arg {
            "--input" => options.spec.inputs.push(PathBuf::from(value)),
            "--env" => options.spec.env.push(text()?),
            "--extra" => options.spec.extra.push(text()?),
            "--toolchain" => {
                options.spec.toolchain = match text()?.as_str() {
                    "auto" => Toolchain::Auto,
                    "rust" => Toolchain::Rust,
                    "none" => Toolchain::None,
                    other => return Err(format!("unknown toolchain mode {other}")),
                }
            }
            "--runq" => options.runq_choice = Some(value.clone()),
            "--memory" => options.runq.memory = Some(text()?),
            "--cpu-slots" => options.runq.cpu_slots = Some(text()?),
            "--timeout" => options.runq.timeout = Some(text()?),
            other => return Err(format!("unknown option {other}")),
        }
        index += 2;
    }
    if options.spec.argv.is_empty() {
        return Err("missing -- COMMAND".into());
    }
    Ok(options)
}

fn quiet() -> bool {
    std::env::var_os("NANOCI_QUIET").is_some_and(|value| value != "0")
}

fn note(message: &str) {
    if !quiet() {
        eprintln!("nanoci: {message}");
    }
}

fn run(mut options: Options) -> i32 {
    let cwd = match std::env::current_dir() {
        Ok(cwd) => cwd,
        Err(error) => {
            eprintln!("nanoci: working directory: {error}");
            return 125;
        }
    };
    let store = match Store::open() {
        Ok(store) => store,
        Err(error) => {
            eprintln!("nanoci: store: {error}; running uncached");
            return run_uncached(&options, None);
        }
    };
    options.runq.program = exec::resolve_runq(options.runq_choice.as_deref(), &store.tmp());
    let key = match key::compute(&cwd, &options.spec, &store.tmp()) {
        Ok(key) => key,
        Err(error) => {
            eprintln!("nanoci: no cache key ({error}); running uncached");
            return run_uncached(&options, Some(&store));
        }
    };
    let digest = key.digest;
    let short = key::short(&digest);
    if options.refresh {
        // Concurrent callers then miss and wait on this run instead of reusing the old result.
        let _ = fs::remove_file(store.path(Kind::Results, &digest));
    }
    let outcome = flight::fly(&store, &digest, flight::wait_max());
    match outcome {
        Outcome::Hit { record, waited_ms } => {
            let event = if waited_ms > 0 { "coalesced" } else { "hit" };
            store.log(
                event,
                &digest,
                &format!(
                    "exit={} saved_ms={} waited_ms={waited_ms}",
                    record.exit, record.duration_ms
                ),
            );
            replay(&store, &record);
            note(&format!(
                "{event} {short} (exit {}, {} saved{})",
                record.exit,
                seconds(record.duration_ms),
                waited_note(waited_ms)
            ));
            record.exit
        }
        Outcome::SharedFailure { record, waited_ms } => {
            store.log(
                "coalesced-failure",
                &digest,
                &format!("exit={} waited_ms={waited_ms}", record.exit),
            );
            replay(&store, &record);
            note(&format!(
                "{short} failed in the run this one waited on (exit {}{}); run again to retry",
                record.exit,
                waited_note(waited_ms)
            ));
            record.exit
        }
        Outcome::Run { lease, waited_ms } => execute(&options, &store, &digest, lease, waited_ms),
    }
}

fn execute(
    options: &Options,
    store: &Store,
    digest: &sha256::Digest,
    lease: Option<flight::Lease>,
    waited_ms: u64,
) -> i32 {
    let short = key::short(digest);
    let line = exec::command_line(&options.spec.argv, &options.runq);
    let held_env: &[(&str, &str)] = if lease.is_some() {
        &[(flight::ENV_LEASE_HELD, "1")]
    } else {
        &[]
    };
    let ran = match exec::run(
        &line,
        options.runq.program.is_some(),
        held_env,
        &store.tmp(),
    ) {
        Ok(ran) => ran,
        Err(error) => {
            eprintln!("nanoci: {}: {error}", line[0].to_string_lossy());
            return if error.kind() == io::ErrorKind::NotFound {
                127
            } else {
                126
            };
        }
    };
    let cacheable = !ran.interrupted && !ran.stdout.overflow && !ran.stderr.overflow;
    let kind = match (cacheable, ran.exit == 0, &lease) {
        (true, true, _) => Some(Kind::Results),
        (true, false, Some(_)) => Some(Kind::Failures),
        _ => None,
    };
    let mut stored = false;
    if let Some(kind) = kind {
        let record = Record {
            exit: ran.exit,
            duration_ms: ran.duration_ms,
            finished_ms: store::now_ms(),
            flight: lease.as_ref().map_or(0, |lease| lease.flight),
            stdout: ran.stdout.stream.clone(),
            stderr: ran.stderr.stream.clone(),
        };
        let result = store
            .adopt_blob(&ran.stdout.tmp, &record.stdout)
            .and_then(|()| store.adopt_blob(&ran.stderr.tmp, &record.stderr))
            .and_then(|()| store.write(kind, digest, &record));
        match result {
            Ok(()) => stored = true,
            Err(error) => eprintln!("nanoci: storing the result: {error}"),
        }
    }
    let _ = fs::remove_file(&ran.stdout.tmp);
    let _ = fs::remove_file(&ran.stderr.tmp);
    let via = if options.runq.program.is_some() {
        " via runq"
    } else {
        ""
    };
    store.log(
        "ran",
        digest,
        &format!(
            "exit={} ms={} waited_ms={waited_ms} stored={} leased={}{}",
            ran.exit,
            ran.duration_ms,
            if stored {
                kind.map_or("no", |kind| {
                    if kind == Kind::Results {
                        "result"
                    } else {
                        "failure"
                    }
                })
            } else {
                "no"
            },
            lease.is_some(),
            if options.runq.program.is_some() {
                " runq=1"
            } else {
                ""
            }
        ),
    );
    let what = if stored && ran.exit == 0 {
        "stored"
    } else if ran.interrupted {
        "interrupted, not stored"
    } else if !cacheable {
        "output over the capture limit, not stored"
    } else {
        "failed, not reused"
    };
    note(&format!(
        "ran {short}{via} (exit {}, {}; {what})",
        ran.exit,
        seconds(ran.duration_ms)
    ));
    // The lease drops here, after the record is in place.
    drop(lease);
    ran.exit
}

fn run_uncached(options: &Options, store: Option<&Store>) -> i32 {
    let scratch = store.map_or_else(std::env::temp_dir, Store::tmp);
    let mut runq = options.runq.clone();
    if runq.program.is_none() {
        runq.program = exec::resolve_runq(options.runq_choice.as_deref(), &scratch);
    }
    let line = exec::command_line(&options.spec.argv, &runq);
    match exec::run(&line, runq.program.is_some(), &[], &scratch) {
        Ok(ran) => {
            let _ = fs::remove_file(&ran.stdout.tmp);
            let _ = fs::remove_file(&ran.stderr.tmp);
            ran.exit
        }
        Err(error) => {
            eprintln!("nanoci: {}: {error}", line[0].to_string_lossy());
            if error.kind() == io::ErrorKind::NotFound {
                127
            } else {
                126
            }
        }
    }
}

fn replay(store: &Store, record: &Record) {
    if let Err(error) = exec::replay(&store.blob_path(&record.stdout.digest), io::stdout()) {
        eprintln!("nanoci: replaying stdout: {error}");
    }
    if let Err(error) = exec::replay(&store.blob_path(&record.stderr.digest), io::stderr()) {
        eprintln!("nanoci: replaying stderr: {error}");
    }
}

fn print_key(options: Options) -> i32 {
    let cwd = match std::env::current_dir() {
        Ok(cwd) => cwd,
        Err(error) => {
            eprintln!("nanoci: working directory: {error}");
            return 125;
        }
    };
    let store = match Store::open() {
        Ok(store) => store,
        Err(error) => {
            eprintln!("nanoci: store: {error}");
            return 125;
        }
    };
    match key::compute(&cwd, &options.spec, &store.tmp()) {
        Ok(key) => {
            println!("{}", sha256::hex(&key.digest));
            print!("{}", String::from_utf8_lossy(&key.material));
            let state = if store.read(Kind::Results, &key.digest).is_some() {
                "stored"
            } else {
                "not stored"
            };
            println!("# {state}; repository {}", key.root.display());
            0
        }
        Err(error) => {
            eprintln!("nanoci: {error}");
            1
        }
    }
}

fn stats() -> i32 {
    let store = match Store::open() {
        Ok(store) => store,
        Err(error) => {
            eprintln!("nanoci: store: {error}");
            return 125;
        }
    };
    let log = fs::read_to_string(store.root.join("events.log")).unwrap_or_default();
    let mut counts: BTreeMap<&str, u64> = BTreeMap::new();
    let mut saved_ms = 0u64;
    let mut ran_ms = 0u64;
    for line in log.lines() {
        let mut fields = line.split(' ');
        let (Some(_time), Some(event), Some(_key)) = (fields.next(), fields.next(), fields.next())
        else {
            continue;
        };
        *counts.entry(event).or_default() += 1;
        for field in fields {
            if let Some(value) = field.strip_prefix("saved_ms=") {
                saved_ms += value.parse::<u64>().unwrap_or(0);
            }
            if event == "ran"
                && let Some(value) = field.strip_prefix("ms=")
            {
                ran_ms += value.parse::<u64>().unwrap_or(0);
            }
        }
    }
    println!("store {}", store.root.display());
    for (event, count) in &counts {
        println!("{event:>18} {count}");
    }
    println!("{:>18} {}", "time run", seconds(ran_ms));
    println!("{:>18} {}", "time saved", seconds(saved_ms));
    0
}

fn seconds(ms: u64) -> String {
    format!("{}.{:01}s", ms / 1000, (ms % 1000) / 100)
}

fn waited_note(waited_ms: u64) -> String {
    if waited_ms == 0 {
        String::new()
    } else {
        format!(", waited {}", seconds(waited_ms))
    }
}
