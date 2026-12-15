# SPDX-License-Identifier: MIT
# shellcheck shell=bash disable=SC2034 # GPU_ACCESS, REASON, SIG_*: for the caller
#
# The GPU access decision (tracker D21, D26) and the module signature checks,
# shared by nvidia-dp-cec-check (Arch), the PKGBUILD's build() and
# packaging/steamos/install.sh. Sourced; the caller defines say and die and
# sets FORCE_GPU_ACCESS (empty: decide).

in_list() {
	case ",$2," in
	*",$1,"*) return 0 ;;
	esac
	return 1
}

# decide_gpu_access KO KVER KDIR: sets GPU_ACCESS and REASON (install-time
# decision, tracker D21): kernel GPU access (the module calls the NVIDIA
# driver itself) for the open driver on a branch the module allowlists, on a
# kernel without kCFI; userspace GPU access (the helper does) otherwise.
decide_gpu_access() {
	local ko=$1 kver=$2 kdir=$3 branches license version loaded major
	if [ -n "${FORCE_GPU_ACCESS-}" ]; then
		GPU_ACCESS=$FORCE_GPU_ACCESS
		REASON="--gpu-access $FORCE_GPU_ACCESS given"
		return
	fi
	branches=$(modinfo -F nvidia_branches "$ko") || die "modinfo $ko failed"
	[ -n "$branches" ] || die "$ko has no nvidia_branches field; is it an old build?"
	license=$(modinfo -k "$kver" -F license nvidia 2>/dev/null) ||
		die "no NVIDIA kernel module for kernel $kver (modinfo -k $kver nvidia).
  Install the NVIDIA driver first, or choose with --gpu-access kernel|userspace."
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
		GPU_ACCESS=userspace
		REASON="closed NVIDIA driver $version (license \"$license\"); kernel GPU access needs the open kernel modules"
	elif ! in_list "$major" "$branches"; then
		GPU_ACCESS=userspace
		REASON="open NVIDIA driver $version: branch $major is not one the module supports for kernel GPU access ($branches)"
	elif grep -Eq '^CONFIG_CFI(_CLANG)?=y' "$kdir/.config"; then
		GPU_ACCESS=userspace
		REASON="kernel $kver has kernel CFI (CONFIG_CFI), which the module's calls into the NVIDIA driver cannot pass"
	else
		GPU_ACCESS=kernel
		REASON="open NVIDIA driver $version, branch $major supported, no kernel CFI"
	fi
}

# modprobe_gpu_access: the gpu_access= modprobe applies at the next load (Arch):
# that of the last options line for nvidia_dp_cec, so /etc/modprobe.d
# overrides count; kernel without one
modprobe_gpu_access() {
	local v
	v=$(modprobe --showconfig 2>/dev/null | awk '$1 == "options" && $2 == "nvidia_dp_cec" {
		for (i = 3; i <= NF; i++) if ($i ~ /^gpu_access=/) v = substr($i, 12) } END { print v }')
	echo "${v:-kernel}"
}

# Kernel and firmware state the signature checks read (tests point these at
# stubs)
SECURE_BOOT_VAR=/sys/firmware/efi/efivars/SecureBoot-8be4df61-93ca-11d2-aa0d-00e098032b8c
SIG_ENFORCE=/sys/module/module/parameters/sig_enforce
LOCKDOWN=/sys/kernel/security/lockdown
MOK_VARS=/sys/firmware/efi/mok-variables
EFIVARS=/sys/firmware/efi/efivars
DKMS_FRAMEWORK=/etc/dkms/framework.conf

SECURE_BOOT_ABORT="Secure Boot is enabled on this machine but you do not have enrolled signing keys, aborting install. Please see docs/install.md for instructions on generating and enrolling Secure Boot keys for kernel module signing."
SIGNING_ABORT="Kernel module signing is enforced on this machine but you do not have enrolled signing keys, aborting install. Please see docs/install.md for instructions on generating and enrolling Secure Boot keys for kernel module signing."

# secure_boot_enabled: the firmware booted with Secure Boot (EFI variable)
secure_boot_enabled() {
	[ -r "$SECURE_BOOT_VAR" ] && [ "$(od -An -tu1 -j4 -N1 "$SECURE_BOOT_VAR" | tr -d ' ')" = 1 ]
}

# unsigned_modules_allowed KVER KDIR: whether kernel KVER loads unsigned
# modules (marking itself tainted, E). Sets UNSIGNED_REASON either way. It
# refuses them, and modules signed with a key it does not trust:
# - the running kernel: when module.sig_enforce is on ($SIG_ENFORCE is Y:
#   CONFIG_MODULE_SIG_FORCE, module.sig_enforce=1, or the IMA policy under
#   Secure Boot, tracker F42) or lockdown is in integrity or confidentiality
#   mode ($LOCKDOWN);
# - another kernel, from KDIR/.config: CONFIG_MODULE_SIG_FORCE, lockdown
#   forced by CONFIG_LOCK_DOWN_KERNEL_FORCE_*, or CONFIG_LOCK_DOWN_IN_SECURE_BOOT
#   with Secure Boot on. Boot parameters are unknown there.
unsigned_modules_allowed() {
	local kver=$1 cfg=$2/.config enforce lockdown
	if [ "$kver" = "$(uname -r)" ]; then
		enforce=$(cat "$SIG_ENFORCE" 2>/dev/null) || enforce=''
		lockdown=$(sed -n 's/.*\[\([a-z]*\)\].*/\1/p' "$LOCKDOWN" 2>/dev/null) || lockdown=''
		if [ -z "$enforce" ]; then
			UNSIGNED_REASON="kernel $kver does not check module signatures"
		elif [ "$enforce" = Y ]; then
			UNSIGNED_REASON="module.sig_enforce is on"
			return 1
		elif [ "$lockdown" = integrity ] || [ "$lockdown" = confidentiality ]; then
			UNSIGNED_REASON="kernel lockdown is in $lockdown mode"
			return 1
		else
			UNSIGNED_REASON="module.sig_enforce is off and lockdown is ${lockdown:-not enabled}"
		fi
		return 0
	fi
	if ! grep -q '^CONFIG_MODULE_SIG=y' "$cfg" 2>/dev/null; then
		UNSIGNED_REASON="kernel $kver does not check module signatures"
	elif grep -q '^CONFIG_MODULE_SIG_FORCE=y' "$cfg"; then
		UNSIGNED_REASON="kernel $kver is built with CONFIG_MODULE_SIG_FORCE"
		return 1
	elif grep -Eq '^CONFIG_LOCK_DOWN_KERNEL_FORCE_(INTEGRITY|CONFIDENTIALITY)=y' "$cfg"; then
		UNSIGNED_REASON="kernel $kver always runs in lockdown"
		return 1
	elif secure_boot_enabled && grep -q '^CONFIG_LOCK_DOWN_IN_SECURE_BOOT=y' "$cfg"; then
		UNSIGNED_REASON="kernel $kver turns on lockdown with Secure Boot"
		return 1
	else
		UNSIGNED_REASON="kernel $kver does not enforce module signatures by itself (unless booted with module.sig_enforce=1 or lockdown=integrity)"
	fi
	return 0
}

# dkms_signing_key: sets DKMS_KEY and DKMS_CERT, the key DKMS signs modules
# with: mok_signing_key and mok_certificate from /etc/dkms/framework.conf and
# framework.conf.d/*.conf (the last one wins), else DKMS's own
# /var/lib/dkms/mok.key and mok.pub
dkms_signing_key() {
	local f v
	DKMS_KEY=/var/lib/dkms/mok.key DKMS_CERT=/var/lib/dkms/mok.pub
	for f in "$DKMS_FRAMEWORK" "$DKMS_FRAMEWORK".d/*.conf; do
		[ -r "$f" ] || continue
		v=$(sed -n "s/^[[:space:]]*mok_signing_key=[\"']\{0,1\}\([^\"']*\)[\"']\{0,1\}[[:space:]]*\$/\1/p" "$f" | tail -n 1)
		[ -z "$v" ] || DKMS_KEY=$v
		v=$(sed -n "s/^[[:space:]]*mok_certificate=[\"']\{0,1\}\([^\"']*\)[\"']\{0,1\}[[:space:]]*\$/\1/p" "$f" | tail -n 1)
		[ -z "$v" ] || DKMS_CERT=$v
	done
}

# hex_bytes FILE: FILE's bytes as " xx xx ... " (matches align to bytes)
hex_bytes() {
	od -An -v -tx1 "$1" | tr '\n' ' ' | tr -s ' '
}

# mok_listed CERT: CERT (DER) is in the Machine Owner Key list shim hands
# the kernel (MokListRT, as EFI_SIGNATURE_LISTs holding the DER verbatim).
# For systems without mokutil, such as SteamOS.
mok_listed() {
	local cert f
	cert=$(hex_bytes "$1")
	[ "${#cert}" -gt 1 ] || return 1
	for f in "$MOK_VARS"/MokListRT* "$EFIVARS"/MokListRT*-605dab50-e046-4300-abb6-3dd810dd8b23; do
		[ -r "$f" ] || continue
		case $(hex_bytes "$f") in
		*"$cert"*) return 0 ;;
		esac
	done
	return 1
}

# signing_key_enrolled KEY CERT: the build can sign with KEY and its
# certificate CERT (DER) is enrolled as a Machine Owner Key: mokutil
# --test-key, else the MokListRT variables. Sets KEY_NOTE when the
# enrollment is missing or still pending.
signing_key_enrolled() {
	local out
	KEY_NOTE=''
	[ -n "$1" ] && [ -e "$1" ] && [ -r "$2" ] || return 1
	if ! command -v mokutil >/dev/null; then
		mok_listed "$2" && return 0
		KEY_NOTE="$2 is not an enrolled Machine Owner Key. After mokutil --import, reboot and enroll it in MokManager."
		return 1
	fi
	out=$(mokutil --test-key "$2" 2>&1) || true
	case $out in
	*"is already enrolled"*) return 0 ;;
	*"is already in the enrollment request"*)
		KEY_NOTE="$2 is waiting to be enrolled: reboot and enroll it in MokManager."
		;;
	esac
	return 1
}

# signing_abort KEY CERT KVER KDIR [KVER KDIR]...: whether installing for
# these kernels must stop because the module would not load: one of the
# kernels refuses unsigned modules (unsigned_modules_allowed fails; Secure
# Boot is one input to that) and KEY/CERT is not an enrolled signing key.
# The key, and so mokutil, is checked only then. The caller prints
# $ABORT_MESSAGE ($SECURE_BOOT_ABORT with Secure Boot on, else
# $SIGNING_ABORT) and $KEY_NOTE; UNSIGNED_REASON is that of a kernel that
# refuses them, if any.
signing_abort() {
	local key=$1 cert=$2 refused=''
	shift 2
	KEY_NOTE=''
	while [ $# -ge 2 ]; do
		unsigned_modules_allowed "$1" "$2" || refused=$UNSIGNED_REASON
		shift 2
	done
	[ -n "$refused" ] || return 1
	UNSIGNED_REASON=$refused
	if secure_boot_enabled; then
		ABORT_MESSAGE=$SECURE_BOOT_ABORT
	else
		ABORT_MESSAGE=$SIGNING_ABORT
	fi
	! signing_key_enrolled "$key" "$cert"
}
