#!/bin/bash
# SPDX-License-Identifier: MIT
#
# Remove everything packaging/steamos/install.sh installed. Run it as the
# desktop user (deck); it asks sudo for the removal.
#
#   packaging/steamos/uninstall.sh [--dry-run]
#
# Stops cecd and cec-audio-control (they keep /dev/cecN open, tracker F21)
# and the helper, unloads the module, disables and removes the load, helper
# and volume units (the volume unit removes the WirePlumber drop-in when it
# stops), deletes /home/.nvidia-dp-cec and the build cache, then restarts
# WirePlumber and cecd. The podman image localhost/nvidia-dp-cec-build is
# removed too. --dry-run prints what it would do and changes nothing.
set -euo pipefail

PROG=steamos/uninstall.sh
[ "$(id -u)" = 0 ] || SUDO=sudo
# shellcheck source=packaging/common.sh
. "$(dirname "$0")/../common.sh"

DIR=/home/.nvidia-dp-cec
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

need_root
unload_module
remove_helper_unit
remove_volume
if [ -e "/etc/systemd/system/$LOAD_UNIT" ]; then
	priv systemctl disable "$LOAD_UNIT"
	remove "/etc/systemd/system/$LOAD_UNIT"
fi
remove "$DIR"
priv systemctl daemon-reload
if [ -d "$CACHE" ]; then
	# the container wrote the toolchain cache as the user; plain rm works
	run rm -rf "$CACHE"
fi
if command -v "$ENGINE" >/dev/null && "$ENGINE" image exists "$IMAGE" 2>/dev/null; then
	run "$ENGINE" rmi "$IMAGE"
fi
[ "$VOLUME_REMOVED" = 0 ] || restart_wireplumber
start_cec_users
finish "removed $NAME"
