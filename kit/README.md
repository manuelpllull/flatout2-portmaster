# On-device build kit

Everything a handheld needs to turn the player's own `FlatOut2.exe` and `d3dx9_30.dll` into `fo2.aarch64` at first
launch. Nothing in it comes from the game: no lifted code, no catalogs, no binaries built from the game.

| Path | What | Where from |
|---|---|---|
| `bin/fo2recomp` | the lift (`recomp-rs/`, aarch64) | this repository |
| `build.sh` | compiles the lifted code and the runtime, links `fo2.aarch64` | this repository (`kit/build.sh`) |
| `src/` | `runtime/`, `third_party/`, `config/` (without the two generated `fo2_*.h`) | this repository |
| `tc/` | clang 18.1.8 + lld, and the libraries they load | apt.llvm.org `llvm-toolchain-bullseye-18`, Debian bullseye arm64 |
| `sysroot/` | glibc 2.31, libgcc and libstdc++ 10: headers and link libraries | Debian bullseye arm64 |
| `licenses/` | the `copyright` file of every package above | the packages themselves |

On the handheld this runs by itself at the first launch: `FlatOut 2.sh` (through `tools/fo2_setup`) starts `tools/patchscript` (through
PortMaster's patcher screen, or on the text console without it) when `fo2.aarch64` is missing or `fo2.built` names
other files than the current exe, `d3dx9_30.dll` and kit. The patchscript refuses a protected or packed exe
(`fo2recomp check-exe`: a DRM wrapper's section, the entry point outside the code, or encrypted-looking code) and
another build than 1.2 (a hash of the code section; `FO2_ANY_EXE=1` lets one through), wants
400 MB free on the card and 30% battery or the charger, mounts `fo2kit.squashfs` (or its zstd copy, `fo2kit-zstd.squashfs`, on kernels without gzip squashfs), then lifts and compiles into
`build/` and installs `fo2.aarch64`. A run cut short keeps a finished lift and the compiled objects; a resumed
compile that fails is redone from scratch once (an object a power cut left half written). Below 560 MB of free
memory the Cranelift stages use one thread (`FO2_THREADS`). By hand:

```
fo2recomp pipeline --exe FlatOut2.exe --dll d3dx9_30.dll --work W --gen G --headers H --config <kit>/src/config --split-bytes 600000 --merge-shared --clif
sh <kit>/build.sh <kit> G H <out>          # jobs: as many as free memory allows (FO2_JOBS caps them)
```

`--split-bytes 2000000` closes each generated file at about 2 MB of C. With `run_lift.py`'s 400 functions a file,
one compile took up to 2.75 GB (PC, clang 18, -O2; -O0 still 2.5 GB). At 2 MB it is 408 MB at most (PC). The functions
are the same; only the file boundaries move.

`--merge-shared` lifts code that several catalogue functions share once: one C body per group, and a wrapper per
extra entry address (most are jump-table targets that `reloc_seeds` turns into functions). An extra entry enters the
body at the x87 depth the body's own code has at its label (`NFS_LW_ENTRY_AT`: the local x87 window then starts with
the caller's top values); an entry the body never reaches is shifted to the depth its code meets the body at. Groups
the local x87 window scheme still rejects are lifted unmerged again, so no function leaves the scheme. PC: 335 MB of C
-> 146 MB, the same 21,341 functions. R36S: a career race with the PC-built binary, 52 fps average (unsteered car);
an `NFS_LW_CHECK` build found only three depth guesses the unmerged build makes too.

`build.sh` starts the largest files first and only while their estimated peak (130 MB + 70 MB per MB of C, fitted
on the PC, matching the two R36S compiles measured) fits in the memory that was free at the start, less 96 MB. A
compile the kernel kills is run again alone. PC, 0.6 MB files, 550 MB budget: at most 3 clangs at once, a forced
kill recovered, same 21,341 functions. Smaller files cost no extra compile time (PC: 782, 753, 759 file-seconds at
2, 1, 0.6 MB). The largest job stays ~383 MB: one d3dx function is 3.8 MB of C.

`--clif` (fo2recomp built with the `clif` feature) compiles most functions with Cranelift instead of writing them for
clang: during the lift every function whose instructions are all integer, string or control flow (merged group bodies
included), and after the x87 analysis every x87 function in its local window scheme that is not in float mode (the
window's slots become Cranelift variables, so x87 values stay in registers as they do with clang). Each is a port of what
lift.rs writes for the same instruction, quirks included, so Cranelift and clang functions mix in one binary: the
compiled code lands in `gen/{,d3dx_}clif{,2}.o`, a one-line C thunk per function (`*clif*_thunks.c`) gives it its C name,
and its C still goes to `clifc*_*.c` (read by the x87 analysis; compiled only by `FO2_CLIF_DUAL=1` diagnostic builds,
where `FO2_CLIF=none|all|<hex ranges>` picks either version of each function at run time). Runtime side:
`runtime/guest/clif_rt.c` (layout checks, helpers). PC: the C left for clang drops from 146 MB to 15.9 MB; R36S race on
the same route: 21.1 ms game thread against clang's 20.3 ms.

## Building the kit (WSL or Linux on x86-64)

Needs host clang 18, lld 18, llvm-ar/strip 18, Rust with `aarch64-unknown-linux-gnu`, `dpkg-deb`, `mksquashfs`.

1. The packages: `libc6 libc6-dev linux-libc-dev libcrypt1 libcrypt-dev libgcc-s1 libgcc-10-dev libstdc++6
   libstdc++-10-dev gcc-10-base libasan6 libatomic1` (Debian bullseye arm64), unpacked with `dpkg-deb -x` into
   `<debs>/sysroot`; `clang-18 libclang-cpp18 libllvm18 lld-18 libclang-common-18-dev libclang1-18` (apt.llvm.org
   bullseye, llvm-toolchain-bullseye-18) and `libffi7 libedit2 libz3-4 libzstd1 libtinfo6 libxml2 libicu67 liblzma5
   zlib1g libbsd0 libmd0` (Debian bullseye arm64) into `<debs>/devtc`. About 70 MB of `.deb`; check each against
   the SHA256 of its `Packages` index.
2. `bash kit/build_devkit.sh <debs> <kit>` (fails if anything lifted from the game gets in).
3. `bash kit/make_port.sh <kit> <out>`: the PortMaster folder, with the kit packed as zlib squashfs (`-comp gzip
   -Xcompression-level 9 -b 1048576`, 90.7 MB; xz would be 69.5 MB, but the R36S's 4.4 kernel mounts only zlib
   squashfs, like PortMaster's own images), split into 50 MB `.part` files as PortMaster-New keeps files of 90 MB or
   more, and `fo2kit.version` (its md5's first 12 digits: `fo2.built` names the kit by it).

## Checks done (all on the PC)

- `fo2recomp` for aarch64 under qemu-aarch64 writes the same 63 files and 2 headers as the Python tools.
- `build.sh` with the host clang 18 and the kit's sysroot links a `fo2.aarch64` with the release's 21,341 functions.
- The kit's own aarch64 clang (under qemu) makes the same objects and the same `fo2.aarch64` as the host clang 18,
  apart from the compiler's version string in `.comment` and the build id.
- The first-launch flow (launcher block + `tools/patchscript`, x86-64 fo2recomp and host clang in a test kit):
  first build, relaunch with nothing to do, resume after a kill in the compile and in the lift, a truncated object,
  a protected exe, a bad `d3dx9_30.dll`, a card with too little space; each finished build gave the same
  `fo2.aarch64` as a direct kit build. On the R36S (2026-12-07, port zip installed with PortMaster, front end
  stopped as when a port runs from the Ports menu): PortMaster's patcher screen ran the build in 2,030 s (33.8 min:
  lift ~945 s, compile + link ~1,085 s; lowest free memory 243 MB, 82 C). The patcher screen itself takes 50-60% of
  one core. The binary was byte-identical to the build measured below, and the game started from the launcher.

## Measured on the R36S (dArkOS, front end running, by DeviceHub test scripts)

- First launch, `--merge-shared --clif`, 4 Cranelift threads: lift 852.8 s (peak 424 MB), compile + link 834.6 s
  (peak 366 MB): 28.1 min. The binary is code-identical to the PC kit build; career race 42.1 fps average.
