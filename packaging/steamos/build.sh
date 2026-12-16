#!/bin/bash
# SPDX-License-Identifier: MIT
#
# Usage: build.sh [--dry-run] [--sign-key KEY --sign-cert CERT] SRC OUT
#
# Builds nvidia-dp-cec.ko for the running SteamOS kernel and the static
# helper from the source tree SRC, for packaging/steamos/install.sh, which
# runs it as root. OUT gets nvidia-dp-cec.ko, nvidia-dp-cec-helper and
# build.log.
#
# SteamOS has no compiler (its unowned /usr/bin/gcc lacks cc1) and no kernel
# headers, so the build runs in a throwaway chroot: an overlay of the running
# root filesystem (lowerdir=/) whose upper layer is a tmpfs, so nothing of it
# reaches the disk. pacman installs into it, from Valve's own repositories
# (/etc/pacman.conf):
# - gcc and make, the compiler the kernel was built with (/proc/version);
#   pahole, for the module's BTF;
# - rust and rust-musl, for the helper, linked statically: /home outlives
#   /usr;
# - the running kernel's linux-neptune-*-headers package, downloaded from
#   the jupiter repository's pool: name and version from the local pacman
#   database (the package that owns /usr/lib/modules/$(uname -r)),
#   repository from /etc/pacman.conf, mirror from its mirrorlist.
# It builds a copy of SRC there (make -C kmod, make static) and signs the
# module with KEY and CERT when given (the kernel's scripts/sign-file; the
# key is copied into the tmpfs only). Every mount is undone on exit, also
# after a failure or Ctrl-C, and the chroot, the downloads and the build go
# with the tmpfs.
# --dry-run (any user) prints the headers package (checked to exist on the
# mirror), the packages and the steps, and changes nothing.
set -euo pipefail

PROG=steamos/build.sh
PACMAN_DB=/usr/lib/holo/pacmandb/local
PACMAN_CONF=/etc/pacman.conf
MIRRORLIST=/etc/pacman.d/mirrorlist
PACKAGES=(gcc make pahole rust rust-musl)
# tmpfs size cap: the toolchain, the headers and the helper's cargo build
# take about 2 GB of memory while the build runs
TMPFS_SIZE=8G
LOCK=/run/nvidia-dp-cec-build.lock
KVER=$(uname -r)
DRY_RUN=0
SIGN_KEY=
SIGN_CERT=
T=
M=
LOCKED=0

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

# headers_url: the URL of the running kernel's headers package in Valve's
# jupiter pool
headers_url() {
	local d entry='' name ver repo mirror url
	for d in "$PACMAN_DB"/linux-neptune-*; do
		case $d in *-headers-*) continue ;; esac
		if [ -f "$d/files" ] && grep -qx "usr/lib/modules/$KVER/" "$d/files"; then
			entry=$d
			break
		fi
	done
	[ -n "$entry" ] || die "no package in $PACMAN_DB owns /usr/lib/modules/$KVER"
	name=$(sed -n '/^%NAME%$/{n;p;q}' "$entry/desc")
	ver=$(sed -n '/^%VERSION%$/{n;p;q}' "$entry/desc")
	repo=$(sed -n 's/^\[\(jupiter-[^]]*\)\]$/\1/p' "$PACMAN_CONF" | head -n 1) || true
	mirror=$(sed -n 's/^Server *= *//p' "$MIRRORLIST" | head -n 1) || true
	[ -n "$name" ] && [ -n "$ver" ] && [ -n "$repo" ] && [ -n "$mirror" ] ||
		die "could not work out the headers package (kernel package '$name' '$ver', repository '$repo', mirror '$mirror')"
	url=${mirror//\$repo/$repo}
	echo "${url//\$arch/x86_64}/$name-headers-$ver-x86_64.pkg.tar.zst"
}

# in_chroot SCRIPT: run SCRIPT with bash in the chroot, in a clean
# environment, its output appended to the build log
in_chroot() {
	chroot "$M" /usr/bin/env -i HOME=/root PATH=/usr/bin LANG=C.UTF-8 \
		KVER="$KVER" JOBS="$(nproc)" /bin/bash -euo pipefail -c "$1" >>"$LOG" 2>&1 || {
		tail -n 30 "$LOG" >&2
		die "build step failed (log: $LOG): $1"
	}
}

# lock: hold $LOCK (flock on fd 9) for this run. The holder removes the file
# when it exits, so a file opened just before that removal locks nothing:
# retry until the locked file is the one at $LOCK.
lock() {
	local _
	for _ in 1 2 3; do
		exec 9>"$LOCK"
		flock -n 9 || die "another nvidia-dp-cec build is running"
		if [ /dev/fd/9 -ef "$LOCK" ]; then
			LOCKED=1
			return 0
		fi
	done
	die "could not lock $LOCK"
}

# cleanup: undo every mount, innermost first, then remove the lock file if
# this run holds it. Never deletes a directory tree: the tmpfs takes the
# chroot with it, and only the then empty mount point is removed.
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
	# still locked (fd 9 stays open until exit): no other run holds this file
	[ "$LOCKED" = 0 ] || rm -f "$LOCK"
}

while [ $# -gt 0 ]; do
	case $1 in
	--dry-run) DRY_RUN=1 ;;
	--sign-key) SIGN_KEY=${2:?--sign-key takes a file} && shift ;;
	--sign-cert) SIGN_CERT=${2:?--sign-cert takes a file} && shift ;;
	-h | --help) usage && exit 0 ;;
	-*) usage >&2 && exit 2 ;;
	*) break ;;
	esac
	shift
done
[ $# = 2 ] || { usage >&2 && exit 2; }
SRC=$(realpath "$1")
OUT=$2
[ -f "$SRC/kmod/nvidia-dp-cec.c" ] || die "$SRC is not an nvidia-dp-cec source tree"
[ "${SIGN_KEY:+1}" = "${SIGN_CERT:+1}" ] || die "--sign-key and --sign-cert go together"

URL=$(headers_url)
curl -sfIL --retry 3 --proto '=https' -o /dev/null "$URL" ||
	die "Valve's mirror has no headers package for kernel $KVER: $URL"
say "kernel $KVER, headers: ${URL##*/}"
if [ "$DRY_RUN" = 1 ]; then
	say "would build in a chroot: an overlay of / on a tmpfs (size=$TMPFS_SIZE) with /proc, /sys and /dev,"
	say "  pacman -S ${PACKAGES[*]} and pacman -U $URL,"
	say "  then make -C kmod KDIR=/usr/lib/modules/$KVER/build and make static on a copy of $SRC${SIGN_KEY:+, signing with $SIGN_CERT};"
	say "  $OUT would get nvidia-dp-cec.ko, nvidia-dp-cec-helper and build.log"
	exit 0
fi
[ "$(id -u)" = 0 ] || die "run as root (packaging/steamos/install.sh does)"

trap cleanup EXIT
trap 'exit 130' INT TERM HUP
lock
mkdir -p "$OUT"
LOG=$OUT/build.log
: >"$LOG"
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

say "downloading the toolchain and headers into the chroot (log: $LOG)"
curl -fL --retry 3 --proto '=https' -sS -o "$M/build/headers.pkg.tar.zst" "$URL" || die "download failed: $URL"
in_chroot '[ -d /etc/pacman.d/gnupg/private-keys-v1.d ] || { pacman-key --init && pacman-key --populate; }'
# --overwrite: SteamOS carries unowned copies of some of these (gcc); the
# chroot is thrown away, so the packages win
in_chroot "pacman -Sy --noconfirm && pacman -S --noconfirm --needed --overwrite '*' ${PACKAGES[*]}"
in_chroot "pacman -U --noconfirm --needed --overwrite '*' /build/headers.pkg.tar.zst"

say "building the module and the helper"
tar -C "$SRC" --exclude=./.git --exclude=./target --exclude=./build -cf - . | tar -C "$M/build/src" -xf -
# shellcheck disable=SC2016 # expanded in the chroot
in_chroot 'cd /build/src && make -C kmod KDIR=/usr/lib/modules/$KVER/build clean >/dev/null &&
	make -C kmod KDIR=/usr/lib/modules/$KVER/build -j"$JOBS" && make static'
if [ -n "$SIGN_KEY" ]; then
	install -m 0600 "$SIGN_KEY" "$M/build/sign.key"
	install -m 0644 "$SIGN_CERT" "$M/build/sign.crt"
	# shellcheck disable=SC2016 # expanded in the chroot
	in_chroot 'k=/usr/lib/modules/$KVER/build
		hash=$(sed -n "s/^CONFIG_MODULE_SIG_HASH=\"\(.*\)\"$/\1/p" "$k/.config")
		[ -n "$hash" ] || { echo "kernel $KVER has no module signing (CONFIG_MODULE_SIG_HASH)"; exit 1; }
		"$k/scripts/sign-file" "$hash" /build/sign.key /build/sign.crt /build/src/kmod/nvidia-dp-cec.ko'
fi
# shellcheck disable=SC2016 # expanded in the chroot
in_chroot 'v=$(modinfo -F vermagic /build/src/kmod/nvidia-dp-cec.ko)
	[ "${v%% *}" = "$KVER" ] || { echo "built for ${v%% *}, expected $KVER"; exit 1; }'
install -m 0644 "$M/build/src/kmod/nvidia-dp-cec.ko" "$OUT/nvidia-dp-cec.ko"
install -m 0755 "$M/build/src/build/nvidia-dp-cec-helper" "$OUT/nvidia-dp-cec-helper"
say "built ${OUT%/}/nvidia-dp-cec.ko and nvidia-dp-cec-helper"
