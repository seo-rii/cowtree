#!/usr/bin/env bash
# Run under unshare -Urnm with a kernel that permits a private tmpfs mount.
set -euo pipefail
binary=$(realpath "${COWTREE:?set COWTREE to the built executable}")
root=$(mktemp -d)
trap 'if mountpoint -q "$root/volume"; then umount "$root/volume" || exit 1; fi; rm -rf -- "$root"' EXIT
export HOME="$root/home" XDG_STATE_HOME="$root/state" XDG_CONFIG_HOME="$root/config"
export SIMGIT_POPULATE=checkout
mkdir -p "$root/home" "$root/repo" "$root/volume"
cd "$root/repo"
git init -q -b main
git config user.name Fixture
git config user.email fixture@example.invalid
mkdir entries
for i in $(seq 1 100); do echo "$i" > "entries/$i"; done
dd if=/dev/zero of=payload bs=1M count=2 status=none
git add .
git commit -qm fixture
for resource in bytes inodes; do
    options=size=256k,nr_inodes=200
    if [ "$resource" = inodes ]; then options=size=8m,nr_inodes=27; fi
    mount -t tmpfs -o "$options" tmpfs "$root/volume"
    dd if=/dev/zero of="$root/volume/test-reserve" bs=4096 count=8 status=none
    target="$root/volume/$resource"
    if "$binary" add -b "failure-$resource" "$target" HEAD >"$root/result" 2>"$root/error"; then
        echo "unexpected success on constrained $resource" >&2
        exit 1
    fi
    grep -Ei 'no space left|could not write|unable to (write|create)' "$root/error" >/dev/null
    git show-ref --verify --quiet "refs/heads/failure-$resource"
    test -s "$target/.git"
    # Restore capacity before a user saves work. The interrupted checkout
    # must not replay over that save or bind the next path to this operation.
    rm "$root/volume/test-reserve"
    entry="$target/late-user-data"
    echo 'saved after the failure' > "$entry"
    if "$binary" repair >"$root/result" 2>"$root/error"; then exit 1; fi
    grep -q 'CWT_RECOVERY_REQUIRED' "$root/error"
    test "$(cat "$entry")" = 'saved after the failure'
    umount "$root/volume"
done
echo 'PASS: checkout ENOSPC and inode exhaustion retain the registration and subsequent user edits'
