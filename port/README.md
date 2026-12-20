## Notes

Thanks to Bugbear Entertainment for FlatOut 2. This port runs the game's own code, statically recompiled to ARM64.
It ships no game files and no code built from the game: the first launch builds `fo2.aarch64` on your console from
your own `FlatOut2.exe` and `d3dx9_30.dll`, with the compiler kit in `fo2kit.squashfs` (or `fo2kit-zstd.squashfs`) (about 35 minutes on an R36S,
once; it needs 400 MB free on the card and 30% battery or the charger). A build cut short carries on at the next launch.

The game must be version 1.2 (v2.1.0.9), such as the GOG or Zoom Platform release. Copies protected by a DRM
(the retail CDs' SecuROM or StarForce) are refused. The GOG release has no `d3dx9_30.dll`: copy it from a Windows PC
(`C:\Windows\SysWOW64\d3dx9_30.dll`, the 32-bit one) into `ports/flatout2/gamedata`, next to `FlatOut2.exe`.

Source code and more settings: https://github.com/badcats72/flatout2-portmaster

## Controls

| Button | Action |
|--|--|
| Left stick / d-pad | Steer (analog) |
| Bottom (B) | Accelerate, confirm |
| Left (Y) | Brake, reverse; extra action in menus |
| Right (A) | Handbrake, back |
| Top (X) | Reset the car |
| R1 | Nitro |
| L1 | Look back |
| L2 | Player list |
| R2 / L3 | Shift up / down |
| Select | Change camera |
| Start | Pause |
| Select + L1 | Swap A/B and X/Y, remembered (if your buttons are the wrong way round; also in Options > Controller options) |
| Select + Start | Quit |

The layout is the PlayStation 2 release's, by position. Options > Game options also has a frame rate limit (30, 60, 90 or 120 FPS).
