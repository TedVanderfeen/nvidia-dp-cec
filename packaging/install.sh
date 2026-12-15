#!/bin/bash
# SPDX-License-Identifier: MIT
#
# Install or update nvidia-dp-cec on a distribution with a toolchain and
# kernel headers (for SteamOS use packaging/steamos/install.sh).
#
#   sudo packaging/install.sh [--dry-run] [--backend rm|helper] [--no-dkms]
#                             [--user NAME] [--sign-key KEY --sign-cert CERT]
#
# - Builds the module for the running kernel: with DKMS when it is installed
#   (rebuilt for every new kernel), otherwise with make into
#   /lib/modules/$(uname -r)/updates (re-run this after a kernel update).
# - Chooses the backend once (tracker D21), from the built module's
#   allowlist (modinfo -F nvidia_branches), the NVIDIA driver (open or
#   closed, branch) and kernel CFI, and writes it to modprobe.d; --backend
#   overrides. The module loads at boot through modules-load.d.
# - Helper backend only: installs the static helper and its systemd unit.
# - With SteamOS's cec-audio-control installed: the WirePlumber drop-in for
#   TV volume (tracker F48), present only while the module is loaded.
# - Updating in place: stops cecd and cec-audio-control (they keep /dev/cecN
#   open, which pins the module, tracker F21) and the helper, swaps the
#   module, loads it and starts them again.
# --dry-run builds in a scratch directory, prints the decision and every
# change it would make, and changes nothing. --user names the desktop user
# (default: the user who ran sudo). --sign-key/--sign-cert sign the module for
# Secure Boot with your MOK key (plain installs; DKMS signs with its own key).
set -euo pipefail

PROG=install.sh
# shellcheck source=packaging/common.sh
. "$(dirname "$0")/common.sh"

USE_DKMS=1
HELPER_BIN=/usr/local/sbin/nvidia-dp-cec-helper
SHARE=/usr/local/share/nvidia-dp-cec
MODPROBE_CONF=/etc/modprobe.d/nvidia-dp-cec.conf
MODULES_LOAD=/etc/modules-load.d/nvidia-dp-cec.conf
DKMS_TREE=/var/lib/dkms

while [ $# -gt 0 ]; do
	parse_common_option "$@"
	if [ "$NSHIFT" = 0 ]; then
		case $1 in
		--no-dkms) USE_DKMS=0 NSHIFT=1 ;;
		-h | --help) usage && exit 0 ;;
		*) usage >&2 && exit 2 ;;
		esac
	fi
	shift "$NSHIFT"
done
check_sign_options
[ "$(id -u)" = 0 ] || [ "$DRY_RUN" = 1 ] || die "run as root: sudo $0"

if grep -qx 'ID=steamos' /etc/os-release 2>/dev/null; then
	die "this is SteamOS: use packaging/steamos/install.sh"
fi
KVER=$(uname -r)
KDIR=/lib/modules/$KVER/build
check_kdir "$KDIR"
VER=$(pkg_version)
if [ "$USE_DKMS" = 1 ] && ! command -v dkms >/dev/null; then
	say "dkms is not installed: plain install (re-run this script after each kernel update)"
	USE_DKMS=0
fi
if [ "$USE_DKMS" = 1 ] && [ -n "$SIGN_KEY" ]; then
	die "DKMS signs modules with its own key (mok_signing_key in /etc/dkms/framework.conf).
  Configure your key there, or use --no-dkms with --sign-key/--sign-cert."
fi
# root: kernel-rustc.sh caches the kernel's rustc in /var/cache/nvidia-dp-cec
[ "$(id -u)" != 0 ] || export XDG_CACHE_HOME=/var/cache

WORK=$(mktemp -d)
trap 'rm -rf "$WORK"' EXIT

# --- build -------------------------------------------------------------------
if [ "$USE_DKMS" = 1 ]; then
	DKMS_SRC=/usr/src/$NAME-$VER
	say "DKMS: $NAME/$VER for kernel $KVER (source in $DKMS_SRC)"
	if [ -d "$DKMS_SRC" ]; then
		priv dkms remove "$NAME/$VER" --all || true
		remove "$DKMS_SRC"
	fi
	if [ "$DRY_RUN" = 1 ]; then
		say "would copy kmod/, include/ and tools/kernel-rustc.sh to $DKMS_SRC"
	else
		copy_sources "$DKMS_SRC" kmod include tools/kernel-rustc.sh
	fi
	sed "s/@PKGVER@/$VER/" "$PACKAGING/dkms.conf" | put "$DKMS_SRC/dkms.conf" 0644
	priv dkms add "$NAME/$VER"
	priv dkms build "$NAME/$VER" -k "$KVER"
fi
if [ "$USE_DKMS" = 0 ] || [ "$DRY_RUN" = 1 ]; then
	# plain install, or a dry run's build for the decision
	copy_sources "$WORK/src"
	build_module "$WORK/src" "$KDIR" "$WORK/build.log"
	KO=$WORK/src/kmod/nvidia-dp-cec.ko
else
	KO=$(compgen -G "$DKMS_TREE/$NAME/$VER/$KVER/*/module/nvidia-dp-cec.ko*" | head -n 1) ||
		die "DKMS built no module (see $DKMS_TREE/$NAME/$VER/build/make.log)"
fi
if [ -n "$SIGN_KEY" ]; then
	run "$KDIR/scripts/sign-file" "$(sign_hash "$KDIR")" "$SIGN_KEY" "$SIGN_CERT" "$KO"
	[ "$DRY_RUN" = 1 ] || say "module signed by: $(modinfo -F signer "$KO")"
fi

decide_backend "$KO" "$KVER" "$KDIR"
say "backend: $BACKEND ($REASON)"
if [ "$BACKEND" = helper ]; then
	[ -d "$WORK/src" ] || copy_sources "$WORK/src"
	say "building the static helper"
	make -C "$WORK/src" static >"$WORK/helper.log" 2>&1 || {
		tail -n 30 "$WORK/helper.log" >&2
		die "helper build failed (static linking needs the C library's static archive, libc.a)"
	}
fi
resolve_desktop_user
if secure_boot_enabled; then
	if [ "$USE_DKMS" = 1 ]; then
		say "Secure Boot is on: DKMS signs the module with its MOK key; enroll that key once (docs/install.md)"
	elif [ -z "$SIGN_KEY" ]; then
		say "warning: Secure Boot is on and the module is unsigned; a kernel that enforces signatures refuses it (--sign-key/--sign-cert, docs/install.md)"
	fi
fi

# --- install -----------------------------------------------------------------
unload_module

if [ "$USE_DKMS" = 1 ]; then
	remove_dkms "$DKMS_SRC"
	priv dkms install "$NAME/$VER" -k "$KVER"
	remove_plain_modules
else
	remove_dkms
	priv install -D -m 0644 "$KO" "/lib/modules/$KVER/updates/nvidia-dp-cec.ko"
	priv depmod -a "$KVER"
fi

put "$MODPROBE_CONF" 0644 <<EOF
# nvidia-dp-cec backend, chosen by packaging/install.sh (re-run it after
# changing the NVIDIA driver): $REASON
options $MODNAME backend=$BACKEND
EOF
echo "$MODNAME" | put "$MODULES_LOAD" 0644

if [ "$BACKEND" = helper ]; then
	priv install -D -m 0755 "$WORK/src/build/nvidia-dp-cec-helper" "$HELPER_BIN"
	install_helper_unit "$HELPER_BIN"
else
	remove_helper_unit
	remove "$HELPER_BIN"
fi
install_volume "$SHARE/$WP_CONF"
[ "$VOLUME" = 1 ] || remove "$SHARE"
priv systemctl daemon-reload

# --- start -------------------------------------------------------------------
if ! priv modprobe "$MODNAME"; then
	start_cec_users
	die "loading the module failed: see journalctl -k -g nvidia_dp_cec. It stays installed; packaging/uninstall.sh removes it."
fi
if [ "$BACKEND" = helper ]; then
	priv systemctl enable "$HELPER_UNIT"
	priv systemctl restart "$HELPER_UNIT"
fi
start_volume
start_cec_users
finish "installed $NAME $VER, backend $BACKEND"
print_checks
