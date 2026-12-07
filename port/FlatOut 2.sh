#!/bin/bash
# FlatOut 2 (PC), its own code recompiled to ARM64. The first launch builds fo2.aarch64 on the console from the
# player's FlatOut2.exe and d3dx9_30.dll (tools/patchscript, about 30 minutes on an R36S); tools/fo2_setup.sh has
# the rest (finding the game files, per-console settings).

XDG_DATA_HOME=${XDG_DATA_HOME:-$HOME/.local/share}

if [ -d "/opt/system/Tools/PortMaster/" ]; then
  controlfolder="/opt/system/Tools/PortMaster"
elif [ -d "/opt/tools/PortMaster/" ]; then
  controlfolder="/opt/tools/PortMaster"
elif [ -d "$XDG_DATA_HOME/PortMaster/" ]; then
  controlfolder="$XDG_DATA_HOME/PortMaster"
else
  controlfolder="/roms/ports/PortMaster"
fi

source "$controlfolder/control.txt"
[ -f "${controlfolder}/mod_${CFW_NAME}.txt" ] && source "${controlfolder}/mod_${CFW_NAME}.txt"
get_controls

GAMEDIR=/$directory/ports/flatout2
cd "$GAMEDIR" || exit 1
> "$GAMEDIR/log.txt" && exec > >(tee "$GAMEDIR/log.txt") 2>&1

source "$GAMEDIR/tools/fo2_setup.sh"
fo2_files || exit 1
fo2_build || exit 1
fo2_settings

export SDL_GAMECONTROLLERCONFIG="$sdl_controllerconfig"
$GPTOKEYB "fo2.aarch64" &
pm_platform_helper "$GAMEDIR/fo2.aarch64"
./fo2.aarch64 --cap="${FO2_CAP:-$DEFAULT_CAP}"

fo2_restore
pm_finish
