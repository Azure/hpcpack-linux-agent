# Builds the agent once for every version of OpenSSL that supported distributions come with.
# See build.sh, or run the checks with: docker build --target test .
#
# EL 8 is the oldest distribution with a usable OpenSSL, so what is linked against its glibc runs on all others.
FROM almalinux:8 AS source
RUN dnf install -y -q epel-release && dnf install -y -q binutils gcc openssl-devel openssl3-devel procps-ng
RUN curl -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal --default-toolchain none
ENV PATH=/root/.cargo/bin:$PATH OPENSSL_STATIC=0
WORKDIR /src
COPY rust-toolchain.toml ./
RUN rustup toolchain install
COPY Cargo.toml Cargo.lock rustfmt.toml ./
COPY src src

FROM source AS test
RUN cargo fmt --check && cargo clippy --locked --all-targets -- -D warnings && cargo test --locked

FROM source AS build
RUN cargo build --locked --release --target-dir /openssl1.1
RUN OPENSSL_INCLUDE_DIR=/usr/include/openssl3 OPENSSL_LIB_DIR=/usr/lib64/openssl3 \
    cargo build --locked --release --target-dir /openssl3
RUN mkdir /out && for v in 1.1 3; do cp /openssl$v/release/nodemanager /out/nodemanager-openssl$v; done
# Cryptography has to come from the system, and may not need a later release than the first with that library name.
RUN objdump -p /out/nodemanager-openssl1.1 | grep -q 'NEEDED *libssl.so.1.1$' && \
    objdump -p /out/nodemanager-openssl3 | grep -q 'NEEDED *libssl.so.3$' && \
    ! objdump -p /out/nodemanager-openssl* | grep -E 'OPENSSL_(1_1_1.|3\.[1-9])' && \
    ! grep -E '^name = "(ring|rustls|aws-lc-.*|openssl-src|boring.*)"' Cargo.lock

FROM scratch
COPY --from=build /out/ /