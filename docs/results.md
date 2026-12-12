# Results

All measurements are on Apple Silicon macOS, on runq's own `cargo test`.

## One machine

Through a live runq broker, with three worktrees of runq sharing one local store:

| Run | Result |
| --- | --- |
| Two worktrees start `cargo test --locked -q --bins` together | One runs it (7.3 s, one runq job). The other waits 7.7 s and replays it. |
| A third worktree with an empty `target/` | Replays the result in 0.78 s. |
| An edit to `src/wire.rs` | New key, not stored, so the command runs. |

`nanoci stats` after these runs: 1 ran, 1 coalesced, 1 hit, 7.3 s run, 14.7 s replayed.

## Across machines

Three clones of runq, each with its own local store, sharing one `nanoci serve`, with misses
through runq. The clones are on one host, so this checks the protocol, not network latency.

| Run | Result |
| --- | --- |
| Clones A and B start a cold `cargo test --locked -q --bins` together | A runs it (35.6 s, one runq job) and pushes it. B waits on the remote lease and replays it. |
| Fresh clone C, no `target/` | Gets the result from the remote in 0.11 s. |
| An edit on C | New key, not stored. |

Server counters after these runs: 1 record put, 2 blob puts, 2 record hits, 4 blob gets.

## Single command, first run and replay

From the quick start, `cargo test --locked -q` on a fresh clone of runq: the first run takes
42.6 s and is stored, and the second is a hit with the same output.
