#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."

cargo fmt --all --check
for features in "" log defmt std std,log std,defmt std,fault-injection log,fault-injection; do
    cargo test --locked --test driver --no-default-features --features "$features"
    cargo clippy --locked --all-targets --no-default-features --features "$features" -- -D warnings
done
for features in "" log defmt; do
    RUSTDOCFLAGS="-D warnings" cargo doc --locked --no-deps --no-default-features --features "$features"
    for target in thumbv6m-none-eabi riscv32imc-unknown-none-elf; do
        cargo check --locked --lib --target "$target" --no-default-features --features "$features"
    done
done
cargo package --locked
