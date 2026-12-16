# SPDX-License-Identifier: GPL-2.0-or-later
# The Rust daemon and every host test, through cargo (docs/development.md, "Building"). The
# workspace has no dependencies, so --locked --offline always works. There is no kernel part.
#   make          build/nvidia-dp-cecd, dynamically linked (glibc)
#   make static   build/nvidia-dp-cecd, static (musl; needs that rustup target or rust-musl)
#   make test     every host test, warnings as errors
#   make dist     the release tarball and its checksum in dist/ (docs/development.md,
#                 "Releases"): git archive HEAD plus the stripped static daemon and
#                 build/VERSION; needs git and the musl target. VERSION=v0.1.0 sets the
#                 version (default: git describe --tags --always --dirty). Uncommitted
#                 changes are not in it.
#   make vmtest   builds the daemon, then runs the holder's two VM suites on the host kernel,
#                 a debug kernel, Debian 6.12 and Ubuntu 5.15: the main suite (the real
#                 holder, a fake daemon and bus) and the systemd suite (packaging/'s units)
#                 (tests/vm/README.md)
CARGO      ?= cargo
TARGET_DIR ?= $(or $(CARGO_TARGET_DIR),target)
MUSL       := $(shell uname -m)-unknown-linux-musl

BUILD  := build
DAEMON := $(BUILD)/nvidia-dp-cecd
CARGO_BUILD := $(CARGO) build --release --locked --offline -p nvidia-dp-cecd

STRIP    ?= strip
DIST     := dist
DIST_TAR := $(DIST)/nvidia-dp-cec-$(shell uname -m).tar.gz
# dist's tree and build, outside dist/: a release uploads dist/*
DIST_WORK = $(abspath $(TARGET_DIR))/dist
DIST_NAME = nvidia-dp-cec-$(VERSION)

.PHONY: all static test vmtest dist clean

all:
	$(CARGO_BUILD)
	mkdir -p $(BUILD)
	cp $(TARGET_DIR)/release/nvidia-dp-cecd $(DAEMON)

# Rust's musl targets link statically by default (crt-static).
static:
	$(CARGO_BUILD) --target $(MUSL)
	mkdir -p $(BUILD)
	cp $(TARGET_DIR)/$(MUSL)/release/nvidia-dp-cecd $(DAEMON)

test:
	RUSTFLAGS=-Dwarnings $(CARGO) test --workspace --locked --offline

vmtest: all
	tests/vm/run.sh

# Builds the archived tree, not the working tree, so the binary matches the sources beside
# it. Reproducible from the same commit and toolchain: the paths of the build are remapped,
# and every member gets the commit's time, owner 0 and a fixed order.
dist: VERSION ?= $(shell git describe --tags --always --dirty)
dist: SOURCE_DATE_EPOCH ?= $(shell git log -1 --format=%ct HEAD)
dist:
	@test -n "$(VERSION)" && test -n "$(SOURCE_DATE_EPOCH)" || { echo "dist: needs a git checkout" >&2; exit 1; }
	rm -rf $(DIST_WORK)/$(DIST_NAME) $(DIST)
	mkdir -p $(DIST_WORK) $(DIST)
	git archive --format=tar --prefix=$(DIST_NAME)/ HEAD | tar -x -C $(DIST_WORK)
	RUSTFLAGS="$$RUSTFLAGS --remap-path-prefix=$(DIST_WORK)/$(DIST_NAME)=$(DIST_NAME) --remap-path-prefix=$(DIST_WORK)/target=target" \
		$(MAKE) -C $(DIST_WORK)/$(DIST_NAME) static CARGO="$(CARGO)" CARGO_TARGET_DIR=$(DIST_WORK)/target
	$(STRIP) $(DIST_WORK)/$(DIST_NAME)/$(DAEMON)
	echo "$(VERSION)" >$(DIST_WORK)/$(DIST_NAME)/$(BUILD)/VERSION
	tar -C $(DIST_WORK) --sort=name --owner=0 --group=0 --numeric-owner --format=gnu \
		--mtime=@$(SOURCE_DATE_EPOCH) --mode=u+rwX,go+rX,go-w -cf $(DIST_TAR:.gz=) $(DIST_NAME)
	gzip -9n $(DIST_TAR:.gz=)
	cd $(DIST) && sha256sum $(notdir $(DIST_TAR)) >$(notdir $(DIST_TAR)).sha256
	rm -rf $(DIST_WORK)/$(DIST_NAME)
	@cat $(DIST_TAR).sha256

clean:
	rm -rf $(BUILD) $(TARGET_DIR) $(DIST)
