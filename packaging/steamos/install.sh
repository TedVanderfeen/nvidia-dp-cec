#!/bin/bash
# SPDX-License-Identifier: MIT
#
# Install, update or rebuild nvidia-dp-cec on SteamOS (tracker D14). Run it as
# the desktop user (deck), not with sudo: it builds in a rootless podman
# container and asks sudo only for the install steps. Run it again after
# every SteamOS update that brings a new kernel (rebuild): until then the
# module does not load (nvidia-dp-cec-load.service fails its
# AssertPathExists) and TV volume stays with the PC.
#
#   packaging/steamos/install.sh [--dry-run] [--backend rm|helper]
#       [--kver RELEASE --headers KDIR] [--sign-key KEY --sign-cert CERT]
#       [--refresh-image]
#
# - SteamOS has no kernel headers or toolchain: it downloads Valve's
#   linux-neptune-*-headers package matching `uname -r` (package name and
#   version from the local pacman database, repository and mirror from
#   /etc/pacman.conf), extracts it under ~/.cache/nvidia-dp-cec/steamos and
#   builds the module and the static helper in an Arch Linux container
#   (packaging/steamos/Containerfile). --headers uses an extracted header
#   tree instead, --kver builds for another kernel release. The container
#   image is built once and reused; --refresh-image pulls a newer Arch Linux
#   base and rebuilds it (when a build fails months after the first one).
# - SteamOS replaces /usr on update and keeps only allowlisted /etc files;
#   systemd units in /etc/systemd/system are kept by default. The module and
#   the helper go to /home/.nvidia-dp-cec (root-owned), one module per kernel
#   release; nvidia-dp-cec-load.service insmods the one for the running
#   kernel with the backend chosen here (tracker D21, or --backend).
# - Helper backend only: the helper and its hardened unit.
# - TV volume (tracker F48): nvidia-dp-cec-volume.service writes the
#   WirePlumber drop-in to /run/wireplumber at boot, only once the module
#   is loaded.
# - Updating in place: stops cecd and cec-audio-control (they keep
#   /dev/cecN open, tracker F21) and the helper, swaps the module, loads it
#   and starts them again.
# --dry-run builds (downloads included), prints the decision and every change
# it would make, and installs nothing.
set -euo pipefail

PROG=steamos/install.sh
[ "$(id -u)" = 0 ] || SUDO=sudo
# shellcheck source=packaging/common.sh
. "$(dirname "$0")/../common.sh"

DIR=/home/.nvidia-dp-cec
CACHE=${XDG_CACHE_HOME:-$HOME/.cache}/nvidia-dp-cec/steamos
ENGINE=${CONTAINER_ENGINE:-podman}
IMAGE=localhost/nvidia-dp-cec-build
PACMAN_DB=/usr/lib/holo/pacmandb/local
PACMAN_CONF=/etc/pacman.conf
MIRRORLIST=/etc/pacman.d/mirrorlist
KVER=$(uname -r)
KDIR=
BUILD_OPTS=()

while [ $# -gt 0 ]; do
	parse_common_option "$@"
	if [ "$NSHIFT" = 0 ]; then
		NSHIFT=2
		case $1 in
		--kver) KVER=${2:?--kver takes a kernel release} ;;
		--headers) KDIR=$(realpath "${2:?--headers takes a directory}") ;;
		--refresh-image) BUILD_OPTS=(--pull=newer --no-cache) NSHIFT=1 ;;
		-h | --help) usage && exit 0 ;;
		*) usage >&2 && exit 2 ;;
		esac
	fi
	shift "$NSHIFT"
done
check_sign_options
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

# words after "pre:" in a softdep string ("pre: nvidia nvidia-drm")
softdep_pre() {
	awk '{ for (i = 1; i <= NF; i++) { if ($i == "pre:") p = 1; else if ($i == "post:") p = 0; else if (p) s = s (s ? " " : "") $i } } END { print s }'
}

# --- build -------------------------------------------------------------------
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
say "building in a container ($ENGINE, image $IMAGE)"
"$ENGINE" build -q "${BUILD_OPTS[@]}" -t "$IMAGE" -f "$PACKAGING/steamos/Containerfile" "$PACKAGING/steamos" >/dev/null
copy_sources "$WORK/src"
sign=()
if [ -n "$SIGN_KEY" ]; then
	sign=(-v "$SIGN_KEY:/keys/key:ro" -v "$SIGN_CERT:/keys/cert:ro" -e "SIGN_HASH=$(sign_hash "$KDIR")")
fi
# kernel-rustc.sh caches the kernel's rustc under XDG_CACHE_HOME, kept here
# between runs
# shellcheck disable=SC2016 # expanded in the container
"$ENGINE" run --rm \
	-v "$WORK/src:/src" -v "$KDIR:/kdir:ro" \
	-v "$CACHE/toolchains:/cache/nvidia-dp-cec/toolchains" -e XDG_CACHE_HOME=/cache \
	"${sign[@]}" "$IMAGE" sh -euc '
		make -C /src/kmod KDIR=/kdir -j"$(nproc)"
		make -C /src static
		if [ -n "${SIGN_HASH-}" ]; then
			/kdir/scripts/sign-file "$SIGN_HASH" /keys/key /keys/cert /src/kmod/nvidia-dp-cec.ko
		fi' >"$WORK/build.log" 2>&1 || {
	tail -n 30 "$WORK/build.log" >&2
	die "build failed"
}
KO=$WORK/src/kmod/nvidia-dp-cec.ko
HELPER=$WORK/src/build/nvidia-dp-cec-helper
vermagic=$(modinfo -F vermagic "$KO")
[ "${vermagic%% *}" = "$KVER" ] || die "built for '${vermagic%% *}', expected $KVER"
[ -z "$SIGN_KEY" ] || say "module signed by: $(modinfo -F signer "$KO")"
for d in "$CACHE"/headers/*; do
	[ "$d" = "$CACHE/headers/$KVER" ] || rm -rf "$d"
done

decide_backend "$KO" "$KVER" "$KDIR"
say "backend: $BACKEND ($REASON)"
depends=$(modinfo -F depends "$KO" | tr , ' ')
softdeps=$(modinfo -F softdep "$KO" | softdep_pre)
resolve_desktop_user

# --- install -----------------------------------------------------------------
need_root
unload_module

priv install -d -m 0755 -o root -g root "$DIR" "$DIR/modules" "$DIR/modules/$KVER"
priv install -m 0644 -o root -g root "$KO" "$DIR/modules/$KVER/nvidia-dp-cec.ko"
# Keep the module of one other kernel: the previous SteamOS version, which
# the boot menu can still start
if [ -d "$DIR/modules" ]; then
	find "$DIR/modules" -mindepth 1 -maxdepth 1 -type d ! -name "$KVER" -printf '%T@ %p\n' |
		sort -rn | tail -n +2 | cut -d' ' -f2- >"$WORK/prune"
	while read -r d; do
		remove "$d"
	done <"$WORK/prune"
fi

if [ "$BACKEND" = helper ]; then
	priv install -m 0755 -o root -g root "$HELPER" "$DIR/nvidia-dp-cec-helper"
	install_helper_unit "$DIR/nvidia-dp-cec-helper" "$DIR"
else
	remove_helper_unit
	remove "$DIR/nvidia-dp-cec-helper"
fi
sed -e "s|@DIR@|$DIR|g" -e "s|@BACKEND@|$BACKEND|g" \
	-e "s|@DEPENDS@|$depends|g" -e "s|@SOFTDEPS@|$softdeps|g" \
	-e '/^ExecStartPre=-\{0,1\}\/usr\/bin\/modprobe -a *$/d' \
	"$PACKAGING/steamos/$LOAD_UNIT" | put "/etc/systemd/system/$LOAD_UNIT" 0644
install_volume "$DIR/$WP_CONF"
[ "$VOLUME" = 1 ] || remove "$DIR/$WP_CONF"
priv systemctl daemon-reload

# --- start -------------------------------------------------------------------
priv systemctl enable "$LOAD_UNIT"
if ! priv systemctl restart "$LOAD_UNIT"; then
	start_cec_users
	die "loading the module failed: see journalctl -k -g nvidia_dp_cec"
fi
if [ "$BACKEND" = helper ]; then
	priv systemctl enable "$HELPER_UNIT"
	priv systemctl restart "$HELPER_UNIT"
fi
start_volume
start_cec_users
finish "installed $NAME $(pkg_version) for $KVER, backend $BACKEND"
print_checks
