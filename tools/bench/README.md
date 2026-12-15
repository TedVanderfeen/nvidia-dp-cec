# Benchmarks

`rust-poll/`: the helper's poll loop (one 1-byte DPCD `0x3004` read per interval) in Rust, for comparison with `nvidia-dp-cec-helper bench`. Results: tracker F15.

```bash
RUSTFLAGS="-C target-feature=+crt-static" cargo build --release --target x86_64-unknown-linux-gnu
sudo ./target/x86_64-unknown-linux-gnu/release/rust-poll 0x200 20 30   # display id, interval ms, seconds
```
