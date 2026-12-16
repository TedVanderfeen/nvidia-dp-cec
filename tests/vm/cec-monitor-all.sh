#!/usr/bin/env bash
# SPDX-License-Identifier: MIT
#
# Before/after VM test of cec-monitor-all.patch, a fix for the CEC core (upstream bug B1:
# monitor-all opened on an already enabled adapter never reaches the driver, and closing it
# on a disabled adapter tells the driver again).
#
#   tests/vm/cec-monitor-all.sh [KERNEL...]   default: ubuntu-5.15 debian-6.12 host debug
#
# For each kernel the b1_* probes of ctl_client.py run three times: with the kernel's own
# cec.ko ("stock"), with drivers/media/cec/core of the kernel's upstream release built here
# ("rebuilt", to show the build is not the difference) and with that source plus the patch
# ("fixed"). The probes drive our module with the fake daemon and, where the kernel has
# CONFIG_DRM_DISPLAY_DP_AUX_CEC, drm_dp_cec.c (amdgpu, i915, nouveau) through
# dp-cec-fake. Ubuntu's 5.15 runs stock only: its CEC core is not an upstream release, and
# it has the regression too (f9222f8ca18b, 5.19, is in 5.10.y, 5.15.y and 6.1.y as well).
# Uses run.sh's cache and kernels.
set -euo pipefail
# shellcheck source=run.sh
source "$(dirname "${BASH_SOURCE[0]}")/run.sh"

PATCH=$VM/cec-monitor-all.patch
STABLE=https://git.kernel.org/pub/scm/linux/kernel/git/stable/linux.git/plain
CEC_FILES=(Makefile cec-adap.c cec-api.c cec-core.c cec-notifier.c cec-pin.c
	cec-pin-error-inj.c cec-pin-priv.h cec-priv.h)

# The upstream release whose drivers/media/cec/core matches the kernel's
upstream_tag() {
	case $1 in
	debian-6.12) echo v6.12.117 ;;
	host) echo "v$(uname -r | cut -d- -f1)" ;;
	debug) echo "v$MAINLINE" ;;
	*) echo "" ;;
	esac
}

ext_build() { # DIR KDIR
	local llvm=
	grep -qx CONFIG_CC_IS_CLANG=y "$2/.config" && llvm=LLVM=1
	make -s -C "$2" M="$1" $llvm modules >"$1/build.log" 2>&1 || { cat "$1/build.log" >&2; return 1; }
}

cec_ko() { # LABEL TAG KDIR VARIANT(rebuilt|fixed)
	local src=$C/b1/src/$2 b=$C/b1/$1/$4 f
	if [ ! -f "$src/.done" ]; then
		mkdir -p "$src"
		for f in "${CEC_FILES[@]}"; do
			fetch "$STABLE/drivers/media/cec/core/$f?h=$2" "$src/$f"
		done
		touch "$src/.done"
	fi
	rm -rf "$b"
	mkdir -p "$b"
	cp "$src"/* "$b/"
	[ "$4" = rebuilt ] || patch -s -p5 -d "$b" <"$PATCH"
	ext_build "$b" "$3"
	echo "$b/cec.ko"
}

dp_ko() { # LABEL KDIR -> path, or nothing without CONFIG_DRM_DISPLAY_DP_AUX_CEC
	local b=$C/b1/$1/dp
	grep -qx CONFIG_DRM_DISPLAY_DP_AUX_CEC=y "$2/.config" || return 0
	rm -rf "$b"
	mkdir -p "$b"
	cp "$VM"/dp-cec-fake/* "$b/"
	ext_build "$b" "$2"
	echo "$b/dp-cec-fake.ko"
}

b1_main() {
	local kernels=("$@") lab tag ko dp ck probes runs=() v
	[ ${#kernels[@]} -gt 0 ] || kernels=(ubuntu-5.15 debian-6.12 host debug)
	mkdir -p "$C/logs"
	tools
	export PATH="$C/bin:$C/venv/bin:$C/xbin:$PATH"
	for lab in "${kernels[@]}"; do
		kernel "$lab"
		ko=$(build_module "$lab" "$KDIR") || die "$lab: module build failed"
		dp=$(dp_ko "$lab" "$KDIR") || die "$lab: dp-cec-fake build failed"
		probes="b1_late_monitor b1_close_hpd_low"
		[ -n "$dp" ] && probes+=" b1_dp_late_monitor b1_dp_close_hpd_low"
		tag=$(upstream_tag "$lab")
		for v in stock rebuilt fixed; do
			[ "$v" = stock ] || [ -n "$tag" ] || continue
			local args=(--only "$probes")
			[ -n "$dp" ] && args+=(--dp-ko "$dp")
			if [ "$v" != stock ]; then
				ck=$(cec_ko "$lab" "$tag" "$KDIR" "$v") || die "$lab: cec.ko ($v) build failed"
				args+=(--cec-ko "$ck")
			fi
			log "$lab: $v cec.ko"
			rm -f "$C/logs/$lab-$v.log"
			CYCLES=0 boot "$lab-$v" "$IMG" "$ko" "${args[@]}"
			runs+=("$lab-$v")
		done
	done
	matrix "${runs[@]}" || true
}

b1_main "$@"
