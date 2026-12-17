# RPT Advanced Endpoint Audio

A Rust library with the bounded sample queue, source clocks, media-isolation claims, mix headroom, receive observations and audio metering shared by the RPT Advanced controller and its audio gateways. The library does not provide a network service, radio control, or a C ABI.

## Develop

Requires Rust 1.88 or newer.

```sh
cargo test --workspace --locked
cargo clippy --workspace --all-targets --locked -- -D warnings
```

Licensed under GPL-2.0-or-later. See [COPYING](COPYING). Dependencies are resolved by Cargo and are not vendored here.
