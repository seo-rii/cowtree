# Cowtree on a single-user Linux host

Install the fork's binary in a user-controlled directory. With a checkout of
this repository and a Rust toolchain, run the following commands.

```sh
cargo install --locked --path sg --bin cowtree
cowtree setup --git /usr/bin/git --shim-dir "$HOME/.local/share/cowtree/bin"
export PATH="$HOME/.local/share/cowtree/bin:$PATH"
cd /path/to/project
cowtree doctor
cowtree enable --preset bun-sveltekit
git worktree add -b feature/search ../search
cd ../search
bun run check
cowtree run . -- bun run dev
```

The last command holds a workspace lease until the command exits. From the
original checkout, use `git worktree remove ../search`. Use
`cowtree status --json` to see which backend and readiness contract an
allocation used. Running `cowtree enable` without a preset selects Git-only allocation by
default, including after disabling a previously enabled Bun preset. Existing
workspaces can still use their local preparation grant. `cowtree add --git-only --detach ../scratch HEAD` explicitly
chooses the Git contract. Put cowtree's own add options before the Git
arguments. Use `--` before a path that starts with a dash.

Bun authorization binds install policy to this clone. The command and
lifecycle scripts appear on stderr at enable time. To copy selected private
files, repeat `--copy-local` at enable time. Copied files stay outside
snapshots and can prevent ordinary removal. See the
[environment adapter](cowtree-environment.md) and [Git shim](cowtree-git.md).

## Returning to work after interruption

`cowtree status --json` includes the workspace UUID, generation, creation
operation, latest operation, admin directory, Git/environment readiness,
backend, source, dependency and lower keys. `environment_failed` leaves the
Git checkout and any hook changes in place. Fix the reported error, then run
`cowtree prepare PATH`. A changed executable or preparation policy can
require local authorization again. The launcher rechecks the actual install
inputs before starting the child.

`cowtree repair` checks the current repository. `cowtree repair --all` uses
the local user repository index. The optional `cowtree setup --user-service`
installs a systemd user timer that invokes the same command after login.
Mounts must be visible in the requesting shell's mount namespace. A service
in a different namespace reports the conflict and preserves the layers.
From the main checkout, status reports an unmounted ready overlay as
offline. For a missing linked checkout or admin directory, status reports
`registration_missing`. If another registration occupies the path, it
reports `registration_changed`. An inaccessible parent is reported as
`registration_unavailable` on that workspace. These observations keep the recorded
workspace identity and report Git readiness as `unavailable`.
After an external Git removal, repair marks an ordinary checkout or clone
`externally_removed` when its path and admin entry are both absent and
Git lists no worktree there. The journal and manifest retain its UUID.
If either entry survives, repair keeps the record for inspection.

For an offline overlay, running repair or run inside its guarded directory resolves the
workspace through the user repository index and remounts it. A repository
leaves this index after creation is disabled and its last managed workspace
is ejected or retired. `doctor --deep` verifies source seals and checks a
registered workspace and its environment outputs.

| State or diagnostic | What to do |
| --- | --- |
| `CWT_WORKSPACE_BUSY` | Finish the session using the worktree, then retry. |
| `CWT_UNKNOWN_IGNORED_DATA` | The message identifies the path. Save it or eject the checkout to keep it in place. |
| `hook_failed` | Inspect the checkout and fix the hook. Its exit status and side effects were preserved. |
| `CWT_HOOK_OUTCOME_UNKNOWN` | Inspect the hook's effects and keep the checkout with `cowtree eject PATH`. Automatic repair never reruns an ambiguous hook. |
| `CWT_MOUNT_FOREIGN` | Verify which program or namespace owns the mount before changing it. |
| `CWT_RECOVERY_REQUIRED` | Inspect the operation journal, the workspace path, Git registration, and retained layers. Paths with ambiguous ownership remain in place. |

A clean `remove` retires the Git registration. The implementation preserves
the directory and its admin metadata across the final check to protect saves
from external writers. The report names the retained paths. An archived
checkout keeps its Git pointer under a guard so Git commands cannot use a
later allocation’s index. Repair and the next managed allocation migrate
verified pointers in archives created by earlier versions. For overlays,
the separate upper and recovery pin are retained as well. This can cost
disk space after removal. Inspect retained data before reclaiming it.
Cowtree keeps a worktree during an active Git index operation and when its
only protecting ref belongs to the worktree itself. This includes commits
saved in private refs after switching back to a branch. Preserve these
commits on a shared branch or tag before removing the worktree. Removal also
checks old and new commit IDs in the worktree's reflog, so switching back
to a branch keeps detached work recoverable. A private
ref pointing to a tag object, tree, or blob can be preserved by copying the
ref to a shared tag. For tracked files marked assume-unchanged or skip-worktree, cowtree
checks the working bytes through a private Git index before retirement.
Edits in those files prevent removal. Repair and launch restore a missing
manager lock and report a conflicting native user lock.

Automatic workspace cleanup is opt-in. `cowtree add --ephemeral ...`
records cleanup eligibility before checkout, including when environment preparation
must be resumed. `cowtree gc` applies the same safety checks
to each eligible workspace and reports skips. Persistent worktrees stay in
place. Git branches survive retirement.

For a clean opt-out, run `cowtree disable`, then `cowtree eject PATH` for
each workspace you want to keep. Eject preserves tracked, untracked and
ignored content. On an overlay it verifies a private copy and the state
across strict unmount before switching the directory. A failure preserves
the candidate copy and original layers. After all allocations have been
ejected or retired, remove the selected integrations. On Linux, finalizing
an overlay eject needs a mounted fusectl filesystem at
`/sys/fs/fuse/connections` to verify that the old connection has closed.
If another namespace still holds the old mount, close or unmount that
view and retry eject. Cowtree includes intervening edits in the new copy.

```sh
cowtree uninstall --shim-dir "$HOME/.local/share/cowtree/bin"
# Add --user-service if you installed the systemd user units.
```

Remove the corresponding PATH entry and the cowtree executable when finished.
The upstream simgit binary has a separate updater. Install a newer cowtree
from this fork. Schema 1 is the first cowtree format. Unknown schema versions
require a compatible binary. Eject live overlays before changing helper
versions or downgrading. Keep existing simgit worktrees on their original
lifecycle until retired.

## Agent entry points

`cowtree run PATH -- codex` and `cowtree run PATH -- claude` prepare and lease
an existing workspace. The optional `cowtree hook claude-code` entry point
accepts a JSON event on stdin. It uses the event's `cwd`, `session_id`,
`name` (create) and `worktree_path` (remove). On create, stdout contains
only the workspace path. On remove, session ownership and generation must
match and the usual retention rules apply. Hook payload fixtures define
this interface. Compatibility with a particular installed agent build
requires exercising that build's create, cancel, resume and background flows.

On enabled repositories, supported `simgit add` allocations and managed
`simgit remove` / explicit reuse call the same Rust facade. Their cleanup
token identifies the allocation and generation. Legacy sparse and
`--require-cow` requests retain the simgit allocation interface.

## State and recovery evidence

Git assigns the final path's actual HEAD and branch using `worktree add
--no-checkout`. Cowtree identifies the linked registration with its admin
directory, a UUID marker and a manager-owned Git lock. The native worktree
list shows the lock. The shim records user locks separately. Refs and
objects remain shared with other worktrees of the repository.

The common Git directory owns `cowtree/repo.json`, per-UUID workspace and
operation JSON, locks, retained registrations, and sealed dependency
snapshots. Source baselines and per-workspace uppers retain the inherited
`simgit` store layout. Symlink targets and executable bits are materialized
from Git. Unsupported recipes select native checkout. A real backend probe
runs against the destination volume and mount namespace.

A path lock serializes mutation of a single allocation. Repository identity
and snapshot builder locks protect their own short scopes. Package installs
and hooks hold no repository-wide allocator lock. Journal entries and snapshot
seals are written using file sync, atomic publication and parent-directory
sync. An interrupted transition is checked against Git and filesystem state
before replay. Foreign mounts, unknown ignored data, and retained layers
must be inspected before manual cleanup.

For native packaging, run `packaging/cowtree/package.sh OUTPUT_DIRECTORY`.
The archive contains the executable, operator instructions and MIT license.
Install the executable under a user-controlled PATH. A local package build
does not publish a release.

The [Linux validation record](cowtree-validation.md) lists exercised recovery
and filesystem conditions and links to measured development startup times.
