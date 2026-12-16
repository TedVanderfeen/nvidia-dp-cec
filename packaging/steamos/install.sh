#!/bin/bash
# SPDX-License-Identifier: GPL-2.0-or-later
#
# Install, update or remove nvidia-dp-cec on SteamOS (design
# docs/reports/serio-cec-design.md §8.2). Run it as the desktop user (deck),
# not with sudo: it asks sudo for the build and install steps. Nothing is
# built for the kernel, so a SteamOS update needs no re-run.
#
#   curl -fsSLO https://raw.githubusercontent.com/TedVanderfeen/nvidia-dp-cec/main/packaging/steamos/install.sh
#   bash install.sh [--dry-run] [--ref REF] [--user NAME]
#   bash install.sh [--dry-run] [--ref REF] --uninstall
#
# - Source: run from a source tree (a git checkout), it builds that tree as
#   it is. On its own, as downloaded above, it downloads the source of REF
#   (--ref: a tag, branch or commit; default main) from
#   https://github.com/TedVanderfeen/nvidia-dp-cec/archive/REF.tar.gz and
#   runs that tree's install.sh. The download is deleted afterwards.
# - Kernel: /dev/cecN comes from the kernel's own serport and pulse8-cec; it
#   stops before anything else when the running kernel lacks them.
# - Build: packaging/steamos/build.sh, as root, in a throwaway chroot with
#   Valve's gcc, make, rust and rust-musl: the static daemon.
# - Install: SteamOS replaces /usr on update and keeps only allowlisted /etc
#   files; systemd units and their drop-in directories in /etc/systemd/system
#   are kept. So everything else goes to /home/.nvidia-dp-cec (root-owned):
#   the daemon, the install logic (lib/), the TV volume drop-in template and
#   the installed version. The units: nvidia-dp-cec-holder.service (the port
#   holder, which loads serport and pulse8-cec) and nvidia-dp-cecd.service,
#   both enabled; the resume barrier, a drop-in for systemd-suspend,
#   systemd-hibernate, systemd-hybrid-sleep and
#   systemd-suspend-then-hibernate.service; and, when cec-audio-control is
#   installed, nvidia-dp-cec-volume@USER.service for the desktop user (or
#   --user): TV volume over CEC (tracker F48), a WirePlumber drop-in that
#   exists only while CEC is available.
# - Updating in place: each file is replaced by a rename, so none is ever
#   missing. Then (lib/restart.sh if-changed): when the holder's unit
#   changed, or the new binary's holder build differs from the running
#   holder's, the holder restarts and every /dev/cecN is re-created once;
#   otherwise, when the daemon's unit or the binary changed, only
#   nvidia-dp-cecd restarts, and /dev/cecN stays.
# - Migration: an install of the C module (nvidia-dp-cec-load.service,
#   /home/.nvidia-dp-cec/modules) is replaced in the same run: cecd,
#   cec-audio-control and nvidia-dp-cecd stop, the module is unloaded and its
#   load unit and modules deleted; then the new units start, cecd starts
#   again, and the new /dev/cecN are listed.
# --uninstall stops and removes all of it: the units, the drop-ins, the TV
# volume drop-in and /home/.nvidia-dp-cec (and a C-module install), then
# unloads pulse8-cec and serport unless in use.
# --dry-run builds nothing and changes nothing: it prints the build plan,
# the files and every change it would make (it does download the source).
set -euo pipefail

PROG=steamos/install.sh
REPO=TedVanderfeen/nvidia-dp-cec
# The source a downloaded install.sh builds without --ref. A release commit
# sets its tag here.
DEFAULT_REF=main

HERE=$(cd "$(dirname "${BASH_SOURCE[0]:-$0}")" && pwd)

# in_tree DIR: DIR is packaging/steamos of a source tree this installer
# builds (also an older tree, such as the C module's, for --ref)
in_tree() {
	[ -f "$1/build.sh" ] && [ -f "$1/../lib/common.sh" ]
}

# fetch_and_run ARGS...: download the source of --ref and run its installer
# with the other arguments
fetch_and_run() {
	local ref=$DEFAULT_REF args=() tmp url commit='' status=0
	while [ $# -gt 0 ]; do
		case $1 in
		--ref)
			ref=${2:?--ref takes a tag, branch or commit}
			shift
			;;
		--ref=*) ref=${1#--ref=} ;;
		-h | --help)
			awk 'NR > 2 && /^#/ { sub(/^# ?/, ""); print; next } NR > 2 { exit }' "$0"
			exit 0
			;;
		*) args+=("$1") ;;
		esac
		shift
	done
	tmp=$(mktemp -d "${TMPDIR:-/tmp}/nvidia-dp-cec.XXXXXX")
	trap 'rm -rf "$tmp"' EXIT
	trap 'exit 130' INT TERM HUP
	url=https://github.com/$REPO/archive/$ref.tar.gz
	printf '%s: downloading %s\n' "$PROG" "$url" >&2
	if ! curl -fL --retry 3 --proto '=https' -sS -o "$tmp/src.tar.gz" "$url"; then
		printf '%s: error: could not download %s. Check the ref (a tag, branch or commit of %s). While the repository is private, an anonymous download fails: run packaging/steamos/install.sh from a git checkout instead.\n' \
			"$PROG" "$url" "https://github.com/$REPO" >&2
		exit 1
	fi
	mkdir "$tmp/src"
	tar -xzf "$tmp/src.tar.gz" -C "$tmp/src" --strip-components=1
	# GitHub's tarballs carry their commit (git archive's pax header)
	if command -v git >/dev/null; then
		# git stops reading after the header: no pipefail for gzip's SIGPIPE
		commit=$(set +o pipefail; gzip -dc "$tmp/src.tar.gz" 2>/dev/null | git get-tar-commit-id) || commit=''
	fi
	rm -f "$tmp/src.tar.gz"
	if ! in_tree "$tmp/src/packaging/steamos"; then
		printf '%s: error: %s has no installer that builds from source (packaging/steamos/build.sh); it is older than this install.sh\n' "$PROG" "$ref" >&2
		exit 1
	fi
	NVDPCEC_VERSION="$ref${commit:+ (${commit:0:12})}" bash "$tmp/src/packaging/steamos/install.sh" "${args[@]}" || status=$?
	exit "$status"
}

in_tree "$HERE" || fetch_and_run "$@"

# --- from here on: run from a source tree -------------------------------------
[ "$(id -u)" = 0 ] || SUDO=sudo
PACKAGING=$(cd "$HERE/.." && pwd)
SRCDIR=$(dirname "$PACKAGING")
# shellcheck source=packaging/lib/common.sh
. "$PACKAGING/lib/common.sh"

DIR=$STEAMOS_DIR
UNITS=/etc/systemd/system
UNINSTALL=0
DESKTOP_USER=
# Set once a dry run has shown the module unload: the dry if-changed then
# shows the migration's second half without the unload again
DRY_UNLOADED=

while [ $# -gt 0 ]; do
	n=2
	case $1 in
	--dry-run) DRY_RUN=1 n=1 ;;
	--uninstall) UNINSTALL=1 n=1 ;;
	--user)
		[ -n "${2-}" ] || die "--user takes a user name"
		DESKTOP_USER=$2
		;;
	--ref | --ref=*) die "--ref is for a downloaded install.sh; this one builds the source tree it is in ($SRCDIR)" ;;
	-h | --help) usage && exit 0 ;;
	*) usage >&2 && exit 2 ;;
	esac
	shift "$n"
done
if ! grep -qx 'ID=steamos' /etc/os-release 2>/dev/null; then
	[ "$DRY_RUN" = 1 ] || die "this is not SteamOS (other systems: docs/install.md)"
	say "warning: this is not SteamOS: a dry run of what it would do there"
fi

# source_version: the installed version: the downloaded ref, else the
# checkout's r<commits>.<hash> (as the PKGBUILD's), -dirty with local changes
source_version() {
	local git=(env GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0=safe.directory GIT_CONFIG_VALUE_0="$SRCDIR" git -C "$SRCDIR") v
	if [ -n "${NVDPCEC_VERSION-}" ]; then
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
		NVDPCEC_DRY_UNLOADED=$DRY_UNLOADED NVDPCEC_DRY_UNITS=$STAGE$UNITS "$script" --dry-run "$@"
	else
		priv "$script" "$@"
	fi
}

# check_kernel: stop when the running kernel lacks serport or pulse8-cec:
# the holder could not start, and a C-module install would be replaced by
# one that doesn't work
check_kernel() {
	local msg
	kernel_has_modules && return 0
	msg="kernel $(uname -r) has no serport or pulse8-cec module (CONFIG_SERIO_SERPORT, CONFIG_USB_PULSE8_CEC)"
	[ "$DRY_RUN" = 1 ] || die "$msg"
	say "warning: $msg: a real run stops here"
}

# legacy_install: the C-module install is (partly) there: its module is
# loaded, or its load unit or modules exist (§8.5)
legacy_install() {
	[ -d /sys/module/$LEGACY_MODNAME ] || [ -e "$UNITS/$LEGACY_LOAD_UNIT" ] || [ -d "$DIR/modules" ]
}

# build: packaging/steamos/build.sh as root into $WORK/out; a dry run prints
# its plan
build() {
	if [ "$DRY_RUN" = 1 ]; then
		bash "$HERE/build.sh" --dry-run "$SRCDIR" "$WORK/out"
		say "dry run: nothing built; the daemon below is what the build would make"
		return 0
	fi
	say "building $NAME $VERSION: a few minutes"
	# this user's directory: the root-owned results in it go with $WORK
	mkdir "$WORK/out"
	priv bash "$HERE/build.sh" "$SRCDIR" "$WORK/out"
}

# stage: the installed trees under $STAGE, as this user, with the SteamOS
# layout filled in. The one owner of the SteamOS file layout.
stage() {
	local d=$STAGE$DIR u=$STAGE$UNITS daemon=$DIR/bin/nvidia-dp-cecd f mode svc
	install -d "$d/bin" "$d/lib" "$d/share" "$u"
	if [ "$DRY_RUN" = 1 ]; then
		# nothing built: an empty stand-in, for the file list
		install -m 0755 /dev/null "$d/bin/nvidia-dp-cecd"
	else
		install -m 0755 "$WORK/out/nvidia-dp-cecd" "$d/bin/nvidia-dp-cecd"
	fi
	for f in common restart volume; do
		mode=0644
		[ ! -x "$PACKAGING/lib/$f.sh" ] || mode=0755
		sed -e "s|@LAYOUT@|steamos|g" -e "s|@LIBDIR@|$DIR/lib|g" -e "s|@SHAREDIR@|$DIR/share|g" \
			-e "s|@DAEMON@|$daemon|g" -e "s|@UNITDIR@|$UNITS|g" "$PACKAGING/lib/$f.sh" >"$d/lib/$f.sh"
		chmod "$mode" "$d/lib/$f.sh"
	done
	install -m 0644 "$PACKAGING/90-nvidia-dp-cec-volume.conf" "$d/share/"
	printf '%s\n' "$VERSION" >"$d/version"
	chmod 0644 "$d/version"
	sed "s|@LIBDIR@|$DIR/lib|g" "$PACKAGING/nvidia-dp-cec-volume@.service" >"$u/nvidia-dp-cec-volume@.service"
	# the daemon lives under /home, which both units otherwise hide: only
	# this tree is made visible, read-only
	for f in "$HOLDER_UNIT" "$DAEMON_UNIT"; do
		sed -e "s|@DAEMON@|$daemon|g" \
			-e "s|^ProtectHome=yes\$|ProtectHome=tmpfs\nBindReadOnlyPaths=$DIR|" \
			"$PACKAGING/$f" >"$u/$f"
	done
	# the resume barrier: kept with the rest of *.service.d (F50)
	for svc in "${SLEEP_SERVICES[@]}"; do
		install -d "$u/$svc.d"
		sed "s|@DAEMON@|$daemon|g" "$PACKAGING/$BARRIER_CONF" >"$u/$svc.d/$BARRIER_CONF"
	done
	find "$u" -type f -exec chmod 0644 {} +
	if [ "$DRY_RUN" = 1 ]; then
		say "files it would install (as root):"
		(cd "$STAGE" && find home etc -type f | sort | sed -e 's|^|    /|' -e "s|^    $daemon\$|& (built)|") >&2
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

print_checks() {
	cat >&2 <<EOF

Check:
  systemctl status $HOLDER_UNIT $DAEMON_UNIT
  journalctl -b -u $HOLDER_UNIT -u $DAEMON_UNIT   # ports and /dev/cecN; displays found
  sudo $DIR/bin/nvidia-dp-cecd status                       # the holder's ports
  cec-ctl -d0                                                         # /dev/cec0: adapter serioN, physical address
EOF
}

install_all() {
	local f volume_unit='' legacy=0
	check_kernel
	need_root
	build
	stage
	LIB=$STAGE$DIR/lib
	need_root
	# 1. a C-module install (§8.5): stop cecd, cec-audio-control and
	#    nvidia-dp-cecd, which keep the module pinned, unload it, and delete
	#    its load unit and modules
	if legacy_install; then
		legacy=1
		say "replacing the C-module install (nvidia-dp-cec.ko, $LEGACY_LOAD_UNIT)"
		lib_run restart.sh unload-module
		DRY_UNLOADED=1
		if [ -e "$UNITS/$LEGACY_LOAD_UNIT" ]; then
			priv systemctl disable "$LEGACY_LOAD_UNIT"
			remove "$UNITS/$LEGACY_LOAD_UNIT"
		fi
		remove "$DIR/modules"
	fi
	# 2. the files, each replaced by a rename (the units' old copy kept for
	#    restart.sh if-changed); what an older layout had in bin, lib and
	#    share and this one hasn't goes
	lib_run restart.sh save-units
	priv install -d -m 0755 -o root -g root "$DIR"
	replace_files "$STAGE$DIR" "$DIR"
	remove_stale "$STAGE$DIR" "$DIR" bin lib share
	replace_files "$STAGE$UNITS" "$UNITS"
	# 3. the units: holder and daemon always
	priv systemctl daemon-reload
	priv systemctl enable "$HOLDER_UNIT" "$DAEMON_UNIT"
	# 4. TV volume (tracker F48): one instance, for the desktop user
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
	# 5. restart a holder or daemon whose binary changed; after the
	#    migration, start the new units, the TV volume and cecd, and list the
	#    new /dev/cecN. Then start what is not running yet (a no-op for what
	#    is).
	[ "$DRY_RUN" = 0 ] || say "dry run: no binary is replaced, so this shows only the restarts the changed units cause"
	lib_run restart.sh if-changed
	priv systemctl start "$HOLDER_UNIT" "$DAEMON_UNIT" ${volume_unit:+"$volume_unit"} ||
		say "warning: could not start $HOLDER_UNIT $DAEMON_UNIT ${volume_unit}: see journalctl -u $HOLDER_UNIT -u $DAEMON_UNIT"
	if [ "$legacy" = 1 ]; then
		say "a Machine Owner Key enrolled for the module stays enrolled: docs/install.md says how to delete it (mokutil --delete)"
	fi
	finish "installed $NAME $VERSION"
	[ "$DRY_RUN" = 1 ] || print_checks
}

uninstall_all() {
	local f svc units=() files=() legacy=0
	# this tree's lib: unload-module, disable-all and start-cecd need no
	# installed layout
	LIB=$PACKAGING/lib
	need_root
	if legacy_install; then
		legacy=1
		lib_run restart.sh unload-module
		DRY_UNLOADED=1
	fi
	lib_run volume.sh disable-all
	# the volume template's instances went with disable-all; systemctl
	# refuses to stop a template. Stopping the holder removes every
	# /dev/cecN; cecd copes.
	for f in "$UNITS/$DAEMON_UNIT" "$UNITS/$HOLDER_UNIT" "$UNITS/$LEGACY_LOAD_UNIT" "$UNITS/nvidia-dp-cec-volume@.service"; do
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
	remove "$DIR"
	priv systemctl daemon-reload
	priv modprobe -r pulse8-cec serport ||
		say "pulse8-cec or serport stays loaded (in use, or not loaded) until reboot"
	[ "$legacy" = 0 ] || lib_run restart.sh start-cecd
	finish "removed $NAME"
}

# cleanup STATUS: delete $WORK, keeping the build log of a failed run
cleanup() {
	local log=${TMPDIR:-/tmp}/nvidia-dp-cec-build.log
	if [ "$1" != 0 ] && [ -s "$WORK/out/build.log" ] && cp "$WORK/out/build.log" "$log"; then
		say "build log: $log"
	fi
	rm -rf "$WORK"
}

VERSION=$(source_version)
resolve_desktop_user
WORK=$(mktemp -d "${TMPDIR:-/tmp}/nvidia-dp-cec-install.XXXXXX")
STAGE=$WORK/stage
trap 'cleanup $?' EXIT
trap 'exit 130' INT TERM HUP
if [ "$UNINSTALL" = 1 ]; then
	uninstall_all
else
	install_all
fi
