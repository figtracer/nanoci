//! The remote store: one `nanoci serve` that machines share, so a result stored on one machine
//! is reused on every other, and single flight spans machines.
//!
//! Protocol, under `/v1/`:
//!
//! - `GET|PUT /v1/results/aa/<key>` and `/v1/failures/aa/<key>`: records. The server refuses a
//!   record whose blobs it does not hold, so a reader that finds a record can fetch its output.
//! - `GET|HEAD|PUT /v1/blobs/aa/<sha256>`: captured output. The server checks the hash.
//! - `POST /v1/lease/<key>` with `claim|renew|release <flight>`: the remote lease. Answers are
//!   `granted <ttl_ms>`, `held <flight> <age_ms>`, `released` or `lost`. A holder renews every
//!   third of the TTL; a holder that stops renewing (it died, or lost its network) loses the lease
//!   when the TTL runs out, and a waiter takes over.
//! - `GET /v1/stats`.
//!
//! A machine takes its local flock lease first and only then the remote lease, so at most one
//! process per machine talks to the server about a key; local waiters wait on the local lease.

use crate::http::{self, Body};
use crate::sha256::{self, Digest, Sha256};
use crate::store::{self, Kind, Record, Store, Stream};
use std::fs::{self, File};
use std::io::{self, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread::JoinHandle;
use std::time::Duration;

pub const ENV_REMOTE: &str = "NANOCI_REMOTE";
pub const LEASE_BODY_BYTES_MAX: u64 = 128;

pub fn record_path(kind: Kind, key: &Digest) -> String {
    let dir = match kind {
        Kind::Results => "results",
        Kind::Failures => "failures",
        Kind::Leases => "leases",
    };
    let hex = sha256::hex(key);
    format!("/v1/{dir}/{}/{hex}", &hex[..2])
}

pub fn blob_path(digest: &Digest) -> String {
    let hex = sha256::hex(digest);
    format!("/v1/blobs/{}/{hex}", &hex[..2])
}

pub fn lease_path(key: &Digest) -> String {
    format!("/v1/lease/{}", sha256::hex(key))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verb {
    Claim,
    Renew,
    Release,
}

impl Verb {
    pub fn encode(self, flight: u64) -> String {
        let verb = match self {
            Verb::Claim => "claim",
            Verb::Renew => "renew",
            Verb::Release => "release",
        };
        format!("{verb} {flight}\n")
    }

    pub fn decode(text: &str) -> Option<(Verb, u64)> {
        let (verb, flight) = text.strip_suffix('\n')?.split_once(' ')?;
        let verb = match verb {
            "claim" => Verb::Claim,
            "renew" => Verb::Renew,
            "release" => Verb::Release,
            _ => return None,
        };
        let flight: u64 = flight.parse().ok()?;
        (flight != 0).then_some((verb, flight))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Answer {
    Granted { ttl_ms: u64 },
    Held { flight: u64, age_ms: u64 },
    Released,
    Lost,
}

impl Answer {
    pub fn encode(self) -> String {
        match self {
            Answer::Granted { ttl_ms } => format!("granted {ttl_ms}\n"),
            Answer::Held { flight, age_ms } => format!("held {flight} {age_ms}\n"),
            Answer::Released => "released\n".to_string(),
            Answer::Lost => "lost\n".to_string(),
        }
    }

    pub fn decode(text: &str) -> Option<Answer> {
        let mut words = text.strip_suffix('\n')?.split(' ');
        let answer = match words.next()? {
            "granted" => Answer::Granted {
                ttl_ms: words.next()?.parse().ok()?,
            },
            "held" => Answer::Held {
                flight: words.next()?.parse().ok()?,
                age_ms: words.next()?.parse().ok()?,
            },
            "released" => Answer::Released,
            "lost" => Answer::Lost,
            _ => return None,
        };
        words.next().is_none().then_some(answer)
    }
}

/// A client of one server. After the first network failure it stops trying, so a dead server
/// costs one connect timeout per run, not one per request.
#[derive(Clone)]
pub struct Remote {
    pub addr: String,
    down: Arc<AtomicBool>,
}

impl Remote {
    pub fn new(addr: &str) -> Remote {
        let addr = addr
            .trim()
            .trim_start_matches("http://")
            .trim_end_matches('/');
        Remote {
            addr: addr.to_string(),
            down: Arc::new(AtomicBool::new(false)),
        }
    }

    pub fn from_env() -> Option<Remote> {
        let addr = std::env::var(ENV_REMOTE).ok()?;
        (!addr.trim().is_empty()).then(|| Remote::new(&addr))
    }

    fn request(&self, method: &str, path: &str, body: Body) -> io::Result<http::Response> {
        if self.down.load(Ordering::Relaxed) {
            return Err(io::Error::new(
                io::ErrorKind::NotConnected,
                "remote is down",
            ));
        }
        http::request(&self.addr, method, path, body).inspect_err(|error| {
            if !self.down.swap(true, Ordering::Relaxed) {
                eprintln!(
                    "nanoci: remote {} unreachable ({error}); using the local store only",
                    self.addr
                );
            }
        })
    }

    fn get_record(&self, kind: Kind, key: &Digest) -> io::Result<Option<Record>> {
        let response = self.request("GET", &record_path(kind, key), Body::Empty)?;
        match response.status {
            200 => {
                let bytes = response.body.bytes(store::RECORD_BYTES_MAX)?;
                let text = std::str::from_utf8(&bytes)
                    .map_err(|_| http::invalid("record is not UTF-8"))?;
                Record::decode(text)
                    .map(Some)
                    .ok_or_else(|| http::invalid("bad record from the remote"))
            }
            404 => Ok(None),
            status => Err(status_error("GET record", status)),
        }
    }

    /// A remote record that `accept` takes, with its blobs copied into the local store. The record
    /// itself is not written locally; the caller decides where it goes.
    pub fn fetch(
        &self,
        store: &Store,
        kind: Kind,
        key: &Digest,
        accept: impl Fn(&Record) -> bool,
    ) -> io::Result<Option<Record>> {
        let Some(record) = self.get_record(kind, key)? else {
            return Ok(None);
        };
        if !accept(&record) {
            return Ok(None);
        }
        for stream in [&record.stdout, &record.stderr] {
            self.fetch_blob(store, stream)?;
        }
        Ok(Some(record))
    }

    fn fetch_blob(&self, store: &Store, stream: &Stream) -> io::Result<()> {
        let local = store.blob_path(&stream.digest);
        if fs::metadata(&local).is_ok_and(|metadata| metadata.len() == stream.len) {
            return Ok(());
        }
        let response = self.request("GET", &blob_path(&stream.digest), Body::Empty)?;
        if response.status != 200 {
            return Err(status_error("GET blob", response.status));
        }
        if response.body.len != stream.len {
            return Err(http::invalid("blob has the wrong size"));
        }
        let tmp = store.tmp().join(store::temporary_name("fetch"));
        let result = (|| {
            let mut file = HashingFile {
                file: File::create(&tmp)?,
                hasher: Sha256::new(),
            };
            response.body.copy_to(&mut file)?;
            file.file.sync_data()?;
            if file.hasher.finish() != stream.digest {
                return Err(http::invalid("blob does not match its hash"));
            }
            store.adopt_blob(&tmp, stream)
        })();
        if result.is_err() {
            let _ = fs::remove_file(&tmp);
        }
        result
    }

    /// Uploads a locally stored record: its missing blobs first, then the record.
    pub fn push(&self, store: &Store, kind: Kind, key: &Digest, record: &Record) -> io::Result<()> {
        for stream in [&record.stdout, &record.stderr] {
            let path = blob_path(&stream.digest);
            let head = self.request("HEAD", &path, Body::Empty)?;
            if head.status == 200 {
                continue;
            }
            let response =
                self.request("PUT", &path, Body::File(&store.blob_path(&stream.digest)))?;
            if response.status != 204 {
                return Err(status_error("PUT blob", response.status));
            }
        }
        let response = self.request(
            "PUT",
            &record_path(kind, key),
            Body::Bytes(record.encode().as_bytes()),
        )?;
        match response.status {
            204 => Ok(()),
            status => Err(status_error("PUT record", status)),
        }
    }

    pub fn lease(&self, verb: Verb, key: &Digest, flight: u64) -> io::Result<Answer> {
        let response = self.request(
            "POST",
            &lease_path(key),
            Body::Bytes(verb.encode(flight).as_bytes()),
        )?;
        if response.status != 200 {
            return Err(status_error("lease", response.status));
        }
        let bytes = response.body.bytes(LEASE_BODY_BYTES_MAX)?;
        std::str::from_utf8(&bytes)
            .ok()
            .and_then(Answer::decode)
            .ok_or_else(|| http::invalid("bad lease answer"))
    }
}

fn status_error(what: &str, status: u16) -> io::Error {
    io::Error::other(format!("{what}: HTTP {status}"))
}

struct HashingFile {
    file: File,
    hasher: Sha256,
}

impl Write for HashingFile {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let written = self.file.write(bytes)?;
        self.hasher.update(&bytes[..written]);
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

/// A granted remote lease, renewed by a background thread every third of its TTL and released
/// on drop.
pub struct RemoteLease {
    stop: Option<mpsc::Sender<()>>,
    renewer: Option<JoinHandle<bool>>,
    remote: Remote,
    key: Digest,
    flight: u64,
}

impl RemoteLease {
    pub fn start(remote: Remote, key: Digest, flight: u64, ttl_ms: u64) -> RemoteLease {
        let (stop, stopped) = mpsc::channel::<()>();
        let every = Duration::from_millis((ttl_ms / 3).max(50));
        let renewer = {
            let remote = remote.clone();
            std::thread::spawn(move || {
                // Returns whether the lease is still ours.
                loop {
                    match stopped.recv_timeout(every) {
                        Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected) => return true,
                        Err(mpsc::RecvTimeoutError::Timeout) => {}
                    }
                    match remote.lease(Verb::Renew, &key, flight) {
                        Ok(Answer::Granted { .. }) | Err(_) => {}
                        Ok(_) => {
                            eprintln!(
                                "nanoci: lost the remote lease on {}; another machine may run this key too",
                                &sha256::hex(&key)[..12]
                            );
                            return false;
                        }
                    }
                }
            })
        };
        RemoteLease {
            stop: Some(stop),
            renewer: Some(renewer),
            remote,
            key,
            flight,
        }
    }
}

impl Drop for RemoteLease {
    fn drop(&mut self) {
        drop(self.stop.take());
        let ours = self
            .renewer
            .take()
            .is_some_and(|renewer| renewer.join().unwrap_or(false));
        if ours {
            let _ = self.remote.lease(Verb::Release, &self.key, self.flight);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lease_messages_round_trip() {
        for verb in [Verb::Claim, Verb::Renew, Verb::Release] {
            assert_eq!(Verb::decode(&verb.encode(9)), Some((verb, 9)));
        }
        assert_eq!(Verb::decode("claim 0\n"), None);
        assert_eq!(Verb::decode("take 3\n"), None);
        for answer in [
            Answer::Granted { ttl_ms: 30_000 },
            Answer::Held {
                flight: 4,
                age_ms: 12,
            },
            Answer::Released,
            Answer::Lost,
        ] {
            assert_eq!(Answer::decode(&answer.encode()), Some(answer));
        }
        assert_eq!(Answer::decode("granted 1 2\n"), None);
    }

    #[test]
    fn paths_fan_out_by_prefix() {
        let key = sha256::digest(b"k");
        let hex = sha256::hex(&key);
        assert_eq!(
            record_path(Kind::Results, &key),
            format!("/v1/results/{}/{hex}", &hex[..2])
        );
        assert_eq!(blob_path(&key), format!("/v1/blobs/{}/{hex}", &hex[..2]));
        assert_eq!(Remote::new("http://host:1/").addr, "host:1");
    }
}
