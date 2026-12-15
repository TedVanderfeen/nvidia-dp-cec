# SPDX-License-Identifier: MIT
CARGO ?= cargo

.PHONY: test test-rust clean

# Every host test through cargo: shared/ and kmod/logic/ in the workspace's
# tests/host crate (no GPU needed).
test: test-rust

test-rust:
	$(CARGO) test --workspace --locked --offline

clean:
	rm -rf build
