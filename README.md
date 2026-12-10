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
```

Measured on runq's own `cargo test` (Apple Silicon macOS, through a live runq broker): two agent
worktrees starting together ran it once (7.3 s, one runq job) and the second replayed it after
waiting; a third, fresh worktree with an empty target directory got the result in 0.78 s.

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

**Execution.** A miss runs through `runq exec` when runq is on `PATH` and its broker is up, or
through `--runq PATH`; `--memory`, `--cpu-slots` and `--timeout` pass through. stdout and stderr
stream to the terminal as usual and are captured while hashed. Runs ended by a signal, by a runq
supervision error, or with more than 256 MiB of output on a stream are never stored.

## Limits

- One machine. The store is shared by every worktree and agent on the host, not across hosts.
- The key covers the repository's content, not files outside it (a global cargo config, system
  libraries). Add `--env` or `--extra` for what matters.
- Replay writes stdout, then stderr; their interleaving is not kept. Replayed output includes
  runq's own status lines from the original run.
- No garbage collection yet.
- macOS tested. Linux should work (std only, flock) but is untested.

## Next

1. **Remote store and tiers**, on the protocol nanorust's cargo driver uses: batched lookups and
   fetches, sharded servers, a cache tier per node, and a remote lease so single flight spans
   machines.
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
worktrees and concurrent processes.
