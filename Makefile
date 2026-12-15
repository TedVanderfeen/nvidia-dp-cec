# SPDX-License-Identifier: MIT
# The Rust helper and every host test, through cargo (design docs/reports/oo-design-76859d7.md
# §8.2). The workspace has no dependencies, so --locked --offline always works. The kernel
# module builds with kmod/Makefile.
#   make          build/nvidia-dp-cec-helper, dynamically linked (glibc)
#   make static   build/nvidia-dp-cec-helper, static (musl; needs that rustup target or rust-musl)
#   make test     every host test, warnings as errors
CARGO      ?= cargo
TARGET_DIR ?= $(or $(CARGO_TARGET_DIR),target)
MUSL       := $(shell uname -m)-unknown-linux-musl

BUILD  := build
HELPER := $(BUILD)/nvidia-dp-cec-helper
CARGO_BUILD := $(CARGO) build --release --locked --offline -p nvidia-dp-cec-helper

.PHONY: all static test clean

all:
	$(CARGO_BUILD)
	mkdir -p $(BUILD)
	cp $(TARGET_DIR)/release/nvidia-dp-cec-helper $(HELPER)

# Rust's musl targets link statically by default (crt-static).
static:
	$(CARGO_BUILD) --target $(MUSL)
	mkdir -p $(BUILD)
	cp $(TARGET_DIR)/$(MUSL)/release/nvidia-dp-cec-helper $(HELPER)

test:
	RUSTFLAGS=-Dwarnings $(CARGO) test --workspace --locked --offline

clean:
	rm -rf $(BUILD) $(TARGET_DIR)
