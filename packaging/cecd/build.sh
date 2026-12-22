#!/bin/bash
# SPDX-License-Identifier: GPL-2.0-or-later
#
# Usage: build.sh WORK OUT SOURCES VERSION
#
# Builds the patched cecd that install.sh --patch-cecd installs on SteamOS
# (docs/development.md, "The patched cecd"). It clones Valve's linux-cec at
# the tag and commit in upstream, applies patches/, adds the crates cecd
# needs (cargo vendor) and packs that tree; then it runs the tests of that
# tree and builds cecd from it, offline.
#  WORK     scratch directory, deleted and re-created
#  OUT      gets cecd (stripped), version and LICENSES (cecd's license and
#           those of every crate in it)
#  SOURCES  gets the packed tree, cecd-nvidia-dp-cec-source.tar.xz: the
#           complete source of that binary, as the LGPL asks for
#  VERSION  nvidia-dp-cec's version, for OUT/version
# Needs git, cargo (Rust 1.88 or newer), a C compiler, pkg-config, libudev's
# headers, dbus-daemon (for the tests), xz and the network. CARGO, STRIP and
# SOURCE_DATE_EPOCH are used when set.
set -euo pipefail

PROG=cecd/build.sh
HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
CARGO=${CARGO:-cargo}
STRIP=${STRIP:-strip}
SOURCE_NAME=cecd-nvidia-dp-cec-source
# The newest glibc symbol version the binary may need: every SteamOS release
# with cecd has a newer glibc
GLIBC_MAX=2.39
# shellcheck source=packaging/cecd/upstream
. "$HERE/upstream"

say() {
	printf '%s: %s\n' "$PROG" "$*" >&2
}

die() {
	say "error: $*"
	exit 1
}

# fetch: Valve's source at CECD_COMMIT with every patch applied, in $TREE
fetch() {
	local got
	say "cloning $CECD_URL at $CECD_TAG"
	git -c advice.detachedHead=false clone -q --depth 1 --branch "$CECD_TAG" "$CECD_URL" "$TREE"
	got=$(git -C "$TREE" rev-parse HEAD)
	[ "$got" = "$CECD_COMMIT" ] || die "$CECD_TAG is $got, not $CECD_COMMIT: upstream moved the tag"
	git -C "$TREE" -c user.name="$PROG" -c user.email=build@localhost -c commit.gpgSign=false \
		am -q --committer-date-is-author-date "$HERE"/patches/*.patch
}

# pack: the notice of changes, the crates, and the tree as SOURCES' tarball
pack() {
	{
		printf 'This is cecd from %s\n(tag %s, commit %s), changed for\n' "$CECD_URL" "$CECD_TAG" "$CECD_COMMIT"
		printf 'nvidia-dp-cec %s (https://github.com/TedVanderfeen/nvidia-dp-cec) with:\n\n' "$VERSION"
		git -C "$TREE" log --reverse --format='  %as  %an: %s' "$CECD_COMMIT"..HEAD
		printf '\nEach change is a patch in packaging/cecd/patches of nvidia-dp-cec. vendor/ holds\n'
		printf 'the crates it is built with, unchanged. Build: cargo build -r --locked --offline -p cecd\n'
	} >"$TREE/CHANGES-nvidia-dp-cec"
	rm -rf "$TREE/.git"
	mkdir -p "$TREE/.cargo"
	# no -q: it would leave out the configuration that makes cargo use vendor/
	(cd "$TREE" && "$CARGO" vendor --locked >>.cargo/config.toml)
	grep -q 'vendored-sources' "$TREE/.cargo/config.toml" || die "cargo vendor gave no configuration"
	tar -C "$WORK" --sort=name --owner=0 --group=0 --numeric-owner --format=gnu \
		--mtime="@${SOURCE_DATE_EPOCH:-0}" --mode=u+rwX,go+rX,go-w -c "$SOURCE_NAME" |
		xz -T0 -6 >"$SOURCES/$SOURCE_NAME.tar.xz"
}

# licenses: cecd's license, then every crate linked into it with its license
# texts, each distinct text once
licenses() {
	local crate version license dir f sum
	declare -A seen
	printf 'cecd is free software under LGPL-2.1-or-later. Its complete source, with the\n'
	printf 'changes made for nvidia-dp-cec, is %s.tar.xz at\n' "$SOURCE_NAME"
	printf 'https://github.com/TedVanderfeen/nvidia-dp-cec/releases (release %s).\n\n' "$VERSION"
	cat "$TREE/cecd/LICENSE"
	printf '\n\nThe binary also contains the Rust standard library (MIT OR Apache-2.0,\n'
	printf 'https://github.com/rust-lang/rust) and these crates:\n'
	while read -r crate version license; do
		printf '\n---- %s %s: %s\n' "$crate" "${version#v}" "$license"
		for dir in "$TREE/vendor/$crate-${version#v}" "$TREE/vendor/$crate" "$TREE/$crate"; do
			[ -d "$dir" ] && break
		done
		[ -d "$dir" ] || die "no source of crate $crate $version"
		while IFS= read -r f; do
			sum=$(sha256sum <"$f")
			if [ -n "${seen[$sum]-}" ]; then
				printf '%s: the same text as %s\n' "${f##*/}" "${seen[$sum]}"
			else
				seen[$sum]="$crate's ${f##*/}"
				printf '%s:\n\n' "${f##*/}"
				cat "$f"
				printf '\n'
			fi
		done < <(find "$dir" -maxdepth 1 -type f \( -iname 'licen[cs]e*' -o -iname 'copying*' -o -iname 'notice*' -o -iname 'copyright*' \) | LC_ALL=C sort)
	done < <(cd "$TREE" && "$CARGO" tree -q --locked --offline -p cecd -e normal --prefix none \
		--no-dedupe --format '{p}|{l}' | sed -E 's/ \([^|]*\)//; s/\|/ /' | grep -v '^cecd ' | LC_ALL=C sort -u)
}

# build: test and build the tree offline, into OUT
build() {
	local target=$WORK/target need
	# an empty one: every crate must come from the packed tree
	export CARGO_HOME=$WORK/cargo
	say "running cecd's tests"
	(cd "$TREE" && CARGO_TARGET_DIR=$target "$CARGO" test -q --locked --offline -p cecd -p linux-cec) >&2
	say "building cecd"
	(cd "$TREE" && CARGO_TARGET_DIR=$target \
		RUSTFLAGS="${RUSTFLAGS-} --remap-path-prefix=$TREE=$SOURCE_NAME --remap-path-prefix=$target=target" \
		"$CARGO" build -q --release --locked --offline -p cecd) >&2
	install -m 0755 "$target/release/cecd" "$OUT/cecd"
	"$STRIP" "$OUT/cecd"
	need=$(objdump -T "$OUT/cecd" | grep -o 'GLIBC_[0-9.]*' | sort -Vu | tail -n 1)
	need=${need#GLIBC_}
	[ "$(printf '%s\n' "$need" "$GLIBC_MAX" | sort -V | tail -n 1)" = "$GLIBC_MAX" ] ||
		die "cecd needs glibc $need, newer than $GLIBC_MAX: build it on an older system"
	printf '%s with the patches of nvidia-dp-cec %s\n' "$("$OUT/cecd" --version)" "$VERSION" >"$OUT/version"
	licenses >"$OUT/LICENSES"
	chmod 0644 "$OUT/version" "$OUT/LICENSES"
	say "built $(cat "$OUT/version") (needs glibc $need)"
}

[ $# = 4 ] || {
	awk 'NR > 2 && /^#/ { sub(/^# ?/, ""); print; next } NR > 2 { exit }' "$0" >&2
	exit 2
}
rm -rf "$1"
mkdir -p "$1" "$2" "$3"
WORK=$(cd "$1" && pwd)
OUT=$(cd "$2" && pwd)
SOURCES=$(cd "$3" && pwd)
VERSION=$4
TREE=$WORK/$SOURCE_NAME
fetch
pack
build
