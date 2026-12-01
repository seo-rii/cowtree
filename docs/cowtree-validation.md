# Linux validation on 2026-12-01

The Rust crate starts at simgit-cli 0.5.0. The host ran Debian 12, Linux
6.1.0-57-cloud-amd64, Git 2.39.5 and Bun 1.3.4. The normal shell denied
unprivileged FUSE mount requests. A private user and mount namespace on
the same kernel permitted fuse-overlayfs 1.10. Tests used both conditions.

| Check | Observed result |
| --- | --- |
| Native Git differential | Supported allocations preserved the selected HEAD, tracking, index entries and modes, file bytes, symlinks and hook effects, including a non-UTF-8 path, bare SHA-256 repository and index v4. |
| Interrupted allocation | SIGKILL at seven persisted transitions produced an abandoned pre-registration intent, a resumed allocation, or an explicit uncertain hook outcome. The hook was never automatically repeated. |
| Busy and dirty workspaces | Concurrent launcher leases, late removal tokens, unknown ignored files and staged work were protected. |
| FUSE lifecycle | Helper death, offline saves, foreign mounts and busy unmounts were exercised. Source and dependency lowers survived remount. |
| VM cold boot | A QEMU guest fsynced a staged edit and an ignored file while the FUSE workspace was active. Killing the VM, rebooting on the same ext4 image and running repair recovered both and the original branch and index. |
| Reflink | A Btrfs guest chose `cow-clone` for a historical commit despite a dirty main checkout. The baseline and both destinations had separate inodes and a verified shared physical extent. Writing one preserved the other two. |
| Space and inode exhaustion | An actual tmpfs limit made checkout fail after registration. Repair preserved the branch and data saved after the failure. |
| Environment | Twenty allocations racing for one validated dependency key produced one build and nineteen hits. SvelteKit sync, check, Vite HTTP readiness, Chromium HMR and strict eject ran on a pinned application fixture. |
| Eject recovery | A live writer prevented unmount. A subsequent attempt retained its final save, staged and unstaged content, a symlink and a user xattr. Foreign offline data blocked conversion. Repair resumed after an injected kill at unlock. |

To reproduce the additional gates, build the binaries and point `SG` and
`COWTREE` at the matching build. Use a mount namespace with a working
fuse-overlayfs helper for the overlay and eject scripts.

```sh
cargo fmt --all -- --check
cargo clippy --all-targets --locked -- -D warnings
cargo test --all --locked
cargo test --locked --test cowtree_env -- --ignored
python3 tests/cli_picker.py
bash tests/overlay_integration.sh
bash tests/cowtree_eject.sh
unshare -Urnm bash tests/cowtree_storage_failures.sh
unshare -Urm python3 tests/cowtree_env_sveltekit.py "$COWTREE"
python3 tests/cowtree_vm_powercut.py --help
```

See [development readiness timings](cowtree-environment.md) and
[1/5/20-worker source timings](cowtree-source-benchmark.md). These runs
used local fixtures under shared host load. The operator's application,
installed agent versions, graphical IDE flows, login-time systemd activation
and historical overlay migration still require deployment-specific validation.
