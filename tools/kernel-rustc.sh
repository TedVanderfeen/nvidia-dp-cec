#!/bin/sh
# SPDX-License-Identifier: MIT
#
# Usage: tools/kernel-rustc.sh KDIR
#
# Prints the path of a rustc that is the identical build the kernel in KDIR
# (its headers, with .config) was built with: the kernel's Rust metadata only
# loads with that exact build (tracker F18, AGENTS.md rule 7). Whatever it
# finds or fetches must report exactly CONFIG_RUSTC_VERSION_TEXT.
#
#  - The system rustc, or a versioned rustc-X.Y (Ubuntu's rustc-1.93 and
#    the like), if it reports exactly that text: prints it.
#  - Otherwise it fetches the kernel's toolchain and extracts it, without
#    installing anything, into
#    ${XDG_CACHE_HOME:-~/.cache}/nvidia-dp-cec/toolchains/<version>, and
#    prints a wrapper there that sets LD_LIBRARY_PATH:
#    - "(Arch Linux rust 1:X-N)": the matching rust package and, unless the
#      system has the same LLVM, the llvm-libs package it was built against,
#      from pacman's package cache or archive.archlinux.org; signatures are
#      checked against pacman's keyring (/etc/pacman.d/gnupg).
#    - "(Fedora X-N.fcNN)": the rust package and, unless the system has it,
#      the llvm-libs of the kernel's LLVM release (CONFIG_RUSTC_LLVM_VERSION),
#      from Fedora's Koji; the RPM signatures are checked against the
#      release's key in /etc/pki/rpm-gpg.
#    - Any other text, on hosts whose apt offers rustc-X.Y of that release
#      (Ubuntu): rustc-X.Y, libstd-rust-X.Y and, unless the system has that
#      LLVM release, libllvmN, with apt-get download, which checks them
#      against apt's signed package lists.
#    Without gpg or the keyring a signature check only warns, as does a
#    signing key missing from the keyring (archived packages can be signed by
#    packager keys that have since left it) or one it does not trust. A bad
#    signature, a revoked key or a key that had expired when it signed fails.
#  - Fails otherwise.
#
# Each run deletes the cached toolchains that no kernel in /usr/lib/modules
# was built with, except the two used last (the previous SteamOS kernel's,
# whose headers live elsewhere).
#
# Needs: POSIX sh. Arch packages: curl, zstd, tar. Fedora packages: curl,
# od, dd, sha256sum, and bsdtar, or cpio with zstd. Ubuntu: apt-get,
# apt-cache, dpkg-deb. gpg (and gpgv for Fedora) to check signatures.
# Messages go to stderr; stdout is the path.

set -eu

ARCHIVE=https://archive.archlinux.org/packages
ARCH=x86_64
KEYRING=/etc/pacman.d/gnupg
PACMAN_CONF=/etc/pacman.conf
KOJI=https://kojipkgs.fedoraproject.org/packages
RPM_KEYS=/etc/pki/rpm-gpg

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

# "rustc 1.100.0 (0ef1bc386 2026-11-09) (Fedora 1.100.0-1.fc45)" -> 1.100.0-1.fc45
fedora_nvr() {
	printf '%s\n' "$1" | sed -n 's/^rustc .* (Fedora \([0-9][0-9.]*-[0-9][0-9.]*\.fc[0-9][0-9]*\))$/\1/p'
}

# toolchain_name TEXT: the cache directory name of the toolchain for TEXT:
# the Arch or Fedora package version, else release-commit
# ("rustc 1.93.1 (01f6ddf75 2026-02-11) (built from a source tarball)" ->
# 1.93.1-01f6ddf75)
toolchain_name() {
	n=$(arch_pkgver "$1")
	[ -z "$n" ] || {
		printf '%s\n' "${n#*:}"
		return
	}
	n=$(fedora_nvr "$1")
	[ -z "$n" ] || {
		printf '%s\n' "$n"
		return
	}
	printf '%s\n' "$1" | sed -n 's/^rustc \([0-9][0-9.]*\) (\([0-9a-f][0-9a-f]*\) .*/\1-\2/p'
}

# prune CACHE [NAME]: delete the toolchains in CACHE that no kernel in
# /usr/lib/modules needs, except NAME and the two used last (tracker K5)
prune() {
	keep=" ${2-} "
	for c in /usr/lib/modules/*/build/.config; do
		[ -r "$c" ] || continue
		v=$(toolchain_name "$(sed -n 's/^CONFIG_RUSTC_VERSION_TEXT="\(.*\)"$/\1/p' "$c")")
		[ -z "$v" ] || keep="$keep$v "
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

# The system rustc, or Ubuntu's versioned rustc-X.Y of the kernel's release
minor=$(printf '%s\n' "$want_text" | sed -n 's/^rustc \([0-9]*\.[0-9]*\)\.[0-9].*/\1/p')
for cand in rustc ${minor:+"rustc-$minor"}; do
	sys=$(command -v "$cand") || continue
	[ "$(version_text "$sys")" = "$want_text" ] || continue
	[ ! -d "$cache" ] || prune "$cache"
	printf '%s\n' "$sys"
	exit 0
done

name=$(toolchain_name "$want_text")
[ -n "$name" ] || die "cannot parse the kernel's rustc version text '$want_text'"
[ -n "${XDG_CACHE_HOME:-}" ] || : "${HOME:?neither XDG_CACHE_HOME nor HOME is set}"
dir=$cache/$name
case $dir in
*[!A-Za-z0-9/._+-]*) die "unsupported characters in toolchain path '$dir' (set XDG_CACHE_HOME)" ;;
esac

need() {
	for tool in "$@"; do
		command -v "$tool" >/dev/null || die "$tool is required to fetch the kernel's rustc"
	done
}

download() {
	curl -fL --retry 3 --proto '=https' -sS -o "$2" "$1"
}

# place TMP DEST: move the extracted TMP/root to DEST and delete TMP. A
# concurrent run may have finished first; then its copy stays.
place() {
	[ -d "$2" ] || mv "$1/root" "$2"
	rm -rf "$1"
}

# judge STATUS FILE KEYRING TRUST: the verdict on gpg's status lines STATUS
# for FILE's signature, checked against KEYRING (its name, for messages).
# TRUST=web: only keys gpg reports as trusted count (pacman's keyring, where
# the master keys certify the packager keys); TRUST=all: every key in the
# keyring counts (gpgv). Returns 1 for a bad signature, a revoked key or a
# key that had expired when it signed; warns for a missing or untrusted key.
judge() {
	key=$(printf '%s\n' "$1" | sed -n 's/^\[GNUPG:\] VALIDSIG .* \([0-9A-F]*\)$/\1/p')
	case $1 in
	*"[GNUPG:] REVKEYSIG "*) return 1 ;;
	*"[GNUPG:] EXPKEYSIG "*"[GNUPG:] VALIDSIG "*)
		made=$(printf '%s\n' "$1" | sed -n 's/^\[GNUPG:\] VALIDSIG [0-9A-F]* [^ ]* \([0-9]*\) .*/\1/p')
		expired=$(printf '%s\n' "$1" | sed -n 's/^\[GNUPG:\] KEYEXPIRED \([0-9]*\).*/\1/p' | sort -n | head -n 1)
		[ -n "$made" ] && [ -n "$expired" ] && [ "$made" -lt "$expired" ] || return 1
		say "signature good (key $key in $3; the key has expired since it signed $2)"
		;;
	*"[GNUPG:] VALIDSIG "*"[GNUPG:] TRUST_FULLY "* | *"[GNUPG:] VALIDSIG "*"[GNUPG:] TRUST_ULTIMATE "*)
		say "signature good (key $key, trusted by $3)"
		;;
	*"[GNUPG:] VALIDSIG "*)
		if [ "$4" = all ]; then
			say "signature good (key $key, in $3)"
		else
			say "warning: $2 is signed by key $key, which $3 does not trust (a retired packager key?)"
		fi
		;;
	*"[GNUPG:] NO_PUBKEY "*)
		say "warning: $2 not verified: its signing key is not in $3 ($(printf '%s\n' "$1" | sed -n 's/^\[GNUPG:\] NO_PUBKEY //p'))"
		;;
	*) return 1 ;;
	esac
}

# --- Arch Linux ----------------------------------------------------------------

# pacman_cached FILE: FILE in pacman's package cache (pacman.conf CacheDir,
# default /var/cache/pacman/pkg), if it is there (tracker K4a)
pacman_cached() {
	dirs=$(sed -n 's/^[[:space:]]*CacheDir[[:space:]]*=[[:space:]]*//p' "$PACMAN_CONF" 2>/dev/null) || dirs=
	# CacheDir takes several paths, separated by spaces
	# shellcheck disable=SC2086
	for d in ${dirs:-/var/cache/pacman/pkg}; do
		if [ -r "${d%/}/$1" ]; then
			printf '%s\n' "${d%/}/$1"
			return 0
		fi
	done
	return 1
}

# verify_pacman PKG SIG FILE: check the package's signature with pacman's
# keyring (tracker K4b)
verify_pacman() {
	if ! command -v gpg >/dev/null || [ ! -r "$KEYRING/trustdb.gpg" ]; then
		say "warning: $3 not verified: needs gpg and pacman's keyring ($KEYRING)"
		return 0
	fi
	judge "$(gpg --homedir "$KEYRING" --batch --no-auto-check-trustdb --lock-never \
		--no-permission-warning --status-fd 1 --verify "$2" "$1" 2>/dev/null)" \
		"$3" "pacman's keyring" web
}

# fetch_arch NAME FILE DEST MEMBERS...: extract MEMBERS of the package FILE,
# from pacman's cache or $ARCHIVE/<n>/NAME/, into DEST, atomically (DEST
# appears complete or not at all), after checking its signature
fetch_arch() {
	file=$2 dest=$3
	url=$ARCHIVE/$(printf %.1s "$1")/$1/$(printf '%s' "$file" | sed 's/:/%3A/g')
	shift 3
	[ -d "$dest" ] && return 0
	tmp=$(mktemp -d "$dir/.tmp.XXXXXX")
	if pkg=$(pacman_cached "$file"); then
		say "using $pkg"
		sig=$pkg.sig
		if [ ! -r "$sig" ]; then
			sig=$tmp/pkg.sig
			download "$url.sig" "$sig" || sig=
		fi
	else
		pkg=$tmp/pkg.tar.zst sig=$tmp/pkg.tar.zst.sig
		say "fetching $url"
		if ! download "$url" "$pkg"; then
			rm -rf "$tmp"
			die "download failed: $url"
		fi
		download "$url.sig" "$sig" || sig=
	fi
	if [ -z "$sig" ]; then
		say "warning: $file not verified: no signature in pacman's cache or at $url.sig"
	elif ! verify_pacman "$pkg" "$sig" "$file"; then
		rm -rf "$tmp"
		die "bad signature on $pkg (or a revoked or expired key); not using it"
	fi
	mkdir "$tmp/root"
	if ! zstd -dcq <"$pkg" | tar -xf - -C "$tmp/root" "$@"; then
		rm -rf "$tmp"
		die "extracting $file failed"
	fi
	place "$tmp" "$dest"
}

arch_toolchain() {
	[ "$(uname -m)" = "$ARCH" ] || die "archive.archlinux.org only has $ARCH packages (this host: $(uname -m))"
	need curl zstd tar
	fetch_arch rust "rust-$pkgver-$ARCH.pkg.tar.zst" "$dir/rust" .BUILDINFO usr/bin/rustc usr/lib
	rustc=$dir/rust/usr/bin/rustc
	libpath=$dir/rust/usr/lib
	origin="rust $pkgver from the Arch Linux Archive"

	# The package links the system libLLVM; use the exact llvm-libs it was
	# built against (.BUILDINFO) unless the system has the same LLVM release.
	llvmver=$(sed -n "s/^installed = llvm-libs-\(.*\)-$ARCH\$/\1/p" "$dir/rust/.BUILDINFO")
	[ -n "$llvmver" ] || die "$dir/rust/.BUILDINFO does not name the llvm-libs build"
	llvm_canon=$(printf '%s\n' "${llvmver%-*}" | { IFS=. read -r a b c && echo $((10000 * a + 100 * b + c)); })
	[ -z "$want_llvm" ] || [ "$llvm_canon" = "$want_llvm" ] ||
		die "rust $pkgver was built against llvm-libs $llvmver, but the kernel says LLVM $want_llvm"
	sysllvm=$(pacman -Q llvm-libs 2>/dev/null | sed -n 's/^llvm-libs \(.*\)-[^-]*$/\1/p')
	if [ "$sysllvm" != "${llvmver%-*}" ] || [ -d "$dir/llvm" ]; then
		fetch_arch llvm-libs "llvm-libs-$llvmver-$ARCH.pkg.tar.zst" "$dir/llvm" usr/lib
		libpath=$libpath:$dir/llvm/usr/lib
	fi
}

# --- Fedora --------------------------------------------------------------------

# u32 FILE OFFSET: the big-endian 32-bit number at OFFSET
u32() {
	od -An -v -tu1 -j "$2" -N4 "$1" | { read -r a b c d && echo $((((a * 256 + b) * 256 + c) * 256 + d)); }
}

# rpm_tag FILE HDR TAG: "TYPE OFFSET COUNT" of TAG in the RPM header at HDR
rpm_tag() {
	od -An -v -tu1 -j $(($2 + 16)) -N $((16 * $(u32 "$1" $(($2 + 8))))) "$1" | awk -v t="$3" '
		{ for (i = 1; i <= NF; i++) b[n++] = $i }
		END {
			for (e = 0; e < n; e += 16) {
				for (f = 0; f < 4; f++) {
					v[f] = 0
					for (j = 0; j < 4; j++) v[f] = v[f] * 256 + b[e + 4 * f + j]
				}
				if (v[0] == t) { print v[1], v[2], v[3]; exit }
			}
		}'
}

# rpm_string FILE OFFSET: the NUL-terminated string at OFFSET (up to 128 bytes)
rpm_string() {
	dd if="$1" bs=1 skip="$2" count=128 2>/dev/null | tr '\0' '\n' | sed -n 1p
}

# rpm_layout FILE: the RPM's header offsets. Sets sig_hdr, sig_store,
# hdr, hdr_len, hdr_store and payload (byte offsets).
rpm_layout() {
	[ "$(od -An -tx1 -N4 "$1" | tr -d ' ')" = edabeedb ] || return 1
	sig_hdr=96
	[ "$(od -An -tx1 -j $sig_hdr -N3 "$1" | tr -d ' ')" = 8eade8 ] || return 1
	sig_store=$((sig_hdr + 16 + 16 * $(u32 "$1" $((sig_hdr + 8)))))
	hdr=$(((sig_store + $(u32 "$1" $((sig_hdr + 12))) + 7) / 8 * 8))
	[ "$(od -An -tx1 -j "$hdr" -N3 "$1" | tr -d ' ')" = 8eade8 ] || return 1
	hdr_store=$((hdr + 16 + 16 * $(u32 "$1" $((hdr + 8)))))
	hdr_len=$((hdr_store - hdr + $(u32 "$1" $((hdr + 12)))))
	payload=$((hdr + hdr_len))
}

# verify_rpm RPM KEYFILE FILE TMP: check the RPM's header signature
# (RSAHEADER) with gpgv against KEYFILE, and its payload against the
# header's SHA-256 payload digest, as rpmkeys --checksig does
verify_rpm() {
	gpg --homedir "$4" --batch --dearmor -o "$4/key.gpg" "$2" 2>/dev/null || return 1
	# RSAHEADER: an OpenPGP signature (BIN, COUNT bytes) over the main header
	rsaheader=$(rpm_tag "$1" "$sig_hdr" 268)
	[ -n "$rsaheader" ] || return 1
	dd if="$1" bs=1 skip=$((sig_store + $(echo "$rsaheader" | cut -d' ' -f2))) \
		count="$(echo "$rsaheader" | cut -d' ' -f3)" of="$4/hdr.sig" 2>/dev/null
	dd if="$1" bs=1 skip="$hdr" count="$hdr_len" of="$4/hdr.bin" 2>/dev/null
	judge "$(gpgv --keyring "$4/key.gpg" --status-fd 1 "$4/hdr.sig" "$4/hdr.bin" 2>/dev/null)" \
		"$3" "$2" all || return 1
	# PAYLOADDIGEST (5092), PAYLOADDIGESTALGO (5093) 8 = SHA-256
	algo=$(rpm_tag "$1" "$hdr" 5093)
	[ -n "$algo" ] && [ "$(u32 "$1" $((hdr_store + $(echo "$algo" | cut -d' ' -f2))))" = 8 ] || return 1
	digest=$(rpm_tag "$1" "$hdr" 5092)
	[ -n "$digest" ] || return 1
	digest=$(rpm_string "$1" $((hdr_store + $(echo "$digest" | cut -d' ' -f2))))
	[ "$(tail -c +$((payload + 1)) "$1" | sha256sum | cut -d' ' -f1)" = "$digest" ]
}

# fetch_rpm NAME VERSION RELEASE RPM DEST MEMBERS...: extract MEMBERS of RPM
# from Koji's build NAME-VERSION-RELEASE into DEST, atomically, after
# checking its signature. Koji's signed copies live under data/signed/<key>.
fetch_rpm() {
	file=$4 dest=$5
	base=$KOJI/$1/$2/$3
	keyfile=$RPM_KEYS/RPM-GPG-KEY-fedora-${3##*.fc}-primary
	shift 5
	[ -d "$dest" ] && return 0
	tmp=$(mktemp -d "$dir/.tmp.XXXXXX")
	keyid=
	if command -v gpg >/dev/null && command -v gpgv >/dev/null && [ -r "$keyfile" ]; then
		keyid=$(gpg --homedir "$tmp" --batch --with-colons --show-keys "$keyfile" 2>/dev/null |
			awk -F: '$1 == "fpr" { print tolower(substr($10, length($10) - 7)); exit }')
	fi
	# the copy signed with that key, else any signed copy
	keys=$(curl -fL --retry 3 --proto '=https' -sS "$base/data/signed/" 2>/dev/null |
		sed -n 's/.*href="\([0-9a-f]\{8\}\)\/".*/\1/p') || keys=
	if [ -z "$keyid" ] || ! printf '%s\n' "$keys" | grep -qx "$keyid"; then
		keyid=$(printf '%s\n' "$keys" | sed -n 1p)
	fi
	url=$base/${keyid:+data/signed/$keyid/}$rpm_arch/$file
	say "fetching $url"
	if ! download "$url" "$tmp/pkg.rpm"; then
		rm -rf "$tmp"
		die "download failed: $url"
	fi
	if ! rpm_layout "$tmp/pkg.rpm"; then
		rm -rf "$tmp"
		die "$url is not an RPM package"
	fi
	if [ -z "$keyid" ]; then
		say "warning: $file not verified: Koji has no signed copy"
	elif ! command -v gpg >/dev/null || ! command -v gpgv >/dev/null || [ ! -r "$keyfile" ]; then
		say "warning: $file not verified: needs gpg, gpgv and Fedora's key $keyfile"
	elif ! verify_rpm "$tmp/pkg.rpm" "$keyfile" "$file" "$tmp"; then
		rm -rf "$tmp"
		die "bad signature or payload digest on $url (or a revoked or expired key); not using it"
	fi
	mkdir "$tmp/root"
	if command -v bsdtar >/dev/null; then
		bsdtar -xf "$tmp/pkg.rpm" -C "$tmp/root" "$@" || {
			rm -rf "$tmp"
			die "extracting $file failed"
		}
	else
		case $(rpm_string "$tmp/pkg.rpm" $((hdr_store + $(rpm_tag "$tmp/pkg.rpm" "$hdr" 1125 | cut -d' ' -f2)))) in
		zstd) decompress="zstd -dcq" ;;
		xz) decompress="xz -dc" ;;
		*) die "$file: unsupported payload compression (install bsdtar)" ;;
		esac
		tail -c +$((payload + 1)) "$tmp/pkg.rpm" | $decompress |
			(cd "$tmp/root" && cpio -idm --quiet "$@") || {
			rm -rf "$tmp"
			die "extracting $file failed"
		}
	fi
	place "$tmp" "$dest"
}

fedora_toolchain() {
	need curl od dd sha256sum
	command -v bsdtar >/dev/null || need cpio zstd
	[ -n "$want_llvm" ] || die "$config has no CONFIG_RUSTC_LLVM_VERSION"
	rpm_arch=$(uname -m)
	fetch_rpm rust "${nvr%%-*}" "${nvr#*-}" "rust-$nvr.$rpm_arch.rpm" "$dir/rust" \
		./usr/bin/rustc './usr/lib64/librustc_driver-*'
	rustc=$dir/rust/usr/bin/rustc
	libpath=$dir/rust/usr/lib64
	origin="rust-$nvr from Fedora's Koji"

	# librustc_driver links libLLVM.so.X.Y, and rustc reports the LLVM it
	# loads: use the kernel's LLVM release, the newest Koji build of it for
	# the same Fedora release, unless the system has it
	llvm=$((want_llvm / 10000)).$((want_llvm / 100 % 100)).$((want_llvm % 100))
	sysllvm=$(rpm -q --qf '%{VERSION}\n' llvm-libs 2>/dev/null) || sysllvm=
	if [ "$sysllvm" != "$llvm" ] || [ -d "$dir/llvm" ]; then
		dist=${nvr##*.}
		llvm_release=$(curl -fL --retry 3 --proto '=https' -sS "$KOJI/llvm/$llvm/" 2>/dev/null |
			sed -n "s/.*href=\"\([0-9][0-9.]*\.$dist\)\/\".*/\1/p" | sort -n | tail -n 1) || llvm_release=
		[ -n "$llvm_release" ] || [ -d "$dir/llvm" ] ||
			die "no $dist build of LLVM $llvm at $KOJI/llvm/$llvm/ (the kernel's CONFIG_RUSTC_LLVM_VERSION=$want_llvm)"
		fetch_rpm llvm "$llvm" "$llvm_release" "llvm-libs-$llvm-$llvm_release.$rpm_arch.rpm" \
			"$dir/llvm" './usr/lib64/libLLVM.so.*'
		libpath=$libpath:$dir/llvm/usr/lib64
	fi
}

# --- apt (Ubuntu) ----------------------------------------------------------------

# apt_version PKG RELEASE: the newest version apt offers of PKG whose upstream
# version is RELEASE (1:21.1.8-6ubuntu1 and 21.1.8+dfsg-1 are 21.1.8)
apt_version() {
	apt-cache madison "$1" 2>/dev/null | awk -F'|' -v r="$2" '{
		v = $2; gsub(/ /, "", v); u = v
		sub(/^[0-9]+:/, "", u); sub(/[-+~].*/, "", u)
		if (u == r) { print v; exit }
	}'
}

# upstream VERSION: a Debian version without epoch and revision
upstream() {
	printf '%s\n' "$1" | sed 's/^[0-9]*://; s/[-+~].*//'
}

# fetch_deb DEST PKG=VERSION...: download the packages with apt-get (which
# checks them against apt's signed package lists) and extract them into DEST,
# atomically
fetch_deb() {
	dest=$1
	shift
	[ -d "$dest" ] && return 0
	tmp=$(mktemp -d "$dir/.tmp.XXXXXX")
	say "fetching $* (apt-get download)"
	if ! (cd "$tmp" && apt-get download -qq "$@" >&2); then
		rm -rf "$tmp"
		die "apt-get download $* failed"
	fi
	mkdir "$tmp/root"
	for f in "$tmp"/*.deb; do
		dpkg-deb -x "$f" "$tmp/root" || {
			rm -rf "$tmp"
			die "extracting ${f##*/} failed"
		}
	done
	place "$tmp" "$dest"
}

apt_toolchain() {
	deb=$(apt_version "rustc-$minor" "$release")
	fetch_deb "$dir/rust" "rustc-$minor=$deb" "libstd-rust-$minor=$deb"
	rustc=$dir/rust/usr/lib/rust-$minor/bin/rustc
	libpath=$dir/rust/usr/lib/rust-$minor/lib
	origin="rustc-$minor $deb from apt"

	# rustc reports the LLVM it loads: the kernel's release, from the system
	# or apt
	[ -n "$want_llvm" ] || return 0
	llvm=$((want_llvm / 10000)).$((want_llvm / 100 % 100)).$((want_llvm % 100))
	pkg=libllvm$((want_llvm / 10000))
	sysllvm=$(dpkg-query -W -f '${Version}' "$pkg" 2>/dev/null) || sysllvm=
	if [ "$(upstream "$sysllvm")" != "$llvm" ] || [ -d "$dir/llvm" ]; then
		v=$(apt_version "$pkg" "$llvm")
		[ -n "$v" ] || [ -d "$dir/llvm" ] ||
			die "apt offers no $pkg $llvm (the kernel's CONFIG_RUSTC_LLVM_VERSION=$want_llvm)"
		fetch_deb "$dir/llvm" "$pkg=$v"
		for f in "$dir"/llvm/usr/lib/*/libLLVM.so.*; do
			[ -e "$f" ] && libpath=$libpath:${f%/*}
			break
		done
	fi
}

# ---------------------------------------------------------------------------------

pkgver=$(arch_pkgver "$want_text")
nvr=$(fedora_nvr "$want_text")
release=$(printf '%s\n' "$want_text" | sed -n 's/^rustc \([0-9][0-9.]*\) .*/\1/p')
mkdir -p "$dir"
if [ -n "$pkgver" ]; then
	arch_toolchain
elif [ -n "$nvr" ]; then
	fedora_toolchain
elif [ -n "$minor" ] && { [ -d "$dir/rust" ] || { command -v apt-cache >/dev/null &&
	command -v dpkg-deb >/dev/null && [ -n "$(apt_version "rustc-$minor" "$release")" ]; }; }; then
	apt_toolchain
else
	rmdir "$dir" 2>/dev/null || true
	die "the kernel in $kdir was built with '$want_text';
  only Arch Linux and Fedora rustc builds, and Ubuntu's rustc-X.Y through apt,
  can be fetched automatically. Install that exact rustc build and pass its
  path as RUSTC=... (the kernel's Rust metadata does not load with any other
  build, not even the same upstream version)."
fi

wrapper=$dir/rustc
tmp=$(mktemp "$dir/.rustc.XXXXXX")
cat >"$tmp" <<EOF
#!/bin/sh
# $origin, for kernels built with it
# (generated by nvidia-dp-cec tools/kernel-rustc.sh)
LD_LIBRARY_PATH=$libpath\${LD_LIBRARY_PATH:+:\$LD_LIBRARY_PATH}
export LD_LIBRARY_PATH
exec $rustc "\$@"
EOF
chmod 755 "$tmp"
mv -f "$tmp" "$wrapper"
prune "$cache" "$name"

got=$(version_text "$wrapper")
[ "$got" = "$want_text" ] || die "$wrapper reports '$got', expected '$want_text'"
got=$(llvm_version "$wrapper") || got=none
[ -z "$want_llvm" ] || [ "$got" = "$want_llvm" ] ||
	die "$wrapper uses LLVM $got, the kernel expects $want_llvm"
printf '%s\n' "$wrapper"
