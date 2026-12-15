# SPDX-License-Identifier: MIT
# shellcheck shell=bash disable=SC2034 # BACKEND, REASON, SIG_*: for the caller
#
# The backend decision (tracker D21) and the module signature check, shared by
# packaging/common.sh (the SteamOS scripts) and nvidia-dp-cec-check (the
# packages). Sourced; the caller defines say and die and sets FORCE_BACKEND
# (empty: decide).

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

# secure_boot_enabled: the firmware booted with Secure Boot (EFI variable)
secure_boot_enabled() {
	local f=/sys/firmware/efi/efivars/SecureBoot-8be4df61-93ca-11d2-aa0d-00e098032b8c
	[ -r "$f" ] && [ "$(od -An -tu1 -j4 -N1 "$f" | tr -d ' ')" = 1 ]
}

# signature_policy KVER KDIR: whether kernel KVER loads unsigned modules.
# Sets SIG_POLICY: required (it refuses unsigned modules, and modules signed
# with a key it does not trust), taint (it loads them and taints itself, E)
# or none (no signature checking); SIG_REASON says why, and SIG_LIVE=1 when
# that comes from the running kernel's state rather than from KDIR/.config.
# - module.sig_enforce (/sys/module/module/parameters/sig_enforce) is set by
#   CONFIG_MODULE_SIG_FORCE, the module.sig_enforce=1 boot parameter and the
#   IMA architecture policy under Secure Boot (CONFIG_IMA_ARCH_POLICY,
#   tracker F42).
# - Kernel lockdown (/sys/kernel/security/lockdown) in integrity or
#   confidentiality mode refuses unsigned modules too; kernels with
#   CONFIG_LOCK_DOWN_IN_SECURE_BOOT turn it on with Secure Boot.
# For a kernel that is not running, boot parameters are unknown.
signature_policy() {
	local kver=$1 cfg=$2/.config enforce='' lockdown='' sb=''
	secure_boot_enabled && sb=1
	SIG_POLICY=required SIG_LIVE=0
	if ! grep -q '^CONFIG_MODULE_SIG=y' "$cfg"; then
		SIG_POLICY=none
		SIG_REASON="kernel $kver does not check module signatures (no CONFIG_MODULE_SIG)"
		return
	fi
	if [ "$kver" = "$(uname -r)" ]; then
		enforce=$(cat /sys/module/module/parameters/sig_enforce 2>/dev/null) || enforce=''
		lockdown=$(sed -n 's/.*\[\([a-z]*\)\].*/\1/p' /sys/kernel/security/lockdown 2>/dev/null) || lockdown=''
	fi
	if [ "$enforce" = Y ]; then
		SIG_LIVE=1
		SIG_REASON="module.sig_enforce is on (CONFIG_MODULE_SIG_FORCE, module.sig_enforce=1, or the IMA policy for Secure Boot)"
	elif [ -n "$lockdown" ] && [ "$lockdown" != none ]; then
		SIG_LIVE=1
		SIG_REASON="kernel lockdown is in $lockdown mode"
	elif [ -z "$enforce" ] && grep -q '^CONFIG_MODULE_SIG_FORCE=y' "$cfg"; then
		SIG_REASON="kernel $kver is built with CONFIG_MODULE_SIG_FORCE"
	elif [ -z "$lockdown" ] && grep -Eq '^CONFIG_LOCK_DOWN_KERNEL_FORCE_(INTEGRITY|CONFIDENTIALITY)=y' "$cfg"; then
		SIG_REASON="kernel $kver always runs in lockdown"
	elif [ -z "$lockdown" ] && [ -n "$sb" ] && grep -q '^CONFIG_LOCK_DOWN_IN_SECURE_BOOT=y' "$cfg"; then
		SIG_REASON="Secure Boot is on, and kernel $kver turns on lockdown with it"
	elif [ -z "$enforce" ] && [ -n "$sb" ] && grep -q '^CONFIG_IMA_ARCH_POLICY=y' "$cfg"; then
		SIG_REASON="Secure Boot is on, and kernel $kver's IMA policy enforces module signatures with it"
	else
		SIG_POLICY=taint
		if [ -n "$enforce" ]; then
			SIG_LIVE=1
			SIG_REASON="module.sig_enforce is off and lockdown is ${lockdown:-not enabled}"
		else
			SIG_REASON="kernel $kver does not enforce module signatures by itself (unless booted with module.sig_enforce=1 or lockdown=integrity)"
		fi
		[ -z "$sb" ] || SIG_REASON="Secure Boot is on, but $SIG_REASON"
	fi
}
