#!/bin/sh
# SPDX-License-Identifier: MIT
#
# Usage: tools/kernel-rustc.sh KDIR
#
# Prints the path of a rustc that is the identical build the kernel in KDIR
# (its headers, with .config) was built with: the kernel's Rust metadata only
# loads with that exact build (tracker F18, AGENTS.md rule 7).
#
#  - If the system rustc reports exactly CONFIG_RUSTC_VERSION_TEXT, prints it.
#  - For "(Arch Linux rust 1:X-N)" kernels, downloads the matching rust package
#    (and, unless the system has the same LLVM, the llvm-libs package it was
#    built against) from archive.archlinux.org, extracts it without installing
#    into ${XDG_CACHE_HOME:-~/.cache}/nvidia-dp-cec/toolchains/X-N and prints
#    a wrapper there that sets LD_LIBRARY_PATH. The downloads are checked
#    against pacman's keyring when gpg and /etc/pacman.d/gnupg exist.
#  - Fails otherwise.
#
# Each run deletes the cached toolchains that no kernel in /usr/lib/modules
# was built with, except the two used last (the previous SteamOS kernel's,
# whose headers live elsewhere).
#
# Needs: POSIX sh, curl, zstd, tar; gpg to check signatures. Messages go to
# stderr; stdout is the path.

set -eu

ARCHIVE=https://archive.archlinux.org/packages
ARCH=x86_64
KEYRING=/etc/pacman.d/gnupg

die() {
	printf 'kernel-rustc: %s\n' "$*" >&2
	exit 1
}

say() {
	printf 'kernel-rustc: %s\n' "$*" >&2
}

[ $# -eq 1 ] || die "usage: $0 KDIR"
kdir=$1
config=$kdir/.config
[ -r "$config" ] || die "$config not found (KDIR must be a configured kernel build or header tree)"

# value of a CONFIG_ string or integer option, quotes removed
config_value() {
	sed -n "s/^$1=\"\{0,1\}\([^\"]*\)\"\{0,1\}\$/\1/p" "$config"
}

want_text=$(config_value CONFIG_RUSTC_VERSION_TEXT)
want_llvm=$(config_value CONFIG_RUSTC_LLVM_VERSION)
[ -n "$want_text" ] || die "$config has no CONFIG_RUSTC_VERSION_TEXT: the kernel was built without Rust support (CONFIG_RUST)"

# as the kernel Makefile computes RUSTC_VERSION_TEXT ('#' removed)
version_text() {
	"$1" --version 2>/dev/null | tr -d '#'
}

# as scripts/rustc-llvm-version.sh computes CONFIG_RUSTC_LLVM_VERSION
llvm_version() {
	"$1" --version --verbose 2>/dev/null |
		sed -n 's/^LLVM version: \([0-9]*\)\.\([0-9]*\)\.\([0-9]*\).*/\1 \2 \3/p' |
		{ read -r a b c && echo $((10000 * a + 100 * b + c)); }
}

# "rustc 1.100.1 (20ddd0171 2026-11-25) (Arch Linux rust 1:1.100.1-1)" -> 1:1.100.1-1
arch_pkgver() {
	printf '%s\n' "$1" | sed -n 's/^rustc .* (Arch Linux rust \([0-9][0-9.:]*-[0-9][0-9.]*\))$/\1/p'
}

# prune CACHE [VER]: delete the toolchains in CACHE that no kernel in
# /usr/lib/modules needs, except VER and the two used last (tracker K5)
prune() {
	keep=" ${2-} "
	for c in /usr/lib/modules/*/build/.config; do
		[ -r "$c" ] || continue
		v=$(arch_pkgver "$(sed -n 's/^CONFIG_RUSTC_VERSION_TEXT="\(.*\)"$/\1/p' "$c")")
		[ -z "$v" ] || keep="$keep${v#*:} "
	done
	n=0
	# newest first: every run rewrites its toolchain's wrapper. The names are
	# toolchain versions, so ls output is safe to read.
	# shellcheck disable=SC2012
	ls -1t "$1" | while IFS= read -r name; do
		[ -d "$1/$name" ] || continue
		n=$((n + 1))
		case $keep in *" $name "*) continue ;; esac
		[ "$n" -gt 2 ] || continue
		say "removing $1/$name (no installed kernel uses it)"
		rm -rf "${1:?}/$name"
	done
}

cache=${XDG_CACHE_HOME:-${HOME:-}/.cache}/nvidia-dp-cec/toolchains

if sys=$(command -v rustc) && [ "$(version_text "$sys")" = "$want_text" ]; then
	[ ! -d "$cache" ] || prune "$cache"
	printf '%s\n' "$sys"
	exit 0
fi

pkgver=$(arch_pkgver "$want_text")
[ -n "$pkgver" ] || die "the kernel in $kdir was built with '$want_text';
  only Arch Linux rustc builds can be fetched automatically. Install that exact
  rustc build and pass its path as RUSTC=... (the kernel's Rust metadata does not
  load with any other build, not even the same upstream version)."
[ "$(uname -m)" = "$ARCH" ] || die "archive.archlinux.org only has $ARCH packages (this host: $(uname -m))"
for tool in curl zstd tar; do
	command -v "$tool" >/dev/null || die "$tool is required to fetch the kernel's rustc"
done

ver=${pkgver#*:}
[ -n "${XDG_CACHE_HOME:-}" ] || : "${HOME:?neither XDG_CACHE_HOME nor HOME is set}"
dir=$cache/$ver
case $dir in
*[!A-Za-z0-9/._+-]*) die "unsupported characters in toolchain path '$dir' (set XDG_CACHE_HOME)" ;;
esac

# verify PKG SIG FILE: check the package's signature with pacman's keyring
# (tracker K4b). Without gpg, the keyring or the signing key it only warns:
# archived packages can be signed by packager keys that have since left the
# keyring. A bad signature or a revoked key fails.
verify() {
	if ! command -v gpg >/dev/null || [ ! -r "$KEYRING/trustdb.gpg" ]; then
		say "warning: $3 not verified: needs gpg and pacman's keyring ($KEYRING)"
		return 0
	fi
	status=$(gpg --homedir "$KEYRING" --batch --no-auto-check-trustdb --lock-never \
		--no-permission-warning --status-fd 1 --verify "$2" "$1" 2>/dev/null) || true
	key=$(printf '%s\n' "$status" | sed -n 's/^\[GNUPG:\] VALIDSIG .* \([0-9A-F]*\)$/\1/p')
	case $status in
	*"[GNUPG:] REVKEYSIG "*) return 1 ;;
	*"[GNUPG:] VALIDSIG "*"[GNUPG:] TRUST_FULLY "* | *"[GNUPG:] VALIDSIG "*"[GNUPG:] TRUST_ULTIMATE "*)
		say "signature good (key $key, trusted by pacman's keyring)" ;;
	*"[GNUPG:] VALIDSIG "*)
		say "warning: $3 is signed by key $key, which pacman's keyring does not trust (a retired packager key?)" ;;
	*"[GNUPG:] NO_PUBKEY "*)
		say "warning: $3 not verified: its signing key is not in pacman's keyring ($(printf '%s\n' "$status" | sed -n 's/^\[GNUPG:\] NO_PUBKEY //p'))" ;;
	*) return 1 ;;
	esac
}

# fetch NAME FILE DEST MEMBERS...: download $ARCHIVE/<n>/NAME/FILE, check its
# signature and extract MEMBERS into DEST, atomically (DEST appears complete
# or not at all)
fetch() {
	name=$1 file=$2 dest=$3
	shift 3
	[ -d "$dest" ] && return 0
	first=$(printf %.1s "$name")
	url=$ARCHIVE/$first/$name/$(printf '%s' "$file" | sed 's/:/%3A/g')
	tmp=$(mktemp -d "$dir/.tmp.XXXXXX")
	say "fetching $url"
	if ! curl -fL --retry 3 --proto '=https' -sS -o "$tmp/pkg.tar.zst" "$url"; then
		rm -rf "$tmp"
		die "download failed: $url"
	fi
	if ! curl -fL --retry 3 --proto '=https' -sS -o "$tmp/pkg.tar.zst.sig" "$url.sig"; then
		say "warning: $file not verified: no signature at $url.sig"
	elif ! verify "$tmp/pkg.tar.zst" "$tmp/pkg.tar.zst.sig" "$file"; then
		rm -rf "$tmp"
		die "bad signature on $url (or a revoked key); not using it"
	fi
	mkdir "$tmp/root"
	if ! zstd -dcq "$tmp/pkg.tar.zst" | tar -xf - -C "$tmp/root" "$@"; then
		rm -rf "$tmp"
		die "extracting $file failed"
	fi
	# a concurrent run may have finished first; keep its copy
	[ -d "$dest" ] || mv "$tmp/root" "$dest"
	rm -rf "$tmp"
}

mkdir -p "$dir"
fetch rust "rust-$pkgver-$ARCH.pkg.tar.zst" "$dir/rust" .BUILDINFO usr/bin/rustc usr/lib
rustc=$dir/rust/usr/bin/rustc
libpath=$dir/rust/usr/lib

# The package links the system libLLVM; use the exact llvm-libs it was built
# against (.BUILDINFO) unless the system has the same LLVM release.
llvmver=$(sed -n "s/^installed = llvm-libs-\(.*\)-$ARCH\$/\1/p" "$dir/rust/.BUILDINFO")
[ -n "$llvmver" ] || die "$dir/rust/.BUILDINFO does not name the llvm-libs build"
llvm_canon=$(printf '%s\n' "${llvmver%-*}" | { IFS=. read -r a b c && echo $((10000 * a + 100 * b + c)); })
[ -z "$want_llvm" ] || [ "$llvm_canon" = "$want_llvm" ] ||
	die "rust $pkgver was built against llvm-libs $llvmver, but the kernel says LLVM $want_llvm"
sysllvm=$(pacman -Q llvm-libs 2>/dev/null | sed -n 's/^llvm-libs \(.*\)-[^-]*$/\1/p')
if [ "$sysllvm" != "${llvmver%-*}" ] || [ -d "$dir/llvm" ]; then
	fetch llvm-libs "llvm-libs-$llvmver-$ARCH.pkg.tar.zst" "$dir/llvm" usr/lib
	libpath=$libpath:$dir/llvm/usr/lib
fi

wrapper=$dir/rustc
tmp=$(mktemp "$dir/.rustc.XXXXXX")
cat >"$tmp" <<EOF
#!/bin/sh
# rustc $pkgver from the Arch Linux Archive, for kernels built with it
# (generated by nvidia-dp-cec tools/kernel-rustc.sh)
LD_LIBRARY_PATH=$libpath\${LD_LIBRARY_PATH:+:\$LD_LIBRARY_PATH}
export LD_LIBRARY_PATH
exec $rustc "\$@"
EOF
chmod 755 "$tmp"
mv -f "$tmp" "$wrapper"
prune "$cache" "$ver"

got=$(version_text "$wrapper")
[ "$got" = "$want_text" ] || die "$wrapper reports '$got', expected '$want_text'"
got=$(llvm_version "$wrapper") || got=none
[ -z "$want_llvm" ] || [ "$got" = "$want_llvm" ] ||
	die "$wrapper uses LLVM $got, the kernel expects $want_llvm"
printf '%s\n' "$wrapper"
