#!/bin/bash
# Runs in the container that build.sh starts.
set -euo pipefail
export CARGO_HOME=/src/target/ubuntu/cargo CARGO_TARGET_DIR=/src/target/ubuntu
flags="-C link-arg=-L/static -L native=/static -C link-arg=-Wl,--push-state,--as-needed -C link-arg=-Wl,--start-group"
for lib in xkbcommon-x11 xkbcommon xcb-xkb xcb Xau Xdmcp bsd md; do
    flags+=" -C link-arg=/static/lib$lib.a"
done
export CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS="$flags -C link-arg=-Wl,--end-group -C link-arg=-Wl,--pop-state"
cargo build --release --locked

version=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
root=$(mktemp -d)
install -Dm755 target/ubuntu/release/dataview "$root/usr/bin/dataview"
install -Dm644 assets/dataview.desktop "$root/usr/share/applications/dataview.desktop"
install -Dm644 assets/logo.svg "$root/usr/share/icons/hicolor/scalable/apps/dataview.svg"
install -Dm644 assets/logo.png "$root/usr/share/icons/hicolor/256x256/apps/dataview.png"
install -Dm644 LICENSE "$root/usr/share/doc/dataview/copyright"
{
    python3 packaging/licenses.py
    for package in libxkbcommon-dev libxcb-xkb-dev libxau-dev libxdmcp-dev libbsd-dev libmd-dev; do
        printf '\n%s\n\n' "======== $package (part of the Ubuntu build)"
        cat "/usr/share/doc/$package/copyright"
    done
} > target/dist/THIRD-PARTY-LICENSES.txt
gzip -9nc target/dist/THIRD-PARTY-LICENSES.txt > "$root/usr/share/doc/dataview/THIRD-PARTY-LICENSES.txt.gz"
mkdir "$root/DEBIAN"
cat > "$root/DEBIAN/control" <<CONTROL
Package: dataview
Version: $version
Architecture: amd64
Section: database
Priority: optional
Maintainer: Dataview <dataview@localhost>
Installed-Size: $(du -sk "$root/usr" | cut -f1)
Depends: libc6 (>= 2.35), libgcc-s1, libxcb1, libwayland-client0, libwayland-egl1, libegl1, libgl1-mesa-dri, xkb-data
Recommends: libvulkan1, mesa-vulkan-drivers, gnome-keyring | kwalletmanager
Suggests: wireguard-tools, pkexec
Description: Client for databases, NATS, S3 and HTTP
 Browses and edits PostgreSQL, ClickHouse, Scylla and Redis, and works with
 NATS, S3 storage and HTTP requests in one window.
CONTROL
chmod -R u=rwX,go=rX "$root"
dpkg-deb --root-owner-group -Zxz --build "$root" target/dist/dataview-ubuntu-x64.deb
install -m755 target/ubuntu/release/dataview target/dist/dataview-ubuntu-x64
