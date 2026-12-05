# Building bliq from Source

## Prerequisites

- macOS 13 (Ventura) or newer
- Xcode Command Line Tools (`xcode-select --install`)
- Rust toolchain (`rustup` / `cargo`, 2024 edition)

## Build & Run

```sh
cargo build --release
./target/release/bliq
```

To start hidden in the background:

```sh
./target/release/bliq --hidden
```

## Build a Local `bliq.app` Bundle

To package `bliq.app` with its icon and optionally install it to `/Applications`:

```sh
./scripts/bundle-app.sh            # outputs target/release/bliq.app
./scripts/bundle-app.sh --install  # also copies to /Applications/bliq.app
```

## Development Checks

Run formatting, strict `clippy` lints, and unit tests before committing:

```sh
./scripts/check.sh
```

To verify a reproducible release build using `Cargo.lock`:

```sh
cargo build --release --locked
```
