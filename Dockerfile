# syntax=docker/dockerfile:1

# ==============================================================================
# Stage 1: Build a fully static musl RustBox binary & assemble a scratch rootfs
# ==============================================================================
FROM rust:1-alpine AS builder

ARG FEATURES=""
ARG NO_DEFAULT_FEATURES="0"
ARG RUSTBOX_GIT_SHA=""
ARG RUSTBOX_BUILD_TIME=""

RUN apk add --no-cache build-base ca-certificates

WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY crates ./crates
COPY examples ./examples

# Compile a 100% static musl binary (works natively for both linux/amd64 & linux/arm64).
# Passing `--target "${HOST_TRIPLE}"` ensures `RUSTFLAGS` only applies to the target binary
# and NOT to host proc-macro crates (which must remain dynamically linked `.so` libraries).
RUN set -eux; \
    HOST_TRIPLE="$(rustc -vV | sed -n 's/^host: //p')"; \
    EXTRA_FLAGS=""; \
    if [ "${NO_DEFAULT_FEATURES}" = "1" ]; then \
        EXTRA_FLAGS="${EXTRA_FLAGS} --no-default-features"; \
    fi; \
    if [ -n "${FEATURES}" ]; then \
        EXTRA_FLAGS="${EXTRA_FLAGS} --features ${FEATURES}"; \
    fi; \
    RUSTBOX_GIT_SHA="${RUSTBOX_GIT_SHA}" \
    RUSTBOX_BUILD_TIME="${RUSTBOX_BUILD_TIME}" \
    RUSTFLAGS="-C target-feature=+crt-static" \
        cargo build --release --locked --target "${HOST_TRIPLE}" -p rustbox ${EXTRA_FLAGS}; \
    cp "/src/target/${HOST_TRIPLE}/release/rustbox" /src/rustbox-static

# Assemble minimal BusyBox-compatible rootfs with relative symlinks,
# Debian usrmerge library symlinks (/lib -> usr/lib, /lib64 -> usr/lib64),
# and preconfigured APT / dpkg directories so `apt update && apt install ...` works out of the box.
RUN set -eux; \
    mkdir -p /rootfs/bin /rootfs/sbin /rootfs/usr/bin /rootfs/usr/sbin \
             /rootfs/usr/lib /rootfs/usr/lib64 \
             /rootfs/usr/local/bin /rootfs/usr/local/sbin /rootfs/usr/local/lib /rootfs/usr/local/share \
             /rootfs/etc/init.d /rootfs/etc/apt/sources.list.d /rootfs/etc/alternatives \
             /rootfs/etc/ssl/certs \
             /rootfs/var/lib/apt/lists /rootfs/var/cache/apt/archives \
             /rootfs/var/lib/dpkg/info /rootfs/var/lib/dpkg/alternatives \
             /rootfs/var/log /rootfs/var/tmp /rootfs/var/www \
             /rootfs/run /rootfs/dev /rootfs/proc /rootfs/sys \
             /rootfs/opt /rootfs/home /rootfs/mnt /rootfs/srv \
             /rootfs/tmp /rootfs/root; \
    chmod 1777 /rootfs/tmp /rootfs/var/tmp; \
    ln -sf usr/lib /rootfs/lib; \
    ln -sf usr/lib64 /rootfs/lib64; \
    ln -sf /run /rootfs/var/run; \
    touch /rootfs/var/lib/dpkg/status; \
    cp /src/rustbox-static /rootfs/bin/rustbox; \
    chmod 0755 /rootfs/bin/rustbox; \
    for rel in $(/rootfs/bin/rustbox --list-full); do \
        case "$rel" in \
            bin/*)      target="rustbox" ;; \
            sbin/*)     target="../bin/rustbox" ;; \
            usr/bin/*)  target="../../bin/rustbox" ;; \
            usr/sbin/*) target="../../bin/rustbox" ;; \
            *)          target="bin/rustbox" ;; \
        esac; \
        ln -sf "$target" "/rootfs/$rel"; \
    done; \
    cp /src/examples/inittab.docker /rootfs/etc/inittab; \
    cp /src/examples/sources.list /rootfs/etc/apt/sources.list; \
    cp /src/examples/issue /rootfs/etc/issue; \
    cp /src/examples/motd /rootfs/etc/motd; \
    cp /src/examples/profile /rootfs/etc/profile; \
    cp /src/examples/profile /rootfs/etc/bash.bashrc; \
    cp /src/examples/passwd /rootfs/etc/passwd; \
    cp /src/examples/group /rootfs/etc/group; \
    cp /src/examples/nsswitch.conf /rootfs/etc/nsswitch.conf; \
    cp /etc/ssl/certs/ca-certificates.crt /rootfs/etc/ssl/certs/ca-certificates.crt; \
    cp /src/examples/install-latest-go.sh /rootfs/usr/local/bin/install-latest-go.sh; \
    chmod 0755 /rootfs/usr/local/bin/install-latest-go.sh; \
    cp /src/examples/install-latest-mise.sh /rootfs/usr/local/bin/install-latest-mise.sh; \
    chmod 0755 /rootfs/usr/local/bin/install-latest-mise.sh; \
    BUILD_ID="$(date -u +%Y-%m-%dT%H:%M:%SZ)"; \
    RUSTBOX_VER="$(/rootfs/bin/rustbox --version)"; \
    printf 'NAME="RustBox OSFun/Linux"\nID=rustbox\nVERSION_ID="0.1"\nPRETTY_NAME="RustBox OSFun/Linux 0.1"\nBUILD_ID="%s"\nHOME_URL="https://github.com/airdb/rustbox"\nRUSTBOX_VERSION="%s"\n' \
        "${BUILD_ID}" "${RUSTBOX_VER}" > /rootfs/etc/os-release; \
    printf '127.0.0.1\tlocalhost\n::1\t\tlocalhost\n' > /rootfs/etc/hosts; \
    printf '#!/bin/sh\necho "RustBox container initialized."\n' > /rootfs/etc/init.d/rcS; \
    chmod 0755 /rootfs/etc/init.d/rcS

# ==============================================================================
# Stage 2: Base FROM scratch rootfs
# ==============================================================================
FROM scratch AS base

COPY --from=builder /rootfs /

ENV PATH="/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin" \
    HOME="/root" \
    SHELL="/bin/sh" \
    USER="root" \
    TERM="xterm"

WORKDIR /

# ==============================================================================
# Stage 3 (optional): Boot rustbox-init directly as container PID 1
#   docker build --target init -t rustbox:init .
# ==============================================================================
FROM base AS init

ENTRYPOINT ["/sbin/init", "--verbose"]

# ==============================================================================
# Stage 4 (default): Minimal BusyBox drop-in replacement image (CMD /bin/sh)
#   docker build -t rustbox:latest .
# ==============================================================================
FROM base AS runtime

WORKDIR /root
CMD ["/bin/bash"]
