# Fuzzing cowtree on Linux

The two libFuzzer targets exercise public, in-memory Rust interfaces. They can be run from the repository root with Rust nightly and cargo-fuzz (tested with rustc 1.97.0-nightly, commit `913e4bea8`, and cargo-fuzz 0.13.2). The standalone Cargo workspace has its own lockfile.

`add_path` reads NUL-separated Unix argv, including invalid UTF-8, and checks that any intercepted path came from the request. It also constructs supported calls with optional branch, detach, and start point arguments and checks the exact path bytes with options and the `--` boundary in different positions. It checks delegation for an unsupported option and surplus operands.

`workspace_manifest` decodes raw JSON as a workspace manifest and checks canonical round trips and preservation of recognized metadata. A second input interpretation varies a legacy manifest's generation and path fields on every iteration. Its oracle checks exact path bytes, NUL rejection, string and byte-array encodings, invalid types, legacy defaults, and preservation of 64-bit counters. Fuzz inputs never select files to open or programs to run.

## Run

Install the tools if needed. Use an isolated Cargo target directory when running this in parallel with a different source checkout.

```sh
rustup toolchain install nightly
cargo install cargo-fuzz --version 0.13.2 --locked
cargo +nightly metadata --manifest-path fuzz/Cargo.toml --locked --format-version 1 >/dev/null
cargo +nightly fuzz build
for target in add_path workspace_manifest; do
    mkdir -p "fuzz/corpus/$target"
    cargo +nightly fuzz run "$target" "fuzz/corpus/$target" "fuzz/seeds/$target" -- \
        -seed=3416 -runs=100000 -max_len=2048 -print_final_stats=1 || exit 1
done
```

libFuzzer writes new inputs to the first corpus directory. Committed seeds live in the second directory. For a longer campaign, change the run count or replace `-runs=100000` with `-max_total_time=3600`. The reported `cov` and `ft` values count instrumentation edges and features across the linked binary.

## Replay and minimize

For a seed or saved failure, pass the file itself. This command replays the included non-UTF-8 argument fixture.

```sh
cargo +nightly fuzz run add_path fuzz/seeds/add_path/non-utf8
```

On a failure, use the artifact filename printed by libFuzzer as `input`, and the corresponding target as `target`. The minimized input can be replayed the same way.

```sh
target=add_path
input=fuzz/artifacts/add_path/crash-REPLACE_WITH_HASH
cargo +nightly fuzz run "$target" "$input"
cargo +nightly fuzz tmin "$target" "$input"
```

## Workspace lifecycle sequences

Run `python3 tests/cowtree_lifecycle_fuzz.py /path/to/cowtree` to exercise
the Git-checkout backend in disposable repositories. Four deterministic
seeds mix allocation, path reuse, ignored and tracked edits, native removal,
locks, worktree-private commits, repair, launcher calls and ephemeral GC.
After each step the model checks files, private refs, Git registrations and
whether a retained directory can see a later allocation. Use
`--seed NUMBER --steps COUNT` to replay or extend a sequence.
