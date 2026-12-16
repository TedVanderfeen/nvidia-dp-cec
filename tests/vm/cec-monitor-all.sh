#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-2.0-or-later
#
# Before/after VM test of cec-monitor-all.patch, a fix for the CEC core (upstream bug B1:
# monitor-all opened on an already enabled adapter never reaches the driver, and closing it
# on a disabled adapter tells the driver again).
#
#   tests/vm/cec-monitor-all.sh [KERNEL...]   default: debian-6.12 host
#
# For each kernel the probes of cec_monitor_all.py run three times: with the kernel's own
# cec.ko ("stock"), with drivers/media/cec/core of the kernel's upstream release built here
# ("rebuilt", to show the build is not the difference) and with that source plus the patch
# ("fixed"). The probes drive drm_dp_cec.c (amdgpu, i915, nouveau) through dp-cec-fake, so
# they need CONFIG_DRM_DISPLAY_DP_AUX_CEC: Debian's 6.12 and the host kernel (Ubuntu's 5.15
# has the older symbol and the debug kernel lacks it; both are skipped). The regression,
# f9222f8ca18b (5.19), is in 5.10.y, 5.15.y and 6.1.y as well. Uses run.sh's cache and kernels.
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

boot_b1() { # LABEL IMAGE ARGS...
	vm "$C/logs/b1-$1.b1.log" "$2" "python3 $VM/cec_monitor_all.py --label b1-$1 ${*:3}"
}

b1_main() {
	local kernels=("$@") lab tag dp ck runs=() v
	[ ${#kernels[@]} -gt 0 ] || kernels=(debian-6.12 host)
	mkdir -p "$C/logs"
	tools
	export PATH="$C/bin:$C/venv/bin:$C/xbin:$PATH"
	for lab in "${kernels[@]}"; do
		kernel "$lab"
		dp=$(dp_ko "$lab" "$KDIR") || die "$lab: dp-cec-fake build failed"
		if [ -z "$dp" ]; then
			log "$lab: no CONFIG_DRM_DISPLAY_DP_AUX_CEC, skipped"
			continue
		fi
		tag=$(upstream_tag "$lab")
		for v in stock rebuilt fixed; do
			[ "$v" = stock ] || [ -n "$tag" ] || continue
			local args=(--dp-ko "$dp")
			if [ "$v" != stock ]; then
				ck=$(cec_ko "$lab" "$tag" "$KDIR" "$v") || die "$lab: cec.ko ($v) build failed"
				args+=(--cec-ko "$ck")
			fi
			log "$lab: $v cec.ko"
			boot_b1 "$lab-$v" "$IMG" "${args[@]}"
			runs+=("b1-$lab-$v")
		done
	done
	matrix "${runs[@]}" || true
}

b1_main "$@"
