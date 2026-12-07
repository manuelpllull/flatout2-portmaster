#!/bin/bash
# Assemble the on-device build kit for FlatOut 2 (nothing derived from the game in it):
#   tc/       clang 18 + lld (apt.llvm.org bullseye arm64 builds) and the libraries they load
#   sysroot/  glibc 2.31, libgcc and libstdc++ 10 from Debian bullseye arm64: headers and link libraries
#   src/      this repository's runtime/, third_party/ and config/ (sources and headers, MIT / zlib)
#   bin/      fo2recomp for aarch64 (recomp-rs/), which lifts the player's FlatOut2.exe and d3dx9_30.dll
#   build.sh  compiles the lifted code and the runtime into fo2.aarch64
#
#   bash kit/build_devkit.sh <debs dir> <out kit dir>
# <debs dir> holds the unpacked .debs: sysroot/ and devtc/ (see kit/README.md for the package list).
set -euo pipefail
REPO=$(cd "$(dirname "$0")/.." && pwd)
DL=$(cd "$1" && pwd); K=$2
S=$DL/sysroot; TC=$DL/devtc
rm -rf "$K"; mkdir -p "$K"/{tc/bin,tc/lib,sysroot,src,bin}; K=$(cd "$K" && pwd)

# --- toolchain -----------------------------------------------------------------------------
cp "$TC/usr/lib/llvm-18/bin/clang-18" "$TC/usr/lib/llvm-18/bin/lld" "$K/tc/bin/"
# clang finds the linker as ld.lld next to itself (lld picks its flavour from its own name)
mv "$K/tc/bin/clang-18" "$K/tc/bin/clang"; mv "$K/tc/bin/lld" "$K/tc/bin/ld.lld"
cp -L "$TC/usr/lib/llvm-18/lib/libclang-cpp.so.18.1" "$K/tc/lib/"
cp -L "$TC/usr/lib/aarch64-linux-gnu/libLLVM-18.so.1" "$K/tc/lib/libLLVM-18.so.18.1"
for l in libffi.so.7 libedit.so.2 libz3.so.4 libzstd.so.1 libtinfo.so.6 libxml2.so.2 libicuuc.so.67 \
         libicudata.so.67 liblzma.so.5 libz.so.1 libbsd.so.0 libmd.so.0; do
    for d in "$TC/usr/lib/aarch64-linux-gnu" "$TC/lib/aarch64-linux-gnu"; do
        [ -e "$d/$l" ] && { cp -L "$d/$l" "$K/tc/lib/$l"; break; }
    done
    [ -e "$K/tc/lib/$l" ] || { echo "missing $l" >&2; exit 1; }
done
# bullseye's C++ runtime, so clang runs on any firmware with glibc >= 2.29
cp -L "$S/usr/lib/aarch64-linux-gnu/libstdc++.so.6" "$S/lib/aarch64-linux-gnu/libgcc_s.so.1" "$K/tc/lib/"
mkdir -p "$K/tc/lib/clang/18"
cp -r "$TC/usr/lib/llvm-18/lib/clang/18/include" "$K/tc/lib/clang/18/"

# --- sysroot -------------------------------------------------------------------------------
L=usr/lib/aarch64-linux-gnu; G=usr/lib/gcc/aarch64-linux-gnu/10
mkdir -p "$K/sysroot/$L" "$K/sysroot/$G" "$K/sysroot/lib/aarch64-linux-gnu" "$K/sysroot/usr/include"
cp -a "$S/usr/include/." "$K/sysroot/usr/include/"
rm -rf "$K/sysroot/usr/include/c++/10/"{ext/pb_ds,tr2}   # (bits/ and debug/ include each other: kept whole)
for f in crt1.o crti.o crtn.o Scrt1.o libc.so libc_nonshared.a libm.so libpthread.so libpthread_nonshared.a \
         libdl.so librt.so libm-2.31.a; do
    [ -e "$S/$L/$f" ] && cp -P "$S/$L/$f" "$K/sysroot/$L/" || true
done
for f in libm.so.6 libpthread.so.0 libdl.so.2 librt.so.1 libc.so.6 ld-linux-aarch64.so.1 libgcc_s.so.1; do
    cp -L "$S/lib/aarch64-linux-gnu/$f" "$K/sysroot/lib/aarch64-linux-gnu/"
done
# the link-time .so names, onto the sonames copied above (bullseye points them at libX-2.31.so)
for f in libm.so.6 libpthread.so.0 libdl.so.2 librt.so.1; do
    ln -sfn "../../../lib/aarch64-linux-gnu/$f" "$K/sysroot/$L/${f%.so.*}.so"
done
# (libm.so is a plain link on arm64 bullseye; libc.so is a linker script naming /lib/... paths inside the sysroot)
ln -s aarch64-linux-gnu/ld-linux-aarch64.so.1 "$K/sysroot/lib/ld-linux-aarch64.so.1"
cp "$S/$G/"{crtbegin.o,crtend.o,crtbeginS.o,crtendS.o,crtbeginT.o,libgcc.a,libgcc_eh.a,libstdc++.a,libsupc++.a} "$K/sysroot/$G/"
printf 'GROUP ( libgcc_s.so.1 -lgcc )\n' > "$K/sysroot/$G/libgcc_s.so"
ln -s ../../../../../lib/aarch64-linux-gnu/libgcc_s.so.1 "$K/sysroot/$G/libgcc_s.so.1"

# --- sources: the runtime, third_party, config (never the generated headers) ----------------------
cp -a "$REPO/runtime" "$REPO/third_party" "$REPO/config" "$K/src/"
rm -f "$K/src/runtime/native/fo2_exe_profile.h" "$K/src/runtime/native/fo2_text_tables.h" \
      "$K/src/runtime/sdk/include/recomp32/"*.orig-nfsu2
cp "$REPO/LICENSE" "$REPO/THIRD_PARTY_NOTICES.md" "$K/"
cp "$REPO/kit/build.sh" "$K/build.sh"; chmod +x "$K/build.sh"

# --- fo2recomp for aarch64, with the Cranelift backend (lift --clif; Cranelift is Apache-2.0 WITH LLVM-exception) --
( source ~/.cargo/env; cd "$REPO/recomp-rs" && FO2_SYSROOT=$S CARGO_TARGET_DIR=${CARGO_TARGET_DIR:-$HOME/fo2rs-target} \
    cargo build -q --release --features clif --target aarch64-unknown-linux-gnu 2>/dev/null )
llvm-strip-18 -o "$K/bin/fo2recomp" "${CARGO_TARGET_DIR:-$HOME/fo2rs-target}/aarch64-unknown-linux-gnu/release/fo2recomp"
cp "$REPO/recomp-rs/README.md" "$K/bin/fo2recomp.README.md"
cp "$REPO/recomp-rs/vendor/capstone-sys/capstone/LICENSE.TXT" "$K/bin/LICENSE.capstone" 2>/dev/null || true
# the Rust crates compiled into fo2recomp (Cranelift and its dependencies): each one's license files
( source ~/.cargo/env; cd "$REPO/recomp-rs" && cargo tree -q --features clif --target aarch64-unknown-linux-gnu -e normal     --prefix none --format '{p}' 2>/dev/null ) | awk '{print $1 "-" substr($2, 2)}' | sort -u | while read -r c; do
    d=$(ls -d ~/.cargo/registry/src/*/"$c" 2>/dev/null | head -1 || true)
    [ -n "$d" ] || continue   # (capstone-sys is vendored: its license is bin/LICENSE.capstone)
    for l in "$d"/LICENSE* "$d"/COPYING* "$d"/COPYRIGHT*; do
        if [ -f "$l" ]; then mkdir -p "$K/licenses/rust-$c"; cp "$l" "$K/licenses/rust-$c/"; fi
    done
    # a few Wasmtime-project crates ship no license file; they declare the project's license, whose text
    # cranelift-codegen carries
    if [ ! -d "$K/licenses/rust-$c" ] && grep -q '^license = "Apache-2.0 WITH LLVM-exception"' "$d/Cargo.toml"; then
        cg=$(ls -d "$(dirname "$d")"/cranelift-codegen-*/LICENSE 2>/dev/null | head -1 || true)
        [ -n "$cg" ] && { mkdir -p "$K/licenses/rust-$c"; cp "$cg" "$K/licenses/rust-$c/LICENSE"; }
    fi
    [ -d "$K/licenses/rust-$c" ] || { echo "no license file for crate $c" >&2; exit 1; }
done

# --- licenses of every Debian / apt.llvm.org package the kit takes files from -------------------------
mkdir -p "$K/licenses"
for root in "$S" "$TC"; do
    for c in "$root"/usr/share/doc/*/copyright; do
        p=$(basename "$(dirname "$c")"); [ -e "$K/licenses/$p" ] || cp -L "$c" "$K/licenses/$p"
    done
done

# no symlinks: the ports partition of most handheld firmwares is FAT/exFAT, which has none
find "$K" -type l | while read -r l; do t=$(readlink -f "$l"); rm "$l"; cp "$t" "$l"; done

# never ship anything lifted from the game
if find "$K" \( -name "recomp_[0-9]*" -o -name "d3dx_recomp_*" -o -name "recomp_funcs.h" -o -name "recomp_dispatch.c" \
        -o -name "recomp_imports.c" -o -name "nfs_lw.h" -o -name "fo2_exe_profile.h" -o -name "fo2_text_tables.h" \
        -o -iname "*.exe" -o -iname "*.dll" -o -name "*.aarch64" \) | grep -q .; then
    echo "generated game code found in the kit" >&2; exit 1
fi
du -sh "$K" "$K"/*
