#!/bin/bash
# SPDX-License-Identifier: MIT
#
# Usage: restart.sh [--dry-run] if-changed | unload-module | start-cecd
#
# Puts a newly installed nvidia-dp-cecd into service without a reboot, the
# one owner of every holder, daemon and module restart after an install
# (design docs/reports/serio-cec-design.md §8.3, §8.5). Runs as root;
# --dry-run prints what it would do.
#  if-changed     after the files were replaced (95-nvidia-dp-cec-restart.hook
#                 on Arch, packaging/steamos/install.sh). The holder and the
#                 daemon run one binary; when the running one was replaced:
#                 - its holder build id or protocol major differs from the
#                   running holder's (nvidia-dp-cecd status), or status gives
#                   no answer: restart nvidia-dp-cec-holder, which restarts
#                   nvidia-dp-cecd through its Requires=. Every /dev/cecN is
#                   re-created once; cecd and cec-audio-control find the new
#                   nodes by themselves;
#                 - otherwise: restart only nvidia-dp-cecd; /dev/cecN stays.
#                 A loaded nvidia-dp-cec.ko (the C-module install) is
#                 unloaded first (unload-module). After an unload, by this run
#                 or an earlier one, it starts the holder, the daemon, the
#                 enabled TV volume instances and cecd where it was stopped,
#                 and lists the new /dev/cecN. Does nothing without systemd.
#  unload-module  the C-module install's part of the migration: stop
#                 nvidia-dp-cecd, cecd and cec-audio-control (they keep
#                 /dev/cecN open, which pins the module, tracker F21), unload
#                 nvidia-dp-cec.ko and stop SteamOS's load unit. Remembers
#                 whose cecd it stopped, for if-changed or start-cecd
#  start-cecd     start cecd where unload-module stopped it
#                 (packaging/steamos/install.sh --uninstall)
set -euo pipefail

PROG=nvidia-dp-cec-restart
LIB=$(dirname "$(readlink -f "${BASH_SOURCE[0]}")")
# shellcheck source=packaging/lib/common.sh
. "$LIB/common.sh"

# Written by unload-module: the migration's second half is pending; the
# users whose cecd it stopped, one per line (a separate run on SteamOS:
# install.sh copies the new files in between). A dry run writes nothing:
# install.sh sets NVDPCEC_DRY_UNLOADED for the dry if-changed instead.
STATE=/run/nvidia-dp-cec-migration
# Set by unload-module in this run
UNLOADED=0

# unload_module: stop nvidia-dp-cecd and the CEC users, then rmmod, retrying
# while cecd (D-Bus activated) might come back in between
unload_module() {
	local i holders
	UNLOADED=1
	if [ ! -d /sys/module/$LEGACY_MODNAME ]; then
		say "$LEGACY_MODNAME is not loaded"
		stop_load_unit
		save_state
		return 0
	fi
	say "unloading $LEGACY_MODNAME (the C-module install)"
	if systemctl is-active -q "$DAEMON_UNIT" 2>/dev/null; then
		run systemctl stop "$DAEMON_UNIT"
	fi
	for i in 1 2 3 4 5 6 7 8 9 10; do
		stop_cec_users
		if [ "$DRY_RUN" = 1 ]; then
			run rmmod $LEGACY_MODNAME
		elif rmmod $LEGACY_MODNAME 2>/dev/null; then
			say "unloaded $LEGACY_MODNAME"
		else
			[ "$i" = 10 ] || sleep 1
			continue
		fi
		stop_load_unit
		save_state
		return 0
	done
	start_cec_users
	holders=$({ find /proc/[0-9]*/fd \( -lname '/dev/cec*' -o -lname /dev/nvidia-dp-cec \) 2>/dev/null || true; } |
		cut -d/ -f3 | sort -u |
		while read -r pid; do printf ' %s(%s)' "$pid" "$(cat "/proc/$pid/comm" 2>/dev/null)"; done)
	die "rmmod $LEGACY_MODNAME failed. Processes with /dev/cecN or /dev/nvidia-dp-cec open:${holders:- none visible (run as root to see all)}"
}

# stop_load_unit: SteamOS's load unit of the C module (its ExecStop rmmod
# finds nothing to do)
stop_load_unit() {
	if systemctl is-active -q "$LEGACY_LOAD_UNIT" 2>/dev/null; then
		run systemctl stop "$LEGACY_LOAD_UNIT"
	fi
}

save_state() {
	if [ "$DRY_RUN" = 1 ]; then
		say "would remember in $STATE whose cecd to start again: ${CEC_STOPPED_USERS[*]:-none}"
		return 0
	fi
	printf '%s\n' "${CEC_STOPPED_USERS[@]}" >>"$STATE"
}

load_cec_users() {
	local u
	if [ ! -e "$STATE" ]; then
		if [ "$DRY_RUN" = 1 ]; then
			# a dry unload records nothing: list whose cecd a real one stops
			for u in $(session_users); do
				if user_systemctl "$u" is-active -q cecd.service 2>/dev/null; then
					CEC_STOPPED_USERS+=("$u")
				fi
			done
		fi
		return 0
	fi
	while read -r u; do
		if [ -n "$u" ] && ! printf '%s\n' "${CEC_STOPPED_USERS[@]}" | grep -qx "$u"; then
			CEC_STOPPED_USERS+=("$u")
		fi
	done < <(sort -u "$STATE")
	run rm -f "$STATE"
}

migration_pending() {
	[ "$UNLOADED" = 1 ] || [ -e "$STATE" ] || [ -n "${NVDPCEC_DRY_UNLOADED-}" ]
}

# exe_replaced UNIT: the binary UNIT's main process runs is no longer the
# installed one
exe_replaced() {
	local pid
	pid=$(systemctl show -P MainPID "$1" 2>/dev/null) || return 1
	[ -n "$pid" ] && [ "$pid" != 0 ] || return 1
	case $(readlink "/proc/$pid/exe" 2>/dev/null) in
	*" (deleted)") return 0 ;;
	esac
	return 1
}

# status_line WHO: "<major> <build>" from the installed binary's status line
# "WHO protocol <major>.<minor> build <16 hex>" on stdin (WHO: holder, the
# running holder's; binary, the installed binary's own)
status_line() {
	awk -v who="$1" '$1 == who && $2 == "protocol" && $4 == "build" { sub(/\..*/, "", $3); print $3, $5; exit }'
}

# holder_differs: prints why the running holder must be restarted for the
# installed binary (Decision 4: another holder build id or protocol major,
# or no way to tell), and fails when it must not
holder_differs() {
	local out held this
	# status exits non-zero after its two lines when the majors differ
	out=$("$DAEMON" status 2>/dev/null) || true
	held=$(status_line holder <<<"$out")
	this=$(status_line binary <<<"$out")
	if [ -z "$held" ] || [ -z "$this" ]; then
		echo "nvidia-dp-cecd status gave no build ids to compare"
	elif [ "${held%% *}" != "${this%% *}" ]; then
		echo "protocol major ${held%% *} -> ${this%% *}"
	elif [ "${held#* }" != "${this#* }" ]; then
		echo "holder build ${held#* } -> ${this#* }"
	else
		echo "holder build ${this#* } unchanged"
		return 1
	fi
}

# volume_instances: the enabled nvidia-dp-cec-volume@USER.service instances
volume_instances() {
	local f
	for f in /etc/systemd/system/*.wants/nvidia-dp-cec-volume@*.service; do
		[ -L "$f" ] && printf '%s\n' "${f##*/}"
	done | sort -u
}

# serio_nodes: "/dev/cecN serioM" for every CEC adapter on a serio port (the
# holder's: pulse8-cec registers it with the port as parent)
serio_nodes() {
	local d dev
	for d in /sys/class/cec/cec*; do
		[ -e "$d/device" ] || continue
		dev=$(readlink -f "$d/device")
		case ${dev##*/} in
		serio*) echo "/dev/${d##*/} ${dev##*/}" ;;
		esac
	done
}

# report_nodes: the new /dev/cecN with their adapter and physical address,
# once the daemon's first scan has asked for them (up to 10 s; none without
# a CEC-capable display)
report_nodes() {
	local i nodes='' node serio pa
	if [ "$DRY_RUN" = 1 ]; then
		say "would list the new /dev/cecN with their serioN adapter and physical address"
		return 0
	fi
	for i in $(seq 20); do
		nodes=$(serio_nodes)
		[ -z "$nodes" ] || break
		[ "$i" = 20 ] || sleep 0.5
	done
	if [ -z "$nodes" ]; then
		say "no /dev/cecN after 10 s (no CEC-capable display found yet): see journalctl -u $DAEMON_UNIT"
		return 0
	fi
	while read -r node serio; do
		pa=''
		if command -v cec-ctl >/dev/null; then
			pa=$(cec-ctl -d "$node" 2>/dev/null | sed -n 's/^[[:space:]]*Physical Address[[:space:]]*:[[:space:]]*//p' | head -n 1)
		fi
		say "$node: adapter $serio, physical address ${pa:-unknown (cec-ctl -d $node)}"
	done <<<"$nodes"
}

# finish_migration: start what replaces the C-module install, and what
# unload-module stopped
finish_migration() {
	local unit
	load_cec_users
	say "starting $HOLDER_UNIT and $DAEMON_UNIT"
	run systemctl start "$HOLDER_UNIT" "$DAEMON_UNIT" ||
		say "warning: could not start them: see journalctl -u $HOLDER_UNIT -u $DAEMON_UNIT"
	# rewrites the drop-in now that CEC comes from the holder; a plain start
	# is a no-op if active
	for unit in $(volume_instances); do
		run systemctl restart "$unit" || say "warning: could not restart $unit"
	done
	start_cec_users
	report_nodes
}

if_changed() {
	local reason=
	[ -d /run/systemd/system ] || return 0
	need_layout
	if [ -d /sys/module/$LEGACY_MODNAME ] && [ -z "${NVDPCEC_DRY_UNLOADED-}" ]; then
		unload_module
	fi
	if exe_replaced "$HOLDER_UNIT" && reason=$(holder_differs); then
		say "restarting $HOLDER_UNIT ($reason): every /dev/cecN is re-created"
		run systemctl try-restart "$HOLDER_UNIT"
	elif exe_replaced "$DAEMON_UNIT"; then
		say "restarting $DAEMON_UNIT: its binary was replaced${reason:+ ($reason)}"
		run systemctl try-restart "$DAEMON_UNIT"
	fi
	if migration_pending; then
		finish_migration
	fi
}

while [ $# -gt 0 ]; do
	case $1 in
	--dry-run) DRY_RUN=1 ;;
	if-changed | unload-module | start-cecd) break ;;
	-h | --help) usage && exit 0 ;;
	*) usage >&2 && exit 2 ;;
	esac
	shift
done
case ${1-} in
if-changed) if_changed ;;
unload-module) unload_module ;;
start-cecd)
	load_cec_users
	start_cec_users
	;;
*) usage >&2 && exit 2 ;;
esac
