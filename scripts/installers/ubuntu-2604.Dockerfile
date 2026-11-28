# scripts/installers/ubuntu-2604.Dockerfile: the build environment of
# ubuntu-2604.sh, for building its release binary off the server.
#
# Every installer `<id>-<version>.sh` (named from /etc/os-release: ID, then
# VERSION_ID without dots) can have a `<id>-<version>.Dockerfile` beside it.
# A binary built in it links against that release's libraries, so the server
# can install it with WIRED_PREBUILT instead of compiling. The image needs
# bash, curl, CA certificates, git, a C toolchain, cmake and pkg-config; the
# Rust toolchain comes from rustup at build time.
FROM ubuntu:26.04
RUN apt-get update -qq \
 && DEBIAN_FRONTEND=noninteractive apt-get install -y -qq --no-install-recommends \
      bash ca-certificates curl git build-essential pkg-config cmake \
 && rm -rf /var/lib/apt/lists/*
