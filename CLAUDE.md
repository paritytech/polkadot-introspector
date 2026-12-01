# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## Project Overview

Polkadot Introspector is a collection of monitoring and debugging tools for Polkadot and Substrate-based blockchains. It's structured as a Rust workspace with multiple specialized binaries that leverage RPC endpoints and telemetry data.

## Architecture

The project follows a shared library pattern:

- **essentials/** - Core shared functionality including API clients, blockchain subscriptions, telemetry processing, and chain data decoding
- **Individual tools** (block-time, parachain-tracer, kvdb, whois, jaeger) - Each is a separate binary crate depending on essentials
- **priority-channel/** - Internal async channel implementation used across tools

### Key Components

**essentials/src/api/** - API client layer on subxt's metadata-free RPC layer (`subxt-rpcs`: `RpcClient` + `LegacyRpcMethods`), over websocket or an embedded smoldot light client (`subxt-lightclient`). No `OnlineClient`, so runtime metadata is never fetched. Key files: `api_client.rs` (RPC calls and transport), `executor.rs` (request execution), `storage.rs` (storage access), `decode.rs` (decoders).

**essentials/src/collector/** - Collects chain data per block and stores it, then broadcasts updates to subscribers over a WebSocket endpoint (`collector/ws.rs`). Telemetry is separate: `telemetry_feed.rs` and `telemetry_subscription.rs`.

**essentials/src/chain_*.rs** - Blockchain subscription patterns: `chain_subscription.rs` and `chain_head_subscription.rs` (live chain head), `historical_subscription.rs` (block range queries), `chain_events.rs` (decoded events).

**Decoding** - Chain data is decoded without runtime metadata, by hand-written decoders in `essentials/src/api/decode.rs`. They decode strictly, so a runtime layout change fails loud and the decoder has to be updated. Avoid depending on polkadot-primitives or subxt's metadata-driven APIs (`subxt` crate, `OnlineClient`, codegen), which would tie releases to SDK and metadata bumps again.

### CLI Pattern

All tools use **clap derive** with a consistent structure:
- Common options: `--ws` (WebSocket endpoint), `--verbose/-v`, `--retry-*` options, `--client` (RPC/Light mode)
- Output modes via subcommands: `cli` (terminal output) or `prometheus` (metrics endpoint via warp)
- parachain-tracer additionally supports `--historical --from <block> --to <block>` for block range analysis

## Development Commands

### Building
```bash
cargo build                              # Build all tools
cargo build -p polkadot-parachain-tracer # Build specific tool
cargo build --release                    # Release build
```

### Testing
Tests require a running Polkadot/Substrate test network via Zombienet (Linux only):
```bash
./scripts/ci/zombienet/zombie.sh setup
ZOMBIE_WS_PORT=9900 ./scripts/ci/zombienet/zombie.sh run ./scripts/ci/zombienet/network.toml
WS_URL=ws://127.0.0.1:9900 cargo test --all-targets --workspace
./scripts/ci/zombienet/zombie.sh shutdown
```

Run a single test:
```bash
WS_URL=ws://127.0.0.1:9900 cargo test -p polkadot-parachain-tracer test_name
```

Tests are inline (`#[cfg(test)]` modules), not in a separate integration test directory. Some crates have dedicated test utility modules (e.g., `parachain-tracer/src/test_utils.rs`).

### Code Quality
```bash
cargo +nightly fmt --all                        # Format (requires nightly)
cargo clippy --all-targets -- -D warnings       # Lint
cargo check --all-targets --workspace           # Type check
```

### Running Tools
```bash
cargo run -p polkadot-parachain-tracer -- --ws wss://rpc.polkadot.io:443 --para-id 2107 cli
cargo run -p polkadot-parachain-tracer -- --ws wss://rpc.polkadot.io:443 --para-id 2107 --historical --from 16080000 --to 16080050 cli
cargo run -p polkadot-block-time -- --ws=wss://rpc.polkadot.io:443,wss://kusama-rpc.polkadot.io:443 cli
cargo run -p polkadot-kvdb -- --db /path/to/rocksdb usage
```

## Code Conventions

- **Rust Edition 2024** with async-first design using Tokio
- **Hard tabs**, 120 character line width (see rustfmt.toml)
- **Error handling** - `thiserror` for custom errors, `color-eyre` for CLI error reporting
- **Async patterns** - `tokio::spawn` for task spawning, `tokio::select!` for multiplexing, bounded channels for backpressure, `tokio::sync::Mutex`/`RwLock` for shared state
- **Imports** - Crate-level granularity, reordered (see rustfmt.toml `imports_granularity = "Crate"`)

## Important Notes

- **Linux requirement** - Testing infrastructure (Zombienet) only works on Linux
- **Network dependency** - Most tools require live RPC endpoints to Polkadot/Substrate chains
- **Docker** - `scripts/ci/dockerfiles/polkadot-introspector_injected.Dockerfile`
