#!/usr/bin/env bash
# SPDX-License-Identifier: MIT
#
# VM test of the C module (docs/reports/userspace-only-option.md §12 U5); see README.md.
#
#   tests/vm/run.sh [KERNEL...]      KERNEL: ubuntu-5.15 debian-6.12 host debug (default: all)
#
# Needs no root: QEMU, virtiofsd, busybox and bc come from pinned Arch packages, virtme-ng from
# PyPI into a venv, the distro kernels from their .debs, all under $VMTEST_CACHE. The debug
# kernel (mainline, virtme-ng's minimal config + debug.config) is built once. Each kernel boots
# with the host's root filesystem read-only (vng), builds nothing inside, and runs
# ctl_client.py against kmod/nvidia-dp-cec.ko built here for that kernel.
#
# Environment: VMTEST_CACHE (default ~/.cache/vmtest), VMTEST_CYCLES (load/add/remove/unload
# cycles per kernel, default 20), VMTEST_ONLY (scenario names for ctl_client.py --only),
# VMTEST_KEEP_SRC=1 keeps the debug kernel's source tree after building it.
set -euo pipefail

REPO=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)
VM=$REPO/tests/vm
C=${VMTEST_CACHE:-$HOME/.cache/vmtest}
CYCLES=${VMTEST_CYCLES:-20}
JOBS=$(nproc)

ARCH_PKGS=(
	q/qemu-system-x86/qemu-system-x86-11.1.4-1-x86_64
	q/qemu-system-x86-firmware/qemu-system-x86-firmware-11.1.4-1-x86_64
	q/qemu-common/qemu-common-11.1.4-1-x86_64
	s/seabios/seabios-1.17.0-2-any
	v/virtiofsd/virtiofsd-1.15.0-1-x86_64
	c/capstone/capstone-5.0.9-1-x86_64
	r/rdma-core/rdma-core-66.0-1-x86_64
	l/libslirp/libslirp-4.9.8-1-x86_64
	v/vde2/vde2-2.3.3-10-x86_64
	l/libxdp/libxdp-1.6.3-2-x86_64
	l/libcbor/libcbor-0.14.0-1-x86_64
	n/ndctl/ndctl-85-1-x86_64
	d/dtc/dtc-1:1.8.1-1-x86_64
	b/busybox/busybox-1.36.1-4-x86_64
	b/bc/bc-1.08.2-1-x86_64
)
VIRTME_NG=virtme-ng==1.42

UBUNTU=http://archive.ubuntu.com/ubuntu/pool/main/l/linux
UBUNTU_REL=5.15.0-203-generic
UBUNTU_DEBS=(
	"linux-image-unsigned-${UBUNTU_REL}_5.15.0-203.213_amd64.deb"
	"linux-modules-${UBUNTU_REL}_5.15.0-203.213_amd64.deb"
	"linux-modules-extra-${UBUNTU_REL}_5.15.0-203.213_amd64.deb"
	"linux-headers-${UBUNTU_REL}_5.15.0-203.213_amd64.deb"
	"linux-headers-5.15.0-203_5.15.0-203.213_all.deb"
)
DEBIAN=http://deb.debian.org/debian/pool/main/l/linux
DEBIAN_REL=6.12.117+deb13-amd64
DEBIAN_DEBS=(
	"linux-image-${DEBIAN_REL}-unsigned_6.12.117-1_amd64.deb"
	"linux-headers-${DEBIAN_REL}_6.12.117-1_amd64.deb"
	"linux-headers-6.12.117+deb13-common_6.12.117-1_all.deb"
	"linux-kbuild-6.12.117+deb13_6.12.117-1_amd64.deb"
)
MAINLINE=7.3.7
MAINLINE_URL=https://cdn.kernel.org/pub/linux/kernel/v7.x/linux-$MAINLINE.tar.xz
DEBUG_REL=$MAINLINE-vmtest-debug

# Modules a distro kernel keeps in the cache: what vng's guest needs, cec, and
# drm_display_helper for dp-cec-fake (cec-monitor-all.sh). The rest of the module tree is
# deleted after unpacking.
KEEP_MODS=(cec virtiofs 9p 9pnet_virtio overlay fuse virtio_pci virtio_mmio virtio_console
	virtio_blk virtio_net virtio_rng vmw_vsock_virtio_transport vsock unix i8042 atkbd
	serio_raw crc32c_generic drm_display_helper)

log() { printf '== %s\n' "$*" >&2; }
die() { printf 'run.sh: %s\n' "$*" >&2; exit 1; }

fetch() { # URL FILE
	[ -s "$2" ] && return
	curl -fsSL --retry 3 -o "$2.part" "$1" && mv "$2.part" "$2"
}

stamp_ok() { [ -f "$1" ] && [ "$(cat "$1")" = "$2" ]; }

tools() {
	local want="${ARCH_PKGS[*]} $VIRTME_NG" p f
	stamp_ok "$C/.tools" "$want" && return
	log "tools: QEMU, virtiofsd, busybox, bc from archive.archlinux.org; $VIRTME_NG"
	rm -rf "$C/root" "$C/bin" "$C/venv"
	mkdir -p "$C/pkgs" "$C/root" "$C/bin" "$C/xbin"
	for p in "${ARCH_PKGS[@]}"; do
		f=$C/pkgs/$(basename "$p" | tr : _).pkg.tar.zst
		fetch "https://archive.archlinux.org/packages/$p.pkg.tar.zst" "$f"
		bsdtar -xf "$f" -C "$C/root" --exclude '.[A-Z]*'
	done
	for p in qemu-system-x86_64:usr/bin/qemu-system-x86_64 virtiofsd:usr/lib/virtiofsd; do
		cat >"$C/bin/${p%%:*}" <<-EOF
		#!/bin/sh
		R="\$(dirname "\$(readlink -f "\$0")")/../root"
		LD_LIBRARY_PATH="\$R/usr/lib\${LD_LIBRARY_PATH:+:\$LD_LIBRARY_PATH}" exec "\$R/${p#*:}" $([ "${p%%:*}" = virtiofsd ] || echo '-L "$R/usr/share/qemu"') "\$@"
		EOF
		chmod +x "$C/bin/${p%%:*}"
	done
	ln -sf ../root/usr/bin/busybox "$C/bin/busybox"
	ln -sf ../root/usr/bin/bc "$C/bin/bc"
	# Debian's header tree calls the x86_64-linux-gnu- toolchain
	for p in ar as ld nm objcopy objdump readelf strip; do
		ln -sf "$(command -v $p)" "$C/xbin/x86_64-linux-gnu-$p"
	done
	ln -sf "$(command -v gcc)" "$C/xbin/x86_64-linux-gnu-gcc-14"
	python3 -m venv "$C/venv"
	"$C/venv/bin/pip" install -q "$VIRTME_NG"
	"$C/bin/qemu-system-x86_64" --version >/dev/null
	rm -rf "$C/pkgs"
	echo "$want" >"$C/.tools"
}

# Deletes every module outside the closure of KEEP_MODS, then refreshes modules.dep.
# ROOT/lib/modules/RELEASE must exist (Debian's /lib is a link to usr/lib).
prune_mods() { # ROOT RELEASE
	local root=$1 rel=$2 keep m
	depmod -b "$root" "$rel"
	keep=$(mktemp)
	for m in "${KEEP_MODS[@]}"; do
		modprobe -d "$root" -S "$rel" --show-depends "$m" 2>/dev/null || true
	done | awk '$1 == "insmod" { n = split($2, p, "/"); print p[n] }' | sort -u >"$keep"
	grep -q '^cec\.ko' "$keep" || die "no cec module in $rel"
	find "$root/lib/modules/$rel/kernel" -name '*.ko*' |
		awk -F/ 'NR == FNR { keep[$0]; next } !($NF in keep)' "$keep" - | xargs -r rm -f
	find "$root/lib/modules/$rel/kernel" -type d -empty -delete
	rm -f "$keep"
	depmod -b "$root" "$rel"
}

distro() { # LABEL URL RELEASE DEBS...
	local label=$1 url=$2 rel=$3 k=$C/k/$1 d
	shift 3
	stamp_ok "$k/.stamp" "$* ${KEEP_MODS[*]}" && return
	log "$label: kernel, modules and headers from $url"
	rm -rf "$k/root"
	mkdir -p "$k/debs" "$k/root"
	for d in "$@"; do
		fetch "$url/$d" "$k/debs/$d"
		bsdtar -xOf "$k/debs/$d" 'data.tar*' | bsdtar -xf - -C "$k/root"
	done
	[ -e "$k/root/lib" ] || ln -s usr/lib "$k/root/lib"
	# Debian's header tree includes its common half by its installed path
	find "$k/root/usr/src" -mindepth 2 -maxdepth 2 -name Makefile |
		xargs -r sed -i "s|^include /usr/src/|include $k/root/usr/src/|"
	prune_mods "$k/root" "$rel"
	rm -rf "$k/debs" "$k/root/usr/share"
	echo "$* ${KEEP_MODS[*]}" >"$k/.stamp"
}

debug_kernel() {
	local k=$C/kdebug src=$C/src/linux-$MAINLINE want
	want="$MAINLINE $(sha256sum "$VM/debug.config" | cut -d' ' -f1)"
	stamp_ok "$k/.stamp" "$want" && return
	log "debug: building $MAINLINE with debug.config ($JOBS jobs; a few minutes)"
	mkdir -p "$C/src"
	if [ ! -d "$src" ]; then
		fetch "$MAINLINE_URL" "$C/src/linux-$MAINLINE.tar.xz"
		tar -xf "$C/src/linux-$MAINLINE.tar.xz" -C "$C/src"
	fi
	(
		cd "$src"
		vng --kconfig --config "$VM/debug.config" >/dev/null
		for o in CEC_CORE=m AUXILIARY_BUS=y DEBUG_KOBJECT_RELEASE=y KASAN=y PROVE_LOCKING=y; do
			grep -qx "CONFIG_$o" .config || die "debug.config: CONFIG_$o did not stick"
		done
		make -s -j"$JOBS" bzImage modules
		[ "$(cat include/config/kernel.release)" = "$DEBUG_REL" ] ||
			die "release is not $DEBUG_REL"
		rm -rf "$k"
		mkdir -p "$k/root/boot"
		make -s modules_install INSTALL_MOD_PATH="$k/root" INSTALL_MOD_STRIP=1
		rm -f "$k/root/lib/modules/$DEBUG_REL/build"
		cp arch/x86/boot/bzImage "$k/root/boot/vmlinuz-$DEBUG_REL"
		make -s run-command \
			KBUILD_RUN_COMMAND="\${srctree}/scripts/package/install-extmod-build $k/build"
		cp .config "$k/build/.config"
	)
	[ "${VMTEST_KEEP_SRC:-0}" = 1 ] || rm -rf "$C/src"
	echo "$want" >"$k/.stamp"
}

# LABEL -> IMG (kernel image) and KDIR (its module build tree), fetching or building it first
kernel() {
	case $1 in
	ubuntu-5.15)
		distro "$1" "$UBUNTU" "$UBUNTU_REL" "${UBUNTU_DEBS[@]}"
		IMG=$C/k/$1/root/boot/vmlinuz-$UBUNTU_REL
		KDIR=$C/k/$1/root/usr/src/linux-headers-$UBUNTU_REL
		;;
	debian-6.12)
		distro "$1" "$DEBIAN" "$DEBIAN_REL" "${DEBIAN_DEBS[@]}"
		IMG=$C/k/$1/root/boot/vmlinuz-$DEBIAN_REL
		KDIR=$C/k/$1/root/usr/src/linux-headers-$DEBIAN_REL
		;;
	host)
		IMG=/usr/lib/modules/$(uname -r)/vmlinuz
		KDIR=/usr/lib/modules/$(uname -r)/build
		[ -r "$IMG" ] || die "host: no readable $IMG"
		;;
	debug)
		debug_kernel
		IMG=$C/kdebug/root/boot/vmlinuz-$DEBUG_REL
		KDIR=$C/kdebug/build
		;;
	*) die "unknown kernel $1 (ubuntu-5.15 debian-6.12 host debug)" ;;
	esac
}

build_module() { # LABEL KDIR
	local b=$C/build/$1
	rm -rf "$b"
	mkdir -p "$b"
	cp -r "$REPO/kmod" "$REPO/include" "$b/"
	rm -f "$b"/kmod/*.ko "$b"/kmod/*.o
	make -s -C "$b/kmod" KDIR="$2" >"$b/build.log" 2>&1 || { cat "$b/build.log" >&2; return 1; }
	echo "$b/kmod/nvidia-dp-cec.ko"
}

boot() { # LABEL IMAGE KO [CTL_CLIENT_ARGS...]
	local cmd="python3 $VM/ctl_client.py --ko $3 --label $1 --cycles $CYCLES ${*:4}"
	[ -n "${VMTEST_ONLY:-}" ] && cmd+=" --only $VMTEST_ONLY"
	# a scratch cwd: vng shares the cwd with the guest. vng's default 1 GiB of memory:
	# with --memory 2G the CachyOS 7.3 kernel hangs in ACPI init under this QEMU.
	(cd "$C/logs" && timeout 1800 vng -r "$2" --cpus 2 --exec "$cmd") 2>&1 |
		tee "$C/logs/$1.log" | grep --line-buffered -E '^VMTEST|^    (kmsg|info)' || true
}

matrix() {
	python3 - "$C/logs" "$@" <<-'EOF'
	import re, sys
	logdir, labels = sys.argv[1], sys.argv[2:]
	res, order, rel = {}, [], {}
	for lab in labels:
	    try:
	        text = open(f"{logdir}/{lab}.log", errors="replace").read()
	    except FileNotFoundError:
	        text = ""
	    m = re.search(rf"^VMTEST-START {re.escape(lab)} (\S+)", text, re.M)
	    rel[lab] = m.group(1) if m else "?"
	    for m in re.finditer(rf"^VMTEST {re.escape(lab)} (\S+) (PASS|FAIL)", text, re.M):
	        if m.group(1) not in order:
	            order.append(m.group(1))
	        res[lab, m.group(1)] = m.group(2)
	    if not re.search(rf"^VMTEST-END {re.escape(lab)} ", text, re.M):
	        res[lab, "(run completed)"] = "FAIL"
	        if "(run completed)" not in order:
	            order.append("(run completed)")
	w = max(len(s) for s in order + ["scenario"])
	cw = [max(len(l), len(rel[l])) for l in labels]
	print("\n" + "scenario".ljust(w) + "  " + "  ".join(l.ljust(c) for l, c in zip(labels, cw)))
	print(" " * w + "  " + "  ".join(rel[l].ljust(c) for l, c in zip(labels, cw)))
	bad = 0
	for s in order:
	    cells = [res.get((l, s), "-") for l in labels]
	    bad += sum(c != "PASS" for c in cells)
	    print(s.ljust(w) + "  " + "  ".join(c.ljust(n) for c, n in zip(cells, cw)))
	sys.exit(1 if bad or not order else 0)
	EOF
}

main() {
	local labels=("$@") lab ko
	[ ${#labels[@]} -gt 0 ] || labels=(ubuntu-5.15 debian-6.12 host debug)
	[ -e /dev/kvm ] || die "/dev/kvm missing"
	mkdir -p "$C/logs"
	tools
	export PATH="$C/bin:$C/venv/bin:$C/xbin:$PATH"
	for lab in "${labels[@]}"; do
		kernel "$lab"
		log "$lab: module against $KDIR"
		ko=$(build_module "$lab" "$KDIR") || die "$lab: module build failed"
		log "$lab: booting $IMG"
		rm -f "$C/logs/$lab.log"
		boot "$lab" "$IMG" "$ko"
	done
	matrix "${labels[@]}"
}

# cec-monitor-all.sh sources this file for its functions
[[ ${BASH_SOURCE[0]} != "$0" ]] || main "$@"
