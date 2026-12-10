//! The local result store. Every write is a temporary file renamed into place, so readers never
//! see a partial record and several processes (and worktrees) can share one store.
//!
//! Layout under the root (`NANOCI_STORE`, default `~/.nanoci/store`):
//!
//! - `results/aa/<key>`: the record of a run that exited 0. Any later run with the key reuses it.
//! - `failures/aa/<key>`: the record of the latest failed run, tagged with its flight. Only
//!   callers that waited on that flight replay it; a fresh call runs the command again.
//! - `blobs/aa/<sha256>`: captured stdout and stderr, shared between records.
//! - `leases/aa/<key>`: single-flight lock files (see `flight`).
//! - `tmp/`, `events.log`.

use crate::sha256::{self, Digest};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

pub const RECORD_VERSION: &str = "nanoci-record 1";
pub const RECORD_BYTES_MAX: u64 = 4096;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Results,
    Failures,
    Leases,
}

impl Kind {
    fn dir(self) -> &'static str {
        match self {
            Kind::Results => "results",
            Kind::Failures => "failures",
            Kind::Leases => "leases",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Stream {
    pub digest: Digest,
    pub len: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Record {
    pub exit: i32,
    pub duration_ms: u64,
    pub finished_ms: u64,
    pub flight: u64,
    pub stdout: Stream,
    pub stderr: Stream,
}

impl Record {
    pub fn encode(&self) -> String {
        format!(
            "{RECORD_VERSION}\nexit {}\nduration_ms {}\nfinished_ms {}\nflight {}\nstdout {} {}\nstderr {} {}\n",
            self.exit,
            self.duration_ms,
            self.finished_ms,
            self.flight,
            sha256::hex(&self.stdout.digest),
            self.stdout.len,
            sha256::hex(&self.stderr.digest),
            self.stderr.len,
        )
    }

    pub fn decode(text: &str) -> Option<Record> {
        let mut lines = text.lines();
        if lines.next()? != RECORD_VERSION {
            return None;
        }
        let mut value = |name: &str| -> Option<String> {
            let line = lines.next()?;
            line.strip_prefix(name)?
                .strip_prefix(' ')
                .map(str::to_string)
        };
        let exit = value("exit")?.parse().ok()?;
        let duration_ms = value("duration_ms")?.parse().ok()?;
        let finished_ms = value("finished_ms")?.parse().ok()?;
        let flight = value("flight")?.parse().ok()?;
        let stream = |text: String| -> Option<Stream> {
            let (digest, len) = text.split_once(' ')?;
            Some(Stream {
                digest: sha256::parse_hex(digest)?,
                len: len.parse().ok()?,
            })
        };
        let stdout = stream(value("stdout")?)?;
        let stderr = stream(value("stderr")?)?;
        if lines.next().is_some() {
            return None;
        }
        Some(Record {
            exit,
            duration_ms,
            finished_ms,
            flight,
            stdout,
            stderr,
        })
    }
}

pub struct Store {
    pub root: PathBuf,
}

impl Store {
    pub fn open() -> io::Result<Store> {
        let root = match std::env::var_os("NANOCI_STORE") {
            Some(root) if !root.is_empty() => PathBuf::from(root),
            _ => {
                let home =
                    std::env::var_os("HOME").ok_or_else(|| io::Error::other("HOME is not set"))?;
                PathBuf::from(home).join(".nanoci").join("store")
            }
        };
        Store::at(root)
    }

    pub fn at(root: PathBuf) -> io::Result<Store> {
        for dir in ["results", "failures", "blobs", "leases", "tmp"] {
            fs::create_dir_all(root.join(dir))?;
        }
        Ok(Store { root })
    }

    pub fn tmp(&self) -> PathBuf {
        self.root.join("tmp")
    }

    pub fn path(&self, kind: Kind, key: &Digest) -> PathBuf {
        let hex = sha256::hex(key);
        self.root.join(kind.dir()).join(&hex[..2]).join(hex)
    }

    pub fn blob_path(&self, digest: &Digest) -> PathBuf {
        let hex = sha256::hex(digest);
        self.root.join("blobs").join(&hex[..2]).join(hex)
    }

    /// A record whose blobs are all present with their stated sizes, else nothing.
    pub fn read(&self, kind: Kind, key: &Digest) -> Option<Record> {
        let path = self.path(kind, key);
        let metadata = fs::metadata(&path).ok()?;
        if metadata.len() > RECORD_BYTES_MAX {
            return None;
        }
        let record = Record::decode(&fs::read_to_string(&path).ok()?)?;
        for stream in [&record.stdout, &record.stderr] {
            if fs::metadata(self.blob_path(&stream.digest)).ok()?.len() != stream.len {
                return None;
            }
        }
        Some(record)
    }

    pub fn write(&self, kind: Kind, key: &Digest, record: &Record) -> io::Result<()> {
        write_atomic(
            &self.tmp(),
            &self.path(kind, key),
            record.encode().as_bytes(),
        )
    }

    /// Moves a captured temporary file into the blob store under its digest.
    pub fn adopt_blob(&self, tmp: &Path, stream: &Stream) -> io::Result<()> {
        let path = self.blob_path(&stream.digest);
        if fs::metadata(&path).is_ok_and(|metadata| metadata.len() == stream.len) {
            let _ = fs::remove_file(tmp);
            return Ok(());
        }
        fs::create_dir_all(path.parent().expect("blob has a parent"))?;
        fs::rename(tmp, &path)
    }

    pub fn log(&self, event: &str, key: &Digest, detail: &str) {
        let line = format!("{} {event} {} {detail}\n", now_ms(), sha256::hex(key));
        // One short O_APPEND write per event, so concurrent writers never interleave lines.
        if let Ok(mut file) = OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.root.join("events.log"))
        {
            let _ = file.write_all(line.as_bytes());
        }
    }
}

pub fn write_atomic(tmp_dir: &Path, path: &Path, bytes: &[u8]) -> io::Result<()> {
    fs::create_dir_all(path.parent().expect("path has a parent"))?;
    let tmp = tmp_dir.join(temporary_name("record"));
    {
        let mut file = File::create(&tmp)?;
        file.write_all(bytes)?;
        file.sync_data()?;
    }
    fs::rename(&tmp, path).inspect_err(|_| {
        let _ = fs::remove_file(&tmp);
    })
}

pub fn temporary_name(hint: &str) -> String {
    format!("{hint}-{}-{}-{}", std::process::id(), now_ns(), unique())
}

fn unique() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| {
            u64::try_from(since.as_millis()).unwrap_or(u64::MAX)
        })
}

pub fn now_ns() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_nanos())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Record {
        Record {
            exit: 3,
            duration_ms: 1234,
            finished_ms: 99,
            flight: 42,
            stdout: Stream {
                digest: sha256::digest(b"out"),
                len: 3,
            },
            stderr: Stream {
                digest: sha256::digest(b""),
                len: 0,
            },
        }
    }

    #[test]
    fn record_round_trip() {
        let record = sample();
        assert_eq!(Record::decode(&record.encode()), Some(record));
    }

    #[test]
    fn record_rejects_damage() {
        let text = sample().encode();
        assert_eq!(Record::decode(&text.replace("exit 3", "exit x")), None);
        assert_eq!(Record::decode(&format!("{text}junk\n")), None);
        assert_eq!(Record::decode(&text[..text.len() / 2]), None);
        assert_eq!(
            Record::decode(&text.replace(RECORD_VERSION, "nanoci-record 0")),
            None
        );
    }
}
