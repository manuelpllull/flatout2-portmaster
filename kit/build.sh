#!/bin/sh
# Compile the lifted game code and the runtime into fo2.aarch64, with the kit's clang (on the handheld) or
# any clang 18 (on a PC: FO2_CLANG=clang-18). The flags are build_guest.ps1's and build_host.ps1's.
#   build.sh <kit> <gen> <headers> <out>
#     kit      this kit: tc/ (clang + lld), sysroot/, src/ (runtime, third_party)
#     gen      the C written by `fo2recomp pipeline` (recomp_*.c, d3dx_recomp_*.c, *funcs.h, nfs_lw.h)
#     headers  fo2_exe_profile.h and fo2_text_tables.h, also written by the pipeline
#     out      objects, logs and fo2.aarch64
# FO2_JOBS (default: the number of cores) caps the files compiled at a time; free memory may allow fewer
# (FO2_MEM_MB, FO2_RESERVE_MB, FO2_MEM_BASE, FO2_MEM_PER_MB: see the guest section). An object newer than its
# source is kept, so a run cut short (power loss) carries on where it stopped.
set -eu
K=$(cd "$1" && pwd); GEN=$(cd "$2" && pwd); HDR=$(cd "$3" && pwd); OUT=$4
mkdir -p "$OUT/guest" "$OUT/host" "$OUT/stubs"; OUT=$(cd "$OUT" && pwd)
# (the kit's libraries for clang only: its RUNPATH does not reach the libraries its own libraries load)
CLANG=${FO2_CLANG:-env LD_LIBRARY_PATH=$K/tc/lib $K/tc/bin/clang}
JOBS=${FO2_JOBS:-$(nproc 2>/dev/null || echo 4)}
OPT=${FO2_OPT:--O2}
R=$K/src/runtime; SDK=$R/sdk/include; DXVK=$SDK/dxvk/native; MOJO=$K/src/third_party/mojoshader
TGT="--target=aarch64-linux-gnu --sysroot=$K/sysroot -mcpu=cortex-a53"
export R SDK GEN TGT CLANG OUT OPT

# ---- guest: the lifted code (largest first, so the long ones do not end the run alone)
GUEST="-fno-pie -DNFS_FIXED_GUEST_BASE=0x1000000000ULL -DRECOMP_TLS=__thread -DRECOMP_TLS_STRUCT
 -ftls-model=local-exec -fno-math-errno -fno-stack-protector -w -fwrapv -fno-strict-aliasing -fexceptions
 -ffp-contract=off -g0 -fvisibility=hidden -ffunction-sections -include $R/guest/arm64_guest.h
 -DRECOMP_STRICT_ICALL -DRECOMP_LOCAL_REGS -DRECOMP_X87_WINDOW -DRECOMP_MEM_QUAL= -DNFS_X87_LOCAL -DNFS_X87_LW
 -I$SDK/recomp32 -I$GEN"
export GUEST
# (with `fo2recomp lift --clif`: also the thunks that give the Cranelift-compiled functions their C names)
# FO2_CLIF_DUAL=1 (diagnostics): the clang copies of the Cranelift-compiled functions too (clifc_*.c, renamed)
CLIFPAT='clif2?_thunks'; [ "${FO2_CLIF_DUAL:-0}" = 1 ] && CLIFPAT='clif2?_thunks|clifc2?_(d3dx_)?recomp_[0-9]+'
ls -S "$GEN" | grep -E "^(d3dx_)?(recomp_[a-z0-9_]+|$CLIFPAT)\.c$" | while read -r f; do
    o=$OUT/guest/${f%.c}.o
    [ "$o" -nt "$GEN/$f" ] || echo "$f"
done > "$OUT/guest.todo"
# Jobs start while their estimated memory fits: clang's peak grows with the size of the file (about
# MEM_BASE MB + MEM_PER_MB MB per MB of C), and the budget is what was free at the start (MemAvailable)
# less a reserve, or FO2_MEM_MB. A file that does not fit next to the running ones waits for a smaller one
# to be skipped to; a compile the kernel kills (out of memory) runs again with nothing beside it (counted
# as the whole budget while it runs).
MEM_BASE=${FO2_MEM_BASE:-130}; MEM_PER_MB=${FO2_MEM_PER_MB:-70}  # PC and R36S, clang 18 -O2
AVAIL=$(awk '/^MemAvailable:/ { print int($2 / 1024) }' /proc/meminfo 2>/dev/null || echo 0)
BUDGET=${FO2_MEM_MB:-$(( AVAIL - ${FO2_RESERVE_MB:-96} ))}
NTODO=$(wc -l < "$OUT/guest.todo")
echo "guest: $NTODO files to compile, up to $JOBS at a time within $BUDGET MB"
est() { echo $(( MEM_BASE + MEM_PER_MB * $(wc -c < "$GEN/$1") / 1000000 )); }
compile() {  # compile <file>: one guest file, in the background; its pid in $!
    ( f=$1; b=${f%.c}; s=$(date +%s)
      x=""; if [ "${FO2_CLIF_DUAL:-0}" = 1 ]; then
          case "$f" in clifc*_d3dx_*) x="-include $GEN/d3dx_clif_rename.h -include $GEN/d3dx_clif2_rename.h" ;;
              clifc*) x="-include $GEN/clif_rename.h -include $GEN/clif2_rename.h" ;; *_thunks.c) x="-DFO2_CLIF_DUAL" ;; esac
      fi
      if $CLANG $TGT -c "$GEN/$f" -o "$OUT/guest/$b.o.tmp" $OPT $GUEST $x 2> "$OUT/guest/$b.log"; then
          mv -f "$OUT/guest/$b.o.tmp" "$OUT/guest/$b.o"; echo "  CC $f $(( $(date +%s) - s ))s"
      else
          rc=$?; rm -f "$OUT/guest/$b.o.tmp"; exit $rc
      fi ) &
}
todo=$(cat "$OUT/guest.todo"); running=""; used=0; done_n=0; alone=""
while [ -n "$todo" ] || [ -n "$running" ]; do
    # reap: each running entry is pid:mb:file
    still=""
    for e in $running; do
        pid=${e%%:*}; rest=${e#*:}; mb=${rest%%:*}; f=${rest#*:}
        if kill -0 "$pid" 2>/dev/null; then still="$still $e"; continue; fi
        rc=0; wait "$pid" || rc=$?
        used=$(( used - mb ))
        if [ "$rc" = 0 ]; then done_n=$(( done_n + 1 )); echo "  [$done_n/$NTODO]"
        elif { [ "$rc" -ge 128 ] || grep -qiE "killed|signal" "$OUT/guest/${f%.c}.log"; } && [ "$alone" != "$f" ]; then
            echo "  KILLED $f (signal $(( rc - 128 ))): again, alone"; alone=$f; todo="$f
$todo"
        else echo "  FAILED $f"; head -5 "$OUT/guest/${f%.c}.log"; wait; exit 255
        fi
    done
    running=$still
    # start what fits, largest first; a file to run alone waits for an empty machine
    n=$(echo $running | wc -w); left=""
    for f in $todo; do
        m=$(est "$f")
        if [ "$f" = "$alone" ]; then
            if [ "$n" = 0 ]; then compile "$f"; running="$running $!:$BUDGET:$f"; used=$(( used + BUDGET )); n=1
            else left="$left $f"; fi
        elif [ "$n" -lt "$JOBS" ] && { [ "$n" = 0 ] || [ $(( used + m )) -le "$BUDGET" ]; }; then
            compile "$f"; running="$running $!:$m:$f"; used=$(( used + m )); n=$(( n + 1 ))
        else left="$left $f"; fi
    done
    todo=$(echo $left)
    [ -n "$running" ] && sleep 1
done

echo "runtime: host, guest runtime, D3D9 layer, MojoShader"
# ---- host: SDL2 host, guest runtime, D3D9 -> GLES 2 layer, MojoShader (FO2_HOST_JOBS at a time, default 2:
#      their memory on a handheld is not measured yet)
COPT="-O2 -DNDEBUG -fno-strict-aliasing -ffp-contract=off -ffunction-sections"
MOJODEF="-DSUPPORT_PROFILE_ARB1=0 -DSUPPORT_PROFILE_ARB1_NV=0 -DSUPPORT_PROFILE_HLSL=0 -DSUPPORT_PROFILE_METAL=0
 -DSUPPORT_PROFILE_D3D=0 -DSUPPORT_PROFILE_BYTECODE=0 -DSUPPORT_PROFILE_SPIRV=0 -DSUPPORT_PROFILE_GLSPIRV=0
 -DMOJOSHADER_DEPTH_CLIPPING -DMOJOSHADER_FLIP_RENDERTARGET"
SDLINC="-I$SDK -I$SDK/SDL2"
GLESINC="-I$R/d3d9_gles -I$MOJO -I$SDK/dxvk -I$DXVK -I$DXVK/windows -I$DXVK/directx $SDLINC"
APPINC="-I$HDR -I$SDK/dxvk -I$R/host -I$R/d3d9_gles -I$R/guest -I$R/native -I$SDK/recomp32 -I$SDK/win32hle $SDLINC
 -isystem $DXVK -isystem $DXVK/windows -isystem $DXVK/directx"
APPDEF="-DRECOMP_TLS=__thread -DRECOMP_TLS_STRUCT -DNFS_PARALLEL_GUEST -DNFS_FIXED_GUEST_BASE=0x1000000000ULL
 -DNFS_R36S -DNFS_GLES -DNFS_D3D9_BACKEND -DNFS_SDL_AUDIO -DRECOMP_STRICT_ICALL -DRECOMP_X87_WINDOW -DFO2_D3DX_LIFTED $MOJODEF"
# one line each: the unit list below is one line per unit
MOJODEF=$(echo $MOJODEF); GLESINC=$(echo $GLESINC); APPINC=$(echo $APPINC); APPDEF=$(echo $APPDEF)
{
    echo "$R/d3d9_gles/d3d9_gles.cpp|-x c++ -std=c++17 $COPT $MOJODEF -DNFS_R36S -DNFS_GLES $GLESINC"
    for s in host/main.cpp guest/guest_runtime.cpp guest/d3d9_bridge.cpp; do
        echo "$R/$s|-x c++ -std=c++17 $COPT $APPDEF $APPINC"
    done
    for s in native/port_native.c native/fo2_video.c; do echo "$R/$s|$COPT $APPDEF $APPINC"; done
    for s in mojoshader.c mojoshader_common.c profiles/mojoshader_profile_common.c profiles/mojoshader_profile_glsl.c; do
        echo "$MOJO/$s|$COPT $MOJODEF -DNFS_R36S -DNFS_GLES -I$MOJO"
    done
} | tr '\n' '\0' | xargs -0 -P "${FO2_HOST_JOBS:-2}" -n 1 sh -c '
    src=${1%%|*}; fl=${1#*|}; b=$(basename "${src%.*}")
    if $CLANG $TGT -c "$src" -o "$OUT/host/$b.o" $fl 2> "$OUT/host/$b.log"; then echo "  CC $b"
    else echo "  FAILED $b"; grep -m 15 "error:" "$OUT/host/$b.log"; exit 255; fi' sh

# ---- GLES, EGL and SDL2 link stubs with the device libraries' sonames (the real ones are loaded at run time)
stub() {  # stub <soname> <header> <prefix before the name> <name pattern>: one empty function per entry point
    tr '\r\n' '  ' < "$2" | grep -oE "$3 +$4 *\(" | grep -oE "$4" | sort -u | sed 's/.*/void &(void){}/' > "$OUT/stubs/$1.c"
    $CLANG $TGT -shared -fPIC -fuse-ld=lld -nostdlib -o "$OUT/stubs/$1" "-Wl,-soname,$1" "$OUT/stubs/$1.c"
}
stub libGLESv2.so.2 "$SDK/GLES2/gl2.h" GL_APIENTRY 'gl[A-Za-z0-9_]+'
stub libEGL.so.1 "$SDK/EGL/egl.h" EGLAPIENTRY 'egl[A-Za-z0-9_]+'
cat "$SDK"/SDL2/SDL*.h > "$OUT/stubs/sdl_all.h"
stub libSDL2-2.0.so.0 "$OUT/stubs/sdl_all.h" SDLCALL 'SDL_[A-Za-z0-9_]+'

# ---- link (libstdc++ and libgcc static: the handhelds' own libstdc++ can be older than the kit's)
echo "link"
# the Cranelift backend's runtime helpers (layout checks; nothing calls them without --clif) and its objects
if [ ! "$OUT/guest/clif_rt.o" -nt "$R/guest/clif_rt.c" ]; then
    $CLANG $TGT -c "$R/guest/clif_rt.c" -o "$OUT/guest/clif_rt.o" $OPT $GUEST || { echo "  FAILED clif_rt.c"; exit 1; }
fi
CLIFOBJ=$(ls "$GEN"/*clif_t*.o "$GEN"/*clif2_t*.o 2>/dev/null || true)
# Code layout: the functions named in config/hot_order.txt (one symbol per line) are placed first and together, so the
# code a race runs takes fewer TLB pages and cache lines (every function has its own section: -ffunction-sections, and
# fo2recomp's Cranelift objects). FO2_HOT_ORDER=0 links without it.
ORDER=""
if [ "${FO2_HOT_ORDER:-1}" != 0 ] && [ -f "$K/src/config/hot_order.txt" ]; then
    ORDER="-Wl,--symbol-ordering-file=$K/src/config/hot_order.txt -Wl,--no-warn-symbol-ordering"
fi
$CLANG $TGT -fuse-ld=lld -o "$OUT/fo2.aarch64.tmp" "$OUT"/host/*.o "$OUT"/guest/*.o $CLIFOBJ $ORDER \
    "$OUT/stubs/libSDL2-2.0.so.0" "$OUT/stubs/libGLESv2.so.2" "$OUT/stubs/libEGL.so.1" \
    -static-libgcc -Wl,-Bstatic -lstdc++ -Wl,-Bdynamic -lpthread -ldl -lrt -lm -rdynamic -no-pie -Wl,--allow-shlib-undefined
mv -f "$OUT/fo2.aarch64.tmp" "$OUT/fo2.aarch64"
echo "built $OUT/fo2.aarch64 ($(wc -c < "$OUT/fo2.aarch64") bytes)"
