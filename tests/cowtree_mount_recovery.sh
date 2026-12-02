#!/usr/bin/env bash
# Requires Linux user namespaces, fuse-overlayfs, fusermount3, and COWTREE.
# Invoke directly. All mounts, including a foreign bind, are private to this test.
set -euo pipefail

fail() { echo "FAIL: $*" >&2; exit 1; }
if [[ ${BASH_SOURCE[0]} == "$0" ]]; then
    [[ $# -eq 0 ]] || fail 'this harness takes no arguments'
    for tool in unshare realpath readlink git fusermount3 fuse-overlayfs mount umount python3; do
        command -v "$tool" >/dev/null || fail "missing $tool"
    done
    [[ -r /dev/fuse && -w /dev/fuse ]] || fail '/dev/fuse is unavailable'
    binary=$(realpath "${COWTREE:?set COWTREE to the built executable}")
    [[ -x "$binary" ]] || fail "cannot execute $binary"
    exec env -i PATH="$PATH" COWTREE="$binary" LC_ALL=C \
        unshare --user --map-root-user --mount --propagation private \
        bash -c 'source "$1"' bash "$(realpath "$0")" "$(readlink /proc/self/ns/user)" "$(readlink /proc/self/ns/mnt)"
fi
[[ $# -eq 3 &&
    $(readlink /proc/self/ns/user) != "$2" && $(readlink /proc/self/ns/mnt) != "$3" ]] ||
    fail 'private user and mount namespaces required'

root=$(mktemp -d /tmp/cowtree-mount-recovery.XXXXXXXX)
wt="$root/workspace"
mount_ids() { awk -v wt="$wt" '$5 == wt {print $1}' /proc/self/mountinfo; }
cleanup() {
    local status=$?
    cd /
    # A failed assertion can leave two mounts at the same fixture path.
    while [[ -n $(mount_ids) ]]; do
        umount "$wt" || break
    done
    if awk -v dir="$root" '$5 == dir || index($5, dir "/")==1 {seen=1} END {exit !seen}' /proc/self/mountinfo; then
        echo "Fixture retained at $root because a mount is still present" >&2
        exit 1
    fi
    rm -rf -- "$root"
    exit "$status"
}
trap cleanup EXIT
refused() {
    local diagnostic=$1
    shift
    if "$COWTREE" "$@" >"$root/out" 2>"$root/err"; then
        fail "unexpected success for $*"
    fi
    if ! grep -Fq -- "$diagnostic" "$root/err"; then
        cat "$root/err" >&2
        fail "missing '$diagnostic' for $*"
    fi
}

export HOME="$root/home" XDG_CONFIG_HOME="$root/config" XDG_STATE_HOME="$root/state"
export SIMGIT_POPULATE=overlay GIT_CONFIG_NOSYSTEM=1
mkdir "$HOME" "$root/repo"
cd "$root/repo"
git init -q -b main
git config user.name Fixture
git config user.email fixture@example.invalid
printf 'base\n' > tracked
printf 'private.db\n' > .gitignore
git add . && git commit -qm seed
"$COWTREE" enable >/dev/null
"$COWTREE" --json add -b work "$wt" > "$root/workspace.json"
python3 - "$root/workspace.json" <<'PY'
import json, sys
with open(sys.argv[1]) as f:
    assert json.load(f)["backend"] == "overlay", "actual FUSE backend required"
PY
admin=$(git -C "$wt" rev-parse --absolute-git-dir)
lower=$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["lower"])' "$admin/simgit-overlay")
[[ $lower == "$root/repo/.git/"* && -d $lower ]] || fail 'unexpected source snapshot location'
printf 'staged\n' > "$wt/tracked"
git -C "$wt" add -- tracked
printf 'unstaged\n' > "$wt/tracked"
printf 'local state\n' > "$wt/private.db"
git -C "$wt" ls-files --stage -z > "$root/index"
verify_original() {
    [[ $(git -C "$wt" branch --show-current) == work ]]
    [[ $(cat "$wt/tracked") == unstaged && $(cat "$wt/private.db") == 'local state' ]]
    [[ $(git -C "$wt" show :tracked) == staged ]]
    git -C "$wt" ls-files --stage -z | cmp "$root/index" -
}

# Even the correct .git pointer on a foreign bind cannot authenticate the top
# mount. Check both kernel mount IDs survive all three manager entry points.
original_id=$(mount_ids)
[[ $original_id =~ ^[0-9]+$ ]] || fail 'expected one FUSE mount'
mkdir "$root/foreign"
cp "$wt/.git" "$root/foreign/.git"
printf 'foreign content\n' > "$root/foreign/tracked"
mount --bind "$root/foreign" "$wt"
mapfile -t stacked < <(mount_ids)
[[ ${#stacked[@]} -eq 2 ]] || fail 'failed to construct stacked mount'
stacked_ids=$(mount_ids)
refused CWT_MOUNT_FOREIGN repair
refused CWT_MOUNT_FOREIGN run "$wt" -- touch launched
refused CWT_MOUNT_FOREIGN remove "$wt"
[[ $(mount_ids) == "$stacked_ids" && $(cat "$wt/tracked") == 'foreign content' ]]
[[ ! -e "$wt/launched" ]]
umount "$wt"
[[ $(mount_ids) == "$original_id" && $(cat "$root/foreign/tracked") == 'foreign content' ]]
verify_original

# In a child mount namespace only, detach the inherited view. The parent's
# daemon is still serving the upper, so creating another mount here is unsafe.
unshare --mount --propagation private bash -seu -o pipefail -- "$wt" "$root" <<'CHILD'
wt=$1
root=$2
umount "$wt"
grep -q "^gitdir: cowtree-offline-" "$wt/.git"
if "$COWTREE" repair > "$root/child-out" 2> "$root/child-err"; then
    echo "repair mounted an upper already in use in the parent namespace" >&2
    exit 1
fi
grep -Fq 'different mount namespace' "$root/child-err"
[[ -z $(awk -v wt="$wt" '$5 == wt {print $1}' /proc/self/mountinfo) ]]
grep -q "^gitdir: cowtree-offline-" "$wt/.git"
CHILD
[[ $(mount_ids) == "$original_id" ]]
verify_original

# Take the complete source snapshot out of reach without changing its bytes.
# Restore the same lower to its recorded path to resume recovery.
fusermount3 -u "$wt"
[[ -z $(mount_ids) ]] || fail 'expected offline workspace'
cp "$wt/.git" "$root/guard"
mv "$lower" "$root/saved-source"
refused 'missing or unexpected source snapshot' repair
refused 'missing or unexpected source snapshot' run "$wt" -- touch launched
refused 'missing or unexpected source snapshot' remove "$wt"
[[ ! -e $lower && ! -e "$wt/launched" && -z $(mount_ids) ]]
cmp "$wt/.git" "$root/guard"
mv "$root/saved-source" "$lower"
"$COWTREE" --json status "$wt" | python3 -c 'import json,sys; assert json.load(sys.stdin)[0]["lifecycle"] == "offline"'
(cd "$wt"; "$COWTREE" repair >/dev/null)
fusermount3 -u "$wt"
(cd "$wt"; "$COWTREE" run . -- git rev-parse --verify HEAD >/dev/null)
restored_id=$(mount_ids)
[[ $restored_id =~ ^[0-9]+$ ]] || fail 'repair did not restore the overlay'
verify_original
"$COWTREE" repair >/dev/null
[[ $(mount_ids) == "$restored_id" ]]
verify_original
# A busy strict unmount leaves a usable workspace for an ordinary retry.
busy="$root/busy"
"$COWTREE" add -b busy "$busy" >/dev/null
sh -eu -c 'cd "$1"; touch "$2/open"; while test ! -e "$2/close"; do sleep .02; done' sh "$busy" "$root" &
holder=$!
for _ in {1..200}; do test ! -f "$root/open" || break; sleep .02; done
test -f "$root/open"
refused 'could not unmount' remove "$busy"
touch "$root/close"
wait "$holder"
"$COWTREE" repair >/dev/null
"$COWTREE" run "$busy" -- test -f tracked
busy_admin=$(git -C "$busy" rev-parse --absolute-git-dir)
old_upper=$(python3 -c 'import json, sys; print(json.load(open(sys.argv[1]))["overlay_dir"] + "/upper")' "$busy_admin/simgit-overlay")
"$COWTREE" --json remove "$busy" >"$root/retired.json"
test ! -e "$busy"
retained=$(python3 -c 'import json, sys; print(json.load(open(sys.argv[1]))["retained_files"])' "$root/retired.json")
"$COWTREE" add -b replacement "$busy" >/dev/null
[[ $(git -C "$busy" rev-parse --absolute-git-dir) == "$busy_admin" ]]
for directory in "$retained" "$old_upper"; do
    if git -C "$directory" rev-parse --absolute-git-dir >"$root/out" 2>"$root/err"; then
        fail "Git in the retained directory still uses a live registration at $directory"
    fi
done
"$COWTREE" remove "$busy" >/dev/null
echo 'PASS: stacked mounts, overlapping mount namespaces and absent source lower preserve the Git index and user data'
