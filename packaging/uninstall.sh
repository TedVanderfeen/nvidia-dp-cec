#!/bin/bash
# SPDX-License-Identifier: MIT
#
# Remove everything packaging/install.sh installed.
#
#   sudo packaging/uninstall.sh [--dry-run]
#
# Stops cecd and cec-audio-control (they keep /dev/cecN open, tracker F21)
# and the helper, unloads the module, removes the DKMS module or the plain
# install for every kernel, the modprobe.d and modules-load.d entries, the
# helper and its unit, the WirePlumber volume drop-in and its unit, and the
# cached kernel rustc, then restarts WirePlumber and cecd. --dry-run prints
# what it would do and changes nothing.
set -euo pipefail

PROG=uninstall.sh
# shellcheck source=packaging/common.sh
. "$(dirname "$0")/common.sh"

HELPER_BIN=/usr/local/sbin/nvidia-dp-cec-helper
SHARE=/usr/local/share/nvidia-dp-cec
MODPROBE_CONF=/etc/modprobe.d/nvidia-dp-cec.conf
MODULES_LOAD=/etc/modules-load.d/nvidia-dp-cec.conf

while [ $# -gt 0 ]; do
	case $1 in
	--dry-run) DRY_RUN=1 ;;
	-h | --help) usage && exit 0 ;;
	*) usage >&2 && exit 2 ;;
	esac
	shift
done
[ "$(id -u)" = 0 ] || [ "$DRY_RUN" = 1 ] || die "run as root: sudo $0"

unload_module
remove_helper_unit
remove_volume
remove "$HELPER_BIN" "$SHARE" "$MODPROBE_CONF" "$MODULES_LOAD"
remove_dkms
remove_plain_modules
remove /var/cache/nvidia-dp-cec
priv systemctl daemon-reload
[ "$VOLUME_REMOVED" = 0 ] || restart_wireplumber
start_cec_users
finish "removed $NAME"
