## Notes

Thanks to Bugbear Entertainment for FlatOut 2. This port runs the game's own code, statically recompiled to ARM64.
It ships no game files and no code built from the game: the first launch builds `fo2.aarch64` on your console from
your own `FlatOut2.exe` and `d3dx9_30.dll`, with the compiler kit in `fo2kit.squashfs` (about 35 minutes on an R36S,
once; it needs 400 MB free on the card and 30% battery or the charger). A build cut short carries on at the next launch.

The game must be version 1.2 (v2.1.0.9), such as the GOG or Zoom Platform release. Copies protected by a DRM
(the retail CDs' SecuROM or StarForce) are refused. If your copy has no `d3dx9_30.dll`, take it from a Windows PC:
`C:\Windows\SysWOW64\d3dx9_30.dll`.

Source code and more settings: https://github.com/badcats72/flatout2-portmaster

## Controls

| Button | Action |
|--|--|
| Left stick / d-pad | Steer (analog) |
| South button | Accelerate, confirm |
| West button | Brake, reverse |
| East button | Handbrake, back |
| North button | Reset the car |
| R1 | Nitro |
| R2 / L2 | Shift up / down |
| Select | Change camera |
| Start | Pause |
| Select + L1 | Swap A/B and X/Y, remembered (if your buttons are the wrong way round) |
| Select + Start | Quit |
