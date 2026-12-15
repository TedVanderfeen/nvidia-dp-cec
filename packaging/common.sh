# SPDX-License-Identifier: MIT
# shellcheck shell=bash disable=SC2034 # globals for the scripts that source this file
#
# Shared by packaging/install.sh, packaging/uninstall.sh and
# packaging/steamos/{install,uninstall}.sh (sourced; bash). The caller sets
# PROG and, when it runs as a normal user, SUDO=sudo.

NAME=nvidia-dp-cec
MODNAME=nvidia_dp_cec
HELPER_UNIT=nvidia-dp-cec-helper.service
VOLUME_UNIT=nvidia-dp-cec-volume.service
LOAD_UNIT=nvidia-dp-cec-load.service
WP_CONF=90-nvidia-dp-cec-volume.conf
# SteamOS's cec-audio-control (Valve, holo repository): TV volume over CEC
CEC_AUDIO_SOCKET=/usr/lib/systemd/user/cec-audio-control.socket
PACKAGING=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
SRCDIR=$(dirname "$PACKAGING")

DRY_RUN=0
SUDO=${SUDO-}
FORCE_BACKEND=
SIGN_KEY=
SIGN_CERT=
DESKTOP_USER=
CEC_STOPPED_USERS=()
VOLUME=0
VOLUME_REMOVED=0
NSHIFT=0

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

# remove_plain_modules: modules from plain installs, for every kernel
remove_plain_modules() {
	local f kv
	for f in /lib/modules/*/updates/nvidia-dp-cec.ko*; do
		[ -e "$f" ] || continue
		kv=${f#/lib/modules/}
		kv=${kv%%/*}
		remove "$f"
		priv depmod -a "$kv"
	done
}

# remove_dkms [KEEP]: every DKMS version of the module and its source, except
# the source directory KEEP
remove_dkms() {
	local d
	for d in /usr/src/"$NAME"-*; do
		[ -d "$d" ] && [ "$d" != "${1-}" ] || continue
		if command -v dkms >/dev/null; then
			priv dkms remove "$NAME/${d#/usr/src/"$NAME"-}" --all || true
		fi
		remove "$d"
	done
}

# parse_common_option ARGS...: handles an option shared by the scripts and
# sets NSHIFT to the number of arguments it used (0: not a common option)
parse_common_option() {
	NSHIFT=2
	case $1 in
	--dry-run) DRY_RUN=1 NSHIFT=1 ;;
	--backend)
		case ${2-} in
		rm | helper) FORCE_BACKEND=$2 ;;
		*) die "--backend takes rm or helper" ;;
		esac
		;;
	--user)
		[ -n "${2-}" ] || die "--user takes a user name"
		DESKTOP_USER=$2
		;;
	--sign-key)
		[ -r "${2-}" ] || die "--sign-key: cannot read '${2-}'"
		SIGN_KEY=$(realpath "$2")
		;;
	--sign-cert)
		[ -r "${2-}" ] || die "--sign-cert: cannot read '${2-}'"
		SIGN_CERT=$(realpath "$2")
		;;
	*) NSHIFT=0 ;;
	esac
}

check_sign_options() {
	if [ "${SIGN_KEY:+1}" != "${SIGN_CERT:+1}" ]; then
		die "--sign-key and --sign-cert go together"
	fi
}

# Version for DKMS and messages: r<commits>.<hash> in a git checkout
pkg_version() {
	local n h
	if n=$(git -C "$SRCDIR" rev-list --count HEAD 2>/dev/null) &&
		h=$(git -C "$SRCDIR" rev-parse --short HEAD 2>/dev/null); then
		echo "r$n.$h"
	else
		echo 0
	fi
}

# config_value KDIR OPTION: value of a CONFIG_ option in KDIR/.config, unquoted
config_value() {
	sed -n "s/^$2=\"\{0,1\}\([^\"]*\)\"\{0,1\}\$/\1/p" "$1/.config"
}

# check_kdir KDIR: a header tree the module can build against
check_kdir() {
	[ -r "$1/.config" ] || die "no kernel headers at $1 (.config missing)"
	[ "$(config_value "$1" CONFIG_RUST)" = y ] ||
		die "the kernel in $1 has no Rust support (CONFIG_RUST); the module needs it (Linux 6.17+ with CONFIG_RUST=y)"
	compgen -G "$1/rust/*.rmeta" >/dev/null ||
		die "the headers in $1 lack the kernel's Rust metadata (rust/*.rmeta)"
}

# copy_sources DEST [PATH...]: the source files the module (and with the
# default paths, the helper) builds from, without build output
copy_sources() {
	local dest=$1
	shift
	[ $# -gt 0 ] || set -- kmod include tools/kernel-rustc.sh src Makefile
	mkdir -p "$dest"
	(cd "$SRCDIR" && find "$@" -type f \( -name '*.rs' -o -name '*.c' -o -name '*.h' \
		-o -name Kbuild -o -name Makefile -o -name '*.sh' \) \
		! -name '.*' ! -name '*.mod.c' -print0 |
		xargs -0 cp --parents -t "$dest")
}

# build_module SRC KDIR LOG: make -C SRC/kmod for KDIR, output in LOG
build_module() {
	say "building the module for $(basename "$(dirname "$2")") (log: $3)"
	make -C "$1/kmod" KDIR="$2" -j"$(nproc)" >"$3" 2>&1 || {
		tail -n 30 "$3" >&2
		die "module build failed (full log: $3)"
	}
}

in_list() {
	case ",$2," in
	*",$1,"*) return 0 ;;
	esac
	return 1
}

# decide_backend KO KVER KDIR: sets BACKEND and REASON (install-time decision,
# tracker D21): the RM backend for the open driver on a branch the module
# allowlists, on a kernel without kCFI; the helper backend otherwise.
decide_backend() {
	local ko=$1 kver=$2 kdir=$3 branches license version loaded major
	if [ -n "$FORCE_BACKEND" ]; then
		BACKEND=$FORCE_BACKEND
		REASON="--backend $FORCE_BACKEND given"
		return
	fi
	branches=$(modinfo -F nvidia_branches "$ko") || die "modinfo $ko failed"
	[ -n "$branches" ] || die "$ko has no nvidia_branches field; is it an old build?"
	license=$(modinfo -k "$kver" -F license nvidia 2>/dev/null) ||
		die "no NVIDIA kernel module for kernel $kver (modinfo -k $kver nvidia).
  Install the NVIDIA driver first, or choose with --backend rm|helper."
	version=$(modinfo -k "$kver" -F version nvidia)
	if [ "$kver" = "$(uname -r)" ] && [ -r /sys/module/nvidia/version ]; then
		loaded=$(cat /sys/module/nvidia/version)
		if [ -z "$version" ]; then
			version=$loaded
		elif [ "$loaded" != "$version" ]; then
			say "warning: NVIDIA driver $loaded is loaded, $version is installed: deciding for $version (reboot after this)"
		fi
	fi
	major=${version%%.*}
	if [ "$license" != "Dual MIT/GPL" ]; then
		BACKEND=helper
		REASON="closed NVIDIA driver $version (license \"$license\"); the in-kernel RM backend needs the open kernel modules"
	elif ! in_list "$major" "$branches"; then
		BACKEND=helper
		REASON="open NVIDIA driver $version: branch $major is not one the module supports in-kernel ($branches)"
	elif grep -Eq '^CONFIG_CFI(_CLANG)?=y' "$kdir/.config"; then
		BACKEND=helper
		REASON="kernel $kver has kernel CFI (CONFIG_CFI), which the in-kernel RM calls cannot pass"
	else
		BACKEND="rm"
		REASON="open NVIDIA driver $version, branch $major supported, no kernel CFI"
	fi
}

secure_boot_enabled() {
	local f=/sys/firmware/efi/efivars/SecureBoot-8be4df61-93ca-11d2-aa0d-00e098032b8c
	[ -r "$f" ] && [ "$(od -An -tu1 -j4 -N1 "$f" | tr -d ' ')" = 1 ]
}

# sign_hash KDIR: the kernel's module signature hash
sign_hash() {
	local hash
	hash=$(config_value "$1" CONFIG_MODULE_SIG_HASH)
	[ -n "$hash" ] || die "the kernel in $1 has no module signing (CONFIG_MODULE_SIG_HASH)"
	echo "$hash"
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

# resolve_desktop_user: DESKTOP_USER (--user), else the user who ran sudo,
# else the only logged-in user; empty if none
resolve_desktop_user() {
	local users
	[ -n "$DESKTOP_USER" ] && return
	if [ "$(id -u)" != 0 ]; then
		DESKTOP_USER=$(id -un)
	elif [ -n "${SUDO_USER-}" ] && [ "$SUDO_USER" != root ]; then
		DESKTOP_USER=$SUDO_USER
	else
		users=$(session_users | grep -vx root || true)
		[ "$(printf '%s\n' "$users" | grep -c .)" = 1 ] && DESKTOP_USER=$users
	fi
	if [ -n "$DESKTOP_USER" ]; then
		id -u "$DESKTOP_USER" >/dev/null 2>&1 || die "no such user: $DESKTOP_USER"
	fi
}

# Stop what keeps /dev/cecN open (tracker F21): cecd and the socket-activated
# cec-audio-control in each user session. Remembers whose cecd ran.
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

# Start cecd again where stop_cec_users stopped it (it is also D-Bus
# activated, so steamos-manager would start it on its next call anyway)
start_cec_users() {
	local u
	for u in "${CEC_STOPPED_USERS[@]}"; do
		say "starting cecd of $u"
		run user_systemctl "$u" start cecd.service || say "warning: could not start cecd for $u"
	done
}

# restart_wireplumber: pick up an added or removed drop-in
restart_wireplumber() {
	local u
	for u in $(session_users); do
		user_systemctl "$u" is-active -q wireplumber.service 2>/dev/null || continue
		say "restarting WirePlumber of $u"
		run user_systemctl "$u" restart wireplumber.service || say "warning: could not restart WirePlumber for $u"
	done
}

# unload_module: stop the helper and the CEC users, then rmmod, retrying while
# cecd (D-Bus activated) might come back in between
unload_module() {
	local i holders
	if [ ! -d /sys/module/$MODNAME ]; then
		say "$MODNAME is not loaded"
		return 0
	fi
	if systemctl is-active -q "$HELPER_UNIT" 2>/dev/null; then
		priv systemctl stop "$HELPER_UNIT"
	fi
	for i in 1 2 3 4 5 6 7 8 9 10; do
		stop_cec_users
		if priv rmmod $MODNAME 2>/dev/null; then
			[ "$DRY_RUN" = 1 ] || say "unloaded $MODNAME"
			if systemctl is-active -q "$LOAD_UNIT" 2>/dev/null; then
				priv systemctl stop "$LOAD_UNIT"
			fi
			return 0
		fi
		[ "$i" = 10 ] || sleep 1
	done
	holders=$({ find /proc/[0-9]*/fd \( -lname '/dev/cec*' -o -lname /dev/nvidia-dp-cec \) 2>/dev/null || true; } |
		cut -d/ -f3 | sort -u |
		while read -r pid; do printf ' %s(%s)' "$pid" "$(cat "/proc/$pid/comm" 2>/dev/null)"; done)
	die "rmmod $MODNAME failed. Processes with /dev/cecN or /dev/nvidia-dp-cec open:${holders:- none visible (run as root to see all)}"
}

# wp_conf_dir: where WirePlumber reads system drop-ins. On SteamOS
# /etc/wireplumber is a symlink to /run/wireplumber (steamdeck-dsp), rebuilt
# at every boot by wireplumber-sysconf.service.
wp_conf_dir() {
	echo "$(readlink -m /etc/wireplumber)/wireplumber.conf.d"
}

# install_volume TEMPLATE_DEST: install the TV volume drop-in machinery
# (tracker F48) if cec-audio-control is installed; remove it otherwise
install_volume() {
	local tmpl=$1 dst uid
	dst=$(wp_conf_dir)/$WP_CONF
	if [ ! -e "$CEC_AUDIO_SOCKET" ]; then
		say "no cec-audio-control ($CEC_AUDIO_SOCKET): not installing the WirePlumber volume drop-in"
		remove_volume
		return
	fi
	if [ -z "$DESKTOP_USER" ]; then
		say "warning: cec-audio-control is installed but the desktop user is unknown: pass --user NAME for TV volume"
		remove_volume
		return
	fi
	uid=$(id -u "$DESKTOP_USER")
	VOLUME=1
	say "TV volume: WirePlumber drop-in for $DESKTOP_USER (uid $uid), active while the module is loaded: $dst"
	sed "s/@UID@/$uid/g" "$PACKAGING/$WP_CONF" | put "$tmpl" 0644
	sed -e "s|@SRC@|$tmpl|g" -e "s|@DST@|$dst|g" "$PACKAGING/$VOLUME_UNIT" |
		put "/etc/systemd/system/$VOLUME_UNIT" 0644
}

remove_volume() {
	local dropin
	dropin=$(wp_conf_dir)/$WP_CONF
	if [ -e "/etc/systemd/system/$VOLUME_UNIT" ]; then
		VOLUME_REMOVED=1
		priv systemctl disable --now "$VOLUME_UNIT"
		remove "/etc/systemd/system/$VOLUME_UNIT"
	fi
	if [ -e "$dropin" ]; then
		VOLUME_REMOVED=1
		remove "$dropin"
	fi
}

# After the module is loaded: (re)apply the drop-in and let WirePlumber read
# it, or only the latter if the drop-in was removed
start_volume() {
	if [ "$VOLUME" = 1 ]; then
		priv systemctl enable "$VOLUME_UNIT"
		priv systemctl restart "$VOLUME_UNIT"
	fi
	if [ "$VOLUME" = 1 ] || [ "$VOLUME_REMOVED" = 1 ]; then
		restart_wireplumber
	fi
}

# install_helper_unit HELPER [STEAMOS_DIR]: the hardened unit for the helper
# backend. On SteamOS the helper lives under /home, which the unit otherwise
# hides; only its directory is made visible, read-only.
install_helper_unit() {
	local helper=$1 homedir=${2-}
	if [ -n "$homedir" ]; then
		sed -e "s|@HELPER@|$helper|g" \
			-e "s|^ProtectHome=yes\$|ProtectHome=tmpfs\nBindReadOnlyPaths=$homedir|" \
			"$PACKAGING/$HELPER_UNIT"
	else
		sed -e "s|@HELPER@|$helper|g" "$PACKAGING/$HELPER_UNIT"
	fi | put "/etc/systemd/system/$HELPER_UNIT" 0644
}

remove_helper_unit() {
	if [ -e "/etc/systemd/system/$HELPER_UNIT" ]; then
		priv systemctl disable --now "$HELPER_UNIT"
		remove "/etc/systemd/system/$HELPER_UNIT"
	fi
}

# After loading: what to check
print_checks() {
	cat >&2 <<EOF

Check:
  journalctl -k -g nvidia_dp_cec       # the module's backend and adapters
  cec-ctl -d0                          # /dev/cec0: name, DRM connector, physical address
EOF
	if [ "$BACKEND" = helper ]; then
		printf '  journalctl -u %s       # helper: adapters found\n' "$HELPER_UNIT" >&2
	fi
}
