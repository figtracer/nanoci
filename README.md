<div align="center">

# nanoci

**Content-addressed command results for agent swarms.**

[Quick start](#quick-start) | [Results](docs/results.md) | [Benchmarking](docs/benchmarking.md) | [Commands](docs/cli.md) | [Design](docs/design.md)

</div>

---

nanoci runs a build or test command once per content and replays the result everywhere else.
When many agents work on one repository, most of their runs repeat a run that another agent
already did on the same files. nanoci skips those runs and gives back the stored output and exit
status.

## Highlights

- A fresh clone with no `target/` gets a 35.6 s cold `cargo test` result in 0.11 s
  ([results](docs/results.md)).
- Agents that start the same command at the same time run it once. The others wait and replay
  it, on one machine or across machines.
- The key is the content of the worktree, not its path, branch or commit. Untracked files count;
  ignored files such as `target/` do not. The real git index is never touched.
- Misses run through [runq](https://github.com/figtracer/runq) when its broker is up, so runq
  decides when a command may run and nanoci decides if it must run at all.
- One binary, standard library only, no dependencies.

## Quick start

```sh
git clone https://github.com/figtracer/nanoci.git
cd nanoci
cargo build --release --locked
cp target/release/nanoci ~/.local/bin/   # or anywhere on PATH
```

Then, in any git repository, run a command through nanoci two times:

```sh
nanoci run -- cargo test --locked -q
nanoci run -- cargo test --locked -q
nanoci stats
```

The first run executes and stores the result. The second replays the same output and exit
status:

```text
running 2 tests
..
test result: ok. 2 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s
nanoci: ran f2e8312d46f4 (exit 0, 42.6s; stored)

running 2 tests
..
test result: ok. 2 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s
nanoci: hit f2e8312d46f4 (exit 0, original run 42.6s)

               hit 1
               ran 1
          time run 42.6s
     time replayed 42.6s
```

## Share results between machines

Start one server, and point every machine at it:

```sh
nanoci serve --listen 10.0.0.5:7979                                   # on one host
NANOCI_REMOTE=10.0.0.5:7979 nanoci run -- cargo test --workspace     # on each machine
```

A local miss asks the server first and copies its result into the local store. When no machine
has a result, one machine runs the command and the others wait for it. If the running machine
dies, its lease runs out after 30 s and a waiting machine runs the command. If the server is
down, nanoci prints one warning and uses the local store only.

Narrow or widen the key when the default is wrong for a command:

```sh
nanoci run --input crates/core -- cargo test -p core       # only this subtree is keyed
nanoci run --env DATABASE_URL -- cargo test                # this variable is keyed too
nanoci key -- cargo test                                   # print the key and its inputs
```

See [commands](docs/cli.md) for all options and environment variables.

## What is and is not guaranteed

| Guarantee | |
| --- | :---: |
| A replay gives the same stdout, stderr and exit status as the stored run | Yes |
| Tracked and untracked files of the repository are part of the key | Yes |
| The command line, directory, OS, architecture and Rust toolchain are part of the key | Yes; the toolchain for cargo and rustc commands, and for any command in a repository with a root `Cargo.toml` |
| Edits made while the command runs | Detected: the result is not stored |
| Concurrent runs of one key run once, on one machine | Yes |
| Concurrent runs of one key run once, across machines (with `NANOCI_REMOTE`) | Yes, while the holder renews its lease |
| A failure is replayed | Only to the runs that waited on that run |
| Uncommitted edits in nested repositories and submodules, and files git is told to ignore changes to | Yes |
| Files outside the repository (global config, system libraries) are part of the key | No: add `--env` or `--extra` |
| A flaky or nondeterministic command is detected | No |
| The order of stdout and stderr lines relative to each other is kept | No |
| Results on the remote are authenticated | No: run the server on a trusted network |

Runs ended by a signal, by a runq supervision error, or with more than 256 MiB of output on one
stream are never stored. See [design](docs/design.md) for how the key, the store, single flight
and the remote work, and for what comes next.

## Documentation

[Commands and environment](docs/cli.md), [results](docs/results.md),
[benchmarking](docs/benchmarking.md), [design](docs/design.md) and [development](docs/dev.md).

## License

[MIT](LICENSE). Works with [runq](https://github.com/figtracer/runq).
