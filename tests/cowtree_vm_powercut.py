#!/usr/bin/env python3
"""Test cowtree in a disposable Debian x86_64 VM without host privileges.

The default test cold-boots an ext4 image twice to check FUSE recovery after
power loss. Add --reflink to boot once with Btrfs, check FIEMAP shared extents
and verify that linked checkouts and the source snapshot isolate writes. This
mode requires btrfs-progs on the host and a kernel with the btrfs module.
"""
import argparse
import gzip
import os
from pathlib import Path
import re
import selectors
import shutil
import signal
import subprocess
import tempfile
import time


def run(*args, **kwargs):
    return subprocess.run(args, check=True, **kwargs)


def build_initramfs(args, work):
    root = work / "initrd"
    root.mkdir()
    for name in ("bin", "proc", "sys", "dev", "persist", "tmp", "etc", "modules"):
        (root / name).mkdir()
    binaries = [(args.busybox, "busybox"), (args.git, "git"), (args.cowtree, "cowtree")]
    if args.reflink:
        binaries.append((args.filefrag, "filefrag"))
    else:
        binaries.extend([(args.fuse, "fuse-overlayfs"), (args.fusermount, "fusermount3")])
    for source, name in binaries:
        shutil.copyfile(source, root / "bin" / name)
        (root / "bin" / name).chmod(0o755)
        # The busybox used here must be static. Copy the guest's dynamic ELF
        # dependencies from the host filesystem; preserve loader path names.
        if name == "busybox":
            continue
        listing = run("ldd", source, capture_output=True, text=True).stdout
        for path in re.findall(r"(/[^\s]+)\s+\(0x", listing):
            dest = root / path.lstrip("/")
            dest.parent.mkdir(parents=True, exist_ok=True)
            shutil.copy2(path, dest)
    for name in ("sh", "mount", "grep", "sleep", "cat", "mkdir", "insmod", "sync", "poweroff", "dd", "ln", "chmod", "sha256sum", "awk", "stat"):
        (root / "bin" / name).symlink_to("busybox")
    (root / "etc/passwd").write_text("root:x:0:0:root:/persist/home:/bin/sh\n")
    (root / "etc/group").write_text("root:x:0:\n")
    loads = []
    for name in ("virtio_pci", "virtio_blk", "btrfs" if args.reflink else "fuse"):
        output = run("/sbin/modprobe", "--set-version", args.release, "--show-depends", name,
                     capture_output=True, text=True).stdout
        for line in output.splitlines():
            if not line.startswith("insmod "):
                continue
            src = Path(line.split()[1])
            if src.suffix != ".ko":
                raise ValueError(f"expected an uncompressed Debian kernel module: {src}")
            if src.name not in loads:
                shutil.copy2(src, root / "modules" / src.name)
                loads.append(src.name)
    script = r"""#!/bin/sh
export PATH=/bin HOME=/persist/home LC_ALL=C
mount -t devtmpfs devtmpfs /dev
exec </dev/console >/dev/console 2>&1
set -eu
mount -t proc proc /proc
mount -t sysfs sysfs /sys
@MODULES@
for x in 1 2 3 4 5; do test -b /dev/vda && break; sleep 1; done
if grep -q 'cowtree.pass=reflink' /proc/cmdline; then
    mount -t btrfs /dev/vda /persist
    mkdir -p "$HOME" /persist/repo
    cd /persist/repo
    git init -q
    git config user.name Test
    git config user.email test@example.invalid
    dd if=/dev/zero of=payload bs=65536 count=1
    echo executable > tool
    chmod 755 tool
    ln -s payload link
    git add .
    git commit -qm fixture
    requested=$(git rev-parse HEAD)
    index=$(git ls-files --stage)
    # Start on a different commit to detect dependence on the source checkout.
    echo new-main > main-only
    git add main-only
    git commit -qm advance
    echo dirty-source > payload
    cowtree enable
    export SIMGIT_POPULATE=reflink
    for name in a b; do
        cowtree --json add --git-only -b "branch-$name" "/persist/$name" "$requested" >"/tmp/$name.json"
        grep -Eq '"backend":[[:space:]]*"cow-clone"' "/tmp/$name.json"
        test "$(git -C "/persist/$name" rev-parse HEAD)" = "$requested"
        test "$(git -C "/persist/$name" ls-files --stage)" = "$index"
        test -z "$(git -C "/persist/$name" status --porcelain)"
        test -L "/persist/$name/link"
        test -x "/persist/$name/tool"
    done
    key=$(cat "$(git -C /persist/a rev-parse --absolute-git-dir)/cowtree-source")
    test "$key" = "$(cat "$(git -C /persist/b rev-parse --absolute-git-dir)/cowtree-source")"
    baseline=".git/simgit/baselines/$key/tree/payload"
    sync
    physical=$(filefrag -v "$baseline" | awk '/shared/ { print $4; exit }')
    test -n "$physical"
    for f in /persist/a/payload /persist/b/payload; do
        test "$(filefrag -v "$f" | awk '/shared/ { print $4; exit }')" = "$physical"
        test "$(stat -c %i "$baseline")" != "$(stat -c %i "$f")"
    done
    test "$(stat -c %i /persist/a/payload)" != "$(stat -c %i /persist/b/payload)"
    original=$(sha256sum "$baseline" | awk '{print $1}')
    echo changed > /persist/a/payload
    test "$(sha256sum /persist/b/payload | awk '{print $1}')" = "$original"
    test "$(sha256sum "$baseline" | awk '{print $1}')" = "$original"
    test "$(git -C /persist/a status --porcelain)" = " M payload"
    test -z "$(git -C /persist/b status --porcelain)"
    echo COWTREE_VM_REFLINK_ISOLATED
    poweroff -f
fi
mount -t ext4 /dev/vda /persist
mkdir -p "$HOME"
export SIMGIT_POPULATE=overlay
if grep -q 'cowtree.pass=1' /proc/cmdline; then
    mkdir /persist/repo
    cd /persist/repo
    git init -q
    git config user.name Test
    git config user.email test@example.invalid
    echo base > tracked
    echo .env > .gitignore
    git add .
    git commit -qm init
    cowtree enable
    cowtree add --git-only -b feature /persist/linked
    grep -q ' /persist/linked .* - fuse.fuse-overlayfs ' /proc/self/mountinfo
    echo preserved > /persist/linked/.env
    echo edited > /persist/linked/tracked
    git -C /persist/linked add tracked
    # Persist the fixture edits. The host then kills the VM with the mount live.
    sync
    echo COWTREE_VM_READY_FOR_CUT
    while :; do sleep 60; done
fi
cd /persist/repo
grep -q '^gitdir: cowtree-offline-' /persist/linked/.git
cowtree repair
grep -q ' /persist/linked .* - fuse.fuse-overlayfs ' /proc/self/mountinfo
grep -qx preserved /persist/linked/.env
grep -qx edited /persist/linked/tracked
test "$(git -C /persist/linked show :tracked)" = edited
test "$(git -C /persist/linked rev-parse --abbrev-ref HEAD)" = feature
echo COWTREE_VM_RECOVERED
poweroff -f
"""
    init = root / "init"
    init.write_text(script.replace("@MODULES@", "\n".join(f"insmod /modules/{f}" for f in loads)))
    init.chmod(0o755)
    paths = ["."] + sorted(str(p.relative_to(root)) for p in root.rglob("*"))
    with tempfile.TemporaryFile() as cpio:
        run("cpio", "--quiet", "--null", "-o", "-H", "newc", "--owner", "0:0", cwd=root,
            input=b"\0".join(map(os.fsencode, paths)) + b"\0", stdout=cpio)
        cpio.seek(0)
        with gzip.open(work / "initrd.gz", "wb", compresslevel=1) as archive:
            shutil.copyfileobj(cpio, archive)


def boot(args, work, phase):
    cmd = [args.qemu, "-machine", "pc,accel=tcg", "-cpu", "max", "-smp", "1",
           "-m", "224", "-nodefaults", "-display", "none", "-monitor", "none", "-net", "none",
           "-serial", "stdio", "-no-reboot", "-kernel", args.kernel, "-initrd", work / "initrd.gz",
           "-append", f"console=ttyS0 panic=-1 loglevel=3 rdinit=/init cowtree.pass={phase}",
           "-drive", f"file={work}/disk.raw,if=virtio,format=raw,cache=none"]
    if args.firmware:
        cmd += ["-L", args.firmware]
    if args.bios:
        cmd += ["-bios", args.bios]
    marker = {1: b"COWTREE_VM_READY_FOR_CUT", 2: b"COWTREE_VM_RECOVERED",
              "reflink": b"COWTREE_VM_REFLINK_ISOLATED"}[phase]
    with subprocess.Popen(cmd, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
                          stderr=subprocess.STDOUT) as vm, selectors.DefaultSelector() as selector:
        selector.register(vm.stdout, selectors.EVENT_READ)
        deadline = time.monotonic() + 120
        tail = b""
        try:
            while time.monotonic() < deadline and selector.select(max(0, deadline - time.monotonic())):
                data = os.read(vm.stdout.fileno(), 8192)
                if not data:
                    break
                tail = (tail + data)[-8192:]
                if marker in tail:
                    if phase == 1:
                        vm.kill()
                        assert vm.wait(timeout=10) == -signal.SIGKILL
                    else:
                        assert vm.wait(timeout=15) == 0
                    print(marker.decode(), flush=True)
                    return
            raise RuntimeError(f"guest boot {phase} did not reach marker\n{tail.decode(errors='replace')}")
        finally:
            if vm.poll() is None:
                vm.kill()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--cowtree", required=True)
    parser.add_argument("--qemu", default="qemu-system-x86_64")
    parser.add_argument("--busybox", default="/bin/busybox")
    parser.add_argument("--git", default="/usr/bin/git")
    parser.add_argument("--fuse", default="/usr/bin/fuse-overlayfs")
    parser.add_argument("--fusermount", default="/usr/bin/fusermount3")
    parser.add_argument("--release", default=os.uname().release)
    parser.add_argument("--kernel")
    parser.add_argument("--reflink", action="store_true")
    parser.add_argument("--mkfs-btrfs", default="/sbin/mkfs.btrfs")
    parser.add_argument("--filefrag", default="/usr/sbin/filefrag")
    parser.add_argument("--bios")
    parser.add_argument("--firmware")
    args = parser.parse_args()
    args.kernel = args.kernel or f"/boot/vmlinuz-{args.release}"
    with tempfile.TemporaryDirectory(prefix="cowtree-powercut-") as temp:
        work = Path(temp)
        build_initramfs(args, work)
        disk = work / "disk.raw"
        with disk.open("xb") as fp:
            fp.truncate((192 if args.reflink else 64) * 1024 * 1024)
        if args.reflink:
            run(args.mkfs_btrfs, "-q", "-f", "-m", "single", disk)
        else:
            run("/sbin/mkfs.ext4", "-q", "-F", disk)
        for phase in (("reflink",) if args.reflink else (1, 2)):
            boot(args, work, phase)


if __name__ == "__main__":
    main()
