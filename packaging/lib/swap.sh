#!/bin/bash
# SPDX-License-Identifier: MIT
#
# Usage: swap.sh [--dry-run] unload|reload|reload-if-changed|start-cecd
#
# Swaps nvidia-dp-cec.ko in place, the one owner of every module and daemon
# restart. Runs as root; --dry-run prints what it would do.
#  unload             stop nvidia-dp-cecd, cecd and cec-audio-control (they
#                     keep /dev/cecN open, tracker F21), unload the module
#  reload             load the module (Arch: modprobe, SteamOS: the load
#                     unit), start nvidia-dp-cecd and the enabled TV volume
#                     instances, then cecd where unload stopped it
#  reload-if-changed  unload and reload if the loaded module is not the
#                     installed build (srcversion). Else, if only the
#                     binary of nvidia-dp-cecd was replaced, restart it and
#                     nothing else: the restart falls within the module's
#                     10 s orphan grace, so /dev/cecN stays and cecd keeps
#                     it open. Run by 95-nvidia-dp-cec-swap.hook (Arch) and
#                     packaging/steamos/install.sh. Does nothing without
#                     systemd or a loaded module.
#  start-cecd         start cecd where unload stopped it, without loading
#                     (packaging/steamos/install.sh --uninstall)
set -euo pipefail

PROG=nvidia-dp-cec-swap
LIB=$(dirname "$(readlink -f "${BASH_SOURCE[0]}")")
# shellcheck source=packaging/lib/common.sh
. "$LIB/common.sh"

# Where unload records whose cecd it stopped, for the reload that follows
# (a separate run on SteamOS: install.sh copies the new files in between)
STATE=/run/nvidia-dp-cec-cecd-stopped

# unload: stop nvidia-dp-cecd and the CEC users, then rmmod, retrying while
# cecd (D-Bus activated) might come back in between
unload() {
	local i holders
	if [ ! -d /sys/module/$MODNAME ]; then
		say "$MODNAME is not loaded"
		stop_load_unit
		return 0
	fi
	if systemctl is-active -q "$DAEMON_UNIT" 2>/dev/null; then
		run systemctl stop "$DAEMON_UNIT"
	fi
	for i in 1 2 3 4 5 6 7 8 9 10; do
		stop_cec_users
		if [ "$DRY_RUN" = 1 ]; then
			run rmmod $MODNAME
		elif rmmod $MODNAME 2>/dev/null; then
			say "unloaded $MODNAME"
		else
			[ "$i" = 10 ] || sleep 1
			continue
		fi
		stop_load_unit
		save_cec_users
		return 0
	done
	start_cec_users
	holders=$({ find /proc/[0-9]*/fd \( -lname '/dev/cec*' -o -lname /dev/nvidia-dp-cec \) 2>/dev/null || true; } |
		cut -d/ -f3 | sort -u |
		while read -r pid; do printf ' %s(%s)' "$pid" "$(cat "/proc/$pid/comm" 2>/dev/null)"; done)
	die "rmmod $MODNAME failed. Processes with /dev/cecN or /dev/nvidia-dp-cec open:${holders:- none visible (run as root to see all)}"
}

# stop_load_unit: SteamOS's load unit (its ExecStop rmmod finds nothing to do)
stop_load_unit() {
	if systemctl is-active -q "$LOAD_UNIT" 2>/dev/null; then
		run systemctl stop "$LOAD_UNIT"
	fi
}

save_cec_users() {
	[ ${#CEC_STOPPED_USERS[@]} -gt 0 ] || return 0
	if [ "$DRY_RUN" = 1 ]; then
		say "would remember for the reload, in $STATE: ${CEC_STOPPED_USERS[*]}"
		return 0
	fi
	printf '%s\n' "${CEC_STOPPED_USERS[@]}" >>"$STATE"
}

load_cec_users() {
	local u
	[ -r "$STATE" ] || return 0
	while read -r u; do
		if [ -n "$u" ] && ! printf '%s\n' "${CEC_STOPPED_USERS[@]}" | grep -qx "$u"; then
			CEC_STOPPED_USERS+=("$u")
		fi
	done < <(sort -u "$STATE")
	run rm -f "$STATE"
}

# installed_srcversion: srcversion of the module the next load uses. On
# SteamOS, NVDPCEC_KO overrides the file (install.sh's dry run: the module it
# would install).
installed_srcversion() {
	if [ "$LAYOUT" = steamos ]; then
		modinfo -F srcversion "${NVDPCEC_KO:-$STEAMOS_DIR/modules/$(uname -r)/nvidia-dp-cec.ko}" 2>/dev/null
	else
		modinfo -k "$(uname -r)" -F srcversion $MODNAME 2>/dev/null
	fi
}

# daemon_replaced: the running daemon's binary is no longer the installed one
daemon_replaced() {
	local pid
	pid=$(systemctl show -P MainPID "$DAEMON_UNIT" 2>/dev/null) || return 1
	[ -n "$pid" ] && [ "$pid" != 0 ] || return 1
	case $(readlink "/proc/$pid/exe" 2>/dev/null) in
	*" (deleted)") return 0 ;;
	esac
	return 1
}

# volume_instances: the enabled nvidia-dp-cec-volume@USER.service instances
volume_instances() {
	local f
	for f in /etc/systemd/system/*.wants/nvidia-dp-cec-volume@*.service; do
		[ -L "$f" ] && printf '%s\n' "${f##*/}"
	done | sort -u
}

# reload: load the module and start what unload stopped
reload() {
	local unit u failed=0
	need_layout
	load_cec_users
	if [ "$DRY_RUN" = 1 ] && [ ${#CEC_STOPPED_USERS[@]} -eq 0 ]; then
		# a dry unload records nothing: list whose cecd a real unload stops
		for u in $(session_users); do
			if user_systemctl "$u" is-active -q cecd.service 2>/dev/null; then
				CEC_STOPPED_USERS+=("$u")
			fi
		done
	fi
	if [ "$LAYOUT" = steamos ]; then
		# insmod of /home/.nvidia-dp-cec/modules/$(uname -r)
		run systemctl restart "$LOAD_UNIT" || failed=1
	else
		run modprobe $MODNAME || failed=1
	fi
	if [ "$failed" = 1 ]; then
		start_cec_users
		die "loading the module failed: see journalctl -k -g $MODNAME"
	fi
	[ "$DRY_RUN" = 1 ] || say "loaded $MODNAME"
	# Arch's udev rule also starts it when /dev/nvidia-dp-cec appears
	run udevadm settle || true
	run systemctl start "$DAEMON_UNIT" || say "warning: could not start $DAEMON_UNIT: see journalctl -u $DAEMON_UNIT"
	# (re)writes the drop-in from the installed template now that the module
	# is loaded, and restarts WirePlumber; a plain start is a no-op if active
	for unit in $(volume_instances); do
		run systemctl restart "$unit" || say "warning: could not restart $unit"
	done
	start_cec_users
}

reload_if_changed() {
	local loaded new
	if [ ! -d /run/systemd/system ] || [ ! -d /sys/module/$MODNAME ]; then
		return 0
	fi
	need_layout
	loaded=$(cat /sys/module/$MODNAME/srcversion 2>/dev/null) || loaded=''
	new=$(installed_srcversion) || new=''
	# no srcversion on either side: cannot tell, so swap
	if [ -z "$loaded" ] || [ -z "$new" ] || [ "$loaded" != "$new" ]; then
		say "swapping $MODNAME: the installed module (srcversion ${new:-unknown}) is not the loaded one (${loaded:-unknown})"
		unload
		reload
	elif daemon_replaced; then
		say "restarting $DAEMON_UNIT: its binary was replaced"
		run systemctl try-restart "$DAEMON_UNIT"
	fi
}

while [ $# -gt 0 ]; do
	case $1 in
	--dry-run) DRY_RUN=1 ;;
	unload | reload | reload-if-changed | start-cecd) break ;;
	-h | --help) usage && exit 0 ;;
	*) usage >&2 && exit 2 ;;
	esac
	shift
done
case ${1-} in
unload) unload ;;
reload) reload ;;
reload-if-changed) reload_if_changed ;;
start-cecd)
	load_cec_users
	start_cec_users
	;;
*) usage >&2 && exit 2 ;;
esac
