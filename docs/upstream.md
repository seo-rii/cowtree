# Fork provenance

Cowtree starts from simgit-cli 0.5.0, with the original MIT license, authors
and history preserved. The Rust source baseline is
[abendrothj/simgit at 4d4ff48](https://github.com/abendrothj/simgit/tree/4d4ff48e08febb623c77a355797cd969a44b1804).

The Git argument, sparse checkout and donor comparison reference is
[josharian/git-cow-worktree at 0f6852c](https://github.com/josharian/git-cow-worktree/tree/0f6852cebe494a29dd5fe28eb5077bdb8fda912c).
Cowtree builds source baselines from resolved Git objects. A mutable sibling
checkout is never used as a source lower.

For an upstream update, run the original simgit gates, the cowtree native Git
and journal differential fixtures, and the Linux filesystem and environment
suites. Use a fresh Cargo target for each checkout being compared.
