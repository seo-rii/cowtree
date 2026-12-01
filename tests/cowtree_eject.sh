#!/usr/bin/env bash
# Run in a mount namespace with working fuse-overlayfs. Refuse a missing backend.
set -euo pipefail
COWTREE=$(realpath "${COWTREE:?set COWTREE to the built executable}")
command -v fuse-overlayfs >/dev/null
tmp=$(mktemp -d)
writer=
cleanup() {
    if [ -n "$writer" ]; then kill "$writer" 2>/dev/null || true; wait "$writer" 2>/dev/null || true; fi
    if awk -v root="$tmp" '$5 == root || index($5,root "/") == 1 {found=1} END {exit !found}' /proc/self/mountinfo; then
        echo "test fixture retained with a mounted workspace at $tmp" >&2
    else
        rm -rf -- "$tmp"
    fi
}
trap cleanup EXIT
export HOME="$tmp" XDG_CONFIG_HOME="$tmp/config" XDG_STATE_HOME="$tmp/state" GIT_CONFIG_NOSYSTEM=1
export SIMGIT_POPULATE=overlay
mkdir "$tmp/repo"
cd "$tmp/repo"
git init -q -b main
git config user.name Fixture
git config user.email fixture@example.invalid
printf 'base\n' > tracked
printf 'removed from worktree\n' > delete-me
printf '.env\n' > .gitignore
git add . && git commit -qm seed
"$COWTREE" enable >/dev/null
wt="$tmp/wt"
"$COWTREE" --json add -b work "$wt" > "$tmp/workspace.json"
python3 -c 'import json,sys; assert json.load(open(sys.argv[1]))["backend"]=="overlay"' "$tmp/workspace.json"

printf 'staged\n' > "$wt/tracked"
git -C "$wt" add tracked
printf 'working copy\n' >> "$wt/tracked"
rm "$wt/delete-me"
printf 'local ignored data\n' > "$wt/.env"
printf 'untracked\n' > "$wt/notes"
ln -s notes "$wt/shortcut"
python3 - "$wt" "$tmp" <<'PY'
import errno, os, pathlib, sys
p=pathlib.Path(sys.argv[1]) / "notes"
try:
    os.setxattr(p, "user.cowtree-eject-test",b"saved")
    (pathlib.Path(sys.argv[2]) / "attr-enabled").touch()
except OSError as e:
    if e.errno != errno.ENOTSUP: raise
PY
# Hold an external descriptor across the strict unmount, then write once
# more before closing it. The next eject must include the late write.
python3 - "$wt/notes" "$tmp" <<'PY' &
import os, pathlib, sys, time
root=pathlib.Path(sys.argv[2])
with open(sys.argv[1],"ab") as f:
    (root/"opened").touch()
    while not (root/"release").exists(): time.sleep(.02)
    f.write(b"last save\n"); f.flush(); os.fsync(f.fileno())
PY
writer=$!
for _ in {1..100}; do test -f "$tmp/opened" && break; sleep .03; done
test -f "$tmp/opened"
if "$COWTREE" eject "$wt" >"$tmp/blocked.out" 2>"$tmp/blocked.err"; then
    echo "eject released a workspace with an external writer" >&2; exit 1
fi
grep -q 'retained workspace staging' "$tmp/blocked.err"
grep -q 'could not unmount' "$tmp/blocked.err"
touch "$tmp/release"
wait "$writer"
writer=
git -C "$wt" ls-files --stage -z > "$tmp/index.before"
"$COWTREE" eject "$wt" >"$tmp/ejected"
if mountpoint -q "$wt"; then echo "mount remains after eject" >&2; exit 1; fi
test "$(cat "$wt/tracked")" = $'staged\nworking copy'
test "$(git -C "$wt" show :tracked)" = staged
test ! -e "$wt/delete-me"
test "$(cat "$wt/.env")" = 'local ignored data'
test "$(cat "$wt/notes")" = $'untracked\nlast save'
test "$(readlink "$wt/shortcut")" = notes
git -C "$wt" ls-files --stage -z | cmp "$tmp/index.before" -
if test -f "$tmp/attr-enabled"; then
    python3 -c 'import os,sys; assert os.getxattr(sys.argv[1],"user.cowtree-eject-test")==b"saved"' "$wt/notes"
fi
admin=$(git -C "$wt" rev-parse --absolute-git-dir)
test ! -e "$admin/locked"
test ! -e "$admin/simgit-overlay"
# Make sure Git itself can move the ordinary linked worktree after conversion.
git worktree move "$wt" "$tmp/normal"
test "$(cat "$tmp/normal/notes")" = $'untracked\nlast save'
# A private child namespace keeps the original FUSE connection alive after
# strict unmount succeeds in this namespace. Capture a relative late save.
ns="$tmp/ns"
"$COWTREE" add -b inherited "$ns" >/dev/null
unshare --mount --propagation private sh -eu -c '
    cd "$1"
    touch "$2/ns-open"
    while test ! -f "$2/ns-save"; do sleep .02; done
    echo "late edit from inherited mount" > tracked
' sh "$ns" "$tmp" &
writer=$!
for _ in {1..200}; do test ! -e "$tmp/ns-open" || break; sleep .02; done
test -e "$tmp/ns-open"
if "$COWTREE" eject "$ns" >"$tmp/ns-out" 2>"$tmp/ns-error"; then
    echo "eject finalized while another namespace could write" >&2; exit 1
fi
grep -q CWT_WORKSPACE_BUSY "$tmp/ns-error"
touch "$tmp/ns-save"
wait "$writer"
writer=
"$COWTREE" eject "$ns" >/dev/null
test "$(cat "$ns/tracked")" = 'late edit from inherited mount'
git worktree move "$ns" "$tmp/plain-after-namespace"
# Deposit foreign data under the freshly unmounted tree exactly between
# unmount and off-line validation. No data under the guard may be overwritten.
race="$tmp/race"
"$COWTREE" add -b race "$race" >/dev/null
mkdir "$tmp/wrappers"
export REAL_COPY
REAL_COPY=$(command -v cp)
cat > "$tmp/wrappers/cp" <<'COPY'
#!/bin/sh
"$REAL_COPY" "$@" || exit $?
for dest do :; done
case "$COPY_CHANGE" in
    source) echo "late source edit" >> "$RACE_TARGET/tracked" ;;
    candidate) echo "wrong candidate" >> "$dest/tracked" ;;
esac
COPY
chmod 755 "$tmp/wrappers/cp"
for change in source candidate; do
    if COPY_CHANGE="$change" RACE_TARGET="$race" PATH="$tmp/wrappers:$PATH" "$COWTREE" eject "$race" >"$tmp/copy.out" 2>"$tmp/copy.err"; then
        echo "eject accepted a changed $change" >&2; exit 1
    fi
    case "$change" in
        source) grep -q 'workspace contents changed during eject copy' "$tmp/copy.err" ;;
        candidate) grep -q 'eject staging copy differs from the verified workspace' "$tmp/copy.err" ;;
    esac
    mountpoint -q "$race"
    test "$(tail -1 "$race/tracked")" = 'late source edit'
done
# Restore the fixture's initial bytes for the independent offline-write case below.
printf 'base\n' > "$race/tracked"
export REAL_FUSERMOUNT
REAL_FUSERMOUNT=$(command -v fusermount3)
cat > "$tmp/wrappers/fusermount3" <<'WRAPPER'
#!/bin/sh
"$REAL_FUSERMOUNT" "$@" || exit $?
for path do :; done
if [ "$path" = "$RACE_TARGET" ]; then
    printf 'offline user write\n' > "$path/foreign"
fi
WRAPPER
chmod 755 "$tmp/wrappers/fusermount3"
if RACE_TARGET="$race" PATH="$tmp/wrappers:$PATH" "$COWTREE" eject "$race" >"$tmp/conflict.out" 2>"$tmp/conflict.err"; then
    echo "eject ignored foreign data under an offline mountpoint" >&2; exit 1
fi
grep -q 'files present in offline mountpoint' "$tmp/conflict.err"
test "$(cat "$race/foreign")" = 'offline user write'
mv "$race/foreign" "$tmp/saved-foreign"

# Simulate process death immediately after native Git unlocks the now-normal
# worktree, before cowtree saves its final state. Repair can finish from disk.
export REAL_GIT
REAL_GIT=$(command -v git)
cat > "$tmp/wrappers/git" <<'WRAPPER'
#!/bin/sh
if [ "$1" = worktree ] && [ "$2" = unlock ]; then
    "$REAL_GIT" "$@" || exit $?
    kill -KILL "$PPID"
    exit 0
fi
exec "$REAL_GIT" "$@"
WRAPPER
chmod 755 "$tmp/wrappers/git"
rc=0
RACE_TARGET= PATH="$tmp/wrappers:$PATH" "$COWTREE" eject "$race" >"$tmp/crash.out" 2>"$tmp/crash.err" || rc=$?
test "$rc" -eq 137
"$COWTREE" repair >"$tmp/repaired"
test "$(cat "$race/tracked")" = base
test "$(cat "$tmp/saved-foreign")" = 'offline user write'
git worktree move "$race" "$tmp/ordinary"
test -f "$tmp/ordinary/tracked"
echo "PASS: strict FUSE eject preserves workspace edits, refuses foreign data and resumes an interrupted unlock"
