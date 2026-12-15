# SPDX-License-Identifier: MIT
CC      ?= cc
CFLAGS  ?= -O2 -g
CFLAGS  += -std=c11 -D_GNU_SOURCE -Wall -Wextra -Werror -Iinclude -Iinclude/uapi -Isrc
LDFLAGS ?=
CARGO   ?= cargo

BUILD   := build
HELPER  := $(BUILD)/nvidia-dp-cec-helper

HELPER_SRCS := src/main.c src/rm.c src/aux.c src/aux_rm.c src/cec_tunnel.c src/discover.c src/drm.c src/edid.c src/log.c src/pump.c src/service.c
TESTS       := $(BUILD)/test_aux $(BUILD)/test_cec_tunnel $(BUILD)/test_discover $(BUILD)/test_drm \
               $(BUILD)/test_edid $(BUILD)/test_pump $(BUILD)/test_version

.PHONY: all test test-rust static clean

all: $(HELPER)

$(HELPER): $(HELPER_SRCS) $(wildcard src/*.h include/*/*.h) | $(BUILD)
	$(CC) $(CFLAGS) $(LDFLAGS) -o $@ $(HELPER_SRCS)

# Fully static binary for distros without a toolchain (SteamOS)
static: LDFLAGS += -static
static: $(HELPER)

$(BUILD)/test_aux: tests/test_aux.c src/aux.c src/log.c | $(BUILD)
	$(CC) $(CFLAGS) -Itests -o $@ $^
$(BUILD)/test_cec_tunnel: tests/test_cec_tunnel.c src/cec_tunnel.c src/aux.c src/log.c | $(BUILD)
	$(CC) $(CFLAGS) -Itests -o $@ $^
$(BUILD)/test_discover: tests/test_discover.c src/discover.c src/aux.c src/aux_rm.c src/rm.c src/drm.c src/log.c | $(BUILD)
	$(CC) $(CFLAGS) -Itests -o $@ $^
$(BUILD)/test_drm: tests/test_drm.c src/drm.c | $(BUILD)
	$(CC) $(CFLAGS) -Itests -o $@ $^
$(BUILD)/test_edid: tests/test_edid.c src/edid.c | $(BUILD)
	$(CC) $(CFLAGS) -Itests -o $@ $^
$(BUILD)/test_pump: tests/test_pump.c src/pump.c | $(BUILD)
	$(CC) $(CFLAGS) -Itests -o $@ $^
$(BUILD)/test_version: tests/test_version.c src/rm.c src/log.c | $(BUILD)
	$(CC) $(CFLAGS) -Itests -o $@ $^

test: $(TESTS)
	@set -e; for t in $(TESTS); do $$t; done

# Host unit tests of the Rust the kernel module includes (shared/, kmod/logic/;
# the workspace's tests/host crate). `make test` runs them too when cargo is
# installed.
test-rust:
	$(CARGO) test --workspace --locked --offline
ifneq ($(shell command -v $(CARGO) 2>/dev/null),)
test: test-rust
endif

$(BUILD):
	mkdir -p $@

clean:
	rm -rf $(BUILD)
