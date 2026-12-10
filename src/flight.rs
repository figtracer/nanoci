//! Single flight: callers that miss the same key at the same time run the command once.
//!
//! A lease is an exclusive flock on `leases/aa/<key>`. The holder writes its flight id into the
//! file, runs the command, stores the record, and only then releases, so a caller that sees the
//! lease free also sees the record. The kernel drops a flock when its holder dies, so a crash
//! frees the lease at once. Lease files are never unlinked: unlinking one while another caller
//! has it open would let two callers lock two different inodes.
//!
//! A waiter polls (20 ms doubling to 250 ms) without holding anything, so waiters never queue
//! behind each other. On each poll it looks for a result, and for a failure stored by the flight
//! it waited on. A successful result is replayed by everyone. A failure is replayed only by the
//! callers that waited on that flight; anyone arriving later runs the command again, so a flaky
//! failure never sticks. A waiter that finds nothing (the holder died, or was interrupted) takes
//! the lease and runs the command itself. No caller waits longer than `NANOCI_WAIT_MAX_SECONDS`
//! (default 30 minutes); after that it runs without a lease.
//!
//! With a remote store (`NANOCI_REMOTE`), a miss first asks the remote for a result. The caller
//! that takes the local lease then claims the remote lease too, so one process per machine, and
//! one machine overall, runs the command. If another machine holds the remote lease, the local
//! holder waits on it (and its local waiters wait on the local lease), then copies the remote
//! result, or the failure of the flight it watched, into the local store under its own flight.
//! A remote that cannot be reached is skipped with one warning.

use crate::remote::{Answer, Remote, RemoteLease, Verb};
use crate::sha256::Digest;
use crate::store::{Kind, Record, Store};
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io;
use std::os::unix::fs::FileExt;
use std::time::{Duration, Instant};

pub const ENV_LEASE_HELD: &str = "NANOCI_LEASE_HELD";
pub const POLL_FIRST_MS: u64 = 20;
pub const POLL_MAX_MS: u64 = 250;
pub const REMOTE_POLL_FIRST_MS: u64 = 100;
pub const REMOTE_POLL_MAX_MS: u64 = 1000;
pub const WAIT_MAX_DEFAULT_S: u64 = 30 * 60;
const LEASE_RECORD_BYTES_MAX: usize = 128;

/// Fields drop in order: the remote lease is released before the local flock.
pub struct Lease {
    pub remote: Option<RemoteLease>,
    _file: File,
    pub flight: u64,
}

pub enum Outcome {
    /// A stored success, found before or after waiting; `remote` when it came from the remote.
    Hit {
        record: Record,
        waited_ms: u64,
        remote: bool,
    },
    /// The failure of the flight this caller waited on.
    SharedFailure { record: Record, waited_ms: u64 },
    /// Run the command. With a lease, store the result before dropping it.
    Run {
        lease: Option<Lease>,
        waited_ms: u64,
    },
}

pub fn wait_max() -> Duration {
    let seconds = std::env::var("NANOCI_WAIT_MAX_SECONDS")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(WAIT_MAX_DEFAULT_S);
    Duration::from_secs(seconds)
}

/// A caller running under a held lease (a nested nanoci) never waits, so holders cannot
/// deadlock on each other.
pub fn may_wait() -> bool {
    std::env::var_os(ENV_LEASE_HELD).is_none()
}

pub fn fly(store: &Store, remote: Option<&Remote>, key: &Digest, wait_max: Duration) -> Outcome {
    let started = Instant::now();
    let waited = || u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    if let Some(record) = store.read(Kind::Results, key) {
        return Outcome::Hit {
            record,
            waited_ms: 0,
            remote: false,
        };
    }
    if let Some(remote) = remote
        && let Some(record) = remote_result(store, remote, key)
    {
        return Outcome::Hit {
            record,
            waited_ms: 0,
            remote: true,
        };
    }
    if !may_wait() {
        return Outcome::Run {
            lease: None,
            waited_ms: 0,
        };
    }
    let path = store.path(Kind::Leases, key);
    if let Err(error) = fs::create_dir_all(path.parent().expect("lease has a parent")) {
        eprintln!("nanoci: lease directory: {error}; running without single flight");
        return Outcome::Run {
            lease: None,
            waited_ms: 0,
        };
    }
    let mut watched: Option<u64> = None;
    let mut poll_ms = POLL_FIRST_MS;
    loop {
        match try_acquire(&path) {
            Ok(Some(file)) => {
                // Whoever held it may have just finished.
                if let Some(record) = store.read(Kind::Results, key) {
                    return Outcome::Hit {
                        record,
                        waited_ms: waited(),
                        remote: false,
                    };
                }
                if let Some(record) = shared_failure(store, key, watched) {
                    return Outcome::SharedFailure {
                        record,
                        waited_ms: waited(),
                    };
                }
                let flight = new_flight();
                if let Err(error) = write_holder(&file, flight) {
                    eprintln!("nanoci: lease record: {error}");
                }
                let remote_lease = match remote {
                    None => None,
                    Some(remote) => match fly_remote(store, remote, key, flight, started, wait_max)
                    {
                        RemoteStep::Run(lease) => lease,
                        // Already in the local store; the local flock drops after it is written.
                        RemoteStep::Hit(record) => {
                            return Outcome::Hit {
                                record,
                                waited_ms: waited(),
                                remote: true,
                            };
                        }
                        RemoteStep::Failure(record) => {
                            return Outcome::SharedFailure {
                                record,
                                waited_ms: waited(),
                            };
                        }
                    },
                };
                return Outcome::Run {
                    lease: Some(Lease {
                        remote: remote_lease,
                        _file: file,
                        flight,
                    }),
                    waited_ms: waited(),
                };
            }
            Ok(None) => {
                if let Some(flight) = read_holder(&path) {
                    watched = Some(flight);
                }
                if let Some(record) = store.read(Kind::Results, key) {
                    return Outcome::Hit {
                        record,
                        waited_ms: waited(),
                        remote: false,
                    };
                }
                if started.elapsed() >= wait_max {
                    eprintln!(
                        "nanoci: waited {} s on another run of this key; running without the lease",
                        started.elapsed().as_secs()
                    );
                    return Outcome::Run {
                        lease: None,
                        waited_ms: waited(),
                    };
                }
                std::thread::sleep(Duration::from_millis(poll_ms));
                poll_ms = (poll_ms * 2).min(POLL_MAX_MS);
            }
            Err(error) => {
                eprintln!("nanoci: lease: {error}; running without single flight");
                return Outcome::Run {
                    lease: None,
                    waited_ms: waited(),
                };
            }
        }
    }
}

enum RemoteStep {
    Run(Option<RemoteLease>),
    Hit(Record),
    Failure(Record),
}

/// A remote result, copied into the local store.
fn remote_result(store: &Store, remote: &Remote, key: &Digest) -> Option<Record> {
    let record = remote.fetch(store, Kind::Results, key, |_| true).ok()??;
    store.write(Kind::Results, key, &record).ok()?;
    Some(record)
}

/// The failure of remote flight `watched`, copied into the local store under the local flight,
/// so the local waiters on this caller share it too.
fn remote_failure(
    store: &Store,
    remote: &Remote,
    key: &Digest,
    watched: u64,
    flight: u64,
) -> Option<Record> {
    let mut record = remote
        .fetch(store, Kind::Failures, key, |record| {
            record.flight == watched
        })
        .ok()??;
    record.flight = flight;
    store.write(Kind::Failures, key, &record).ok()?;
    Some(record)
}

/// Called with the local lease held: claim the remote lease, or wait on the machine that has it.
fn fly_remote(
    store: &Store,
    remote: &Remote,
    key: &Digest,
    flight: u64,
    started: Instant,
    wait_max: Duration,
) -> RemoteStep {
    let mut watched: Option<u64> = None;
    let mut poll_ms = REMOTE_POLL_FIRST_MS;
    loop {
        match remote.lease(Verb::Claim, key, flight) {
            Ok(Answer::Granted { ttl_ms }) => {
                let lease = RemoteLease::start(remote.clone(), *key, flight, ttl_ms);
                // The holder elsewhere may have just finished.
                if let Some(record) = remote_result(store, remote, key) {
                    return RemoteStep::Hit(record);
                }
                if let Some(watched) = watched
                    && let Some(record) = remote_failure(store, remote, key, watched, flight)
                {
                    return RemoteStep::Failure(record);
                }
                return RemoteStep::Run(Some(lease));
            }
            Ok(Answer::Held { flight: holder, .. }) => {
                watched = Some(holder);
                if let Some(record) = remote_result(store, remote, key) {
                    return RemoteStep::Hit(record);
                }
                if let Some(record) = remote_failure(store, remote, key, holder, flight) {
                    return RemoteStep::Failure(record);
                }
                if started.elapsed() >= wait_max {
                    eprintln!(
                        "nanoci: waited {} s on another machine's run of this key; running without the remote lease",
                        started.elapsed().as_secs()
                    );
                    return RemoteStep::Run(None);
                }
                std::thread::sleep(Duration::from_millis(poll_ms));
                poll_ms = (poll_ms * 2).min(REMOTE_POLL_MAX_MS);
            }
            Ok(answer) => {
                eprintln!(
                    "nanoci: remote answered a claim with {answer:?}; running without the remote lease"
                );
                return RemoteStep::Run(None);
            }
            // Unreachable: `Remote` has already warned once.
            Err(_) => return RemoteStep::Run(None),
        }
    }
}

fn shared_failure(store: &Store, key: &Digest, watched: Option<u64>) -> Option<Record> {
    let watched = watched?;
    store
        .read(Kind::Failures, key)
        .filter(|record| record.flight == watched)
}

fn try_acquire(path: &std::path::Path) -> io::Result<Option<File>> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)?;
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(error)) => Err(error),
    }
}

fn write_holder(file: &File, flight: u64) -> io::Result<()> {
    let text = format!("flight {flight} pid {}\n", std::process::id());
    assert!(text.len() <= LEASE_RECORD_BYTES_MAX);
    file.set_len(0)?;
    file.write_all_at(text.as_bytes(), 0)
}

fn read_holder(path: &std::path::Path) -> Option<u64> {
    let bytes = fs::read(path).ok()?;
    if bytes.len() > LEASE_RECORD_BYTES_MAX {
        return None;
    }
    let text = std::str::from_utf8(&bytes).ok()?;
    text.strip_prefix("flight ")?
        .split(' ')
        .next()?
        .parse()
        .ok()
}

fn new_flight() -> u64 {
    // Unique enough across processes: time, pid and a per-process counter, mixed.
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let mut seed = crate::sha256::Sha256::new();
    seed.update(&crate::store::now_ns().to_le_bytes());
    seed.update(&std::process::id().to_le_bytes());
    seed.update(&NEXT.fetch_add(1, Ordering::Relaxed).to_le_bytes());
    let digest = seed.finish();
    u64::from_le_bytes(digest[..8].try_into().expect("8 bytes")).max(1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn holder_record_round_trips() {
        let dir = std::env::temp_dir().join(crate::store::temporary_name("nanoci-lease-test"));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("lease");
        let file = try_acquire(&path).unwrap().expect("free lease");
        write_holder(&file, 77).unwrap();
        assert_eq!(read_holder(&path), Some(77));
        // A second handle sees it held.
        assert!(try_acquire(&path).unwrap().is_none());
        drop(file);
        assert!(try_acquire(&path).unwrap().is_some());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn flights_differ() {
        assert_ne!(new_flight(), new_flight());
    }
}
