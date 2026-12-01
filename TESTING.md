# Testing Guide

simgit is a single-binary CLI (canonical `simgit`, with `sg` as an equivalent
alias) with no daemon or runtime services, so testing is correspondingly small.

## Rust

```bash
cargo build      # compile the simgit and sg binaries
cargo test       # run unit and CLI integration tests
cargo clippy     # lint
cargo fmt -- --check
```

The CLI checks cover create/reuse/attach (including concurrent attaches of one
branch), persistence and GC selection, active workspace locks, failed launches,
option validation, and argument passthrough; the unit tests cover baseline
pruning, including `prune` keeping a baseline an allocation holds.
For the numbered picker, run the stdlib-only PTY test on macOS or Linux:

```bash
cargo build --locked
python3 tests/cli_picker.py
```

It verifies picker selection, invalid-number retry, cancellation, detached
worktree selection, terminal inheritance, and noninteractive rejection.
The macOS/Linux CI jobs run it after the Rust tests.

## Cowtree differential tests and fuzzing

The regular Rust suite generates eight small Git repositories. For each seed,
it gives native Git and the installed test shim identical commits and local
edits. It compares checkout bytes, symlink targets, modes, refs, HEAD, the
staged index and porcelain output. Removal must preserve the original staged,
unstaged and untracked data. Use the same Git version when replaying a failing
decimal seed.

```bash
COWTREE_GIT_FUZZ_SEED=200 COWTREE_GIT_FUZZ_CASES=128 \
  cargo test --locked --test cowtree_git generated_checkout_matches_native_git
COWTREE_GIT_FUZZ_SEED=217 COWTREE_GIT_FUZZ_CASES=1 \
  cargo test --locked --test cowtree_git generated_checkout_matches_native_git -- --nocapture
```

`COWTREE_GIT_FUZZ_BACKEND` can require `git-checkout`, `overlay`, or
`cow-clone`. Each generated case verifies the backend reported by cowtree.
Without this variable, the host's normal backend selection applies.

The [coverage-guided fuzz targets](fuzz/README.md) exercise Git argument
handling and workspace manifest decoding under AddressSanitizer. Their seed
corpora, bounded run commands and failure replay instructions are in that guide.

The environment and recovery suites also run independently.

```bash
cargo test --locked --test cowtree_lifecycle --test cowtree_env
cargo test --locked --test cowtree_env real_bun_worktree_isolation -- --ignored
```

The first command uses an offline Bun fixture for repeatable install failures.
The second requires Bun and prepares 20 worktrees against a shared snapshot store.
On a Linux host with user namespaces, a working `/dev/fuse` and
`fuse-overlayfs` in PATH, exercise foreign mounts, mount namespace visibility
and recovery of a missing snapshot with the mount recovery harness.

```bash
cargo build --locked --bin cowtree
COWTREE="$PWD/target/debug/cowtree" bash tests/cowtree_mount_recovery.sh
```

## Manual smoke test

Run this at an interactive terminal: the two picker lines below read a
selection from the tty and refuse to run without one (`workspace selection
requires a terminal`). Every other line is safe to paste into a script.

```bash
simgit=$(pwd)/target/debug/simgit
tmp=$(mktemp -d) && cd "$tmp"
git init -q && git commit -q --allow-empty -m init

"$simgit" doctor                            # identity, filesystem, CoW, worktree root
(cd / && "$simgit" --json doctor)           # outside a repo: repository fields null; cow_supported null (unwritable cwd)
"$simgit" run feature-x -- sh -c 'echo unfinished > scratch.txt'
"$simgit" run feature-x -- cat scratch.txt  # same workspace and files
"$simgit" run -- pwd                        # TTY ONLY: choose a workspace by number
"$simgit" run -- sh                         # TTY ONLY: choose any workspace for another harness/shell
"$simgit" list                              # branches, paths, persistence, locks
"$simgit" --json list                       # machine-readable
"$simgit" unlock feature-x                  # clear a stranded run lock; success when unlocked
"$simgit" gc --older-than 0s --discard-dirty  # persistent workspace remains
"$simgit" remove feature-x --discard-dirty --delete-branch
"$simgit" --json remove feature-x           # already gone: exits 0, already_absent true
git branch pr-x                             # stands in for an open pull request's branch
"$simgit" --json add --attach pr-x --ephemeral --path "$tmp-pr-x"  # existing branch, not moved
"$simgit" --json add --attach pr-x --path "$tmp-pr-y"  # refused: already checked out, names $tmp-pr-x
"$simgit" --json remove "$tmp-pr-x"         # the branch stays
"$simgit" --json prune                      # cache_busy false: no allocation is running
```

In a script or CI, drop the two picker lines and pass the branch explicitly.

## Overlay mode (Linux)

The `fuse-overlayfs` populate mode can't run on macOS, so it's exercised by an
integration script (also run by the `overlay-linux` CI job):

```bash
sudo apt-get install -y fuse-overlayfs
cargo build --release
SG="$PWD/target/release/sg" bash tests/overlay_integration.sh
```

`SIMGIT_POPULATE=reflink|overlay|checkout` forces a populate mode. The script
also unmounts live overlays to verify `repair`, stale-state cleanup, upperdir
preservation, reuse/remount through `run`, failed-unmount protection, branch
cleanup, and normal remove/GC teardown.

## CoW scaling benchmarks

These measure the physical-disk and I/O properties of `simgit add` versus
plain `git worktree`. They need a filesystem with clone support (APFS, or a
reflink-capable Linux FS). See [docs/scaling_benchmark.md](docs/scaling_benchmark.md)
for methodology and headline numbers.

Neither script is executable, so invoke them through their interpreters, the
way the overlay script above is invoked. `bench_scaling.sh` takes its inputs
from the environment; `bench_worktree_io.py` takes two positional worktrees
that hold the same untouched tracked files — one plain `git worktree`, one
`simgit add` — and it rewrites both, so create them for the run and discard
them afterwards:

```bash
simgit_repo=$(pwd)
cargo build

# disk scaling: N worktrees, du/df accounting
NFILES=400 FSIZE_KB=128 NS="1 2 4 8" bash tests/bench_scaling.sh

# hot-cache stat/read/write cost, on a disposable repository
tmp=$(mktemp -d) && cd "$tmp"
git init -q
for i in $(seq 1 200); do dd if=/dev/urandom of="f$i.bin" bs=1k count=128 2>/dev/null; done
git add . && git commit -qm init
git worktree add -q "$tmp/bench-git" HEAD
"$simgit_repo/target/debug/simgit" add bench/cow --path "$tmp/bench-cow"
python3 "$simgit_repo/tests/bench_worktree_io.py" "$tmp/bench-git" "$tmp/bench-cow"
```

Run benchmarks against disposable repositories only.
