# nanoci

**Content-addressed command results for agent swarms, run through [runq](https://github.com/figtracer/runq).**

When many agents work on one repository, most of their builds and tests repeat work another
agent already did, on the same content. nanoci keys a command by what it runs and the content of
what it reads, stores the result of a run that passed, and replays it for every later run with
the same key, from any worktree. Agents that miss the same key at the same time run the command
once; the others wait and replay it. runq stays the per-machine broker that decides when a miss
may run; nanoci decides whether it needs to run at all.

```sh
cargo build --release
nanoci run -- cargo test --workspace          # runs, stores the result
nanoci run -- cargo test --workspace          # replays it: same output, same exit status
nanoci key -- cargo test --workspace          # the key and everything that went into it
nanoci stats                                  # hits, coalesced waits, time run and saved

nanoci serve --listen 10.0.0.5:7979           # on one host: share results between machines
NANOCI_REMOTE=10.0.0.5:7979 nanoci run -- cargo test --workspace   # on every machine
```

Measured on runq's own `cargo test` (Apple Silicon macOS, through a live runq broker): two agent
worktrees starting together ran it once (7.3 s, one runq job) and the second replayed it after
waiting; a third, fresh worktree with an empty target directory got the result in 0.78 s.

Across machines (two clones with separate local stores and one `nanoci serve`, same host): both
started a cold `cargo test` together; one ran it (35.6 s, one runq job), the other waited on the
remote lease and replayed it. A third fresh clone with no `target/` got the result in 0.11 s.

## How it works

**Key.** The worktree is staged into a throwaway index copied from the real one (so git's stat
cache does most of the work) and written as a tree: tracked and untracked files count, ignored
files such as `target/` do not, and the real index is never touched. The key hashes that tree
(or, with `--input PATH`, only those subtrees), the command line, the directory relative to the
repository root, OS and architecture, `RUSTFLAGS`-style variables plus any `--env NAME`, and
`rustc -vV` for cargo and rustc commands (`--toolchain`). Worktrees with the same content share
keys whatever their paths, branches or commits.

**Store.** `NANOCI_STORE` (default `~/.nanoci/store`): `results/` for runs that exited 0,
`failures/` for the latest failure of each key, `blobs/` for captured stdout and stderr by
SHA-256, `leases/`, and `events.log`. Every write is a temporary file renamed into place.

**Single flight.** A miss takes an exclusive flock on `leases/aa/<key>`, runs the command,
stores the record, and only then releases. Waiters poll without holding anything (20 ms doubling
to 250 ms), so they never queue behind each other and never take a runq slot. A success is
replayed by everyone. A failure is replayed only by the callers that waited on that run; a later
call runs the command again, so a flaky failure never sticks. A crash frees the lease at once
(the kernel drops the flock) and a waiter takes over. Nobody waits longer than
`NANOCI_WAIT_MAX_SECONDS` (30 minutes). A nested nanoci under a held lease never waits.

**Remote store.** `nanoci serve` shares one store between machines over HTTP/1.1 (standard
library only). With `NANOCI_REMOTE=HOST:PORT`, a local miss asks the remote for the result and
copies it, with its output blobs, into the local store. The caller that takes the local lease then
claims the remote lease, so one process per machine talks to the server about a key, and one
machine runs it. A holder renews every third of the TTL (30 s by default) and pushes blobs, then
the record, before releasing; the server refuses a record whose blobs it does not have, and checks
every blob's hash. A holder that dies stops renewing, its lease runs out, and a waiter on another
machine takes over. A failure is shared with the waiters on other machines that watched that
flight, as on one machine. An unreachable remote costs one warning and one connect timeout, then
the run goes on with the local store. `--refresh` skips the remote lookup and overwrites the
remote result.

**Execution.** A miss runs through `runq exec` when runq is on `PATH` and its broker is up, or
through `--runq PATH`; `--memory`, `--cpu-slots` and `--timeout` pass through. stdout and stderr
stream to the terminal as usual and are captured while hashed. Runs ended by a signal, by a runq
supervision error, or with more than 256 MiB of output on a stream are never stored.

## Limits

- The remote has no authentication: anyone who can reach it can store results that others
  replay. Listen on loopback or a trusted network.
- One server: no shards, no per-node tier, no batching, and one TCP connection per request.
  Remote leases live in the server's memory; a restart forgets them (at worst one duplicate run).
- Results stored before a remote was configured are not uploaded; only new runs push.
- The key covers the repository's content, not files outside it (a global cargo config, system
  libraries). Add `--env` or `--extra` for what matters.
- Replay writes stdout, then stderr; their interleaving is not kept. Replayed output includes
  runq's own status lines from the original run.
- No garbage collection yet.
- macOS tested. Linux should work (std only, flock) but is untested.

## Next

1. **Scale the remote** the way nanorust's cargo driver does: batched lookups and fetches over
   keep-alive connections, rendezvous-hashed shards, and a per-node tier so a host's processes
   share one upstream connection and one copy of each blob.
2. **Per-test keys.** Key each test by the hash of the code it reached (nanorust's reached-code
   test selection), so a test whose reached code did not change never runs.
3. **Remote execution.** Misses go to any machine with capacity, where runq admits them; workers
   fetch inputs by tree hash.
4. **Flake detection**: a key whose result differs between runs is flagged, not reused.
5. **nanoversion**: test results as data derived from a changeset, so landing can require a
   passing check without running it again.

## Develop

```sh
cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test
```

Std only, no dependencies. The integration tests in `tests/run.rs` drive real git repositories,
worktrees and concurrent processes; `tests/remote.rs` runs a real server with two "machines"
(clones with separate stores), including a holder killed mid-run.

On macOS the first launch of a freshly linked binary from a new process can take 10 to 20 s
(the system checks the binary); later launches take milliseconds. `cargo test` hits this once
per test binary.
