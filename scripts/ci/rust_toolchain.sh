#!/usr/bin/env bash
# Installs the Rust version the image is built with and makes it the default.
# The Dockerfile is the only place that names it.
set -euo pipefail

version=$(sed -n 's/^FROM rust:\([0-9.]*\)-.*/\1/p' "$(dirname "$0")/../../Dockerfile")
[ -n "$version" ] || { echo "::error::no 'FROM rust:<version>-' in the Dockerfile"; exit 1; }
rustup toolchain install "$version" --profile minimal --component clippy --component rustfmt
rustup default "$version"
rustc --version
