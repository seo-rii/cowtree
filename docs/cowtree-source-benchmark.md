# Source worktree baseline

`tests/cowtree_source_bench.py` times creation and the first clean
`git status --porcelain -z` on a repeatable local Git repository. The fixture
contains numbered files with deterministic bytes across sixteen directories.
One wave runs the selected number of adds concurrently against one clone;
the three programs receive independent clones of the same seed. Each process
gets its own branch and final path. A barrier releases all participants,
program order rotates between waves, and worktrees retire after the timed
region. The script verifies the reported backend and clean status.

To repeat the checkout measurement from a clone of the fork, build cowtree and
the pinned upstream `simgit` in separate target directories, then run the script
with their binary paths.

```sh
python3 tests/cowtree_source_bench.py \
  --upstream /path/to/pinned/simgit --cowtree /path/to/cowtree \
  --files 256 --bytes 512 --samples 3 --jobs 1 5 20
```

For the warm source-snapshot test, add `--backend overlay --cache warm` and
provide a working `fuse-overlayfs` executable in the invoking mount namespace.
A primer workspace is created and removed before each measured wave.
`--cache cold` starts each wave with a fresh clone and empty manager store.
The script leaves the operating system's page cache alone. Native Git always
uses its normal checkout for the comparison. The machine-readable output
includes separate creation, first-status and combined latencies, binary hashes,
kernel, filesystem and load averages. The timer uses a monotonic clock and
rounds milliseconds to one decimal place. The reported quantiles use nearest
rank across all workspace requests at each concurrency.

## Debian 12 measurement on 2026-12-01

The seed contained 256 files of 512 bytes each (128 KiB total file contents).
Three waves per concurrency produced 3, 15 and 60 observations per program,
respectively. All 468 measured allocations completed and returned a clean
first status. The host reported Linux 6.1.0-57-cloud-amd64, x86_64, ext4
(the `stat -f` family label was `ext2/ext3`), Git 2.39.5 and eight CPUs in
the benchmark's affinity mask. The warm overlay run used fuse-overlayfs 1.10
and libfuse 3.14.0 inside a private user and mount namespace. The Rust tools
were local debug builds. Upstream simgit was pinned at
`4d4ff48e08febb623c77a355797cd969a44b1804`.

Other work ran on the server during sampling. One-minute load averages ranged
from 22.2 at checkout start to 29.0 between runs and 38.2 at overlay completion.
Single-workspace p95 is the slowest of three requests. Each matrix used a
frozen copy of its binaries. Cowtree changed between the two matrices during
development, so comparisons among tools within a matrix are the appropriate
unit. The results include source checkout and a status probe. Dependency
install, SvelteKit startup, HMR, and physical disk allocation were outside
these timing intervals.

### Forced checkout

Cowtree binary SHA-256 `8b655a82a14da4a1dff41f83941476cff4d66b1daf0e7a361b9e32d97cb96a0a`.

| Program | Concurrent additions | Add p50 / p95 (ms) | First status p50 / p95 (ms) | Add through status p50 / p95 (ms) |
| --- | ---: | ---: | ---: | ---: |
| Git | 1 | 190.0 / 203.4 | 44.4 / 48.1 | 234.4 / 251.5 |
| simgit | 1 | 528.2 / 646.6 | 28.4 / 80.1 | 556.7 / 726.8 |
| cowtree | 1 | 703.6 / 739.3 | 40.3 / 83.3 | 779.7 / 785.3 |
| Git | 5 | 210.4 / 347.4 | 38.3 / 89.1 | 266.0 / 375.1 |
| simgit | 5 | 470.7 / 693.4 | 37.7 / 76.4 | 487.0 / 730.1 |
| cowtree | 5 | 695.8 / 809.1 | 40.6 / 68.4 | 736.5 / 851.0 |
| Git | 20 | 386.7 / 548.9 | 92.3 / 191.6 | 510.4 / 634.1 |
| simgit | 20 | 970.2 / 1565.7 | 33.6 / 62.9 | 1018.0 / 1594.4 |
| cowtree | 20 | 1095.2 / 1419.8 | 91.9 / 194.3 | 1191.4 / 1481.2 |

### Warm overlay source snapshot

Cowtree binary SHA-256 `dd530cb9f94584377d6eef11bebd632b0714de3c057e82bd22989961953f9678`.

| Program | Concurrent additions | Add p50 / p95 (ms) | First status p50 / p95 (ms) | Add through status p50 / p95 (ms) |
| --- | ---: | ---: | ---: | ---: |
| Git | 1 | 168.2 / 292.6 | 34.9 / 35.5 | 198.4 / 328.2 |
| simgit | 1 | 392.7 / 446.4 | 30.7 / 48.4 | 423.5 / 494.8 |
| cowtree | 1 | 1145.1 / 1170.5 | 35.7 / 51.1 | 1180.8 / 1221.7 |
| Git | 5 | 250.5 / 352.9 | 35.5 / 92.0 | 283.3 / 390.4 |
| simgit | 5 | 650.5 / 1098.7 | 37.0 / 90.8 | 675.3 / 1161.1 |
| cowtree | 5 | 1051.1 / 3822.6 | 53.3 / 96.3 | 1121.4 / 3863.7 |
| Git | 20 | 401.7 / 716.2 | 91.4 / 239.2 | 503.0 / 755.2 |
| simgit | 20 | 1232.6 / 2124.7 | 35.3 / 65.2 | 1277.6 / 2157.0 |
| cowtree | 20 | 1792.5 / 2144.5 | 85.9 / 262.4 | 1921.6 / 2251.7 |

Native Git had the lowest median time to a clean status at each concurrency on this small source-only fixture.
