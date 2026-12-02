# Bun and SvelteKit workspaces

Enable the preset from a trusted checkout with a committed Bun lockfile. The
preset records the commands and authorization in the common Git directory.
Pass each local configuration file individually when enabling private copies.

```sh
cowtree enable --preset bun-sveltekit --copy-local .env.local
cowtree add -b feature/search ../search
cowtree run ../search -- bun run check
cowtree run ../search -- bun run dev
```

`--copy-local` accepts an exact, repository-relative, untracked regular file.
Its parent directories must exist in both checkouts. Destination files retain
their own edits on subsequent prepares. Copied local files have mode 0600 and
remain protected on removal. The copy allowlist lives under the common Git
directory and applies to this clone. Changing the allowlist invalidates ready
environments so the next prepare can copy newly granted files. Prepare also restores missing destination
copies and preserves edited regular files. A failed grant
does not enable a previously disabled repository. When an allowlisted package
manager configuration such as `.npmrc` is missing at the destination,
preparation validates the proposed configuration before copying it and checks
the live grant again before installation. Enabling the same preset from another
checkout uses the retained source for missing resolver files. A conflicting
local resolver file must be reconciled before replacing the grant. Re-enabling after a move updates the
copy source when cowtree can verify the original checkout. Newly granted
linked sources carry an identity in their Git registration so a later worktree
at the same path cannot supply the earlier grant. Supply the explicit
`--copy-local` paths to select a different source.

## Readiness

The adapter installs with `bun install --frozen-lockfile --backend copyfile`.
It runs the installed `@sveltejs/kit` executable with `sync` in each package
that depends on Kit. It verifies the generated tsconfig, ambient declarations,
per-route `$types.d.ts` files and the load proxies those declarations import. Bundle outputs,
route types and local configuration stay in the destination. The adapter
records the generated tsconfig at the configured Kit output path. Referencing
it from a package tsconfig or jsconfig resolves ambiguity if several old
generated directories coexist. Custom output directories remain user data on
removal. Source changes in the checked-out revision, each Kit package’s `src/routes` and
`src/params`, and Git-visible route entries named `+*` in custom routes directories enter
the readiness key. Named route matchers, process environment names, and local
development-mode dotenv files also participate. A missing type proxy may require
a full Kit type regeneration. If that would discard an unrecognized file, prepare
reports its path so the user can preserve it. Missing installed direct packages or
recorded outputs trigger preparation again. `doctor --deep` also reports
content changes to outputs recorded as manager-owned.

Enable prints project lifecycle commands. Changing the relevant lifecycle
scripts, Kit command, trusted dependency policy, project configuration or Bun
path can require a new enable. Private installs that could run changed
dependency scripts require a locally approved lockfile. A project with
arbitrary lifecycle inputs uses destination installs on subsequent launches.
A failed prepare retains the checkout. Fix the reported failure, then use
`cowtree prepare PATH`.

Inside `cowtree run`, a scoped Bun executable supplies copyfile and a private
worktree cache to install, ci, add, update and remove, including their short forms.
Other Bun commands execute the configured binary directly. An explicit path
to Bun, such as `/opt/bun/bin/bun`, uses that executable's own policy.
Workspace isolation covers managed installations. Intentional external
symlinks created by a package or the user still have their ordinary Unix
meaning.

## Dependency reuse

A SHA-256 key binds a per-repository store to the adapter version, Bun runtime,
Node version and ABI, operating system, architecture, libc, lock bytes,
workspace layout and manifests, bytes of declared patch files, and install profile.
The adapter accepts Bun JSONC workspace manifests. Unrelated fixture manifests
outside the declared workspaces do not participate in the installation key. Cold builds stage only
declared package inputs, perform a frozen install with lifecycle scripts
disabled, then inspect native modules, install scripts and symlinks before
publishing dependency directories. The esbuild transform and Rollup parser
probes exercise their selected platform binaries. Other native builds and
trusted install scripts use a workspace-local install. Custom package
configuration and environment files also take the private path. File and
external link dependencies require a separate adapter. Text Bun locks support
workspace layouts, including brace alternatives in declared patterns. Binary Bun locks support a private root-package install.

A per-key OS lock serializes builders. Two per-user installation slots bound
concurrent Bun installs across repositories. Installer processes inherit the
permit and workspace preparation lock. An interrupted launcher leaves the
workspace busy while its installer continues running. GC reclaims marked
staging directories after the builder and its installer have exited. Older
unmarked staging trees remain available for inspection. Publication flushes files,
directories and the seal before rename. The seal includes content digests
and an inode/ctime signature for fast detection of changed files in the
private store. Fresh copies create independent inodes. The workspace receipt
records the content digest of each manager-produced output. Removal checks
the complete tree again before classifying an output as disposable. Changes
under a dependency directory, including newly added ignored files, protect it.

An overlay workspace can mount a validated warm dependency tree above its
source lower when the origin is clean, at the requested HEAD, and has no
private copy allowlist. The engine pins that exact tree before mounting. After
the Git hook, the adapter checks its input key and mount ownership again.
Changes to installation inputs prepare against the workspace's upper. Cold
allocations and other backends prepare after the hook. Branch changes keep
the original mounted lower pinned until the mount is retired.

## Reproducing the environment checks

```sh
cargo test --locked --test cowtree_env -- --ignored
cargo build --locked --release --bin cowtree
python3 tests/cowtree_bun_regressions.py /absolute/path/to/cowtree
python3 tests/cowtree_env_sveltekit.py /absolute/path/to/cowtree --custom-out-dir
```

The Rust fixture launches twenty real Bun preparations using one frozen
workspace dependency graph. It checks the single publication, relative links,
isolation, scoped Bun executable, changed-script refusal, seal tampering and
local-file preservation.

The SvelteKit Python fixture needs Git, Bun, Node, the npm registry and Playwright with
Chromium. It creates a temporary home and Git repository. Its pinned SvelteKit
project has a single route. It resolves a fresh transitive lockfile once,
then uses those exact bytes for all three worktrees in that run. It times native checkout with frozen Bun install,
a cold allocation and a warm allocation in sequence. Each scenario runs its
first check and starts Vite. The warm scenario edits the route while Chromium
is open and checks for a DOM update without a full navigation. Set
`SIMGIT_POPULATE=overlay` in a working FUSE mount namespace to require and
verify the warm dependency lower. The script ejects mounted worktrees and
cleans up its fixture on success.

### Linux fixture observations (2026-12-01)

One sequential run used the Rust release binary on Debian 12, Linux
6.1.0-57-cloud-amd64, ext4, Git 2.39.5, Bun 1.3.4, Node 24.22.1,
fuse-overlayfs 1.10 and libfuse 3.14.0. The fixture pinned Kit 2.48.5,
Svelte 5.46.1, Vite 7.2.2 and svelte-check 4.3.4. Its npm metadata/download
cache was shared after lock resolution, and the cold/hit distinction refers
to cowtree's source and dependency snapshots. The warm overlay's admin marker
matched the published dependency key. Each column is elapsed seconds since
that workspace's create request.

| Scenario | Environment ready | First successful check | First Vite HTTP 200 |
| --- | ---: | ---: | ---: |
| Native linked worktree + frozen copyfile install | 10.737 | 30.004 | 45.535 |
| cowtree overlay, cold | 21.130 | 28.811 | 36.272 |
| cowtree overlay, warm dependency lower | 6.212 | 15.245 | 24.067 |

Vite startup itself took 15.531, 7.460 and 8.822 seconds respectively.
Chromium observed the warm route edit after 145 ms without a navigation.
Both mounted worktrees ejected successfully, including the modified route.
The server was shared and the experiment left its OS page caches in place.
An earlier release run on the same host measured 7.262 s for native
environment readiness and 7.589 s for the warm overlay. These individual
observations do not establish a repeatable speedup or a percentile for a user
project.

A final rerun after the large-lockfile parser fix measured native readiness,
first check and first development response at 1.027, 2.942 and 4.947 seconds.
The warm overlay took 2.068, 4.260 and 6.680 seconds respectively, with a
100 ms HMR update. Cold overlay took 7.677, 11.097 and 14.390 seconds.
The change in ordering across runs matters when choosing a backend for a
particular application and server.
