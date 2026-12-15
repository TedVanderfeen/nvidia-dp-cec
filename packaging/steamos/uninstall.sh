#!/bin/bash
# SPDX-License-Identifier: MIT
#
# Remove everything packaging/steamos/install.sh installed. Run it as the
# desktop user (deck); it asks sudo for the removal.
#
#   packaging/steamos/uninstall.sh [--dry-run]
#
# Stops cecd and cec-audio-control (they keep /dev/cecN open, tracker F21)
# and the helper, unloads the module (lib/swap.sh unload), stops and disables
# the TV volume instances (lib/volume.sh disable-all: the drop-in goes, and
# WirePlumber restarts), disables and removes the units
# /etc/systemd/system/nvidia-dp-cec-*.service, deletes /home/.nvidia-dp-cec
# and the build cache, then starts cecd again. The podman image
# localhost/nvidia-dp-cec-build is removed too. Also removes an install from
# before the one packaging pipeline (D25). --dry-run prints what it would do
# and changes nothing.
set -euo pipefail

PROG=steamos/uninstall.sh
[ "$(id -u)" = 0 ] || SUDO=sudo
LIB=$(cd "$(dirname "$0")/../lib" && pwd)
# shellcheck source=packaging/lib/common.sh
. "$LIB/common.sh"

DIR=$STEAMOS_DIR
CACHE=${XDG_CACHE_HOME:-$HOME/.cache}/nvidia-dp-cec/steamos
ENGINE=${CONTAINER_ENGINE:-podman}
IMAGE=localhost/nvidia-dp-cec-build

while [ $# -gt 0 ]; do
	case $1 in
	--dry-run) DRY_RUN=1 ;;
	-h | --help) usage && exit 0 ;;
	*) usage >&2 && exit 2 ;;
	esac
	shift
done

# lib_run SCRIPT ARGS...: this checkout's lib/SCRIPT (unload and disable-all
# need no installed layout) as root, or with --dry-run as this user
lib_run() {
	local script=$LIB/$1
	shift
	if [ "$DRY_RUN" = 1 ]; then
		say "would run as root: $script $*"
		"$script" --dry-run "$@"
	else
		priv "$script" "$@"
	fi
}

need_root
lib_run swap.sh unload
lib_run volume.sh disable-all
units=()
for f in /etc/systemd/system/nvidia-dp-cec-*.service; do
	[ -e "$f" ] && units+=("${f##*/}")
done
if [ ${#units[@]} -gt 0 ]; then
	# stopping the pre-D25 volume unit removes its drop-in
	priv systemctl disable --now "${units[@]}"
	remove "${units[@]/#//etc/systemd/system/}"
fi
remove "$DIR"
priv systemctl daemon-reload
if [ -d "$CACHE" ]; then
	# the container wrote the toolchain cache as the user; plain rm works
	run rm -rf "$CACHE"
	run rmdir --ignore-fail-on-non-empty "${CACHE%/*}"
fi
if command -v "$ENGINE" >/dev/null && "$ENGINE" image exists "$IMAGE" 2>/dev/null; then
	run "$ENGINE" rmi "$IMAGE"
fi
lib_run swap.sh start-cecd
finish "removed $NAME"
