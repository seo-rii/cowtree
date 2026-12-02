# Using cowtree through Git

Run `cowtree setup` as the user who will own the worktrees. It checks Git,
the current repository's backend and the availability of the systemd user
manager. Run `cowtree doctor` from the repository on the volume where you
intend to work. A destination on another volume may select a different backend
during allocation.

To install the opt-in shim, use a dedicated directory on your PATH.

```sh
cowtree setup --git /usr/bin/git --shim-dir "$HOME/.local/share/cowtree/bin"
export PATH="$HOME/.local/share/cowtree/bin:$PATH"
cowtree enable --preset bun-sveltekit
git worktree add -b feature/search ../search HEAD
cowtree run ../search -- bun run check
git worktree remove ../search
```

Persist the PATH setting in your shell's configuration if desired. An IDE with
a Git executable setting can use the absolute path printed as
`ide_git_executable` by setup. Use `cowtree doctor --json` in the relevant
shell to inspect `shell_git`, `shell_uses_shim`, `original_git` and
`git_version`. Repeating setup with the same directory is supported.
An existing executable at the requested shim path is preserved.

The original Git path is stored under `$XDG_CONFIG_HOME/cowtree`, with
`~/.config` as the default configuration root. After moving Git or changing
distributions, run setup again with the new binary's absolute path. The shim
checks that the configured path is executable, recognizes its native binary
format, rejects a self-reference and verifies Git's version after a binary
replacement. Scripts used as Git wrappers are unsuitable as the configured
original.

## Which requests are managed

| Command | Behavior |
| --- | --- |
| `git worktree add PATH [REF]` | Uses Git to infer the branch and register the final destination. An add using an unborn HEAD as its default start is delegated to native Git and follows that Git version’s orphan-branch behavior. |
| `git worktree add -b BRANCH PATH [REF]`, `git worktree add --detach PATH [REF]` | Uses Git registration, managed materialization, and the repository's readiness level. A `--` before a leading-dash path is supported. |
| `git worktree add --no-checkout ...`, `-B`, forced add, other creation options | Invokes native Git with the original arguments. These worktrees remain unmanaged. |
| `git worktree list --porcelain -z` | Returns native Git output, including the Git lock held by a managed worktree. |
| `git worktree remove PATH` | Checks management state, lease, user lock, and user data. For a managed removal, stderr names the retained files and registration. |
| `git worktree lock [--reason REASON] PATH`, `git worktree unlock PATH` | Records or clears a managed user lock. The manager's Git lock continues to protect its registration. |
| `git worktree move PATH NEWPATH`, forced remove | Restricts operations on managed targets. Use `cowtree eject PATH` to take over the checkout with native Git. |
| `git worktree prune`, `git worktree repair` | Prune reconciles before changing registrations. Dry-run previews run directly in Git. Repair runs Git's repair first, then reconciles. |

An enabled source-only repository uses Git readiness. With the Bun/SvelteKit
preset, the shim waits for environment preparation. Use `cowtree add --git-only`
when the caller wants Git readiness explicitly. Use `cowtree status --json`
for the workspace ID, readiness and backend.

Checkout hooks are discovered from the invoking checkout and run in the new
worktree. Hook children can invoke Git in another repository with `git -C`.
The linked worktree records `ORIG_HEAD` before hooks run. Cowtree uses the
native checkout for active object replacements, index-change hooks, and
relative hook directories whose contents depend on the target checkout.
Checkout hooks receive the original Git's helper directory in `GIT_EXEC_PATH`
and at the front of `PATH`. When a project requires an accelerated backend,
cowtree checks the proposed tree before registration where Git's start point
is known. It verifies the actual registered HEAD again before materialization.
A changed or remote-inferred incompatible HEAD leaves the registration available
for inspection and reports a capability error. Set `workspace.backend` to
`"git-checkout"` in the original repository and run `cowtree repair` to
complete the same checkout. Alternatively, `cowtree eject PATH` releases
the unpopulated Git worktree and preserves files added at the destination.
The real destination index triggers the Git hook. Source builders isolate
their temporary indexes from hook execution. Automatic backend selection
also checks that overlay can represent the requested path and tracked names.

Repeated `-C`, `-c` and `--config-env` global options are supported. Repository
selectors such as `--git-dir`, `--work-tree`, `--namespace`, `--bare` and
an inherited `GIT_INDEX_FILE` use native creation. Explicit managed cowtree
commands require the workspace's own Git index and repository. Clear repository
selection environment overrides before invoking them. Ownership checks prevent
delegation of an unsupported managed removal. Passthrough uses the original
argument bytes, caller's working directory, environment, file descriptors and
Git exit status. Aliases, libgit2 and absolute calls to the system Git are
outside the interception contract. Deactivating creation with `cowtree disable`
keeps the lifecycle checks on already managed worktrees.

For lock, unlock and remove, Git first checks for a unique suffix of a
registered path using the operand as spelled. If the suffix is missing or
ambiguous it resolves the operand from the invoking directory. The shim uses
this order when a local symlink and a worktree name overlap.

Git's branch inference and unique suffix syntax for worktree arguments are
documented in the [Git worktree manual](https://git-scm.com/docs/git-worktree).
See the [Git CLI manual](https://git-scm.com/docs/git) for global options.

## Project defaults

A repository can include the following `.cowtree.toml` at the checkout root.
Each table is optional. Cowtree reads the invoking checkout's policy, including
local edits. In a bare repository it reads the regular blob at
`HEAD:.cowtree.toml`. Workspace paths keep the same meaning when the command
is issued in a subdirectory.

```toml
version = 1

[workspace]
readiness = "environment"
backend = "auto"

[dependencies]
adapter = "bun"
snapshot = "validated"
frozen_lockfile = true

[project]
preset = "sveltekit"

[cleanup]
automatic_worktree_removal = "ephemeral-only"
preserve_unknown_ignored = true
```

Use `readiness = "git"` for source-only worktrees. The environment level requires
a local Bun/SvelteKit grant from `cowtree enable --preset bun-sveltekit`.
Local file allowlists also belong in the user's enable configuration.
The repository can choose `git-checkout`, `reflink`, or `fuse-overlayfs` in place
of `auto`. Requesting a backend that the destination cannot use gives an
error before registration. Omitting the file uses automatic backend selection
and the enabled local preset's readiness. Unknown keys, unsafe cleanup
settings, symlink policies and unsupported adapter or schema versions produce
a diagnostic. The configuration file uses [TOML](https://toml.io/en/v1.0.0).
