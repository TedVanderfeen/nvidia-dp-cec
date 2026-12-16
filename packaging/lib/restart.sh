#!/bin/bash
# SPDX-License-Identifier: GPL-2.0-or-later
#
# Usage: restart.sh [--dry-run] save-units | if-changed
#
# Puts a newly installed nvidia-dp-cecd into service without a reboot, the
# one owner of every holder and daemon restart after an install
# (docs/development.md, "Restarts and upgrades"). Runs as root;
# --dry-run prints what it would do.
#  save-units     before the files are replaced (packaging/steamos/install.sh;
#                 the Arch scriptlet's pre_upgrade does the same itself): keep
#                 a copy of the installed units and drop-ins for if-changed
#  if-changed     after the files were replaced (95-nvidia-dp-cec-restart.hook
#                 on Arch, packaging/steamos/install.sh). Changed units or
#                 drop-ins (against save-units' copy) get a daemon-reload if
#                 systemd has not done one yet. Then:
#                 - the holder's unit changed, or the running binary was
#                   replaced and its holder build id or protocol major
#                   differs from the running holder's (nvidia-dp-cecd
#                   status), or status gives no answer: restart
#                   nvidia-dp-cec-holder, which restarts nvidia-dp-cecd
#                   through its Requires=. Every /dev/cecN is re-created
#                   once; cecd and cec-audio-control find the new nodes by
#                   themselves;
#                 - otherwise, the daemon's unit changed or the running
#                   binary was replaced: restart only nvidia-dp-cecd;
#                   /dev/cecN stays.
#                 A changed volume template restarts its running instances.
#                 Does nothing without systemd.
set -euo pipefail

PROG=nvidia-dp-cec-restart
LIB=$(dirname "$(readlink -f "${BASH_SOURCE[0]}")")
# shellcheck source=packaging/lib/common.sh
. "$LIB/common.sh"

# Written by save-units or the Arch scriptlet's pre_upgrade, read and
# deleted by if-changed: the installed units and drop-ins (unit_files) as
# they were before the files were replaced, at their paths below UNITDIR; a
# missing one was not installed. A dry run compares the installed ones with
# NVDPCEC_DRY_UNITS instead (install.sh's staged ones, at the same paths).
UNITS_BEFORE=/run/nvidia-dp-cec-units
# Set by if-changed: the unit_files that changed, one per line
CHANGED=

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

# save_units: copy the installed unit_files to UNITS_BEFORE. A copy no
# if-changed has read yet (an install that failed after it) stays: the
# running units were started from it, not from what is installed now.
save_units() {
	local f
	[ -d /run/systemd/system ] || return 0
	need_layout
	if [ -e "$UNITS_BEFORE" ]; then
		say "keeping $UNITS_BEFORE of an unfinished install"
		return 0
	fi
	run install -d -m 0700 "$UNITS_BEFORE"
	for f in $(unit_files); do
		[ ! -e "$UNITDIR/$f" ] || run install -D -m 0644 "$UNITDIR/$f" "$UNITS_BEFORE/$f"
	done
}

# changed_units: the unit_files the install changed or removed; none without
# a copy from before the install. An added one is no change: nothing runs
# from it yet (a first install; reload_if_needed covers its daemon-reload)
changed_units() {
	local f old new
	if [ "$DRY_RUN" = 1 ] && [ -n "${NVDPCEC_DRY_UNITS-}" ]; then
		old=$UNITDIR new=$NVDPCEC_DRY_UNITS
	elif [ -d "$UNITS_BEFORE" ]; then
		old=$UNITS_BEFORE new=$UNITDIR
	else
		return 0
	fi
	for f in $(unit_files); do
		[ -e "$old/$f" ] || continue
		if [ -e "$new/$f" ]; then
			[ "$(sha256sum <"$old/$f")" != "$(sha256sum <"$new/$f")" ] || continue
		fi
		printf '%s\n' "$f"
	done
}

# unit_changed FILE: if-changed found FILE (one of unit_files) changed
unit_changed() {
	grep -qxF "$1" <<<"$CHANGED"
}

# reload_if_needed: daemon-reload when systemd has not read the installed
# units yet (on Arch systemd's own hook has, before this one; install.sh
# reloads before if-changed)
reload_if_needed() {
	local need
	# shellcheck disable=SC2046 # unit names have no spaces
	need=$(systemctl show -P NeedDaemonReload "$HOLDER_UNIT" "$DAEMON_UNIT" "${SLEEP_SERVICES[@]}" \
		$(volume_instances) 2>/dev/null) || true
	if grep -qx yes <<<"$need"; then
		run systemctl daemon-reload
	fi
}

# volume_instances: the enabled nvidia-dp-cec-volume@USER.service instances
volume_instances() {
	local f
	for f in /etc/systemd/system/*.wants/nvidia-dp-cec-volume@*.service; do
		[ -L "$f" ] && printf '%s\n' "${f##*/}"
	done | sort -u
}

if_changed() {
	local reason='' unit
	[ -d /run/systemd/system ] || return 0
	need_layout
	CHANGED=$(changed_units)
	[ -z "$CHANGED" ] || say "changed units and drop-ins: ${CHANGED//$'\n'/ }"
	reload_if_needed
	if unit_changed "$HOLDER_UNIT"; then
		say "restarting $HOLDER_UNIT if running (its unit changed): every /dev/cecN is re-created"
		run systemctl try-restart "$HOLDER_UNIT"
	elif exe_replaced "$HOLDER_UNIT" && reason=$(holder_differs); then
		say "restarting $HOLDER_UNIT ($reason): every /dev/cecN is re-created"
		run systemctl try-restart "$HOLDER_UNIT"
	elif unit_changed "$DAEMON_UNIT"; then
		say "restarting $DAEMON_UNIT if running: its unit changed${reason:+ ($reason)}"
		run systemctl try-restart "$DAEMON_UNIT"
	elif exe_replaced "$DAEMON_UNIT"; then
		say "restarting $DAEMON_UNIT: its binary was replaced${reason:+ ($reason)}"
		run systemctl try-restart "$DAEMON_UNIT"
	fi
	if unit_changed nvidia-dp-cec-volume@.service; then
		for unit in $(volume_instances); do
			say "restarting $unit if running: its unit changed"
			run systemctl try-restart "$unit" || say "warning: could not restart $unit"
		done
	fi
	if [ -e "$UNITS_BEFORE" ]; then
		run rm -rf "$UNITS_BEFORE"
	fi
}

while [ $# -gt 0 ]; do
	case $1 in
	--dry-run) DRY_RUN=1 ;;
	save-units | if-changed) break ;;
	-h | --help) usage && exit 0 ;;
	*) usage >&2 && exit 2 ;;
	esac
	shift
done
case ${1-} in
save-units) save_units ;;
if-changed) if_changed ;;
*) usage >&2 && exit 2 ;;
esac
