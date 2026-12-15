# Tests

All tests run without a GPU: `make test` (also with `CC=clang`).

- `test_*.c`: the helper's unit tests (`src/`) against a fake AUX/DPCD backend.
- `kmod-logic/`: host `cargo test` crate for the kernel module's pure Rust logic. It includes `kmod/logic/` with `#[path]`; `fake.rs` is a fake DPCD, and `test_{aux,tunnel,edid,pump,uapi,ctl,discover}.rs` cover the AUX layer, the tunneling registers, EDID parsing, the pump's timing rules, the uapi mirror, the helper protocol and the discovery bookkeeping. Run it alone with `make test-rust`; `make test` runs it when cargo is installed.
