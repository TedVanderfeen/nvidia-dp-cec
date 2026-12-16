# SPDX-License-Identifier: GPL-2.0-or-later
# The Rust daemon and every host test, through cargo (design docs/reports/oo-design-76859d7.md
# §8.2). The workspace has no dependencies, so --locked --offline always works. There is no
# kernel part.
#   make          build/nvidia-dp-cecd, dynamically linked (glibc)
#   make static   build/nvidia-dp-cecd, static (musl; needs that rustup target or rust-musl)
#   make test     every host test, warnings as errors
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

.PHONY: all static test vmtest clean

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

clean:
	rm -rf $(BUILD) $(TARGET_DIR)
