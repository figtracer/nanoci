# Benchmarking

`bench/run.py` compares nanoci with other ways to reuse Rust builds when several agents work in
worktrees of one repository. It needs Python 3 and git; sccache is needed for its setups.

```bash
python3 bench/run.py --repo ~/src/project --edit-file crates/core/src/lib.rs \
  --cmd 'cargo clippy --workspace --all-targets --locked -- -D warnings' --out ~/bench/project
```

The command, run with `sh -c`, is the workload. `--smoke` runs every scenario once with 2 workers;
use it with a small crate to check the harness, not to measure.

## Scenarios and setups

| Scenario | What happens |
|---|---|
| `s1` | One agent ran the command; a new worktree with the same content and an empty target runs it. |
| `s2` | The same worktree runs it again with no change. |
| `s3` | `--workers` new worktrees with identical content and empty caches start at once. |
| `s3b` | After one warm run, `--workers` worktrees with the same new edit start at once. |
| `s4` | One edit to `--edit-file` after `s1`. For nanoci alone the target is empty, as after a hit. |
| `s5` | The `s4` edit reverted. |

Setups: `baseline` (own target per worktree), `shared` (one `CARGO_TARGET_DIR`), `sccache`,
`nanoci`, `nanoci+shared` and `nanoci+sccache`. Each sample gets fresh private state: its own
target dirs, sccache cache and port, and nanoci store.

## Output

`OUT/results.jsonl` has one line per sample: wall time, compiled units, build-dir lock waits,
nanoci events and key time per worker (from `NANOCI_REPORT`), sccache hits and misses, the load
before and after, and whether the sample is valid. `OUT/machine.json` records the machine, the
toolchain and tool versions. `--summary` prints the median table. `OUT/DONE` marks a full run.

## Rules, and why

Each rule comes from a mistake in an earlier run.

| Rule | Reason |
|---|---|
| Count work, not only time: compiled units, lock waits, nanoci events, sccache hits. | Wall time on a shared machine varied 2x with the load of other jobs. Counts do not. |
| A sample that skipped the work its scenario needs is invalid and stops the run. | A relaunched run found its clones gone and recorded 0.4 s "cold builds" that built nothing. |
| A nanoci replay counts zero units. | A hit replays the original stderr, `Checking` lines included. |
| Count only build-directory lock waits as contention. | Cargo also waits on the package cache lock, even with separate targets. |
| Use a private sccache cache and port, and check the server's cache dir before every use; never stop a server that is not ours. | A fixed port collided with another session's sccache server, which then mixed both caches. |
| Clone the repository; never build in it. | A benchmark must not change the user's checkout or its `.git`. |
| Wait for a quiet machine; record the load and mark samples above `--max-load` (default cores/4) as noisy. | The load ranged from 1 to 50 during one run. |
| Rotate and reverse the setup order each repetition; report medians and the range of at least 3 runs. | Heat and other load drift over a run, and favor whichever setup goes first. |
| Run each binary once before timing. | On macOS the first launch of a freshly linked binary stalls 10-20 s. |
| One harness per output dir; rerunning resumes and skips valid samples. | A background chain died, and another copy was started over it. |
| Report nanoci's original run time as "replayed", not "saved". | A hit after a warm build would have been fast anyway. |

## Where to run

Full runs build large workspaces many times in parallel. Run them on a dedicated machine, such
as a cloud VM, not on a laptop that is also doing other work. On a shared machine use `--smoke`
on a small crate, and hold the machine's build lock if it has one.
