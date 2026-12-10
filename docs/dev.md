# Development

```sh
cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test
```

Standard library only, no dependencies. Keep it that way: the HTTP layer in `src/http.rs` is
the minimum the remote store needs.

| File | Contents |
| --- | --- |
| `src/key.rs` | The cache key: worktree tree, command, directory, environment, toolchain. |
| `src/store.rs` | The local store and the record format. |
| `src/flight.rs` | Single flight: the local flock lease, then the remote lease. |
| `src/exec.rs` | Running a command, through runq or directly, with capture. |
| `src/remote.rs` | The remote protocol and its client. |
| `src/serve.rs` | `nanoci serve`. |
| `src/http.rs` | Minimal HTTP/1.1, one request per connection. |
| `src/sha256.rs` | SHA-256. |

The tests in `tests/run.rs` drive real git repositories, worktrees and concurrent processes.
`tests/remote.rs` runs a real server with two "machines" (clones with separate stores),
including a holder killed mid-run.

On macOS the first launch of a freshly linked binary from a new process can take 10 to 20 s,
while the system checks the binary. Later launches take milliseconds. `cargo test` hits this
once per test binary, so the remote suite takes about 13 s.
