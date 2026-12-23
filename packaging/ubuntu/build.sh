#!/bin/bash
# Builds target/dist/dataview-ubuntu-x64 and its .deb in a container. Needs only Docker.
set -euo pipefail
cd "$(dirname "$0")/../.."
rust=$(sed -n 's/^channel = "\(.*\)"/\1/p' rust-toolchain.toml)
docker build --build-arg RUST="$rust" -t dataview-build packaging/ubuntu
mkdir -p target/dist target/ubuntu
docker run --rm --user "$(id -u):$(id -g)" -v "$PWD:/src" -w /src -e HOME=/tmp dataview-build \
    bash packaging/ubuntu/inside.sh
ls -lh target/dist
