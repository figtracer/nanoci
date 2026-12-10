//! Running a command: through runq when a broker is up, else directly. stdout and stderr stream
//! to the terminal as usual and are captured into the store's temporary directory while being
//! hashed, so a stored result can be replayed later.

use crate::sha256::Sha256;
use crate::store::{self, Stream};
use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::unix::fs::MetadataExt;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Instant;

/// Output beyond this, per stream, still reaches the terminal but makes the run uncacheable.
pub const CAPTURE_BYTES_MAX: u64 = 256 << 20;
const CHUNK_BYTES: usize = 64 << 10;

pub struct Captured {
    pub tmp: PathBuf,
    pub stream: Stream,
    pub overflow: bool,
}

pub struct Ran {
    pub exit: i32,
    /// Ended by a signal (directly, or as runq's 128 + signal) or a supervision error: not the
    /// command's own verdict, so it is never shared with waiters.
    pub interrupted: bool,
    pub duration_ms: u64,
    pub stdout: Captured,
    pub stderr: Captured,
}

#[derive(Clone, Debug, Default)]
pub struct Runq {
    pub program: Option<PathBuf>,
    pub memory: Option<String>,
    pub cpu_slots: Option<String>,
    pub timeout: Option<String>,
}

/// `--runq PATH|off|auto`: auto uses `runq` from PATH when its socket exists.
pub fn resolve_runq(choice: Option<&OsStr>, scratch: &Path) -> Option<PathBuf> {
    let env = std::env::var_os("NANOCI_RUNQ");
    let choice = choice
        .map(OsStr::to_os_string)
        .or(env)
        .unwrap_or_else(|| "auto".into());
    if choice == "off" {
        return None;
    }
    if choice != "auto" {
        return Some(PathBuf::from(choice));
    }
    let program = find_in_path("runq")?;
    runq_socket(scratch).exists().then_some(program)
}

fn runq_socket(scratch: &Path) -> PathBuf {
    if let Some(socket) = std::env::var_os("RUNQ_SOCKET") {
        return PathBuf::from(socket);
    }
    // runq's default is $TMPDIR/runq-<euid>/control.sock. Files this process creates are owned by
    // its effective uid, which saves a libc dependency.
    let uid = fs::metadata(scratch)
        .map(|metadata| metadata.uid())
        .unwrap_or(u32::MAX);
    std::env::temp_dir()
        .join(format!("runq-{uid}"))
        .join("control.sock")
}

fn find_in_path(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|dir| dir.join(name))
        .find(|candidate| {
            fs::metadata(candidate)
                .is_ok_and(|metadata| metadata.is_file() && metadata.mode() & 0o111 != 0)
        })
}

pub fn command_line(argv: &[OsString], runq: &Runq) -> Vec<OsString> {
    let Some(program) = &runq.program else {
        return argv.to_vec();
    };
    let mut line: Vec<OsString> = vec![program.clone().into(), "exec".into()];
    for (flag, value) in [
        ("--memory", &runq.memory),
        ("--cpu-slots", &runq.cpu_slots),
        ("--timeout", &runq.timeout),
    ] {
        if let Some(value) = value {
            line.push(flag.into());
            line.push(value.into());
        }
    }
    line.push("--".into());
    line.extend(argv.iter().cloned());
    line
}

pub fn run(
    line: &[OsString],
    via_runq: bool,
    env: &[(&str, &str)],
    scratch: &Path,
) -> io::Result<Ran> {
    assert!(!line.is_empty());
    let started = Instant::now();
    let mut command = Command::new(&line[0]);
    command
        .args(&line[1..])
        .stdin(Stdio::inherit())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (name, value) in env {
        command.env(name, value);
    }
    let mut child = command.spawn()?;
    let stdout = child.stdout.take().expect("piped stdout");
    let stderr = child.stderr.take().expect("piped stderr");
    let out_tmp = scratch.join(store::temporary_name("stdout"));
    let err_tmp = scratch.join(store::temporary_name("stderr"));
    let out_thread = {
        let tmp = out_tmp.clone();
        std::thread::spawn(move || tee(stdout, io::stdout(), tmp))
    };
    let err_thread = {
        let tmp = err_tmp.clone();
        std::thread::spawn(move || tee(stderr, io::stderr(), tmp))
    };
    let status = child.wait()?;
    let stdout = out_thread.join().expect("stdout thread")?;
    let stderr = err_thread.join().expect("stderr thread")?;
    let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    let (exit, interrupted) = match (status.code(), status.signal()) {
        (Some(code), _) => {
            // runq reports a signal as 128 + signal and its own failures as 125 to 127.
            let interrupted = via_runq && (code > 128 || (125..=127).contains(&code));
            (code, interrupted)
        }
        (None, Some(signal)) => (128 + signal, true),
        (None, None) => (125, true),
    };
    Ok(Ran {
        exit,
        interrupted,
        duration_ms,
        stdout,
        stderr,
    })
}

fn tee(mut source: impl Read, mut sink: impl Write, tmp: PathBuf) -> io::Result<Captured> {
    let mut file = File::create(&tmp)?;
    let mut hasher = Sha256::new();
    let mut len = 0u64;
    let mut overflow = false;
    let mut sink_ok = true;
    let mut buffer = vec![0u8; CHUNK_BYTES];
    loop {
        let read = match source.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => read,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        let chunk = &buffer[..read];
        // A closed terminal must not stop the capture or the command.
        if sink_ok && (sink.write_all(chunk).is_err() || sink.flush().is_err()) {
            sink_ok = false;
        }
        if !overflow {
            if len + read as u64 > CAPTURE_BYTES_MAX {
                overflow = true;
            } else {
                file.write_all(chunk)?;
                hasher.update(chunk);
                len += read as u64;
            }
        }
    }
    file.flush()?;
    Ok(Captured {
        tmp,
        stream: Stream {
            digest: hasher.finish(),
            len,
        },
        overflow,
    })
}

/// Writes a stored stream to the terminal.
pub fn replay(blob: &Path, mut sink: impl Write) -> io::Result<()> {
    let mut file = File::open(blob)?;
    io::copy(&mut file, &mut sink)?;
    sink.flush()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_line_wraps_runq() {
        let runq = Runq {
            program: Some("/bin/runq".into()),
            memory: Some("2GiB".into()),
            cpu_slots: None,
            timeout: Some("60".into()),
        };
        let line = command_line(&["cargo".into(), "test".into()], &runq);
        let line: Vec<&str> = line.iter().map(|part| part.to_str().unwrap()).collect();
        assert_eq!(
            line,
            [
                "/bin/runq",
                "exec",
                "--memory",
                "2GiB",
                "--timeout",
                "60",
                "--",
                "cargo",
                "test"
            ]
        );
        assert_eq!(
            command_line(&["true".into()], &Runq::default()),
            vec![OsString::from("true")]
        );
    }
}
