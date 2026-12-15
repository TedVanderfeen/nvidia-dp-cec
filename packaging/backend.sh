# SPDX-License-Identifier: MIT
# shellcheck shell=bash disable=SC2034 # BACKEND, REASON: for the caller
#
# The backend decision (tracker D21), shared by packaging/common.sh (the
# SteamOS scripts) and nvidia-dp-cec-check (the packages). Sourced; the caller
# defines say and die and sets FORCE_BACKEND (empty: decide).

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
