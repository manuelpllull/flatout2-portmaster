#!/bin/sh
# clang for aarch64 Linux against $FO2_SYSROOT (a Debian bullseye arm64 sysroot), linking with lld
: "${FO2_SYSROOT:?set FO2_SYSROOT to a Debian bullseye arm64 sysroot}"
exec "${FO2_CLANG:-clang-18}" --target=aarch64-linux-gnu --sysroot="$FO2_SYSROOT" -fuse-ld=lld -mcpu=cortex-a35 "$@"
