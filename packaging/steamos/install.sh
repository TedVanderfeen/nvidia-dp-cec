#!/bin/bash
# SPDX-License-Identifier: MIT
#
# Install, update, rebuild or remove nvidia-dp-cec on SteamOS (tracker D27,
# D34). Run it as the desktop user (deck), not with sudo: it asks sudo for
# the build and install steps. Run it again after every SteamOS update that
# brings a new kernel: until then the module does not load
# (nvidia-dp-cec-load.service fails its AssertPathExists).
#
#   curl -fsSLO https://raw.githubusercontent.com/TedVanderfeen/nvidia-dp-cec/main/packaging/steamos/install.sh
#   bash install.sh [--dry-run] [--ref REF] [--user NAME]
#       [--sign-key KEY --sign-cert CERT]
#   bash install.sh [--dry-run] [--ref REF] --uninstall
#
# - Source: run from a source tree (a git checkout), it builds that tree as
#   it is. On its own, as downloaded above, it downloads the source of REF
#   (--ref: a tag, branch or commit; default main) from
#   https://github.com/TedVanderfeen/nvidia-dp-cec/archive/REF.tar.gz and
#   runs that tree's install.sh. The download is deleted afterwards.
# - Secure Boot: before anything else, it stops when the kernel refuses
#   unsigned modules and --sign-key/--sign-cert is not an enrolled Machine
#   Owner Key (docs/install.md).
# - Build: packaging/steamos/build.sh, as root, in a throwaway chroot with
#   Valve's gcc, rust and the running kernel's headers: the module for the
#   running kernel (signed with --sign-key/--sign-cert) and the static
#   daemon.
# - Install: SteamOS replaces /usr on update and keeps only allowlisted /etc
#   files; systemd units in /etc/systemd/system are kept. So everything else
#   goes to /home/.nvidia-dp-cec (root-owned): the module per kernel release
#   (the module of one previous kernel is kept, for the boot menu's previous
#   SteamOS), the daemon, the install logic (lib/), the TV volume drop-in
#   template and the installed version. The units: nvidia-dp-cec-load.service
#   (insmods the module at boot) and nvidia-dp-cecd.service, both
#   enabled, and, when cec-audio-control is installed,
#   nvidia-dp-cec-volume@USER.service for the desktop user (or --user): TV
#   volume over CEC (tracker F48), a WirePlumber drop-in that exists only
#   while the module is loaded.
# - Updating in place (lib/swap.sh reload-if-changed): a changed module is
#   swapped, with cecd, cec-audio-control and the daemon stopped around it
#   (they keep /dev/cecN open, tracker F21); when only the daemon changed,
#   only the daemon restarts, and /dev/cecN stays.
# - It also removes what an install of the design with kernel GPU access
#   left behind: gpu_access.env, a module of that design for another kernel,
#   the build cache ~/.cache/nvidia-dp-cec/steamos and the podman image
#   localhost/nvidia-dp-cec-build.
# --uninstall stops and removes all of it: the module, the units, the TV
# volume drop-in and /home/.nvidia-dp-cec; cecd starts again.
# --dry-run builds nothing and changes nothing: it prints the build plan,
# the files and every change it would make (it does download the source).
set -euo pipefail

PROG=steamos/install.sh
REPO=TedVanderfeen/nvidia-dp-cec
# The source a downloaded install.sh builds without --ref. A release commit
# sets its tag here.
DEFAULT_REF=main

HERE=$(cd "$(dirname "${BASH_SOURCE[0]:-$0}")" && pwd)

# in_tree DIR: DIR is packaging/steamos of a source tree this installer builds
in_tree() {
	[ -f "$1/build.sh" ] && [ -f "$1/../lib/common.sh" ] && [ -f "$1/../../kmod/nvidia-dp-cec.c" ]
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
# shellcheck source=packaging/lib/secure_boot.sh
. "$PACKAGING/lib/secure_boot.sh"

DIR=$STEAMOS_DIR
UNITS=/etc/systemd/system
OLD_IMAGE=localhost/nvidia-dp-cec-build
KVER=$(uname -r)
UNINSTALL=0
SIGN_KEY=
SIGN_CERT=
DESKTOP_USER=

while [ $# -gt 0 ]; do
	n=2
	case $1 in
	--dry-run) DRY_RUN=1 n=1 ;;
	--uninstall) UNINSTALL=1 n=1 ;;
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
	--ref | --ref=*) die "--ref is for a downloaded install.sh; this one builds the source tree it is in ($SRCDIR)" ;;
	-h | --help) usage && exit 0 ;;
	*) usage >&2 && exit 2 ;;
	esac
	shift "$n"
done
if [ "${SIGN_KEY:+1}" != "${SIGN_CERT:+1}" ]; then
	die "--sign-key and --sign-cert go together"
fi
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
		NVDPCEC_KO=$STAGE$DIR/modules/$KVER/nvidia-dp-cec.ko "$script" --dry-run "$@"
	else
		priv "$script" "$@"
	fi
}

# check_signing: stop when the module would not load (Secure Boot,
# module.sig_enforce, lockdown; docs/install.md)
check_signing() {
	if signing_abort "$SIGN_KEY" "$SIGN_CERT" "$KVER" ""; then
		die "$ABORT_MESSAGE${KEY_NOTE:+
  $KEY_NOTE}"
	fi
	if unsigned_modules_allowed "$KVER" ""; then
		if [ -z "$SIGN_KEY" ] && secure_boot_enabled; then
			say "the module is unsigned and loads with a kernel taint (E): Secure Boot is on, but $UNSIGNED_REASON"
		fi
	else
		# signing_abort stopped unless SIGN_KEY is enrolled
		say "kernel $KVER refuses unsigned modules ($UNSIGNED_REASON): signing with $SIGN_CERT"
	fi
}

# build: packaging/steamos/build.sh as root into $WORK/out; a dry run prints
# its plan
build() {
	local sign=()
	[ -z "$SIGN_KEY" ] || sign=(--sign-key "$SIGN_KEY" --sign-cert "$SIGN_CERT")
	if [ "$DRY_RUN" = 1 ]; then
		if grep -qx 'ID=steamos' /etc/os-release 2>/dev/null; then
			bash "$HERE/build.sh" --dry-run "${sign[@]}" "$SRCDIR" "$WORK/out"
		fi
		say "dry run: nothing built; the module and the daemon below are what the build would make"
		return 0
	fi
	say "building $NAME $VERSION for $KVER: a few minutes"
	# this user's directory: the root-owned results in it go with $WORK
	mkdir "$WORK/out"
	priv bash "$HERE/build.sh" "${sign[@]}" "$SRCDIR" "$WORK/out"
}

# stage: the installed trees under $STAGE, as this user, with the SteamOS
# layout filled in. The one owner of the SteamOS file layout.
stage() {
	local d=$STAGE$DIR u=$STAGE$UNITS out=$WORK/out f mode deps='@DEPENDS@' softdeps='@SOFTDEPS@'
	install -d "$d/bin" "$d/lib" "$d/share" "$d/modules/$KVER" "$u"
	if [ "$DRY_RUN" = 0 ]; then
		install -m 0644 "$out/nvidia-dp-cec.ko" "$d/modules/$KVER/nvidia-dp-cec.ko"
		install -m 0755 "$out/nvidia-dp-cecd" "$d/bin/nvidia-dp-cecd"
		# the module's dependencies and pre: softdeps, which insmod does not
		# load: the load unit modprobes them first
		deps=$(modinfo -F depends "$out/nvidia-dp-cec.ko" | tr , ' ')
		softdeps=$(modinfo -F softdep "$out/nvidia-dp-cec.ko" | awk '{ for (i = 1; i <= NF; i++) {
			if ($i == "pre:") p = 1; else if ($i == "post:") p = 0; else if (p) s = s (s ? " " : "") $i } } END { print s }')
	fi
	for f in common swap volume; do
		mode=0644
		[ ! -x "$PACKAGING/lib/$f.sh" ] || mode=0755
		sed -e "s|@LAYOUT@|steamos|g" -e "s|@LIBDIR@|$DIR/lib|g" -e "s|@SHAREDIR@|$DIR/share|g" \
			"$PACKAGING/lib/$f.sh" >"$d/lib/$f.sh"
		chmod "$mode" "$d/lib/$f.sh"
	done
	install -m 0644 "$PACKAGING/90-nvidia-dp-cec-volume.conf" "$d/share/"
	printf '%s\n' "$VERSION" >"$d/version"
	sed -e "s|@DEPENDS@|$deps|g" -e "s|@SOFTDEPS@|$softdeps|g" \
		-e '/^ExecStartPre=-\{0,1\}\/usr\/bin\/modprobe -a *$/d' \
		"$PACKAGING/steamos/nvidia-dp-cec-load.service" >"$u/$LOAD_UNIT"
	sed "s|@LIBDIR@|$DIR/lib|g" "$PACKAGING/nvidia-dp-cec-volume@.service" >"$u/nvidia-dp-cec-volume@.service"
	# the daemon lives under /home, which the unit otherwise hides: only this
	# tree is made visible, read-only
	sed -e "s|@DAEMON@|$DIR/bin/nvidia-dp-cecd|g" \
		-e "s|^ProtectHome=yes\$|ProtectHome=tmpfs\nBindReadOnlyPaths=$DIR|" \
		"$PACKAGING/nvidia-dp-cecd.service" >"$u/$DAEMON_UNIT"
	chmod 0644 "$u"/*.service
	if [ "$DRY_RUN" = 1 ]; then
		say "files it would install (as root):"
		(cd "$STAGE" && find home etc -type f | sort | sed 's|^|    /|') >&2
		say "    $DIR/modules/$KVER/nvidia-dp-cec.ko and $DIR/bin/nvidia-dp-cecd (built)"
	fi
}

# old_module KO: KO is a build of the Rust module of the design with kernel
# GPU access (it has the gpu_access parameter), which this daemon cannot
# drive
old_module() {
	modinfo -F parm "$1" 2>/dev/null | grep -q '^gpu_access:'
}

# remove_old_layout: what an install of the design with kernel GPU access
# left that this one does not overwrite: its build cache (headers and
# toolchains) and podman image, and in /home/.nvidia-dp-cec gpu_access.env
# and modules for other kernels
remove_old_layout() {
	local home cache d
	remove "$DIR/gpu_access.env"
	for d in "$DIR"/modules/*/; do
		if [ "${d%/}" != "$DIR/modules/$KVER" ] && old_module "$d/nvidia-dp-cec.ko"; then
			say "removing a module of the old design (kernel GPU access): ${d%/}"
			remove "${d%/}"
		fi
	done
	if [ -n "$DESKTOP_USER" ]; then
		home=$(getent passwd "$DESKTOP_USER" | cut -d: -f6)
		cache=$home/.cache/nvidia-dp-cec
		if [ -n "$home" ] && [ -d "$cache/steamos" ]; then
			remove "$cache/steamos"
			priv rmdir --ignore-fail-on-non-empty "$cache"
		fi
	fi
	if [ "$(id -u)" != 0 ] && command -v podman >/dev/null && podman image exists "$OLD_IMAGE" 2>/dev/null; then
		say "removing the old build container image $OLD_IMAGE"
		run podman rmi "$OLD_IMAGE" >/dev/null || say "warning: could not remove $OLD_IMAGE (podman rmi $OLD_IMAGE)"
	fi
}

# prune_modules: keep the module of one other kernel, the newest: the
# previous SteamOS version, which the boot menu can still start
prune_modules() {
	local d
	[ -d "$DIR/modules" ] || return 0
	find "$DIR/modules" -mindepth 1 -maxdepth 1 -type d ! -name "$KVER" -printf '%T@ %p\n' |
		sort -rn | tail -n +2 | cut -d' ' -f2- |
		while read -r d; do
			remove "$d"
		done
}

print_checks() {
	cat >&2 <<EOF

Check:
  systemctl status $LOAD_UNIT $DAEMON_UNIT
  journalctl -b -u $DAEMON_UNIT     # the daemon: displays found, adapters registered
  journalctl -k -g $MODNAME              # the module: daemon attached, /dev/cecN registered
  cec-ctl -d0                                 # /dev/cec0: name, DRM connector, physical address
EOF
}

install_all() {
	local f volume_unit=''
	check_signing
	need_root
	build
	stage
	LIB=$STAGE$DIR/lib
	need_root
	# 1. the files: bin, lib and share replace the old ones whole, so no file
	#    of an older layout stays; the running daemon keeps its deleted binary
	#    until swap.sh restarts it
	priv install -d -m 0755 -o root -g root "$DIR"
	remove "$DIR/bin" "$DIR/lib" "$DIR/share"
	priv cp -R --no-preserve=ownership "$STAGE$DIR/." "$DIR/"
	priv install -m 0644 -o root -g root "$STAGE$UNITS"/*.service "$UNITS/"
	remove_old_layout
	prune_modules
	# 2. the units: load and daemon always
	priv systemctl daemon-reload
	priv systemctl enable "$LOAD_UNIT" "$DAEMON_UNIT"
	# 3. TV volume (tracker F48): one instance, for the desktop user
	if [ ! -e "$CEC_AUDIO_SOCKET" ]; then
		say "no cec-audio-control ($CEC_AUDIO_SOCKET): no TV volume drop-in"
		lib_run volume.sh disable-all
	elif [ -z "$DESKTOP_USER" ]; then
		say "warning: cec-audio-control is installed but the desktop user is unknown: pass --user NAME for TV volume"
		lib_run volume.sh disable-all
	else
		volume_unit=nvidia-dp-cec-volume@$DESKTOP_USER.service
		say "TV volume: WirePlumber drop-in for $DESKTOP_USER, while the module is loaded: $(wp_conf_dir)/$WP_CONF"
		for f in "$UNITS"/*.wants/nvidia-dp-cec-volume@*.service; do
			[ -L "$f" ] && [ "${f##*/}" != "$volume_unit" ] || continue
			priv systemctl disable --now "${f##*/}"
		done
		priv systemctl enable "$volume_unit"
	fi
	# 4. a loaded module: swap it if it changed, else restart a replaced
	#    daemon; otherwise load it. Then start what is not running yet (a
	#    no-op for what is).
	if [ -d /sys/module/$MODNAME ]; then
		[ "$DRY_RUN" = 0 ] || say "dry run: the module is not built, so this shows what a changed module gets"
		lib_run swap.sh reload-if-changed
	else
		lib_run swap.sh reload
	fi
	priv systemctl start "$DAEMON_UNIT" ${volume_unit:+"$volume_unit"} ||
		say "warning: could not start $DAEMON_UNIT ${volume_unit}: see journalctl -u $DAEMON_UNIT"
	finish "installed $NAME $VERSION for $KVER"
	[ "$DRY_RUN" = 1 ] || print_checks
}

uninstall_all() {
	local f units=() files=()
	LIB=$PACKAGING/lib
	need_root
	# this tree's lib: unload, disable-all and start-cecd need no installed
	# layout
	lib_run swap.sh unload
	lib_run volume.sh disable-all
	# the volume template's instances went with disable-all; systemctl
	# refuses to stop a template. nvidia-dp-cec-*.service misses the
	# daemon's unit.
	for f in "$UNITS"/nvidia-dp-cec-*.service "$UNITS/$DAEMON_UNIT"; do
		[ -e "$f" ] || continue
		files+=("$f")
		case $f in
		*@.service) ;;
		*) units+=("${f##*/}") ;;
		esac
	done
	[ ${#units[@]} -eq 0 ] || priv systemctl disable --now "${units[@]}"
	[ ${#files[@]} -eq 0 ] || remove "${files[@]}"
	remove_old_layout
	remove "$DIR"
	priv systemctl daemon-reload
	lib_run swap.sh start-cecd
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
