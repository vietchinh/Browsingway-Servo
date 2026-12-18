#!/usr/bin/env bash
# Writes target/THIRD_PARTY_NOTICES.md (every renderer dependency's license, plus the non-crate
# components); the plugin build copies it into its output. Needs: cargo install cargo-about --features cli
set -euo pipefail
cd "$(dirname "$0")/.."
cargo about generate --fail about.hbs -o target/THIRD_PARTY_NOTICES.md
echo "wrote $PWD/target/THIRD_PARTY_NOTICES.md"
