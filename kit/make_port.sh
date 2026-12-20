#!/bin/bash
# The PortMaster submission folder for FlatOut 2 (PortMaster-New ports/flatout2/), from this repository and a kit
# made by build_devkit.sh. Nothing in it comes from the game: the player's console builds fo2.aarch64.
#   bash kit/make_port.sh <kit dir> <out dir> [--whole]
# <out>/flatout2/ gets port.json, README.md, gameinfo.xml, screenshot.png, "FlatOut 2.sh" and flatout2/ (the kit as
# fo2kit.squashfs and fo2kit-zstd.squashfs; one of 90 MB or more goes in 50 MB .part.NNN chunks, as PortMaster-New
# keeps no larger file; --whole keeps it in one piece, for a test zip), its fo2kit.version, tools/, pad/ and licenses/ (flat, one LICENSE.<component>.txt each).
set -euo pipefail
REPO=$(cd "$(dirname "$0")/.." && pwd)
K=$(cd "$1" && pwd); OUT=$2; WHOLE=${3:-}
P=$OUT/flatout2; D=$P/flatout2
rm -rf "$P"; mkdir -p "$D/tools" "$D/pad" "$D/licenses"
lf() { tr -d '\r' < "$1" > "$2"; }   # (a Windows checkout has CRLF; PortMaster needs LF)

lf "$REPO/port/FlatOut 2.sh" "$P/FlatOut 2.sh"
for f in port.json README.md gameinfo.xml; do lf "$REPO/port/$f" "$P/$f"; done
cp "$REPO/images/screenshot.png" "$P/screenshot.png"; chmod 644 "$P/screenshot.png"   # r36s.png squeezed under PortMaster's 100 KB
cp "$REPO/images/cover.png" "$P/cover.png"; chmod 644 "$P/cover.png"   # the cover: another race screenshot, also under 100 KB
lf "$REPO/port/tools/patchscript" "$D/tools/patchscript"
lf "$REPO/port/tools/fo2_setup" "$D/tools/fo2_setup"
cp "$REPO"/port/pad/* "$D/pad/"
mkdir -p "$D/gamedata"; printf "Copy EVERYTHING from your game folder here (FlatOut2.exe, the .bfs files, \"filesystem\" and \"patch\"), plus d3dx9_30.dll.
" > "$D/gamedata/place_game_files_here.txt"

# The kit, twice: no one squashfs compression mounts everywhere. gzip for the R36S's 4.4 kernel (no xz/zstd squashfs
# there), zstd for kernels without zlib squashfs (Knulli on the Allwinner A133, seen on a MagicX Zero 28: its own
# rootfs is zstd). The launcher tries each (tools/patchscript). Same tree for both; the version is the gzip image's.
mksquashfs "$K" "$D/fo2kit.squashfs" -comp gzip -Xcompression-level 9 -b 1048576 -all-root -quiet -no-progress
mksquashfs "$K" "$D/fo2kit-zstd.squashfs" -comp zstd -Xcompression-level 19 -b 1048576 -all-root -quiet -no-progress
md5sum < "$D/fo2kit.squashfs" | cut -c1-12 > "$D/fo2kit.version"
for img in "$D/fo2kit.squashfs" "$D/fo2kit-zstd.squashfs"; do
    if [ "$WHOLE" != "--whole" ] && [ "$(stat -c %s "$img")" -ge 90000000 ]; then   # (90 MB read the strict way)
        split -b 50M -d -a 3 --numeric-suffixes=1 "$img" "$img.part."
        rm "$img"
    fi
done

# licenses, flat: the port, its runtime's third parties, and everything in the kit
L=$D/licenses
cp "$REPO/LICENSE" "$L/LICENSE.flatout2.txt"
cp "$REPO/THIRD_PARTY_NOTICES.md" "$L/LICENSE.third-party-notices.txt"
cp "$REPO/third_party/mojoshader/LICENSE.txt" "$L/LICENSE.mojoshader.txt"
cp "$K/bin/LICENSE.capstone" "$L/LICENSE.capstone.txt"
for e in "$K"/licenses/*; do
    n=$(basename "$e")
    if [ -d "$e" ]; then for f in "$e"/*; do echo "== $(basename "$f")"; cat "$f"; echo; done > "$L/LICENSE.$n.txt"
    else cp "$e" "$L/LICENSE.$n.txt"; fi
done
echo "$P: $(du -sh "$P" | cut -f1), $(ls "$L" | wc -l) licenses, kit $(cat "$D/fo2kit.version")"
