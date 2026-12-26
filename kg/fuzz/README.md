# Fuzz targets

These targets are optional and run on nightly with [`cargo-fuzz`]. They are not
part of the default workspace or the stable test gate.

```bash
rustup toolchain install nightly
cargo install cargo-fuzz
cargo +nightly fuzz run codec
cargo +nightly fuzz run uri
cargo +nightly fuzz run mcp_framing
```

`tests/fuzz_smoke.rs` runs a deterministic corpus through the same entry points
on stable, so regressions still fail the normal `cargo test` gate.

| Target | Entry points |
|---|---|
| `codec` | `decode_record::<CodeEdge>`, `CodeEntityNode`, `FileIndex` |
| `uri` | `SymbolUri::from_str`, `parse_git_status`, `parse_changed_paths` |
| `mcp_framing` | `mcp::protocol::read_frame` followed by `parse_request` for accepted UTF-8 frames |
