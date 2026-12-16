#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-2.0-or-later
#
# VM test of the port holder (docs/reports/serio-cec-design.md §10.2); see README.md.
#
#   tests/vm/run.sh [KERNEL...]      KERNEL: host debug debian-6.12 ubuntu-5.15 (default: all)
#
# Needs no root: QEMU, virtiofsd, busybox and bc come from pinned Arch packages, virtme-ng from
# PyPI into a venv, the distro kernels from their .debs, all under $VMTEST_CACHE. The debug
# kernel (mainline, virtme-ng's minimal config + debug.config) is built once. Each kernel boots
# twice with the host's root filesystem read-only (vng): holder_vm.py's main suite under vng's
# own init, its systemd suite with systemd as init. Both run build/nvidia-dp-cecd (make).
#
# Environment: VMTEST_CACHE (default ~/.cache/vmtest), VMTEST_DAEMON (default
# build/nvidia-dp-cecd), VMTEST_CYCLES (HPD bounces and freezes per kernel, default 25),
# VMTEST_ONLY (scenario names for holder_vm.py --only), VMTEST_SUITES (default "main systemd"),
# VMTEST_KEEP_SRC=1 keeps the debug kernel's source tree after building it.
set -euo pipefail

REPO=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)
VM=$REPO/tests/vm
C=${VMTEST_CACHE:-$HOME/.cache/vmtest}
DAEMON=${VMTEST_DAEMON:-$REPO/build/nvidia-dp-cecd}
CYCLES=${VMTEST_CYCLES:-25}
SUITES=${VMTEST_SUITES:-main systemd}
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
# libcec's cec-client for holder_vm.py's libcec scenario, unpacked on its own (not on QEMU's
# library path)
LIBCEC_PKG=l/libcec/libcec-8.1.7-1-x86_64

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

# Modules a distro kernel keeps in the cache: what vng's guest needs, the holder's serport and
# pulse8-cec (with cec), and drm_display_helper for dp-cec-fake (cec-monitor-all.sh). The rest
# of the module tree is deleted after unpacking.
KEEP_MODS=(cec serport pulse8-cec virtiofs 9p 9pnet_virtio overlay fuse virtio_pci virtio_mmio
	virtio_console virtio_blk virtio_net virtio_rng vmw_vsock_virtio_transport vsock unix i8042
	atkbd serio_raw crc32c_generic drm_display_helper)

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

libcec() {
	local f=$C/pkgs/libcec.pkg.tar.zst
	stamp_ok "$C/libcec/.stamp" "$LIBCEC_PKG" && return
	log "libcec: $LIBCEC_PKG from archive.archlinux.org"
	rm -rf "$C/libcec"
	mkdir -p "$C/pkgs" "$C/libcec"
	fetch "https://archive.archlinux.org/packages/$LIBCEC_PKG.pkg.tar.zst" "$f"
	bsdtar -xf "$f" -C "$C/libcec" --exclude '.[A-Z]*' usr/bin usr/lib
	rm -f "$f"
	echo "$LIBCEC_PKG" >"$C/libcec/.stamp"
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
	for m in cec serport pulse8-cec; do
		grep -q "^$m\.ko" "$keep" || die "no $m module in $rel"
	done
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
		for o in CEC_CORE=m USB_PULSE8_CEC=m PM_DEBUG=y DEBUG_KOBJECT_RELEASE=y KASAN=y PROVE_LOCKING=y; do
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

# LABEL -> IMG (kernel image), MODDIR (its module directory, empty for the host's) and KDIR (its
# module build tree, for cec-monitor-all.sh), fetching or building it first
# shellcheck disable=SC2034
kernel() {
	case $1 in
	ubuntu-5.15)
		distro "$1" "$UBUNTU" "$UBUNTU_REL" "${UBUNTU_DEBS[@]}"
		IMG=$C/k/$1/root/boot/vmlinuz-$UBUNTU_REL
		MODDIR=$C/k/$1/root/lib/modules/$UBUNTU_REL
		KDIR=$C/k/$1/root/usr/src/linux-headers-$UBUNTU_REL
		;;
	debian-6.12)
		distro "$1" "$DEBIAN" "$DEBIAN_REL" "${DEBIAN_DEBS[@]}"
		IMG=$C/k/$1/root/boot/vmlinuz-$DEBIAN_REL
		MODDIR=$C/k/$1/root/lib/modules/$DEBIAN_REL
		KDIR=$C/k/$1/root/usr/src/linux-headers-$DEBIAN_REL
		;;
	host)
		IMG=/usr/lib/modules/$(uname -r)/vmlinuz
		MODDIR=
		KDIR=/usr/lib/modules/$(uname -r)/build
		[ -r "$IMG" ] || die "host: no readable $IMG"
		;;
	debug)
		debug_kernel
		IMG=$C/kdebug/root/boot/vmlinuz-$DEBUG_REL
		MODDIR=$C/kdebug/root/lib/modules/$DEBUG_REL
		KDIR=$C/kdebug/build
		;;
	*) die "unknown kernel $1 (ubuntu-5.15 debian-6.12 host debug)" ;;
	esac
}

# Boots IMAGE with vng and runs CMD in the guest; the guest's output goes to LOG, and its
# VMTEST, kmsg, info and journal lines to stderr. SYSTEMD=1: systemd as init (vng --systemd).
vm() { # LOG IMAGE CMD
	local extra=()
	[ "${SYSTEMD:-0}" = 1 ] && extra=(--systemd)
	# a scratch cwd: vng shares the cwd with the guest. vng's default 1 GiB of memory:
	# with --memory 2G the CachyOS 7.3 kernel hangs in ACPI init under this QEMU.
	rm -f "$1"
	(cd "$C/logs" && timeout 2400 vng -r "$2" --cpus 2 "${extra[@]}" --exec "$3") 2>&1 |
		tee "$1" | grep --line-buffered -E '^VMTEST|^    (kmsg|info|holder|journal)' >&2 || true
}

boot() { # LABEL SUITE IMAGE
	local cmd="python3 $VM/holder_vm.py --daemon $DAEMON --label $1 --suite $2 --cycles $CYCLES"
	cmd+=" --libcec $C/libcec"
	[ -n "$MODDIR" ] && cmd+=" --moddir $MODDIR"
	[ -n "${VMTEST_ONLY:-}" ] && cmd+=" --only $VMTEST_ONLY"
	SYSTEMD=$([ "$2" = systemd ] && echo 1 || echo 0) vm "$C/logs/$1.$2.log" "$3" "$cmd"
}

# One column per label, from every log $C/logs/LABEL.*.log; each log must have its VMTEST-END.
matrix() {
	python3 - "$C/logs" "$@" <<-'EOF'
	import glob, re, sys
	logdir, labels = sys.argv[1], sys.argv[2:]
	res, order, rel = {}, [], {}
	for lab in labels:
	    rel[lab] = "?"
	    logs = sorted(glob.glob(f"{glob.escape(logdir)}/{glob.escape(lab)}.*.log")) or [None]
	    for log in logs:
	        text = open(log, errors="replace").read() if log else ""
	        m = re.search(rf"^VMTEST-START {re.escape(lab)} (\S+)", text, re.M)
	        if m:
	            rel[lab] = m.group(1)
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
	local labels=("$@") lab suite
	[ ${#labels[@]} -gt 0 ] || labels=(host debug debian-6.12 ubuntu-5.15)
	[ -e /dev/kvm ] || die "/dev/kvm missing"
	[ -x "$DAEMON" ] || die "no $DAEMON (make)"
	mkdir -p "$C/logs"
	tools
	libcec
	export PATH="$C/bin:$C/venv/bin:$C/xbin:$PATH"
	for lab in "${labels[@]}"; do
		kernel "$lab"
		rm -f "$C/logs/$lab".*.log
		for suite in $SUITES; do
			log "$lab: $suite suite, booting $IMG"
			boot "$lab" "$suite" "$IMG"
		done
	done
	matrix "${labels[@]}"
}

# cec-monitor-all.sh sources this file for its functions
[[ ${BASH_SOURCE[0]} != "$0" ]] || main "$@"
