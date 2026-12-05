#!/usr/bin/env bash
set -euo pipefail

# Enforce zero-network invariant for bliq's own source and dependency tree.
if grep -rnE '\b(std::net|TcpStream|TcpListener|UdpSocket|reqwest|ureq|hyper|surf|isahc|attohttpc|rustls|native_tls)\b' src/; then
    echo "ERROR: Forbidden network API or crate reference found in src/" >&2
    exit 1
fi

if cargo tree --prefix none --format '{p}' | grep -E '^(tokio|reqwest|ureq|hyper|curl|surf|isahc|rustls|native-tls|tungstenite|async-std|smol) '; then
    echo "ERROR: Forbidden network/async-runtime dependency found in cargo tree" >&2
    exit 1
fi

cargo fmt -- --check
cargo clippy --all-targets -- -D warnings
cargo test
