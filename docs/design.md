# Design

nanoci decides whether a command must run. [runq](https://github.com/figtracer/runq) decides
when it may run. The two stay separate: runq is a small per-machine broker, and nanoci is the
cache and the coordination on top of it.

## Key

The worktree is staged into a throwaway index, copied from the real one so git's stat cache
does most of the work, and written as a tree. Tracked and untracked files count. Ignored files
such as `target/` do not. The real index is never touched.

The key is the SHA-256 of length-prefixed fields:

- a format version, the OS and the architecture;
- the directory relative to the repository root;
- each argument of the command;
- the tree of the worktree, or with `--input PATH` the subtree of each path;
- the keyed environment variables and their values;
- `rustc -vV` for Rust commands (`--toolchain`);
- each `--extra` text.

Worktrees with the same content share keys whatever their paths, branches or commits.
`nanoci key` prints the fields.

The throwaway index drops git's assume-unchanged and skip-worktree flags, so flagged files are
keyed by their content. A nested repository or checked-out submodule is keyed by its own
worktree tree, not only by its HEAD commit. An `--input` file that git ignores is keyed by its
bytes; an ignored directory is refused, since it may be a build directory of any size. Blobs that
git writes while staging go to `tmp/git-objects` in the store, with the repository's objects as an
alternate, so keying never writes to the repository.

`run` computes the key again after the command exits. If it changed, files were edited during
the run (by another agent, or by the command itself), and the result is not stored.

## Store

`NANOCI_STORE`, default `~/.nanoci/store`:

| Path | Contents |
| --- | --- |
| `results/aa/<key>` | The record of a run that exited 0. Any later run with the key reuses it. |
| `failures/aa/<key>` | The record of the latest failed run, tagged with its flight. |
| `blobs/aa/<sha256>` | Captured stdout and stderr, shared between records. |
| `leases/aa/<key>` | Single-flight lock files. |
| `events.log` | One line per hit, wait and run, read by `nanoci stats`. |

A record holds the exit status, the duration, the flight id and the digest and size of each
stream. Every write is a temporary file renamed into place, so readers never see a partial
record and many processes can share one store. A record is used only when both of its blobs are
present with the right sizes.

## Single flight

A miss takes an exclusive flock on `leases/aa/<key>`, runs the command, stores the record, and
only then releases the lock. Waiters poll without holding anything (20 ms, doubling to 250 ms),
so they never queue behind each other and never take a runq slot.

A success is replayed by everyone. A failure is replayed only by the callers that waited on that
run, so a flaky failure never sticks: a later call runs the command again. A crash frees the
lease at once, because the kernel drops the flock, and a waiter takes over. Nobody waits longer
than `NANOCI_WAIT_MAX_SECONDS` (30 minutes). A nested nanoci under a held lease never waits.

## Remote store

`nanoci serve` shares one store between machines over HTTP/1.1:

| Request | Effect |
| --- | --- |
| `GET`, `PUT /v1/results/aa/<key>` and `/v1/failures/aa/<key>` | Records. The server refuses a record whose blobs it does not have. |
| `GET`, `HEAD`, `PUT /v1/blobs/aa/<sha256>` | Captured output. The server checks the hash. |
| `POST /v1/lease/<key>` with `claim`, `renew` or `release` and a flight id | The remote lease. Answers: `granted <ttl_ms>`, `held <flight> <age_ms>`, `released`, `lost`. |
| `GET /v1/stats` | Counters. |

With `NANOCI_REMOTE`, a local miss asks the remote for a result and copies it, with its blobs,
into the local store. The caller that takes the local lease then claims the remote lease. So one
process per machine talks to the server about a key, and one machine runs it. Local waiters wait
on the local lease as before.

The holder renews its lease every third of the TTL (30 s by default). It pushes the blobs, then
the record, and only then releases. A holder that dies stops renewing, its lease runs out, and a
waiter on another machine takes over. A waiter on another machine replays a failure only if it
came from the flight it watched, as on one machine; it copies that failure into its local store
under its own flight, so its local waiters share it too.

An unreachable remote costs one warning and one connect timeout, then the run goes on with the
local store. The server keeps leases in memory: a restart forgets them, which costs at most one
duplicate run.

## Execution

A miss runs through `runq exec` when runq is on `PATH` and its broker is up, or through
`--runq PATH`. `--memory`, `--cpu-slots` and `--timeout` pass through. stdout and stderr stream
to the terminal as usual and are captured while they are hashed. Runs ended by a signal, by a
runq supervision error, or with more than 256 MiB of output on one stream are never stored.

## Limits

- The remote has no authentication. Anyone who can reach it can store results that others
  replay.
- One server: no shards, no per-node tier, no batching, and one TCP connection per request.
- Results stored before a remote was set are not uploaded. Only new runs push.
- The key covers the content of the repository, not files outside it, such as a global cargo
  config or system libraries. Add `--env` or `--extra` for what matters.
- Replay writes stdout, then stderr, so their interleaving is lost. Replayed output includes
  runq's own status lines from the original run.
- No garbage collection yet, of results or of `tmp/git-objects`.
- A nested repository with no commit makes `git add` fail, so commands in the outer repository
  run uncached.
- A command that writes files git does not ignore changes its own key, so it never stores.
- Tested on macOS. Linux should work (standard library and flock only) but is not tested.

## Next

1. **Scale the remote** the way nanorust's cargo driver does: batched lookups and fetches over
   keep-alive connections, rendezvous-hashed shards, and a per-node tier so the processes of a
   host share one upstream connection and one copy of each blob.
2. **Per-test keys.** Key each test by the hash of the code it reached (nanorust's reached-code
   test selection), so a test whose reached code did not change never runs.
3. **Remote execution.** Misses go to any machine with capacity, where runq admits them. Workers
   fetch inputs by tree hash.
4. **Flake detection.** A key whose result differs between runs is flagged, not reused.
5. **nanoversion.** Test results as data derived from a changeset, so landing can require a
   passing check without running it again.
