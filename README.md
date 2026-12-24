# quiet-sync

An open-source, self-hosted sync server for Quiet.md, built with Rust.

## Development

Use a Rust toolchain that supports the 2024 edition. Run these commands from the workspace root.

```sh
cargo build --locked
cargo test --workspace --locked
cargo run --locked
```

The binary currently prints its name and version and exits. The sync service is still under development.
