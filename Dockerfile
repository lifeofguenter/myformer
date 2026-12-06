# syntax=docker/dockerfile:1

# myformer as an image: one binary on distroless Debian, as `nonroot`. The
# same binary is copied out of this image for the releases.

# glibc, built on Debian 13, so the binary runs on the Debian hosts the dumps
# are made on as it does here. The toolchain version is rust-toolchain.toml's
# to say; rustup installs it from there.
FROM rust:1-slim-trixie AS build
WORKDIR /src
COPY rust-toolchain.toml Cargo.toml Cargo.lock ./
COPY src ./src
# The release this build is, which `myformer version` prints; empty, dev.
ARG MYFORMER_VERSION=
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    cargo build --release --locked --bin myformer \
 && cp target/release/myformer /myformer

# Distroless Debian 13 with glibc and libgcc, which is all the binary loads.
FROM gcr.io/distroless/cc-debian13:nonroot
COPY --from=build /myformer /myformer
USER nonroot:nonroot
WORKDIR /dumps
ENTRYPOINT ["/myformer"]
