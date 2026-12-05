#!/usr/bin/env bash
set -euo pipefail

# Ensure the pinned Rust nightly toolchain, its required components and the
# owned `slopos` sysroot are all present.
# Reads the channel from rust-toolchain.toml in the repository root.
#
# `--no-sysroot` stops before the owned sysroot, for a job that only ever builds
# host-target crates. KernMiri is the one.

WANT_SYSROOT=1
for arg in "$@"; do
    case "$arg" in
        --no-sysroot) WANT_SYSROOT=0 ;;
        *)
            echo "usage: ensure_toolchain.sh [--no-sysroot]" >&2
            exit 2
            ;;
    esac
done

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
TOOLCHAIN_FILE="${REPO_ROOT}/rust-toolchain.toml"

"$SCRIPT_DIR/host_tools.sh" require ensure_toolchain rustup

RUST_CHANNEL="$(sed -n 's/^channel[[:space:]]*=[[:space:]]*"\(.*\)"/\1/p' "$TOOLCHAIN_FILE")"
if [ -z "$RUST_CHANNEL" ]; then
    echo "Failed to read Rust channel from $TOOLCHAIN_FILE" >&2
    exit 1
fi

# RUSTUP_AUTO_INSTALL=0: rustup otherwise installs a rust-toolchain.toml's
# missing toolchain just to list, which it has deprecated.
if ! RUSTUP_AUTO_INSTALL=0 rustup toolchain list | grep "^${RUST_CHANNEL}" >/dev/null; then
    rustup toolchain install "$RUST_CHANNEL" \
        --component=rust-src \
        --component=rustfmt \
        --component=clippy \
        --component=llvm-tools-preview
fi

# `rust-src` is where `-Zbuild-std` and the owned sysroot both get the standard
# library from; the install above runs only when the toolchain is absent.
if ! rustup component list --installed --toolchain "$RUST_CHANNEL" | grep -q "^rust-src"; then
    rustup component add rust-src --toolchain "$RUST_CHANNEL"
fi

if [ "$WANT_SYSROOT" -eq 0 ]; then
    exit 0
fi

# The userland target is built by `cargo +slopos`, not by `cargo +$channel`:
# std for `x86_64-unknown-slopos` comes from the pinned std + libc forks, which
# live in an owned sysroot rather than in the rustup toolchain. Materialising it
# is a no-op once the stamp matches.
"$SCRIPT_DIR/make_slopos_sysroot.sh"
