#!/bin/bash
# SPDX-License-Identifier: MIT
#
# Install, update or rebuild nvidia-dp-cec on SteamOS (tracker D14, D25). Run
# it as the desktop user (deck), not with sudo: it builds in a rootless
# podman container and asks sudo only for the install steps. Run it again
# after every SteamOS update that brings a new kernel (rebuild): until then
# the module does not load (nvidia-dp-cec-load.service fails its
# AssertPathExists) and TV volume stays with the PC.
#
#   packaging/steamos/install.sh [--dry-run] [--gpu-access kernel|userspace]
#       [--user NAME] [--kver RELEASE --headers KDIR]
#       [--sign-key KEY --sign-cert CERT] [--refresh-image]
#
# - SteamOS has no kernel headers or toolchain: it downloads Valve's
#   linux-neptune-*-headers package matching `uname -r` (package name and
#   version from the local pacman database, repository and mirror from
#   /etc/pacman.conf) and extracts it under ~/.cache/nvidia-dp-cec/steamos.
#   --headers uses an extracted header tree instead, --kver builds for
#   another kernel release.
# - It builds packaging/PKGBUILD (NVDPCEC_LAYOUT=steamos, the committed HEAD
#   of this checkout) with makepkg in an Arch Linux container
#   (packaging/steamos/Containerfile): the module for that kernel, signed
#   with --sign-key/--sign-cert, and the static helper. The image is built
#   once and reused; --refresh-image pulls a newer Arch Linux base and
#   rebuilds it (when a build fails months after the first one).
# - SteamOS replaces /usr on update and keeps only allowlisted /etc files;
#   systemd units in /etc/systemd/system are kept by default. The package's
#   /home/.nvidia-dp-cec (root-owned: module per kernel release, helper,
#   install logic) and its units are copied there; the module of one
#   previous kernel is kept. nvidia-dp-cec-load.service insmods the module
#   for the running kernel with the GPU access path chosen here (tracker
#   D21, or --gpu-access), from /home/.nvidia-dp-cec/gpu_access.env.
# - TV volume (tracker F48), when cec-audio-control is installed:
#   nvidia-dp-cec-volume@USER.service (the desktop user, or --user) writes
#   the WirePlumber drop-in to /run/wireplumber at boot, only once the
#   module is loaded.
# - Updating in place: stops cecd and cec-audio-control (they keep
#   /dev/cecN open, tracker F21) and the helper, swaps the module, loads it
#   and starts them again. It also removes what an install before the one
#   packaging pipeline (D25) left that this one does not use.
# --dry-run builds (downloads included), prints the GPU access path, the
# staged files and every change it would make, and installs nothing.
set -euo pipefail

PROG=steamos/install.sh
[ "$(id -u)" = 0 ] || SUDO=sudo
PACKAGING=$(cd "$(dirname "$0")/.." && pwd)
SRCDIR=$(dirname "$PACKAGING")
# shellcheck source=packaging/lib/common.sh
. "$PACKAGING/lib/common.sh"
# shellcheck source=packaging/lib/gpu_access.sh
. "$PACKAGING/lib/gpu_access.sh"

DIR=$STEAMOS_DIR
CACHE=${XDG_CACHE_HOME:-$HOME/.cache}/nvidia-dp-cec/steamos
ENGINE=${CONTAINER_ENGINE:-podman}
IMAGE=localhost/nvidia-dp-cec-build
PACMAN_DB=/usr/lib/holo/pacmandb/local
PACMAN_CONF=/etc/pacman.conf
MIRRORLIST=/etc/pacman.d/mirrorlist
KVER=$(uname -r)
KDIR=
BUILD_OPTS=()
FORCE_GPU_ACCESS=
SIGN_KEY=
SIGN_CERT=
DESKTOP_USER=
# What an install before D25 has and this layout does not (oo-design §14.3)
LEGACY_VOLUME_UNIT=nvidia-dp-cec-volume.service
LEGACY_FILES=("$DIR/nvidia-dp-cec-helper" "$DIR/$WP_CONF")

while [ $# -gt 0 ]; do
	n=2
	case $1 in
	--dry-run) DRY_RUN=1 n=1 ;;
	--gpu-access)
		case ${2-} in
		kernel | userspace) FORCE_GPU_ACCESS=$2 ;;
		*) die "--gpu-access takes kernel or userspace" ;;
		esac
		;;
	--user)
		[ -n "${2-}" ] || die "--user takes a user name"
		DESKTOP_USER=$2
		;;
	--sign-key)
		[ -r "${2-}" ] || die "--sign-key: cannot read '${2-}'"
		SIGN_KEY=$(realpath "$2")
		;;
	--sign-cert)
		[ -r "${2-}" ] || die "--sign-cert: cannot read '${2-}'"
		SIGN_CERT=$(realpath "$2")
		;;
	--kver) KVER=${2:?--kver takes a kernel release} ;;
	--headers) KDIR=$(realpath "${2:?--headers takes a directory}") ;;
	--refresh-image) BUILD_OPTS=(--pull=newer --no-cache) n=1 ;;
	-h | --help) usage && exit 0 ;;
	*) usage >&2 && exit 2 ;;
	esac
	shift "$n"
done
if [ "${SIGN_KEY:+1}" != "${SIGN_CERT:+1}" ]; then
	die "--sign-key and --sign-cert go together"
fi
[ "$(id -u)" != 0 ] || [ "$DRY_RUN" = 1 ] || die "run as the desktop user, without sudo (the build runs in a rootless container)"
if ! grep -qx 'ID=steamos' /etc/os-release 2>/dev/null; then
	[ -n "$KDIR" ] || die "this is not SteamOS (other systems: docs/install.md), or pass --headers"
	[ "$DRY_RUN" = 1 ] || die "this is not SteamOS: only --dry-run is possible here"
fi
command -v "$ENGINE" >/dev/null || die "$ENGINE not found (SteamOS ships podman)"

mkdir -p "$CACHE/headers" "$CACHE/toolchains"
WORK=$(mktemp -d "$CACHE/work.XXXXXX")
trap 'rm -rf "$WORK"' EXIT

# fetch_headers: download and extract Valve's headers package for KVER, set KDIR
fetch_headers() {
	local d entry="" name ver repo mirror url pkg dest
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
	pkg=$name-headers-$ver-x86_64.pkg.tar.zst
	url=${mirror//\$repo/$repo}
	url=${url//\$arch/x86_64}/$pkg
	dest=$CACHE/headers/$KVER
	KDIR=$dest/usr/lib/modules/$KVER/build
	if [ -r "$KDIR/.config" ]; then
		say "kernel headers: $KDIR (cached)"
		return
	fi
	say "downloading $url"
	curl -fL --retry 3 --proto '=https' -sS -o "$WORK/$pkg" "$url" ||
		die "download failed: $url"
	rm -rf "$dest.tmp"
	mkdir -p "$dest.tmp"
	tar --zstd -xf "$WORK/$pkg" -C "$dest.tmp" "usr/lib/modules/$KVER/build" ||
		die "$pkg has no usr/lib/modules/$KVER/build"
	mv "$dest.tmp" "$dest"
	rm -f "$WORK/$pkg"
}

# config_value KDIR OPTION: value of a CONFIG_ option in KDIR/.config, unquoted
config_value() {
	sed -n "s/^$2=\"\{0,1\}\([^\"]*\)\"\{0,1\}\$/\1/p" "$1/.config"
}

# check_kdir KDIR: a header tree the module can build against
check_kdir() {
	[ -r "$1/.config" ] || die "no kernel headers at $1 (.config missing)"
	[ "$(config_value "$1" CONFIG_RUST)" = y ] ||
		die "the kernel in $1 has no Rust support (CONFIG_RUST); the module needs it (Linux 6.17+ with CONFIG_RUST=y)"
	compgen -G "$1/rust/*.rmeta" >/dev/null ||
		die "the headers in $1 lack the kernel's Rust metadata (rust/*.rmeta)"
	if [ -n "$SIGN_KEY" ] && [ -z "$(config_value "$1" CONFIG_MODULE_SIG_HASH)" ]; then
		die "the kernel in $1 has no module signing (CONFIG_MODULE_SIG_HASH)"
	fi
}

# resolve_desktop_user: DESKTOP_USER (--user), else the user running this
# script; empty if none
resolve_desktop_user() {
	if [ -z "$DESKTOP_USER" ] && [ "$(id -u)" != 0 ]; then
		DESKTOP_USER=$(id -un)
	fi
	if [ -n "$DESKTOP_USER" ]; then
		id -u "$DESKTOP_USER" >/dev/null 2>&1 || die "no such user: $DESKTOP_USER"
	fi
}

# lib_run SCRIPT ARGS...: the staged lib/SCRIPT as root, or with --dry-run
# as this user, printing what it would do
lib_run() {
	local script=$LIB/$1
	shift
	if [ "$DRY_RUN" = 1 ]; then
		say "would run as root: the staged lib/${script##*/} $*"
		NVDPCEC_GPU_ACCESS_ENV=$WORK/gpu_access.env "$script" --dry-run "$@"
	else
		priv "$script" "$@"
	fi
}

print_checks() {
	cat >&2 <<EOF

Check:
  journalctl -k -g nvidia_dp_cec       # the module's GPU access path and adapters
  cec-ctl -d0                          # /dev/cec0: name, DRM connector, physical address
EOF
	if [ "$GPU_ACCESS" = userspace ]; then
		printf '  journalctl -u %s       # helper: adapters found\n' "$HELPER_UNIT" >&2
	fi
}

# --- Secure Boot --------------------------------------------------------------
[ -n "$KDIR" ] || fetch_headers
check_kdir "$KDIR"

# Module signatures (docs/install.md, Secure Boot), before anything else
if secure_boot_abort "$SIGN_KEY" "$SIGN_CERT" "$KVER" "$KDIR"; then
	die "$SECURE_BOOT_ABORT${KEY_NOTE:+
  $KEY_NOTE}"
fi
if unsigned_modules_allowed "$KVER" "$KDIR"; then
	if [ -z "$SIGN_KEY" ] && secure_boot_enabled; then
		say "the module is unsigned and loads with a kernel taint (E): Secure Boot is on, but $UNSIGNED_REASON"
	fi
elif [ -n "$SIGN_KEY" ]; then
	say "kernel $KVER refuses unsigned modules ($UNSIGNED_REASON): signing with $SIGN_CERT"
elif [ "$KVER" = "$(uname -r)" ]; then
	# Secure Boot is off here (secure_boot_abort covers it on)
	die "kernel $KVER refuses unsigned modules ($UNSIGNED_REASON): sign it with --sign-key/--sign-cert (docs/install.md, Secure Boot)"
else
	say "warning: kernel $KVER refuses unsigned modules ($UNSIGNED_REASON): sign it with --sign-key/--sign-cert (docs/install.md, Secure Boot)"
fi

# --- build: packaging/PKGBUILD in the container -------------------------------
say "building in a container ($ENGINE, image $IMAGE)"
"$ENGINE" build -q "${BUILD_OPTS[@]}" -t "$IMAGE" -f "$PACKAGING/steamos/Containerfile" "$PACKAGING/steamos" >/dev/null
mkdir -p "$WORK/build" "$WORK/out"
sign=()
if [ -n "$SIGN_KEY" ]; then
	sign=(-v "$SIGN_KEY:/keys/key:ro" -v "$SIGN_CERT:/keys/cert:ro"
		-e NVDPCEC_SIGN_KEY=/keys/key -e NVDPCEC_SIGN_CERT=/keys/cert)
fi
# The checkout read-only with its .git (makepkg packages the committed HEAD;
# git's safe.directory lets it read a tree another uid may own). HOME and
# XDG_CACHE_HOME must be writable: cargo's home, and kernel-rustc.sh's
# toolchain cache, kept between runs.
# shellcheck disable=SC2016 # expanded in the container
"$ENGINE" run --rm --userns=keep-id \
	-v "$SRCDIR:/src:ro" -v "$KDIR:/kdir:ro" \
	-v "$CACHE/toolchains:/cache/nvidia-dp-cec/toolchains" \
	-v "$WORK/build:/work" -v "$WORK/out:/out" \
	-e GIT_CONFIG_COUNT=1 -e GIT_CONFIG_KEY_0=safe.directory -e GIT_CONFIG_VALUE_0=/src \
	-e NVDPCEC_KVER="$KVER" "${sign[@]}" "$IMAGE" sh -euc '
		cd /src/packaging
		HOME=/work XDG_CACHE_HOME=/cache NVDPCEC_LAYOUT=steamos NVDPCEC_KDIR=/kdir \
			BUILDDIR=/work SRCDEST=/work PKGDEST=/out makepkg -f --nodeps --noconfirm' \
	>"$WORK/build.log" 2>&1 || {
	tail -n 30 "$WORK/build.log" >&2
	die "build failed (log: makepkg in $ENGINE, see above)"
}
pkgs=("$WORK"/out/nvidia-dp-cec-steamos-*.pkg.tar.zst)
[ ${#pkgs[@]} = 1 ] && [ -f "${pkgs[0]}" ] || die "the build made no single nvidia-dp-cec-steamos package: ${pkgs[*]}"
PKG=${pkgs[0]}
say "built ${PKG##*/}"
for d in "$CACHE"/headers/*; do
	[ "$d" = "$CACHE/headers/$KVER" ] || rm -rf "$d"
done

# --- stage (as this user) -----------------------------------------------------
# Unpacked here, never onto /: install copies the two subtrees as root
STAGE=$WORK/stage
mkdir "$STAGE"
bsdtar -xf "$PKG" -C "$STAGE"
LIB=$STAGE$DIR/lib
KO=$STAGE$DIR/modules/$KVER/nvidia-dp-cec.ko
[ -f "$KO" ] || die "${PKG##*/} has no module for $KVER"
VERSION=$(sed -n 's/^pkgver = //p' "$STAGE/.PKGINFO")
[ -z "$SIGN_KEY" ] || say "module signed by: $(modinfo -F signer "$KO")"
# the staged copy of the decision, the one the package installs
# shellcheck source=packaging/lib/gpu_access.sh
. "$LIB/gpu_access.sh"
decide_gpu_access "$KO" "$KVER" "$KDIR"
say "GPU access: $GPU_ACCESS ($REASON)"
resolve_desktop_user
if [ "$DRY_RUN" = 1 ]; then
	say "staged files (copied to / as root):"
	(cd "$STAGE" && find home etc -type f | sort | sed 's|^|    /|') >&2
	legacy=()
	[ ! -e "/etc/systemd/system/$LEGACY_VOLUME_UNIT" ] || legacy+=("/etc/systemd/system/$LEGACY_VOLUME_UNIT")
	for f in "${LEGACY_FILES[@]}"; do
		[ ! -e "$f" ] || legacy+=("$f")
	done
	say "files of the install before D25 to remove: ${legacy[*]:-none}"
	printf 'GPU_ACCESS=%s\n' "$GPU_ACCESS" >"$WORK/gpu_access.env"
fi

# --- install (oo-design §14.3 step 5) -----------------------------------------
need_root
# 1. stop the helper, cecd and cec-audio-control, unload the module
lib_run swap.sh unload
# 2. the install before D25: its volume unit (stopping it removes the
#    drop-in), the helper's old place, the uid-filled drop-in copy
if [ -e "/etc/systemd/system/$LEGACY_VOLUME_UNIT" ]; then
	priv systemctl disable --now "$LEGACY_VOLUME_UNIT"
	remove "/etc/systemd/system/$LEGACY_VOLUME_UNIT"
fi
remove "${LEGACY_FILES[@]}"
# 3. the staged trees, root-owned with the package's modes
priv install -d -m 0755 -o root -g root "$DIR"
priv cp -R --no-preserve=ownership "$STAGE$DIR/." "$DIR/"
priv install -m 0644 -o root -g root "$STAGE"/etc/systemd/system/nvidia-dp-cec-*.service /etc/systemd/system/
# 4. the GPU access path the load unit passes to insmod
printf 'GPU_ACCESS=%s\n' "$GPU_ACCESS" | put "$GPU_ACCESS_ENV" 0644
# 5. keep the module of one other kernel: the previous SteamOS version, which
#    the boot menu can still start
if [ -d "$DIR/modules" ]; then
	find "$DIR/modules" -mindepth 1 -maxdepth 1 -type d ! -name "$KVER" -printf '%T@ %p\n' |
		sort -rn | tail -n +2 | cut -d' ' -f2- >"$WORK/prune"
	while read -r d; do
		remove "$d"
	done <"$WORK/prune"
fi
# 6.-8. the units: load always, the helper for userspace GPU access only
priv systemctl daemon-reload
priv systemctl enable "$LOAD_UNIT"
if [ "$GPU_ACCESS" = userspace ]; then
	priv systemctl enable "$HELPER_UNIT"
else
	priv systemctl disable "$HELPER_UNIT"
fi
# 9. TV volume (tracker F48): one instance, for the desktop user
VOLUME_UNIT=nvidia-dp-cec-volume@$DESKTOP_USER.service
if [ ! -e "$CEC_AUDIO_SOCKET" ]; then
	say "no cec-audio-control ($CEC_AUDIO_SOCKET): no TV volume drop-in"
	lib_run volume.sh disable-all
elif [ -z "$DESKTOP_USER" ]; then
	say "warning: cec-audio-control is installed but the desktop user is unknown: pass --user NAME for TV volume"
	lib_run volume.sh disable-all
else
	say "TV volume: WirePlumber drop-in for $DESKTOP_USER, while the module is loaded: $(wp_conf_dir)/$WP_CONF"
	for f in /etc/systemd/system/*.wants/nvidia-dp-cec-volume@*.service; do
		[ -L "$f" ] && [ "${f##*/}" != "$VOLUME_UNIT" ] || continue
		priv systemctl disable --now "${f##*/}"
	done
	priv systemctl enable "$VOLUME_UNIT"
fi
# 10. load the module, start the helper, the volume instance and cecd
lib_run swap.sh reload
finish "installed $NAME $VERSION for $KVER, gpu_access=$GPU_ACCESS"
print_checks
