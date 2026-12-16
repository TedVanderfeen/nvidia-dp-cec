#!/bin/bash
# SPDX-License-Identifier: GPL-2.0-or-later
#
# Usage: volume.sh [--dry-run] start USER | stop | disable-all
#
# The WirePlumber drop-in for TV volume over HDMI-CEC (F48), for
# SteamOS's cec-audio-control. It hands the volume to the TV, which only
# works with CEC, so it exists only while CEC is available. Runs as root.
#  start USER   (nvidia-dp-cec-volume@USER.service) write the drop-in with
#               USER's cec-audio-control socket if nvidia-dp-cec-holder.service
#               is enabled and the kernel has pulse8-cec, remove it
#               otherwise; restart USER's WirePlumber
#  stop         (the same unit) remove the drop-in
#  disable-all  disable and stop every volume instance and restart their
#               users' WirePlumber (package removal, uninstall)
set -euo pipefail

PROG=nvidia-dp-cec-volume
LIB=$(dirname "$(readlink -f "${BASH_SOURCE[0]}")")
# shellcheck source=packaging/lib/common.sh
. "$LIB/common.sh"

dropin() {
	echo "$(wp_conf_dir)/$WP_CONF"
}

start() {
	local user=$1 uid
	need_layout
	if ! systemctl is-enabled -q "$HOLDER_UNIT" 2>/dev/null; then
		say "$HOLDER_UNIT is not enabled: no TV volume drop-in"
		run rm -f "$(dropin)"
	elif ! kernel_has_modules; then
		say "kernel $(uname -r) lacks serport or pulse8-cec (CONFIG_SERIO_SERPORT, CONFIG_USB_PULSE8_CEC): no TV volume drop-in"
		run rm -f "$(dropin)"
	else
		uid=$(id -u "$user") || die "no such user: $user"
		sed "s/@UID@/$uid/g" "$SHAREDIR/$WP_CONF" | put "$(dropin)" 0644
	fi
	# a running WirePlumber reads drop-ins only at start (not running yet at boot)
	if [ "$(id -u)" = 0 ]; then
		run systemctl --user -M "$user@" try-restart wireplumber.service 2>/dev/null || true
	fi
}

stop() {
	run rm -f "$(dropin)"
}

# disable_all: every instance, enabled or loaded
disable_all() {
	local units f u
	[ -d /run/systemd/system ] || return 0
	units=$(systemctl list-units --all --plain --no-legend 'nvidia-dp-cec-volume@*.service' | awk '{ print $1 }')
	for f in /etc/systemd/system/*.wants/nvidia-dp-cec-volume@*.service; do
		[ -L "$f" ] && units="$units ${f##*/}"
	done
	# shellcheck disable=SC2086 # unit names have no spaces
	units=$(printf '%s\n' $units | sort -u)
	[ -n "$units" ] || return 0
	# shellcheck disable=SC2086
	run systemctl disable --now $units
	for u in $units; do
		u=${u#nvidia-dp-cec-volume@}
		restart_wireplumber "${u%.service}"
	done
}

while [ $# -gt 0 ]; do
	case $1 in
	--dry-run) DRY_RUN=1 ;;
	start | stop | disable-all) break ;;
	-h | --help) usage && exit 0 ;;
	*) usage >&2 && exit 2 ;;
	esac
	shift
done
case ${1-} in
start) start "${2:?start takes a user name}" ;;
stop) stop ;;
disable-all) disable_all ;;
*) usage >&2 && exit 2 ;;
esac
