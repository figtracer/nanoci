//! `nanoci serve`: the remote store (see `remote` for the protocol). It keeps its data in an
//! ordinary nanoci store and holds remote leases in memory: a restart forgets the leases, so a
//! holder's next renew answers `lost`, which costs at worst one duplicate run.
//!
//! There is no authentication. Anyone who can reach the port can store results that others will
//! replay, so listen on loopback or a trusted network only.

use crate::exec::CAPTURE_BYTES_MAX;
use crate::http::{self, Body, Request};
use crate::remote::{Answer, LEASE_BODY_BYTES_MAX, Verb};
use crate::sha256::{self, Digest, Sha256};
use crate::store::{self, Kind, Record, Store, Stream};
use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File};
use std::io::{self, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

pub const LISTEN_DEFAULT: &str = "127.0.0.1:7979";
pub const LEASE_TTL_DEFAULT_MS: u64 = 30_000;
pub const CONNECTIONS_MAX: usize = 512;

struct Holder {
    flight: u64,
    granted_ms: u64,
    expires_ms: u64,
}

struct Server {
    store: Store,
    ttl_ms: u64,
    leases: Mutex<HashMap<Digest, Holder>>,
    stats: Mutex<BTreeMap<&'static str, u64>>,
    active: AtomicUsize,
}

impl Server {
    fn count(&self, name: &'static str) {
        *self.stats.lock().expect("stats").entry(name).or_default() += 1;
    }
}

pub fn serve(args: &[String]) -> i32 {
    let mut listen = LISTEN_DEFAULT.to_string();
    let mut ttl_ms = LEASE_TTL_DEFAULT_MS;
    let mut index = 0;
    while index < args.len() {
        let Some(value) = args.get(index + 1) else {
            eprintln!("nanoci: {} needs a value", args[index]);
            return 2;
        };
        match args[index].as_str() {
            "--listen" => listen = value.clone(),
            "--lease-ttl-ms" => match value.parse::<u64>() {
                Ok(value) if value >= 100 => ttl_ms = value,
                _ => {
                    eprintln!("nanoci: --lease-ttl-ms takes at least 100");
                    return 2;
                }
            },
            other => {
                eprintln!("nanoci: unknown serve option {other}");
                return 2;
            }
        }
        index += 2;
    }
    let store = match Store::open() {
        Ok(store) => store,
        Err(error) => {
            eprintln!("nanoci: store: {error}");
            return 125;
        }
    };
    let listener = match TcpListener::bind(&listen) {
        Ok(listener) => listener,
        Err(error) => {
            eprintln!("nanoci: listen on {listen}: {error}");
            return 125;
        }
    };
    let local = listener
        .local_addr()
        .map_or(listen.clone(), |addr| addr.to_string());
    // The first stdout line names the bound address, so `--listen 127.0.0.1:0` is usable.
    println!("listening {local}");
    let _ = io::stdout().flush();
    eprintln!("nanoci: serving {} on {local}", store.root.display());
    let server = Arc::new(Server {
        store,
        ttl_ms,
        leases: Mutex::new(HashMap::new()),
        stats: Mutex::new(BTreeMap::new()),
        active: AtomicUsize::new(0),
    });
    for stream in listener.incoming() {
        let Ok(mut stream) = stream else {
            continue;
        };
        if server.active.fetch_add(1, Ordering::AcqRel) >= CONNECTIONS_MAX {
            server.active.fetch_sub(1, Ordering::AcqRel);
            let _ = http::respond(&mut stream, 503, 5, Body::Bytes(b"busy\n"), false);
            continue;
        }
        let server = Arc::clone(&server);
        std::thread::spawn(move || {
            let _ = stream.set_read_timeout(Some(http::IO_TIMEOUT));
            let _ = stream.set_write_timeout(Some(http::IO_TIMEOUT));
            let _ = connection(&server, stream);
            server.active.fetch_sub(1, Ordering::AcqRel);
        });
    }
    0
}

enum Route {
    Record(Kind, Digest),
    Blob(Digest),
    Lease(Digest),
    Stats,
}

fn route(path: &str) -> Option<Route> {
    if path == "/v1/stats" {
        return Some(Route::Stats);
    }
    let parts: Vec<&str> = path.strip_prefix("/v1/")?.split('/').collect();
    let fanned = |fan: &str, hex: &str| -> Option<Digest> {
        let digest = sha256::parse_hex(hex)?;
        (sha256::hex(&digest) == hex && hex.get(..2) == Some(fan)).then_some(digest)
    };
    Some(match parts.as_slice() {
        ["results", fan, hex] => Route::Record(Kind::Results, fanned(fan, hex)?),
        ["failures", fan, hex] => Route::Record(Kind::Failures, fanned(fan, hex)?),
        ["blobs", fan, hex] => Route::Blob(fanned(fan, hex)?),
        ["lease", hex] => {
            let digest = sha256::parse_hex(hex)?;
            (sha256::hex(&digest) == *hex).then_some(Route::Lease(digest))?
        }
        _ => return None,
    })
}

fn connection(server: &Server, stream: TcpStream) -> io::Result<()> {
    let mut out = stream.try_clone()?;
    let request = match http::read_request(stream) {
        Ok(request) => request,
        Err(_) => return reply(&mut out, 400, b"bad request\n"),
    };
    let head_only = request.method == "HEAD";
    let Some(route) = route(&request.path) else {
        return reply(&mut out, 404, b"no such path\n");
    };
    match (request.method.as_str(), route) {
        ("GET", Route::Stats) => {
            let mut text = String::from("nanoci-serve 1\n");
            for (name, count) in server.stats.lock().expect("stats").iter() {
                text.push_str(&format!("{name} {count}\n"));
            }
            text.push_str(&format!(
                "leases_held {}\n",
                server.leases.lock().expect("leases").len()
            ));
            reply(&mut out, 200, text.as_bytes())
        }
        ("GET", Route::Record(kind, key)) => match server.store.read(kind, &key) {
            Some(record) => {
                server.count("record_hits");
                reply(&mut out, 200, record.encode().as_bytes())
            }
            None => {
                server.count("record_misses");
                reply(&mut out, 404, b"")
            }
        },
        ("PUT", Route::Record(kind, key)) => put_record(server, &mut out, kind, &key, request),
        ("GET" | "HEAD", Route::Blob(digest)) => {
            let path = server.store.blob_path(&digest);
            match fs::metadata(&path) {
                Ok(metadata) => {
                    server.count(if head_only { "blob_heads" } else { "blob_gets" });
                    http::respond(&mut out, 200, metadata.len(), Body::File(&path), head_only)
                }
                Err(_) => reply(&mut out, 404, b""),
            }
        }
        ("PUT", Route::Blob(digest)) => put_blob(server, &mut out, &digest, request),
        ("POST", Route::Lease(key)) => {
            let Ok(body) = request.body.bytes(LEASE_BODY_BYTES_MAX) else {
                return reply(&mut out, 400, b"bad lease request\n");
            };
            let Some((verb, flight)) = std::str::from_utf8(&body).ok().and_then(Verb::decode)
            else {
                return reply(&mut out, 400, b"bad lease request\n");
            };
            let answer = decide(server, &key, verb, flight, store::now_ms());
            server.count(match answer {
                Answer::Granted { .. } => "lease_granted",
                Answer::Held { .. } => "lease_held",
                Answer::Released => "lease_released",
                Answer::Lost => "lease_lost",
            });
            reply(&mut out, 200, answer.encode().as_bytes())
        }
        _ => reply(&mut out, 405, b"method not allowed\n"),
    }
}

fn reply(out: &mut TcpStream, status: u16, body: &[u8]) -> io::Result<()> {
    http::respond(out, status, body.len() as u64, Body::Bytes(body), false)
}

fn decide(server: &Server, key: &Digest, verb: Verb, flight: u64, now_ms: u64) -> Answer {
    let mut leases = server.leases.lock().expect("leases");
    let live = leases.get(key).filter(|holder| holder.expires_ms > now_ms);
    match (verb, live) {
        (Verb::Claim, Some(holder)) if holder.flight != flight => Answer::Held {
            flight: holder.flight,
            age_ms: now_ms.saturating_sub(holder.granted_ms),
        },
        (Verb::Claim, _) => {
            let granted_ms = live.map_or(now_ms, |holder| holder.granted_ms);
            leases.insert(
                *key,
                Holder {
                    flight,
                    granted_ms,
                    expires_ms: now_ms + server.ttl_ms,
                },
            );
            Answer::Granted {
                ttl_ms: server.ttl_ms,
            }
        }
        (Verb::Renew, Some(holder)) if holder.flight == flight => {
            let granted_ms = holder.granted_ms;
            leases.insert(
                *key,
                Holder {
                    flight,
                    granted_ms,
                    expires_ms: now_ms + server.ttl_ms,
                },
            );
            Answer::Granted {
                ttl_ms: server.ttl_ms,
            }
        }
        (Verb::Release, Some(holder)) if holder.flight == flight => {
            leases.remove(key);
            Answer::Released
        }
        (Verb::Renew | Verb::Release, _) => {
            // Drop an expired entry so the table does not grow with dead holders.
            if leases
                .get(key)
                .is_some_and(|holder| holder.expires_ms <= now_ms)
            {
                leases.remove(key);
            }
            Answer::Lost
        }
    }
}

fn put_record(
    server: &Server,
    out: &mut TcpStream,
    kind: Kind,
    key: &Digest,
    request: Request,
) -> io::Result<()> {
    let Ok(body) = request.body.bytes(store::RECORD_BYTES_MAX) else {
        return reply(out, 413, b"record too large\n");
    };
    let Some(record) = std::str::from_utf8(&body).ok().and_then(Record::decode) else {
        return reply(out, 400, b"bad record\n");
    };
    for stream in [&record.stdout, &record.stderr] {
        let present = fs::metadata(server.store.blob_path(&stream.digest))
            .is_ok_and(|metadata| metadata.len() == stream.len);
        if !present {
            return reply(
                out,
                409,
                format!("missing blob {}\n", sha256::hex(&stream.digest)).as_bytes(),
            );
        }
    }
    match server.store.write(kind, key, &record) {
        Ok(()) => {
            server.count("record_puts");
            reply(out, 204, b"")
        }
        Err(_) => reply(out, 500, b"write failed\n"),
    }
}

fn put_blob(
    server: &Server,
    out: &mut TcpStream,
    digest: &Digest,
    request: Request,
) -> io::Result<()> {
    let len = request.body.len;
    if len > CAPTURE_BYTES_MAX {
        return reply(out, 413, b"blob too large\n");
    }
    let tmp = server.store.tmp().join(store::temporary_name("upload"));
    let received = (|| -> io::Result<Digest> {
        let mut file = File::create(&tmp)?;
        let mut hasher = Sha256::new();
        let mut sink = Tee {
            file: &mut file,
            hasher: &mut hasher,
        };
        request.body.copy_to(&mut sink)?;
        file.sync_data()?;
        Ok(hasher.finish())
    })();
    match received {
        Ok(actual) if actual == *digest => {
            let stream = Stream {
                digest: *digest,
                len,
            };
            match server.store.adopt_blob(&tmp, &stream) {
                Ok(()) => {
                    server.count("blob_puts");
                    reply(out, 204, b"")
                }
                Err(_) => {
                    let _ = fs::remove_file(&tmp);
                    reply(out, 500, b"write failed\n")
                }
            }
        }
        Ok(_) => {
            let _ = fs::remove_file(&tmp);
            reply(out, 400, b"blob does not match its hash\n")
        }
        Err(_) => {
            let _ = fs::remove_file(&tmp);
            reply(out, 400, b"short upload\n")
        }
    }
}

struct Tee<'a> {
    file: &'a mut File,
    hasher: &'a mut Sha256,
}

impl Write for Tee<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let written = self.file.write(bytes)?;
        self.hasher.update(&bytes[..written]);
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn server(ttl_ms: u64) -> Server {
        let root = std::env::temp_dir().join(store::temporary_name("nanoci-serve-test"));
        Server {
            store: Store::at(root).unwrap(),
            ttl_ms,
            leases: Mutex::new(HashMap::new()),
            stats: Mutex::new(BTreeMap::new()),
            active: AtomicUsize::new(0),
        }
    }

    #[test]
    fn lease_table_grants_holds_expires_and_releases() {
        let server = server(1000);
        let key = sha256::digest(b"key");
        assert_eq!(
            decide(&server, &key, Verb::Claim, 1, 0),
            Answer::Granted { ttl_ms: 1000 }
        );
        assert_eq!(
            decide(&server, &key, Verb::Claim, 2, 10),
            Answer::Held {
                flight: 1,
                age_ms: 10
            }
        );
        // Claiming again as the holder is idempotent.
        assert_eq!(
            decide(&server, &key, Verb::Claim, 1, 20),
            Answer::Granted { ttl_ms: 1000 }
        );
        assert_eq!(decide(&server, &key, Verb::Renew, 2, 30), Answer::Lost);
        assert_eq!(
            decide(&server, &key, Verb::Renew, 1, 900),
            Answer::Granted { ttl_ms: 1000 }
        );
        // The renew at 900 carries it past 1000.
        assert_eq!(
            decide(&server, &key, Verb::Claim, 2, 1500),
            Answer::Held {
                flight: 1,
                age_ms: 1500
            }
        );
        // No renew: it expires, and another flight takes it.
        assert_eq!(
            decide(&server, &key, Verb::Claim, 2, 1901),
            Answer::Granted { ttl_ms: 1000 }
        );
        assert_eq!(decide(&server, &key, Verb::Renew, 1, 1902), Answer::Lost);
        assert_eq!(decide(&server, &key, Verb::Release, 1, 1903), Answer::Lost);
        assert_eq!(
            decide(&server, &key, Verb::Release, 2, 1904),
            Answer::Released
        );
        assert!(server.leases.lock().unwrap().is_empty());
        let _ = fs::remove_dir_all(&server.store.root);
    }

    #[test]
    fn routes_are_strict() {
        let key = sha256::digest(b"k");
        let hex = sha256::hex(&key);
        let fan = &hex[..2];
        assert!(matches!(
            route(&format!("/v1/results/{fan}/{hex}")),
            Some(Route::Record(Kind::Results, _))
        ));
        assert!(matches!(
            route(&format!("/v1/blobs/{fan}/{hex}")),
            Some(Route::Blob(_))
        ));
        assert!(matches!(
            route(&format!("/v1/lease/{hex}")),
            Some(Route::Lease(_))
        ));
        assert!(route(&format!("/v1/results/zz/{hex}")).is_none());
        assert!(route(&format!("/v1/results/{fan}/{}", hex.to_uppercase())).is_none());
        assert!(route(&format!("/v1/leases/{fan}/{hex}")).is_none());
        assert!(route(&format!("/v1/results/{fan}/{hex}/x")).is_none());
        assert!(route("/v1/results/../../etc/passwd").is_none());
    }
}
