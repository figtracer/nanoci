# Commands

```text
nanoci run [OPTIONS] -- COMMAND [ARG...]   reuse a stored result, or run the command once
nanoci key [OPTIONS] -- COMMAND [ARG...]   print the cache key and what went into it
nanoci stats                               count hits, misses and time replayed
nanoci serve [--listen ADDR] [--lease-ttl-ms N]
                                           share this store with other machines
```

## `run` and `key` options

| Option | Effect |
| --- | --- |
| `--input PATH` | Key only this path of the repository (repeatable). Default: the whole repository. A missing path is keyed as absent. A file git ignores is keyed by its bytes; a directory git ignores is refused. |
| `--env NAME` | Key the value of this environment variable (repeatable). |
| `--extra TEXT` | Key any other text (repeatable). |
| `--toolchain auto\|rust\|none` | `auto` keys `rustc -vV` when the command is `cargo`, `rustc`, `rustdoc`, `cargo-nextest` or `clippy-driver`, or when the repository has a root `Cargo.toml`. `rust` always keys it; `none` never does. Default `auto`. |
| `--refresh` | Run even when a result is stored, then replace it. Skips the remote lookup and overwrites the remote result. |
| `--runq PATH\|off\|auto` | Run misses through this runq. `auto` uses `runq` on `PATH` when its broker socket exists. Default `auto`. |
| `--memory SIZE`, `--cpu-slots N`, `--timeout SECONDS` | Passed to `runq exec`. |

These environment variables are always keyed: `RUSTFLAGS`, `RUSTDOCFLAGS`,
`CARGO_ENCODED_RUSTFLAGS`, `CARGO_BUILD_TARGET`, `CARGO_BUILD_RUSTFLAGS`, `RUSTUP_TOOLCHAIN`
and `RUST_MIN_STACK`.

Outside a git repository, `run` runs the command uncached.

## Notes on stderr

`run` writes one line to stderr after the command's own output:

| Note | Meaning |
| --- | --- |
| `hit KEY` | Replayed a local result. |
| `remote-hit KEY` | Replayed a result copied from the remote. |
| `coalesced KEY` / `remote-coalesced KEY` | Waited on a run of the same key, on this machine or another, then replayed it. |
| `KEY failed in the run this one waited on` | Replayed the failure of the run it waited on. A new call runs again. |
| `ran KEY (...; stored)` | Ran the command and stored the result. `stored, pushed` when it also went to the remote. |
| `ran KEY (...; failed, not reused)` | Ran the command; it failed. |
| `ran KEY (...; inputs changed during the run, not stored)` | Files changed while the command ran, so the result matches neither state. |

Set `NANOCI_QUIET=1` to drop these notes.

## `serve`

| Option | Effect |
| --- | --- |
| `--listen ADDR` | Address to listen on. Default `127.0.0.1:7979`. Port `0` picks a free port. |
| `--lease-ttl-ms N` | How long a remote lease lives without a renew. Default 30000, minimum 100. |

The first line on stdout is `listening ADDR`, the bound address. The server keeps its data in
the store named by `NANOCI_STORE`. `GET /v1/stats` returns its counters. The server has no
authentication.

## Environment

| Variable | Effect |
| --- | --- |
| `NANOCI_STORE` | The local store. Default `~/.nanoci/store`. |
| `NANOCI_REMOTE` | `HOST:PORT` of a `nanoci serve`. Unset: local store only. |
| `NANOCI_RUNQ` | Same as `--runq`. |
| `NANOCI_WAIT_MAX_SECONDS` | The longest a run waits on another run of its key. Default 1800. |
| `NANOCI_QUIET` | `1` drops the notes on stderr. |
| `NANOCI_REPORT` | A file. Each `run` appends one JSON line to it with its outcome; see below. |
| `NANOCI_LEASE_HELD` | Set by nanoci for the command it runs, so a nested nanoci never waits on its parent. |
| `RUNQ_SOCKET` | The runq socket that `--runq auto` looks for. |

## `NANOCI_REPORT`

Scripts and benchmarks read this instead of the notes on stderr. Each `nanoci run` appends one
line, in one write, so concurrent runs never interleave. Fields:

| Field | Meaning |
|---|---|
| `report` | Format version, now 1. |
| `exit` | The exit code nanoci returned. |
| `wall_ms` | Time of the whole `nanoci run` call, keying and replay included. |
| `event` | `ran`, `hit`, `coalesced`, `remote-hit`, `remote-coalesced`, `coalesced-failure`, `uncached` or `spawn-failed`. |
| `key` | The full key, when there is one. |
| `key_ms` | Time spent computing the key. |
| `waited_ms` | Time spent waiting on another run of the same key. |
| `replayed_ms` | For a replay: how long the original run took. |
| `ran_ms` | For `ran`: how long the command took. |
| `stored`, `pushed` | For `ran`: whether the result went to the store and the remote. |
| `reason` | For `ran`, `uncached` and `spawn-failed`: why, in words. |

