#!/bin/bash
# SPDX-License-Identifier: GPL-2.0-or-later
#
# Install, update or remove nvidia-dp-cec on SteamOS and other systemd
# distributions (docs/install.md; internals: docs/development.md,
# "Packaging"). Run it as the desktop user, not with sudo: it asks sudo for
# the install steps. Nothing is built for the kernel, so a kernel or OS
# update needs no re-run.
#
#   curl -fsSL https://raw.githubusercontent.com/TedVanderfeen/nvidia-dp-cec/main/packaging/install.sh | bash
#   curl -fsSL …/install.sh | bash -s -- [OPTIONS]      (options when piped)
#   bash install.sh [--dry-run] [--ref TAG | --archive FILE] [--user NAME]
#                   [--patch-cecd]
#   bash install.sh [--dry-run] --from-source [--ref REF] [--user NAME]
#   bash install.sh [--dry-run] [--ref TAG | --archive FILE] [--user NAME] --unpatch-cecd
#   bash install.sh [--dry-run] [--ref TAG | --archive FILE] --probe
#   bash install.sh [--dry-run] [--ref TAG | --archive FILE] --uninstall
#
# - Source: on its own, as downloaded above, it installs a release: the
#   latest (--ref TAG: that one), downloaded from
#   https://github.com/TedVanderfeen/nvidia-dp-cec/releases with its
#   .sha256 and checked against it. Releases are prebuilt for x86_64.
#   --archive FILE installs a release tarball already downloaded, checked
#   against FILE.sha256 when that exists. --from-source downloads the source
#   of REF instead (--ref: a tag, branch or commit; default main) and builds
#   it. It unpacks the download, runs that tree's install.sh with the other
#   options, and deletes it afterwards. Piped into bash, it does the same.
#   Run from a tree: a release tree (build/VERSION beside the daemon)
#   installs its daemon as it is; a git checkout or source tree is built as
#   it is, uncommitted changes included.
# - Kernel: /dev/cecN comes from the kernel's own serport and pulse8-cec; it
#   stops before anything else when the running kernel lacks them.
# - Build (source trees only): on SteamOS packaging/steamos/build.sh, as
#   root, in a throwaway chroot with Valve's gcc, make, rust and rust-musl;
#   elsewhere make static as this user when Rust's musl target is installed,
#   else make (dynamic). Both need cargo (Rust 1.81 or newer).
# - Install: SteamOS (ID=steamos) replaces /usr on update and keeps only
#   allowlisted /etc files; systemd units and their drop-in directories in
#   /etc/systemd/system are kept. So everything else goes to
#   /home/.nvidia-dp-cec (root-owned): bin/ (the daemon), lib/ (the install
#   logic), share/ (the TV volume drop-in template) and the installed
#   version; the units see only that tree of /home, read-only. Every other
#   system: the daemon in /usr/local/bin, the rest in
#   /usr/local/lib/nvidia-dp-cec (on Fedora Atomic and Bazzite /usr/local
#   is /var/usrlocal), and SELinux contexts restored where SELinux is
#   enabled; it refuses while the Arch package nvidia-dp-cec is installed.
#   Both: in /etc/systemd/system the units nvidia-dp-cec-holder.service
#   (the port holder, which loads serport and pulse8-cec) and
#   nvidia-dp-cecd.service, both enabled; the resume barrier, a drop-in for
#   systemd-suspend, systemd-hibernate, systemd-hybrid-sleep and
#   systemd-suspend-then-hibernate.service; and, when cec-audio-control is
#   installed (SteamOS), nvidia-dp-cec-volume@USER.service for the desktop
#   user (or --user): TV volume over CEC (F48), a WirePlumber drop-in that
#   exists only while CEC is available.
# - --patch-cecd (SteamOS, releases only) also installs the release's patched
#   cecd (packaging/cecd/) to /home/.nvidia-dp-cec/cecd, a drop-in in
#   /etc/systemd/user/cecd.service.d that starts it, and an entry in
#   /etc/atomic-update.conf.d that makes SteamOS updates keep the drop-in;
#   then it restarts the desktop user's cecd. SteamOS's cecd still starts
#   when it is newer or the patched one doesn't run (cecd/start). Without
#   the option nothing of it is installed or updated, and an installed one
#   stays as it is.
# - Updating in place: each file is replaced by a rename, so none is ever
#   missing. Then (lib/restart.sh if-changed): when the holder's unit
#   changed, or the new binary's holder build differs from the running
#   holder's, the holder restarts and every /dev/cecN is re-created once;
#   otherwise, when the daemon's unit or the binary changed, only
#   nvidia-dp-cecd restarts, and /dev/cecN stays.
# --probe checks the running kernel for serport and pulse8-cec and runs
# `nvidia-dp-cecd probe` (read-only; asks for sudo) without installing
# anything.
# --unpatch-cecd removes only the patched cecd and restarts SteamOS's; it
# installs and updates nothing.
# --uninstall stops and removes all of it: the units, the drop-ins, the TV
# volume drop-in, the patched cecd and the installed files, then unloads
# pulse8-cec and serport unless in use.
# --dry-run builds nothing and changes nothing: it prints the build plan,
# the files and every change it would make (it does download).
# NVDPCEC_LAYOUT=steamos or local makes a dry run show that layout on any
# system.
set -euo pipefail

PROG=install.sh
REPO=TedVanderfeen/nvidia-dp-cec
# The source --from-source builds without --ref
DEFAULT_REF=main
# The release asset (make dist); releases are x86_64 only
ASSET=nvidia-dp-cec-x86_64.tar.gz
# Temporary password offered on passwordless accounts (e.g. fresh SteamOS),
# cleared on any exit or signal once set
TEMP_PASS=nvidia-dp-cec
TEMP_PASS_SET=0
FETCH_TMP=

# Empty when the script is piped into bash: then it is always the downloaded
# script
if [ -f "${BASH_SOURCE[0]:-}" ]; then
	HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
else
	HERE=
fi

# in_tree DIR: DIR is the packaging/ of a tree this installer installs: one
# with the shared install logic and the port holder's unit
in_tree() {
	[ -f "$1/install.sh" ] && [ -f "$1/lib/common.sh" ] && [ -f "$1/nvidia-dp-cec-holder.service" ]
}

# prebuilt DIR: DIR is a release tree (make dist): the daemon is built
prebuilt() {
	[ -f "$1/build/VERSION" ] && [ -x "$1/build/nvidia-dp-cecd" ]
}

# fetch_say, fetch_die MESSAGE: say and die before lib/common.sh is there
fetch_say() {
	printf '%s: %s\n' "$PROG" "$*" >&2
}

fetch_die() {
	fetch_say "error: $*"
	exit 1
}

# download URL FILE
download() {
	fetch_say "downloading $1"
	curl -fL --retry 3 --proto '=https' -sS -o "$2" "$1"
}

# verify FILE SUMS: FILE's sha256 is the first field of SUMS (sha256sum's
# format)
verify() {
	local want got
	want=$(awk 'NR == 1 { print $1 }' "$2")
	got=$(sha256sum <"$1")
	got=${got%% *}
	[ "${#want}" = 64 ] && [ "$want" = "$got" ] ||
		fetch_die "${1##*/}: sha256 $got does not match ${2##*/} (${want:-empty})"
	fetch_say "sha256 checked: ${1##*/}"
}

# clear_temp_password: remove TEMP_PASS if this script set it; safe to call on
# any exit, error or signal
clear_temp_password() {
	[ "$TEMP_PASS_SET" = 1 ] || return 0
	trap '' INT TERM HUP
	TEMP_PASS_SET=0
	local user
	user=$(id -un)
	if printf '%s\n' "$TEMP_PASS" | sudo -S -k -p '' passwd -d "$user" >/dev/null 2>&1; then
		sudo -k 2>/dev/null || true
		fetch_say "cleared temporary password for $user"
	else
		fetch_say "warning: could not clear temporary password '$TEMP_PASS' for $user; run: sudo passwd -d $user"
	fi
}

# maybe_set_temp_password: when a non-root user has no password (status NP, as
# on a fresh SteamOS install) and no NOPASSWD sudo rule, offer to set TEMP_PASS
# for this run and clear it on exit. Requires an EXIT trap calling
# clear_temp_password.
maybe_set_temp_password() {
	local user status reply=''
	[ "$(id -u)" != 0 ] || return 0
	sudo -n true 2>/dev/null && return 0
	user=$(id -un)
	status=$(passwd -S "$user" 2>/dev/null | awk '{ print $2 }') || return 0
	[ "$status" = NP ] || return 0
	if [ ! -r /dev/tty ] || [ ! -w /dev/tty ]; then
		fetch_die "$user has no password set (no terminal to prompt); run passwd first"
	fi
	printf '%s: user %s has no password set, so sudo cannot authenticate.\n' "$PROG" "$user" >/dev/tty
	printf '%s: temporarily set it to '\''%s'\'' for this run and clear it on exit? [y/N] ' "$PROG" "$TEMP_PASS" >/dev/tty
	read -r reply </dev/tty || reply=''
	case $reply in
	[yY] | [yY][eE][sS]) ;;
	*) fetch_die "cancelled; set a password with passwd and run again" ;;
	esac
	# Mark before calling passwd so even a signal right as passwd finishes
	# triggers cleanup; reset if passwd failed and status is still NP.
	TEMP_PASS_SET=1
	if ! printf '%s\n%s\n' "$TEMP_PASS" "$TEMP_PASS" | passwd >/dev/null 2>&1; then
		status=$(passwd -S "$user" 2>/dev/null | awk '{ print $2 }') || status=''
		[ "$status" != NP ] || TEMP_PASS_SET=0
		fetch_die "could not set temporary password; run passwd manually and try again"
	fi
	fetch_say "temporary password set for $user (will be cleared automatically on exit)"
	printf '%s\n' "$TEMP_PASS" | sudo -S -p '' -v >/dev/null 2>&1 ||
		fetch_die "sudo failed with the temporary password"
}

# fetch_cleanup: clean up fetch_and_run's temp password and temp directory
fetch_cleanup() {
	clear_temp_password
	[ -z "$FETCH_TMP" ] || rm -rf "$FETCH_TMP"
}

# probe_binary BIN DRY_RUN: check kernel modules and run BIN probe (read-only)
probe_binary() {
	local bin=$1 dry=$2 cmd=()
	if PATH=$PATH:/usr/sbin:/sbin modinfo -n serport pulse8-cec >/dev/null 2>&1; then
		fetch_say "kernel modules serport, pulse8-cec: present"
	else
		fetch_say "warning: kernel $(uname -r) lacks serport or pulse8-cec (see docs/install.md)"
	fi
	[ "$(id -u)" = 0 ] || cmd=(sudo)
	cmd+=("$bin" probe)
	if [ "$dry" = 1 ]; then
		printf '  would run:' >&2
		printf ' %q' "${cmd[@]}" >&2
		printf '\n' >&2
		return 0
	fi
	if [ "$(id -u)" != 0 ]; then
		fetch_say "probing DisplayPort AUX needs root"
		if [ "$TEMP_PASS_SET" = 1 ]; then
			printf '%s\n' "$TEMP_PASS" | sudo -S -p '' -v >/dev/null 2>&1 ||
				fetch_die "sudo failed with the temporary password"
		else
			{ sudo -n true 2>/dev/null || sudo -v; } </dev/null ||
				fetch_die "sudo failed (on SteamOS, set a password with passwd first)"
		fi
	fi
	"${cmd[@]}" </dev/null
}

# fetch_and_run ARGS...: download a release (or with --from-source the
# source of --ref), or take --archive, and run its installer with the other
# arguments
fetch_and_run() {
	local ref='' from_source=0 archive='' probe=0 dry_run=0 uninstall=0 patch_cecd=0 unpatch_cecd=0 args=() tmp url base commit='' status=0
	while [ $# -gt 0 ]; do
		case $1 in
		--ref)
			ref=${2:?--ref takes a tag, branch or commit}
			shift
			;;
		--ref=*) ref=${1#--ref=} ;;
		--from-source) from_source=1 ;;
		--archive)
			archive=${2:?--archive takes a release tarball}
			shift
			;;
		--archive=*) archive=${1#--archive=} ;;
		--probe)
			probe=1
			args+=("$1")
			;;
		--dry-run)
			dry_run=1
			args+=("$1")
			;;
		--uninstall)
			uninstall=1
			args+=("$1")
			;;
		--patch-cecd)
			patch_cecd=1
			args+=("$1")
			;;
		--unpatch-cecd)
			unpatch_cecd=1
			args+=("$1")
			;;
		-h | --help)
			if [ -n "$HERE" ]; then
				awk 'NR > 2 && /^#/ { sub(/^# ?/, ""); print; next } NR > 2 { exit }' "$0"
			else
				printf '%s: options: https://github.com/%s/blob/main/docs/install.md\n' "$PROG" "$REPO"
			fi
			exit 0
			;;
		*) args+=("$1") ;;
		esac
		shift
	done
	if [ $((probe + uninstall + patch_cecd + unpatch_cecd)) -gt 1 ]; then
		fetch_die "--probe, --uninstall, --patch-cecd and --unpatch-cecd cannot be combined"
	fi
	if [ -n "$archive" ] && { [ -n "$ref" ] || [ "$from_source" = 1 ]; }; then
		fetch_die "--archive installs that tarball: it takes no --ref or --from-source"
	fi
	if [ "$patch_cecd" = 1 ] && [ "$from_source" = 1 ]; then
		fetch_die "--patch-cecd needs a release: a source build has no patched cecd"
	fi
	if [ "$from_source" = 0 ] && [ "$(uname -m)" != x86_64 ]; then
		fetch_die "releases are built for x86_64, this is $(uname -m): use --from-source"
	fi
	tmp=$(mktemp -d "${TMPDIR:-/tmp}/nvidia-dp-cec.XXXXXX")
	FETCH_TMP=$tmp
	trap fetch_cleanup EXIT
	trap 'exit 130' INT TERM HUP
	mkdir "$tmp/src"
	if [ -n "$archive" ]; then
		[ -f "$archive" ] || fetch_die "no such file: $archive"
		if [ -f "$archive.sha256" ]; then
			verify "$archive" "$archive.sha256"
		else
			fetch_say "warning: no $archive.sha256: the tarball is not checked"
		fi
		tar -xzf "$archive" -C "$tmp/src" --strip-components=1 || fetch_die "could not unpack $archive"
	elif [ "$from_source" = 1 ]; then
		ref=${ref:-$DEFAULT_REF}
		url=https://github.com/$REPO/archive/$ref.tar.gz
		download "$url" "$tmp/src.tar.gz" ||
			fetch_die "could not download $url. Check the ref (a tag, branch or commit of https://github.com/$REPO)."
		tar -xzf "$tmp/src.tar.gz" -C "$tmp/src" --strip-components=1
		# GitHub's tarballs carry their commit (git archive's pax header)
		if command -v git >/dev/null; then
			# git stops reading after the header: no pipefail for gzip's SIGPIPE
			commit=$(set +o pipefail; gzip -dc "$tmp/src.tar.gz" 2>/dev/null | git get-tar-commit-id) || commit=''
		fi
		rm -f "$tmp/src.tar.gz"
		export NVDPCEC_VERSION="$ref${commit:+ (${commit:0:12})}"
	else
		if [ -n "$ref" ]; then
			base=https://github.com/$REPO/releases/download/$ref
		else
			base=https://github.com/$REPO/releases/latest/download
		fi
		{ download "$base/$ASSET" "$tmp/$ASSET" && download "$base/$ASSET.sha256" "$tmp/$ASSET.sha256"; } ||
			fetch_die "could not download release ${ref:-latest} from $base (releases: https://github.com/$REPO/releases). Without one: --from-source, or --archive FILE"
		verify "$tmp/$ASSET" "$tmp/$ASSET.sha256"
		tar -xzf "$tmp/$ASSET" -C "$tmp/src" --strip-components=1
		rm -f "$tmp/$ASSET" "$tmp/$ASSET.sha256"
	fi
	if ! in_tree "$tmp/src/packaging"; then
		fetch_die "${archive:-${ref:-the release}} is older than this install.sh (it lacks packaging/install.sh or packaging/nvidia-dp-cec-holder.service)"
	fi
	if [ "$from_source" = 0 ] && ! prebuilt "$tmp/src"; then
		fetch_die "${archive:-${ref:-the release}} is not a release tarball (no build/VERSION and build/nvidia-dp-cecd)"
	fi
	if [ "$patch_cecd" = 1 ] && [ ! -x "$tmp/src/build/cecd/cecd" ]; then
		fetch_die "${archive:-${ref:-the release}} has no patched cecd: it is older than --patch-cecd"
	fi
	# Offer a temporary password on passwordless accounts (e.g. fresh SteamOS)
	# here so it works for --probe, --uninstall and installs alike — including
	# against releases whose own install.sh predates this — and is always
	# cleared by fetch_cleanup even if the child exits with an error.
	[ "$dry_run" = 1 ] || maybe_set_temp_password
	# Run --probe directly on a prebuilt release binary so it works even with
	# releases whose own install.sh predates --probe
	if [ "$probe" = 1 ] && [ "$from_source" = 0 ]; then
		probe_binary "$tmp/src/build/nvidia-dp-cecd" "$dry_run" || status=$?
		exit "$status"
	fi
	# Piped into bash, stdin is the rest of this script: the installer must
	# not read it (sudo asks on the terminal itself)
	if [ -n "$HERE" ]; then
		bash "$tmp/src/packaging/install.sh" "${args[@]}" || status=$?
	else
		bash "$tmp/src/packaging/install.sh" "${args[@]}" </dev/null || status=$?
	fi
	exit "$status"
}

in_tree "$HERE" || fetch_and_run "$@"

# --- from here on: run from a tree --------------------------------------------
[ "$(id -u)" = 0 ] || SUDO=sudo
PACKAGING=$HERE
SRCDIR=$(dirname "$PACKAGING")
# shellcheck source=packaging/lib/common.sh
. "$PACKAGING/lib/common.sh"
# modinfo, selinuxenabled: not in a normal user's PATH on Debian
PATH=$PATH:/usr/sbin:/sbin

UNITS=/etc/systemd/system
# The patched cecd: SteamOS's unit, our drop-in for it, and the entry that
# makes SteamOS updates keep the drop-in
CECD_UNIT=/usr/lib/systemd/user/cecd.service
CECD_DROPIN=/etc/systemd/user/cecd.service.d/90-nvidia-dp-cec.conf
CECD_KEEP=/etc/atomic-update.conf.d/nvidia-dp-cec.conf
PATCH_CECD=0
UNPATCH_CECD=0
UNINSTALL=0
PROBE=0
DESKTOP_USER=
# The daemon stage() installs: the release tree's or the one build() made;
# empty in a dry run that would build
BINARY=

while [ $# -gt 0 ]; do
	n=2
	case $1 in
	--dry-run) DRY_RUN=1 n=1 ;;
	--probe) PROBE=1 n=1 ;;
	--uninstall) UNINSTALL=1 n=1 ;;
	--patch-cecd) PATCH_CECD=1 n=1 ;;
	--unpatch-cecd) UNPATCH_CECD=1 n=1 ;;
	--user)
		[ -n "${2-}" ] || die "--user takes a user name"
		DESKTOP_USER=$2
		;;
	--ref | --ref=* | --from-source | --archive | --archive=*)
		die "${1%%=*} is for a downloaded install.sh; this one installs the tree it is in ($SRCDIR)"
		;;
	-h | --help) usage && exit 0 ;;
	*) usage >&2 && exit 2 ;;
	esac
	shift "$n"
done
[ $((PROBE + UNINSTALL + PATCH_CECD + UNPATCH_CECD)) -le 1 ] ||
	die "--probe, --uninstall, --patch-cecd and --unpatch-cecd cannot be combined"

# refuse MESSAGE: stop a real run; a dry run warns and goes on
refuse() {
	[ "$DRY_RUN" = 1 ] || die "$*"
	say "warning: $*: a real run stops here"
}

# set_layout: LAYOUT (common.sh's) and its paths: steamos on SteamOS, local
# elsewhere. NVDPCEC_LAYOUT overrides it in a dry run.
set_layout() {
	LAYOUT=local
	! grep -qx 'ID=steamos' /etc/os-release 2>/dev/null || LAYOUT=steamos
	if [ -n "${NVDPCEC_LAYOUT-}" ]; then
		[ "$DRY_RUN" = 1 ] || die "NVDPCEC_LAYOUT is for dry runs only"
		case $NVDPCEC_LAYOUT in
		steamos | local) ;;
		*) die "NVDPCEC_LAYOUT is steamos or local, not $NVDPCEC_LAYOUT" ;;
		esac
		[ "$NVDPCEC_LAYOUT" = "$LAYOUT" ] ||
			say "warning: a dry run of the $NVDPCEC_LAYOUT layout (NVDPCEC_LAYOUT); this system gets $LAYOUT"
		LAYOUT=$NVDPCEC_LAYOUT
	fi
	# DIR: the tree this installer owns, deleted by --uninstall
	case $LAYOUT in
	steamos)
		DIR=/home/.nvidia-dp-cec
		DAEMON=$DIR/bin/nvidia-dp-cecd
		;;
	local)
		DIR=/usr/local/lib/nvidia-dp-cec
		DAEMON=/usr/local/bin/nvidia-dp-cecd
		;;
	esac
	LIBDIR=$DIR/lib
	SHAREDIR=$DIR/share
	CECD_DIR=$DIR/cecd
}

# check_cecd: stop when --patch-cecd can't work here (a dry run goes on
# without it)
check_cecd() {
	[ "$PATCH_CECD" = 1 ] || return 0
	if [ "$LAYOUT" != steamos ]; then
		refuse "--patch-cecd is for SteamOS"
		PATCH_CECD=0
	elif [ ! -x "$SRCDIR/build/cecd/cecd" ]; then
		refuse "$SRCDIR has no patched cecd: releases have one, make cecd builds one"
		PATCH_CECD=0
	elif [ ! -e "$CECD_UNIT" ]; then
		refuse "this system has no cecd ($CECD_UNIT)"
	fi
}

# check_system: stop when systemd is not running, or when pacman's
# nvidia-dp-cec package owns the install
check_system() {
	[ -d /run/systemd/system ] || refuse "systemd is not running; both services are systemd units"
	if [ "$LAYOUT" = local ] && command -v pacman >/dev/null && pacman -Qq "$NAME" >/dev/null 2>&1; then
		refuse "the Arch package $NAME is installed: update or remove it with pacman (docs/install.md)"
	fi
}

# source_version: the installed version: a release tree's build/VERSION, the
# downloaded ref, else the checkout's r<commits>.<hash> (as the PKGBUILD's),
# -dirty with local changes
source_version() {
	local git=(env GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0=safe.directory GIT_CONFIG_VALUE_0="$SRCDIR" git -C "$SRCDIR") v
	if prebuilt "$SRCDIR"; then
		read -r v <"$SRCDIR/build/VERSION"
		echo "$v"
	elif [ -n "${NVDPCEC_VERSION-}" ]; then
		echo "$NVDPCEC_VERSION"
	elif [ "$("${git[@]}" rev-parse --show-toplevel 2>/dev/null)" = "$SRCDIR" ]; then
		v=r$("${git[@]}" rev-list --count HEAD).$("${git[@]}" rev-parse --short HEAD)
		"${git[@]}" diff --quiet HEAD -- || v=$v-dirty
		echo "$v"
	else
		echo unknown
	fi
}

# resolve_desktop_user: DESKTOP_USER (--user), else the user running this
# script (under sudo: the one who ran sudo); empty if none
resolve_desktop_user() {
	if [ -z "$DESKTOP_USER" ]; then
		if [ "$(id -u)" != 0 ]; then
			DESKTOP_USER=$(id -un)
		else
			DESKTOP_USER=${SUDO_USER-}
		fi
	fi
	if [ -n "$DESKTOP_USER" ]; then
		id -u "$DESKTOP_USER" >/dev/null 2>&1 || die "no such user: $DESKTOP_USER"
	fi
}

# lib_run SCRIPT ARGS...: $LIB/SCRIPT as root, or with --dry-run as this
# user, printing what it would do
lib_run() {
	local script=$LIB/$1
	shift
	if [ "$DRY_RUN" = 1 ]; then
		say "would run as root: lib/${script##*/} $*"
		NVDPCEC_DRY_UNITS=$STAGE$UNITS "$script" --dry-run "$@"
	else
		priv "$script" "$@"
	fi
}

# check_kernel: stop when the running kernel lacks serport or pulse8-cec:
# the holder could not start
check_kernel() {
	kernel_has_modules ||
		refuse "kernel $(uname -r) has no serport or pulse8-cec module (CONFIG_SERIO_SERPORT, CONFIG_USB_PULSE8_CEC)"
}

# build: set BINARY. A release tree has the daemon; a source tree is built,
# on SteamOS by build_steamos, elsewhere by build_local. A dry run prints the
# plan and builds nothing.
build() {
	if prebuilt "$SRCDIR"; then
		BINARY=$SRCDIR/build/nvidia-dp-cecd
		say "release $VERSION: its daemon is installed as it is, nothing is built"
		return 0
	fi
	"build_$LAYOUT"
	[ "$DRY_RUN" = 0 ] || say "dry run: nothing built; the daemon below is what the build would make"
}

# build_steamos: packaging/steamos/build.sh as root into $WORK/out
build_steamos() {
	if [ "$DRY_RUN" = 1 ]; then
		bash "$PACKAGING/steamos/build.sh" --dry-run "$SRCDIR" "$WORK/out"
		return 0
	fi
	say "building $NAME $VERSION: a few minutes"
	# this user's directory: the root-owned results in it go with $WORK
	mkdir "$WORK/out"
	priv bash "$PACKAGING/steamos/build.sh" "$SRCDIR" "$WORK/out"
	BINARY=$WORK/out/nvidia-dp-cecd
}

# build_local: make static in the tree, as this user, when Rust's musl
# target is installed (rustup's or the distribution's), else make (glibc)
build_local() {
	local target=all musl libdir
	if ! command -v cargo >/dev/null || ! command -v make >/dev/null; then
		refuse "building needs cargo (Rust 1.81 or newer) and make; a release needs neither (run install.sh on its own)"
		return 0
	fi
	musl=$(uname -m)-unknown-linux-musl
	if libdir=$(rustc --print target-libdir --target "$musl" 2>/dev/null) &&
		compgen -G "$libdir/libstd-*.rlib" >/dev/null; then
		target=static
	fi
	if [ "$DRY_RUN" = 1 ]; then
		if [ "$target" = static ]; then
			say "would build as $(id -un): make static in $SRCDIR"
		else
			say "would build as $(id -un): make in $SRCDIR (dynamic: no $musl target for make static)"
		fi
		return 0
	fi
	say "building $NAME $VERSION: make $target in $SRCDIR"
	make -C "$SRCDIR" "$target" >&2
	BINARY=$SRCDIR/build/nvidia-dp-cecd
}

# stage: the installed trees under $STAGE, as this user, with LAYOUT filled
# in. The one owner of the installer's file layouts.
stage() {
	local s=$STAGE f mode svc protect=() note=built
	install -d "$s${DAEMON%/*}" "$s$LIBDIR" "$s$SHAREDIR" "$s$UNITS"
	if [ -n "$BINARY" ]; then
		install -m 0755 "$BINARY" "$s$DAEMON"
		! prebuilt "$SRCDIR" || note="prebuilt, $VERSION"
	else
		# nothing built: an empty stand-in, for the file list
		install -m 0755 /dev/null "$s$DAEMON"
	fi
	for f in common restart volume; do
		mode=0644
		[ ! -x "$PACKAGING/lib/$f.sh" ] || mode=0755
		sed -e "s|@LAYOUT@|$LAYOUT|g" -e "s|@LIBDIR@|$LIBDIR|g" -e "s|@SHAREDIR@|$SHAREDIR|g" \
			-e "s|@DAEMON@|$DAEMON|g" -e "s|@UNITDIR@|$UNITS|g" "$PACKAGING/lib/$f.sh" >"$s$LIBDIR/$f.sh"
		chmod "$mode" "$s$LIBDIR/$f.sh"
	done
	install -m 0644 "$PACKAGING/90-nvidia-dp-cec-volume.conf" "$s$SHAREDIR/"
	printf '%s\n' "$VERSION" >"$s$DIR/version"
	chmod 0644 "$s$DIR/version"
	sed "s|@LIBDIR@|$LIBDIR|g" "$PACKAGING/nvidia-dp-cec-volume@.service" >"$s$UNITS/nvidia-dp-cec-volume@.service"
	# SteamOS: the daemon lives under /home, which both units otherwise
	# hide: only this tree is made visible, read-only
	[ "$LAYOUT" != steamos ] || protect=(-e "s|^ProtectHome=yes\$|ProtectHome=tmpfs\nBindReadOnlyPaths=$DIR|")
	for f in "$HOLDER_UNIT" "$DAEMON_UNIT"; do
		sed -e "s|@DAEMON@|$DAEMON|g" "${protect[@]}" "$PACKAGING/$f" >"$s$UNITS/$f"
	done
	# the resume barrier: kept with the rest of *.service.d (F50)
	for svc in "${SLEEP_SERVICES[@]}"; do
		install -d "$s$UNITS/$svc.d"
		sed "s|@DAEMON@|$DAEMON|g" "$PACKAGING/$BARRIER_CONF" >"$s$UNITS/$svc.d/$BARRIER_CONF"
	done
	find "$s$UNITS" -type f -exec chmod 0644 {} +
	if [ "$PATCH_CECD" = 1 ]; then
		install -d "$s$CECD_DIR" "$s${CECD_DROPIN%/*}" "$s${CECD_KEEP%/*}"
		install -m 0755 "$SRCDIR/build/cecd/cecd" "$PACKAGING/cecd/start" "$s$CECD_DIR/"
		install -m 0644 "$SRCDIR/build/cecd/version" "$SRCDIR/build/cecd/LICENSES" "$s$CECD_DIR/"
		sed "s|@CECD_DIR@|$CECD_DIR|g" "$PACKAGING/cecd/${CECD_DROPIN##*/}" >"$s$CECD_DROPIN"
		sed "s|@CECD_DROPIN@|$CECD_DROPIN|g" "$PACKAGING/cecd/atomic-update.conf" >"$s$CECD_KEEP"
		chmod 0644 "$s$CECD_DROPIN" "$s$CECD_KEEP"
	fi
	if [ "$DRY_RUN" = 1 ]; then
		say "files it would install (as root), $LAYOUT layout:"
		(cd "$STAGE" && find . -type f | sed 's|^\.||' | sort | sed -e 's|^|    |' -e "s|^    $DAEMON\$|& ($note)|") >&2
	fi
}

# replace_files FROM TO: each file below FROM to the same path below TO, as
# root, with its staged mode: copied to NAME.new beside it, then renamed
# over NAME, so NAME is never missing (a holder or daemon start, or the
# resume barrier, in between runs the old binary or the new one). The
# running holder and daemon keep the replaced binary, which restart.sh sees
# as deleted.
replace_files() {
	local from=$1 to=$2 f
	while IFS= read -r -d '' f; do
		f=${f#"$from"}
		if [ -d "$from$f" ]; then
			[ -d "$to$f" ] || priv install -d -m 0755 -o root -g root "$to$f"
		else
			priv cp --preserve=mode --no-preserve=ownership "$from$f" "$to$f.new"
			priv mv -f "$to$f.new" "$to$f"
		fi
	done < <(find "$from" -mindepth 1 \( -type d -o -type f \) -print0)
}

# remove_stale FROM TO DIR...: delete what TO's DIRs have that FROM's don't
remove_stale() {
	local from=$1 to=$2 f
	shift 2
	while IFS= read -r -d '' f; do
		[ -e "$from${f#"$to"}" ] || remove "$f"
	done < <(find "${@/#/$to/}" -mindepth 1 -print0 2>/dev/null)
}

# daemon_outside: the daemon is not in DIR (local: /usr/local/bin)
daemon_outside() {
	case $DAEMON in
	"$DIR"/*) return 1 ;;
	esac
}

# restore_contexts: with SELinux enabled, the default contexts on the
# installed files, as for files created there
restore_contexts() {
	local paths=("$DIR" "$UNITS/$HOLDER_UNIT" "$UNITS/$DAEMON_UNIT" "$UNITS/nvidia-dp-cec-volume@.service") svc
	selinuxenabled 2>/dev/null || return 0
	! daemon_outside || paths+=("$DAEMON")
	for svc in "${SLEEP_SERVICES[@]}"; do
		paths+=("$UNITS/$svc.d" "$UNITS/$svc.d/$BARRIER_CONF")
	done
	say "SELinux: restoring the default contexts of the installed files"
	priv restorecon -R "${paths[@]}"
}

# cecd_changed: the staged patched cecd differs from the installed one
cecd_changed() {
	local f
	for f in "$CECD_DIR/cecd" "$CECD_DIR/start" "$CECD_DROPIN"; do
		cmp -s "$STAGE$f" "$f" 2>/dev/null || return 0
	done
	return 1
}

# restart_cecd: make the desktop user's running cecd the one the installed
# files now start
restart_cecd() {
	if [ -z "$DESKTOP_USER" ]; then
		say "warning: the desktop user is unknown (--user NAME): cecd changes at the next login"
		return 0
	fi
	say "restarting cecd of $DESKTOP_USER"
	{ run user_systemctl "$DESKTOP_USER" daemon-reload &&
		run user_systemctl "$DESKTOP_USER" try-restart cecd.service; } ||
		say "warning: could not restart cecd of $DESKTOP_USER: it changes at the next login"
}

# cecd_installed: something of the patched cecd is installed
cecd_installed() {
	[ -e "$CECD_DROPIN" ] || [ -e "$CECD_KEEP" ] || [ -d "$CECD_DIR" ]
}

# remove_cecd: the patched cecd, back to SteamOS's
remove_cecd() {
	remove "$CECD_DROPIN" "$CECD_KEEP"
	# the drop-in directory, unless something else is in it
	[ ! -d "${CECD_DROPIN%/*}" ] || priv rmdir --ignore-fail-on-non-empty "${CECD_DROPIN%/*}"
	restart_cecd
	remove "$CECD_DIR"
}

print_checks() {
	{
		printf '\nCheck:\n'
		printf '  %-70s # %s\n' \
			"systemctl status $HOLDER_UNIT $DAEMON_UNIT" "both running" \
			"journalctl -b -u $HOLDER_UNIT -u $DAEMON_UNIT" "ports and /dev/cecN; displays found" \
			"sudo $DAEMON status" "the holder's ports" \
			"cec-ctl -d0" "/dev/cec0: adapter serioN, physical address"
	} >&2
}

install_all() {
	local f volume_unit='' stale=(bin lib share) cecd_restart=0
	check_system
	check_cecd
	check_kernel
	need_root
	build
	stage
	LIB=$STAGE$LIBDIR
	need_root
	# 1. the files, each replaced by a rename (the units' old copy kept for
	#    restart.sh if-changed); what an older layout had in bin, lib and
	#    share and this one hasn't goes
	lib_run restart.sh save-units
	if [ "$PATCH_CECD" = 1 ]; then
		stale+=(cecd)
		! cecd_changed || cecd_restart=1
	fi
	priv install -d -m 0755 -o root -g root "$DIR"
	replace_files "$STAGE$DIR" "$DIR"
	remove_stale "$STAGE$DIR" "$DIR" "${stale[@]}"
	if daemon_outside; then
		[ -d "${DAEMON%/*}" ] || priv install -d -m 0755 -o root -g root "${DAEMON%/*}"
		replace_files "$STAGE${DAEMON%/*}" "${DAEMON%/*}"
	fi
	replace_files "$STAGE$UNITS" "$UNITS"
	if [ "$PATCH_CECD" = 1 ]; then
		for f in "$CECD_KEEP" "$CECD_DROPIN"; do
			[ -d "${f%/*}" ] || priv install -d -m 0755 -o root -g root "${f%/*}"
			replace_files "$STAGE${f%/*}" "${f%/*}"
		done
	fi
	restore_contexts
	# 2. the units: holder and daemon always
	priv systemctl daemon-reload
	priv systemctl enable "$HOLDER_UNIT" "$DAEMON_UNIT"
	# 3. TV volume (F48): one instance, for the desktop user
	if [ ! -e "$CEC_AUDIO_SOCKET" ]; then
		say "no cec-audio-control ($CEC_AUDIO_SOCKET): no TV volume drop-in"
		lib_run volume.sh disable-all
	elif [ -z "$DESKTOP_USER" ]; then
		say "warning: cec-audio-control is installed but the desktop user is unknown: pass --user NAME for TV volume"
		lib_run volume.sh disable-all
	else
		volume_unit=nvidia-dp-cec-volume@$DESKTOP_USER.service
		say "TV volume: WirePlumber drop-in for $DESKTOP_USER, while CEC is available: $(wp_conf_dir)/$WP_CONF"
		for f in "$UNITS"/*.wants/nvidia-dp-cec-volume@*.service; do
			[ -L "$f" ] && [ "${f##*/}" != "$volume_unit" ] || continue
			priv systemctl disable --now "${f##*/}"
		done
		priv systemctl enable "$volume_unit"
	fi
	# 4. restart a holder or daemon whose binary changed, then start what is
	#    not running yet (a no-op for what is)
	[ "$DRY_RUN" = 0 ] || say "dry run: no binary is replaced, so this shows only the restarts the changed units cause"
	lib_run restart.sh if-changed
	priv systemctl start "$HOLDER_UNIT" "$DAEMON_UNIT" ${volume_unit:+"$volume_unit"} ||
		say "warning: could not start $HOLDER_UNIT $DAEMON_UNIT ${volume_unit}: see journalctl -u $HOLDER_UNIT -u $DAEMON_UNIT"
	# 5. cecd: SteamOS's or the patched one, and which of them starts
	[ "$cecd_restart" = 0 ] || restart_cecd
	if [ "$PATCH_CECD" = 1 ] && [ "$DRY_RUN" = 1 ]; then
		say "$("$STAGE$CECD_DIR/start" --check)"
	elif [ -x "$CECD_DIR/start" ]; then
		say "$("$CECD_DIR/start" --check)"
		[ "$PATCH_CECD" = 1 ] ||
			say "the installed patched cecd was left as it is: --patch-cecd updates it, --unpatch-cecd removes it"
	fi
	finish "installed $NAME $VERSION"
	[ "$DRY_RUN" = 1 ] || print_checks
}

unpatch_cecd() {
	if ! cecd_installed; then
		say "the patched cecd is not installed: nothing to remove"
		return 0
	fi
	need_root
	remove_cecd
	finish "removed the patched cecd: SteamOS's runs again"
}

uninstall_all() {
	local f svc units=() files=()
	check_system
	# this tree's lib: disable-all needs no installed layout
	LIB=$PACKAGING/lib
	need_root
	lib_run volume.sh disable-all
	# the volume template's instances went with disable-all; systemctl
	# refuses to stop a template. Stopping the holder removes every
	# /dev/cecN; cecd copes.
	for f in "$UNITS/$DAEMON_UNIT" "$UNITS/$HOLDER_UNIT" "$UNITS/nvidia-dp-cec-volume@.service"; do
		[ -e "$f" ] || continue
		files+=("$f")
		case $f in
		*@.service) ;;
		*) units+=("${f##*/}") ;;
		esac
	done
	for svc in "${SLEEP_SERVICES[@]}"; do
		[ ! -e "$UNITS/$svc.d/$BARRIER_CONF" ] || files+=("$UNITS/$svc.d/$BARRIER_CONF")
	done
	[ ${#units[@]} -eq 0 ] || priv systemctl disable --now "${units[@]}"
	[ ${#files[@]} -eq 0 ] || remove "${files[@]}"
	# the barrier's drop-in directories, unless something else is in them
	for svc in "${SLEEP_SERVICES[@]}"; do
		if [ -d "$UNITS/$svc.d" ]; then
			priv rmdir --ignore-fail-on-non-empty "$UNITS/$svc.d"
		fi
	done
	! cecd_installed || remove_cecd
	remove "$DIR"
	! daemon_outside || remove "$DAEMON"
	priv systemctl daemon-reload
	# a unit that had failed (the daemon's exit 2 without a GPU) stays listed,
	# not-found, until its failed state is reset
	priv systemctl reset-failed 'nvidia-dp-cec*'
	priv modprobe -r pulse8-cec serport ||
		say "pulse8-cec or serport stays loaded (in use, or not loaded) until reboot"
	finish "removed $NAME"
}

# cleanup STATUS: clear any temporary password and delete $WORK, keeping the
# build log of a failed run
cleanup() {
	local log=${TMPDIR:-/tmp}/nvidia-dp-cec-build.log
	clear_temp_password
	if [ "$1" != 0 ] && [ -s "$WORK/out/build.log" ] && cp "$WORK/out/build.log" "$log"; then
		say "build log: $log"
	fi
	rm -rf "$WORK"
}

probe_all() {
	if kernel_has_modules; then
		say "kernel modules serport, pulse8-cec: present"
	else
		say "warning: kernel $(uname -r) lacks serport or pulse8-cec (see docs/install.md)"
	fi
	if prebuilt "$SRCDIR" || [ -x "$SRCDIR/build/nvidia-dp-cecd" ]; then
		BINARY=$SRCDIR/build/nvidia-dp-cecd
	else
		[ "$LAYOUT" != steamos ] || need_root
		build
	fi
	if [ -z "$BINARY" ]; then
		say "would run as root: <built nvidia-dp-cecd> probe"
		return 0
	fi
	need_root
	priv "$BINARY" probe
}

set_layout
VERSION=$(source_version)
resolve_desktop_user
WORK=$(mktemp -d "${TMPDIR:-/tmp}/nvidia-dp-cec-install.XXXXXX")
STAGE=$WORK/stage
trap 'cleanup $?' EXIT
trap 'exit 130' INT TERM HUP
if [ "$PROBE" = 1 ]; then
	probe_all
elif [ "$UNINSTALL" = 1 ]; then
	uninstall_all
elif [ "$UNPATCH_CECD" = 1 ]; then
	unpatch_cecd
else
	install_all
fi
