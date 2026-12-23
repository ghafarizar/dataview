# Ubuntu 22.04, so that the program also starts on systems with an older glibc.
FROM ubuntu:22.04
ARG RUST
ENV DEBIAN_FRONTEND=noninteractive
RUN sed -i 's/^# deb-src/deb-src/' /etc/apt/sources.list && apt-get update -qq \
 && apt-get install -y -qq --no-install-recommends \
    build-essential clang cmake pkg-config ca-certificates curl python3 dpkg-dev meson ninja-build bison \
    libfontconfig-dev libfreetype-dev libxkbcommon-dev libxkbcommon-x11-dev libxcb1-dev libx11-xcb-dev \
    libxcb-xkb-dev libbsd-dev libmd-dev libwayland-dev libssl-dev libdbus-1-dev xkb-data > /dev/null

# Libraries that a fresh Ubuntu may lack are linked in. Ubuntu has no static libxkbcommon.
RUN mkdir /static /xkb && cd /xkb && apt-get source -qq libxkbcommon && cd libxkbcommon-*/ \
 && meson setup b --buildtype=release -Ddefault_library=static -Denable-wayland=false -Denable-docs=false \
    -Denable-xkbregistry=false -Dxkb-config-root=/usr/share/X11/xkb -Dx-locale-root=/usr/share/X11/locale \
 && ninja -C b libxkbcommon.a libxkbcommon-x11.a \
 && cp b/libxkbcommon.a b/libxkbcommon-x11.a /static/ \
 && cd /usr/lib/x86_64-linux-gnu && cp libxcb-xkb.a libXau.a libXdmcp.a libbsd.a libmd.a /static/ \
 # The graphics driver brings its own libxcb, and there must be only one in the program.
 && echo 'INPUT(/usr/lib/x86_64-linux-gnu/libxcb.so)' > /static/libxcb.a

ENV RUSTUP_HOME=/rustup PATH=/rust/bin:/usr/bin:/bin
RUN curl -sSf https://sh.rustup.rs | CARGO_HOME=/rust sh -s -- -y -q --profile minimal --default-toolchain "$RUST"
