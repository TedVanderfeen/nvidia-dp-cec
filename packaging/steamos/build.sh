#!/bin/bash
# SPDX-License-Identifier: GPL-2.0-or-later
#
# Usage: build.sh [--dry-run] SRC OUT
#
# Builds the static daemon from the source tree SRC, for
# packaging/steamos/install.sh, which runs it as root. OUT gets
# nvidia-dp-cecd and build.log. Nothing is built per kernel: /dev/cecN comes
# from the kernel's own serport and pulse8-cec.
#
# SteamOS has no compiler (its unowned /usr/bin/gcc lacks cc1), so the build
# runs in a throwaway chroot: an overlay of the running root filesystem
# (lowerdir=/) whose upper layer is a tmpfs, so nothing of it reaches the
# disk. pacman installs into it, from Valve's own repositories
# (/etc/pacman.conf): rust and rust-musl for the daemon, linked statically
# (/home outlives /usr), and gcc and make, which the musl link and make static
# use (design docs/reports/serio-cec-design.md Decision 10). It builds a copy
# of SRC there (make static). Every mount is undone on exit, also after a
# failure or Ctrl-C, and the chroot, the downloads and the build go with the
# tmpfs.
# --dry-run (any user, any system) prints the packages and the steps, and
# changes nothing.
set -euo pipefail

PROG=steamos/build.sh
PACMAN_CONF=/etc/pacman.conf
MIRRORLIST=/etc/pacman.d/mirrorlist
PACKAGES=(gcc make rust rust-musl)
# tmpfs size cap: the toolchain, the kernel headers (no longer needed) and
# the daemon's cargo build took about 2 GB of memory; less now, not measured
TMPFS_SIZE=8G
LOCK=/run/nvidia-dp-cec-build.lock
DRY_RUN=0
T=
M=

say() {
	printf '%s: %s\n' "$PROG" "$*" >&2
}

die() {
	say "error: $*"
	exit 1
}

usage() {
	awk 'NR > 2 && /^#/ { sub(/^# ?/, ""); print; next } NR > 2 { exit }' "$0"
}

# in_chroot SCRIPT: run SCRIPT with bash in the chroot, in a clean
# environment, its output appended to the build log
in_chroot() {
	chroot "$M" /usr/bin/env -i HOME=/root PATH=/usr/bin LANG=C.UTF-8 \
		/bin/bash -euo pipefail -c "$1" >>"$LOG" 2>&1 || {
		tail -n 30 "$LOG" >&2
		die "build step failed (log: $LOG): $1"
	}
}

# cleanup: undo every mount, innermost first. Never deletes anything: the
# tmpfs takes the chroot with it, and only the then empty mount point is
# removed.
cleanup() {
	set +e
	if [ -n "$M" ] && mountpoint -q "$M"; then
		umount -R "$M" 2>/dev/null || umount -Rl "$M"
	fi
	if [ -n "$T" ] && mountpoint -q "$T"; then
		umount "$T" 2>/dev/null || umount -l "$T"
	fi
	if [ -n "$T" ] && ! mountpoint -q "$T"; then
		rmdir "$T"
	fi
}

while [ $# -gt 0 ]; do
	case $1 in
	--dry-run) DRY_RUN=1 ;;
	-h | --help) usage && exit 0 ;;
	-*) usage >&2 && exit 2 ;;
	*) break ;;
	esac
	shift
done
[ $# = 2 ] || { usage >&2 && exit 2; }
SRC=$(realpath "$1")
OUT=$2
[ -f "$SRC/daemon/Cargo.toml" ] && [ -f "$SRC/Makefile" ] || die "$SRC is not an nvidia-dp-cec source tree"

if [ "$DRY_RUN" = 1 ]; then
	say "would build in a chroot: an overlay of / on a tmpfs (size=$TMPFS_SIZE) with /proc, /sys and /dev,"
	say "  pacman -S ${PACKAGES[*]},"
	say "  then make static on a copy of $SRC;"
	say "  $OUT would get nvidia-dp-cecd and build.log"
	exit 0
fi
[ "$(id -u)" = 0 ] || die "run as root (packaging/steamos/install.sh does)"

# the lock file stays: /run is a tmpfs, and a file nobody unlinks cannot be
# locked twice
exec 9>"$LOCK"
flock -n 9 || die "another nvidia-dp-cec build is running"
mkdir -p "$OUT"
LOG=$OUT/build.log
: >"$LOG"
trap cleanup EXIT
trap 'exit 130' INT TERM HUP
T=$(mktemp -d /tmp/nvidia-dp-cec-build.XXXXXX)
mount -t tmpfs -o "size=$TMPFS_SIZE,mode=0700" nvidia-dp-cec-build "$T"
# the chroot's mounts stay out of other mount namespaces
mount --make-private "$T"
mkdir "$T/upper" "$T/work" "$T/merged"
M=$T/merged
mount -t overlay overlay -o "index=off,lowerdir=/,upperdir=$T/upper,workdir=$T/work" "$M"
mount -t proc proc "$M/proc"
mount --rbind /sys "$M/sys"
mount --make-rslave "$M/sys"
mount --rbind /dev "$M/dev"
mount --make-rslave "$M/dev"
# the running system's network and pacman configuration (the overlay shows
# the root filesystem's /etc, not SteamOS's /etc overlay)
rm -f "$M/etc/resolv.conf"
cp -L /etc/resolv.conf "$M/etc/resolv.conf"
cp -L "$PACMAN_CONF" "$M$PACMAN_CONF"
cp -L "$MIRRORLIST" "$M$MIRRORLIST"
mkdir -p "$M/build/src"

say "downloading the toolchain into the chroot (log: $LOG)"
in_chroot '[ -d /etc/pacman.d/gnupg/private-keys-v1.d ] || { pacman-key --init && pacman-key --populate; }'
# --overwrite: SteamOS carries unowned copies of some of these (gcc); the
# chroot is thrown away, so the packages win
in_chroot "pacman -Sy --noconfirm && pacman -S --noconfirm --needed --overwrite '*' ${PACKAGES[*]}"

say "building the daemon"
tar -C "$SRC" --exclude=./.git --exclude=./target --exclude=./build -cf - . | tar -C "$M/build/src" -xf -
in_chroot 'cd /build/src && make static'
install -m 0755 "$M/build/src/build/nvidia-dp-cecd" "$OUT/nvidia-dp-cecd"
say "built ${OUT%/}/nvidia-dp-cecd"
