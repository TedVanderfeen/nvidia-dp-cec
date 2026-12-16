# SPDX-License-Identifier: GPL-2.0-or-later
# shellcheck shell=bash disable=SC2034 # globals for the scripts that source this file
#
# Shared by the install logic of both systems (sourced; bash): lib/restart.sh,
# lib/volume.sh and packaging/steamos/install.sh. The caller sets PROG and,
# when it runs as a normal user, SUDO=sudo.

NAME=nvidia-dp-cec
HOLDER_UNIT=nvidia-dp-cec-holder.service
DAEMON_UNIT=nvidia-dp-cecd.service
# The in-tree modules the holder unit loads (ExecStartPre=+modprobe)
KERNEL_MODULES=(serport pulse8-cec)
# The resume barrier (design docs/reports/serio-cec-design.md §3.5): this
# drop-in in each sleep service's .service.d directory
BARRIER_CONF=90-nvidia-dp-cec.conf
SLEEP_SERVICES=(systemd-suspend.service systemd-hibernate.service
	systemd-hybrid-sleep.service systemd-suspend-then-hibernate.service)
WP_CONF=90-nvidia-dp-cec-volume.conf
# The C-module install that the migration replaces (§8.5): its module and
# SteamOS's unit that loaded it
LEGACY_MODNAME=nvidia_dp_cec
LEGACY_LOAD_UNIT=nvidia-dp-cec-load.service
# SteamOS's cec-audio-control (Valve, holo repository): TV volume over CEC
CEC_AUDIO_SOCKET=/usr/lib/systemd/user/cec-audio-control.socket

# The installed layout, filled in by the PKGBUILD's package() and
# packaging/steamos/install.sh: arch or steamos, this directory, the volume
# drop-in template's, the daemon binary and the units' directory. A checkout
# copy keeps the placeholders; only the layout-independent modes run from
# there.
LAYOUT='@LAYOUT@'
LIBDIR='@LIBDIR@'
SHAREDIR='@SHAREDIR@'
DAEMON='@DAEMON@'
UNITDIR='@UNITDIR@'
# SteamOS: the persistent tree (daemon, this library, the volume template;
# the C-module install also kept its modules here)
STEAMOS_DIR=/home/.nvidia-dp-cec

DRY_RUN=0
SUDO=${SUDO-}

say() {
	printf '%s: %s\n' "$PROG" "$*" >&2
}

die() {
	say "error: $*"
	exit 1
}

# finish MESSAGE: the closing line
finish() {
	if [ "$DRY_RUN" = 1 ]; then
		say "dry run, nothing changed. Would have: $*"
	else
		say "$*"
	fi
}

# run CMD...: run it, or in a dry run print it
run() {
	if [ "$DRY_RUN" = 1 ]; then
		printf '  would run:' >&2
		printf ' %q' "$@" >&2
		printf '\n' >&2
		return 0
	fi
	"$@"
}

# need_root: ask for the sudo password now, before the first privileged step.
# A NOPASSWD rule passes `sudo -n true` but not `sudo -v`, which still asks
# for the password under sudo's default verifypw=all.
need_root() {
	if [ -n "$SUDO" ] && [ "$DRY_RUN" = 0 ]; then
		say "the next steps need root"
		{ "$SUDO" -n true 2>/dev/null || "$SUDO" -v; } ||
			die "sudo failed (on SteamOS, set a password with passwd first)"
	fi
}

# priv CMD...: run as root
priv() {
	if [ -n "$SUDO" ]; then
		run "$SUDO" "$@"
	else
		run "$@"
	fi
}

# put DEST MODE: write stdin to DEST as root
put() {
	local dest=$1 mode=$2 tmp
	if [ "$DRY_RUN" = 1 ]; then
		say "would write $dest (mode $mode):"
		sed 's/^/    | /' >&2
		return 0
	fi
	tmp=$(mktemp)
	cat >"$tmp"
	priv install -D -m "$mode" "$tmp" "$dest"
	rm -f "$tmp"
}

# remove PATH...: delete files that exist, as root
remove() {
	local p
	for p in "$@"; do
		if [ -e "$p" ] || [ -L "$p" ]; then
			priv rm -rf -- "$p"
		fi
	done
}

# usage: the script's header comment
usage() {
	awk 'NR > 2 && /^#/ { sub(/^# ?/, ""); print; next } NR > 2 { exit }' "$0"
}

# Users with a running systemd user manager
session_users() {
	loginctl list-users --no-legend 2>/dev/null | awk '{print $2}'
}

# user_systemctl USER ARGS...: systemctl --user for USER
user_systemctl() {
	local u=$1
	shift
	if [ "$u" = "$(id -un)" ]; then
		systemctl --user "$@"
	elif [ "$(id -u)" = 0 ]; then
		systemctl --user -M "$u@" "$@"
	else
		return 1
	fi
}

# kernel_has_modules: the running kernel has serport and pulse8-cec (built in
# or as modules); without them the holder unit fails (CONFIG_SERIO_SERPORT,
# CONFIG_USB_PULSE8_CEC)
kernel_has_modules() {
	modinfo -n "${KERNEL_MODULES[@]}" >/dev/null 2>&1
}

# stop_cec_users: stop what keeps /dev/cecN open (tracker F21), cecd and the
# socket-activated cec-audio-control in each user session. Adds the users
# whose cecd ran to CEC_STOPPED_USERS.
CEC_STOPPED_USERS=()
stop_cec_users() {
	local u unit
	for u in $(session_users); do
		for unit in cecd.service cec-audio-control.service; do
			user_systemctl "$u" is-active -q "$unit" 2>/dev/null || continue
			if [ "$unit" = cecd.service ] && ! printf '%s\n' "${CEC_STOPPED_USERS[@]}" | grep -qx "$u"; then
				CEC_STOPPED_USERS+=("$u")
			fi
			say "stopping $unit of $u"
			run user_systemctl "$u" stop "$unit" || true
		done
	done
}

# start_cec_users: start cecd again where stop_cec_users stopped it (it is
# also D-Bus activated, so steamos-manager would start it on its next call
# anyway)
start_cec_users() {
	local u
	for u in "${CEC_STOPPED_USERS[@]}"; do
		say "starting cecd of $u"
		run user_systemctl "$u" start cecd.service || say "warning: could not start cecd for $u"
	done
}

# restart_wireplumber [USER]: pick up an added or removed drop-in, in USER's
# session or in every session
restart_wireplumber() {
	local u
	for u in ${1:-$(session_users)}; do
		user_systemctl "$u" is-active -q wireplumber.service 2>/dev/null || continue
		say "restarting WirePlumber of $u"
		run user_systemctl "$u" restart wireplumber.service || say "warning: could not restart WirePlumber for $u"
	done
}

# wp_conf_dir: where WirePlumber reads system drop-ins. On SteamOS
# /etc/wireplumber is a symlink to /run/wireplumber (steamdeck-dsp), rebuilt
# at every boot by wireplumber-sysconf.service.
wp_conf_dir() {
	echo "$(readlink -m /etc/wireplumber)/wireplumber.conf.d"
}

# unit_files: the installed units and drop-ins, relative to UNITDIR. The
# Arch scriptlet's pre_upgrade has its own copy of this list.
unit_files() {
	local svc
	printf '%s\n' "$HOLDER_UNIT" "$DAEMON_UNIT" nvidia-dp-cec-volume@.service
	for svc in "${SLEEP_SERVICES[@]}"; do
		printf '%s\n' "$svc.d/$BARRIER_CONF"
	done
}

# need_layout: stop when run from a checkout instead of an installed copy
need_layout() {
	case $LAYOUT in
	arch | steamos) ;;
	*) die "run the installed copy of this script (layout not filled in: $LAYOUT)" ;;
	esac
}
