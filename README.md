# FlatOut 2 for ARM64 handhelds

FlatOut 2 (PC) statically recompiled to native ARM64 Linux, as a PortMaster port. You provide the game files; at the first launch the port builds the game from them on your console (about 35 minutes on an R36S, once). The port itself contains nothing of the game.

**Transparency:** this port was developed entirely with Claude, Anthropic's AI, which wrote the code. My own part was testing it on real consoles, analysing the results and proposing improvements.

> **New in 2.4.0:** the game is built on the console at first launch from your own game files (about 35 minutes, once); PlayStation 2 controls with the console's own button legend; no stretching on any screen shape, with the race HUD at the screen's edges; the screen's native resolution with a render scale option; a frame rate limit (30/60/90/120) and a face-button swap in the options; d-pad steering on every console. **New in 2.3.2:** the launcher works on more systems: muOS (finds its PortMaster and the `ports/flatout2` folder) and ZyperOS on the GKD Pixel II (no Wayland there); see [Other systems](#other-systems). **New in 2.3.1:** fixes the game falling back to its highest graphics settings on muOS (races could hang while loading on 1 GB consoles). **New in 2.3.0:** [online multiplayer](#online-multiplayer) through OpenSpy, with other consoles and with PC players. **New in 2.2.0:** the port shows its version at launch. **New in 2.1.0:** the port accepts other releases of the game (GOG, Steam, retail patch 1.2), see [What you need](#what-you-need). **New in 2.0.0:** [LAN multiplayer](#lan-multiplayer) between consoles and with a Windows PC, and native gamepad support with **analog steering** (progressive d-pad steering on consoles without a stick). [Download it from the Releases](https://github.com/badcats72/flatout2-portmaster/releases/latest).

<!-- SCREENSHOTS: one per console, same place in the game, FPS counter visible -->

| RG34XX-SP | RG351P | GKD Pixel II |
|---|---|---|
| <a href="images/rg34xx-sp-v1.1.0.png"><img src="images/rg34xx-sp-v1.1.0.png" height="220" alt="RG34XX-SP"></a> | <a href="images/rg351p-v1.1.0.png"><img src="images/rg351p-v1.1.0.png" height="220" alt="RG351P"></a> | <a href="images/gkd-pixel2-v1.1.0.png"><img src="images/gkd-pixel2-v1.1.0.png" height="220" alt="GKD Pixel II"></a> |

Click an image to see it at its real resolution.

## Tested consoles

| Console | Chip | CPU | GPU | OS | Render size | Average FPS | Min | 1% low |
|---|---|---|---|---|---|---|---|---|
| Anbernic RG34XX-SP (2 GB) | H700 | Cortex-A53 | Mali-G31 MP2 | Knulli Scarab | 648x432 | 52 | 40 | 20 |
| Anbernic RG34XX-SP (2 GB) | H700 | Cortex-A53 | Mali-G31 MP2 | muOS 2606.0 | 648x432 | 52 | 35 | 29 |
| Anbernic RG351P | RK3326 | Cortex-A35 | Mali-G31 MP2 | dArkOS | 480x320 | 33 | 20 | 18 |
| GKD Pixel II | RK3326S | Cortex-A35 | Mali-G31 2EE | RogueOS | 640x480 | 36 | 23 | 17 |
| GKD Pixel II | RK3326S | Cortex-A35 | Mali-G31 2EE | ZyperOS | 640x480 | 30 | 17 | 16 |

Since 2.4.0 the game renders at the screen's own resolution by default, and the picture keeps its shape on every screen (FlatOut 2 was made for 4:3 and was stretched before): in a race the 3D fills a wide screen and shows more at the sides (on a square one, more above and below), and the HUD stays at the screen's edges; menus and loading screens are 4:3 with bars.

Measured with the port's own FPS counter by playing one lap on the same track with the same car, in similar driving, with busy moments and quiet ones. The Knulli, dArkOS and RogueOS figures are the ones on the screenshots above (taken with 1.1.0; 2.0.0 runs at the same speed); the muOS and ZyperOS ones were measured with 2.3.2 (see [Other systems](#other-systems)). Expect some variation between races.

### Version 1.0.0 against 1.1.0 and 2.0.0

Same track, same car, one lap each time. Version 2.0.0 adds LAN multiplayer and the gamepad on top of 1.1.0, with the same performance.

| Console | Average FPS | Min | 1% low |
|---|---|---|---|
| RG34XX-SP | 39 → 52 | 28 → 40 | 23 → 20 |
| RG351P | 26 → 33 | 15 → 20 | 15 → 18 |
| GKD Pixel II | 25 → 36 | 12 → 23 | 12 → 17 |

Version 1.0.0 was limited to 30 FPS on the RG351P and the GKD Pixel II; versions 1.1.0 and 2.0.0 are not. The two RG351P runs were made on two consoles of the same model.

| | RG34XX-SP | RG351P | GKD Pixel II |
|---|---|---|---|
| 1.0.0 | <a href="images/rg34xx-sp.png"><img src="images/rg34xx-sp.png" height="160" alt="RG34XX-SP, 1.0.0"></a> | <a href="images/rg351p.png"><img src="images/rg351p.png" height="160" alt="RG351P, 1.0.0"></a> | <a href="images/gkd-pixel2.png"><img src="images/gkd-pixel2.png" height="160" alt="GKD Pixel II, 1.0.0"></a> |
| 1.1.0 / 2.0.0 | <a href="images/rg34xx-sp-v1.1.0.png"><img src="images/rg34xx-sp-v1.1.0.png" height="160" alt="RG34XX-SP, 1.1.0"></a> | <a href="images/rg351p-v1.1.0.png"><img src="images/rg351p-v1.1.0.png" height="160" alt="RG351P, 1.1.0"></a> | <a href="images/gkd-pixel2-v1.1.0.png"><img src="images/gkd-pixel2-v1.1.0.png" height="160" alt="GKD Pixel II, 1.1.0"></a> |

### Other systems

The muOS and ZyperOS figures in [Tested consoles](#tested-consoles) were measured with the 2.3.2 launcher, on the same race:

<a href="images/rg34xx-sp-muos-v2.3.2.png"><img src="images/rg34xx-sp-muos-v2.3.2.png" height="160" alt="RG34XX-SP, muOS, 2.3.2"></a>

- **muOS:** runs like Knulli. If the game does not start at all, see [Install](#install): its files must be executable.
- **ZyperOS (GKD Pixel II):** slower than RogueOS. The game is limited by the CPU on this chip, and ZyperOS runs it at up to 1296 MHz where RogueOS goes to 1512 MHz (worth about 12% in a test on RogueOS); the kernel and graphics driver differ too.


**R36S (dArkOS RE):** tested. The first launch builds the game in about 34 minutes; a race then runs at 36 to 42 FPS on average (two test races, car not steered). [Screenshot](images/r36s.png). It uses the community fix of [Coreilabs](https://github.com/coreilabs/flatout2-fix-r36s-darkosEN), built into the launcher (KMSDRM video, ALSA sound, 640x480, the text console released while the game runs).

Other consoles are not tested. The launcher tries to adapt to the screen and video driver of an unknown console, but it may need work: please open an issue with your console, your OS and `ports/flatout2/log.txt`.

## What you need

You must own the game. This port does not contain any of its data.

The game must be **version 1.2** (v2.1.0.9): the GOG and Zoom Platform releases are, with the same code. The port is built from your own `FlatOut2.exe`, so other builds of the game are refused at the first launch (they would not run), and so are executables packed or encrypted by a DRM (the retail CDs' SecuROM or StarForce): the port does not remove protections.

### d3dx9_30.dll

The game also needs `d3dx9_30.dll`, next to `FlatOut2.exe` (so in `ports/flatout2/gamedata/`). It is a Microsoft DirectX file: the port cannot include it. **The GOG release does not have it** (its game folder has no copy), so GOG players always need one of the two ways below; check whether your release has it. Either:

- **From a Windows PC:** copy `C:\Windows\SysWOW64\d3dx9_30.dll` (the 32-bit one: not the one in `System32`).
- **From Microsoft:** download the [DirectX End-User Runtimes (June 2010)](https://www.microsoft.com/en-us/download/details.aspx?id=8109) (`directx_Jun2010_redist.exe`, 96 MB). Open it with [7-Zip](https://www.7-zip.org/), then open `Apr2006_d3dx9_30_x86.cab` inside it: the DLL is in there.

If the DLL is missing, the launcher says so when it starts.

## Install

1. Install the port with PortMaster, or copy the launcher `FlatOut 2.sh` and the `flatout2` folder from the release zip into your `ports` folder.
2. Copy everything from your game's folder into `ports/flatout2/gamedata/`. About 3 GB are needed. A folder copied inside `gamedata/` (the game's folder itself, or a GOG installer's `app` folder) is found too: its content is moved up at the first launch.
3. Start `FlatOut 2` from the Ports menu. The first launch builds the game from your `FlatOut2.exe` and `d3dx9_30.dll`, on PortMaster's patcher screen: about 35 minutes on an R36S, once. It needs 400 MB free on the card (freed again at the end, apart from the 39 MB program) and 30% battery or the charger. If the build is cut short (power, battery), the next launch carries on where it stopped. Its log is `ports/flatout2/build.log`.

**muOS:** if nothing happens when you start the game, the files lost their "executable" right on the way (a copy from a PC onto muOS's ext4 card can do that). Make `FlatOut 2.sh` and `flatout2/fo2.aarch64` executable over SSH: `chmod +x "/mnt/mmc/ROMS/Ports/FlatOut 2.sh" /mnt/mmc/ports/flatout2/fo2.aarch64`.

The first race after an install or an update can stutter for a moment: the port is filling its shader cache. It does not come back afterwards.

### Updating

Install the new release over the old one: your game files and your saves stay as they are. The first launch after an update builds the game again, since the kit that builds it changed. From 1.x, also delete the old launchers if you have them (`FlatOut 2 [RK3326 - 30 FPS].sh`, `FlatOut 2 [H700 - FPS Unlock].sh`).

## Controls

The console is seen by the game as an Xbox gamepad: **steering is analog** on the left stick. On consoles without a stick, the d-pad steers progressively, like a stick pushed by the thumb. A small dead zone ignores a stick that drifts at rest.

The buttons follow the PlayStation 2 release of the game, by position: the bottom button accelerates as the PS2's cross did, the left one brakes as its square did, and so on. The menus show the letters printed on the console (Nintendo layout, as on the R36S: B at the bottom, A on the right, Y on the left, X at the top).

| Button | In a race | In the menus |
|---|---|---|
| Left stick / d-pad | Steer | Move |
| Bottom (B) | Accelerate | Confirm |
| Left (Y) | Brake, reverse | Extra action (test car, track info) |
| Right (A) | Handbrake | Back |
| Top (X) | Reset the car | |
| R1 | Nitro | |
| L1 | Look back | |
| L2 | Player list | |
| R2 / L3 | Shift up / down (manual gearbox) | |
| Select | Change camera | |
| Start | Pause | Back |

The game's own Options > Controls menu can remap the controls and set the steering's dead zone, saturation and sensitivity. Your changes are kept. Two settings of the port are in the game's options:

- **Options > Game options > Render scale:** 100% (the screen's own resolution, the default on every console), 90, 75 or 50%, each shown with the size it gives. It applies at the next start (`render_scale.txt`). A lower scale is faster and softer.
- **Options > Game options > Frame rate limit:** 30, 60 (default), 90 or 120 FPS. It applies at once and is kept (`frame_cap.txt`). The screen's refresh rate still limits what you see.
- **Options > Game options > Menus:** *4:3* (the default: menus and loading screens keep the game's shape, with bars) or *Full screen* (stretched to a wide or square screen). Races are not affected. Shown only on screens that are not 4:3 (`menu_stretch.txt`).
- **Options > Controller options > Face buttons:** *Swapped* exchanges A/B and X/Y, for systems that report them the other way round (the same as Select + L1).

| Combination | Action |
|---|---|
| **Select + L1** | Swaps A/B and X/Y, remembered (as the Face buttons option). Use it once if your buttons are the wrong way round |
| **L2 + R2** | Shows or hides the FPS counter, which counts from that moment |
| **L1 + R2** | Screenshot, saved as `ports/flatout2/screenshot_N.ppm` |
| **Select + Start** | Quit |

## Online multiplayer

Races over the Internet through [OpenSpy](https://openspy.net), the community replacement of the closed GameSpy servers. In the game, choose Multiplayer, then **Online (PC)** or **Online (Zoom Platform)**: OpenSpy keeps the rooms of the PC (Steam, GOG) and Zoom Platform releases in two separate lists, and a room you create appears in the list you picked. Then *Find Games* to join a room, or *Create Game* to host one. Tested between an RG34XX-SP and a GKD Pixel II, and by joining a PC player's room.

- Your name online is the name of the game profile you chose at start-up.
- Only players with the same game data can see each other's rooms (the game compares a checksum of its main script).
- Without a network, the game starts and plays as usual: only the online menu cannot connect. `FO2_ONLINE=0` in `fo2.env` takes the online entry out of the menu.
- The online support comes from [MisterRnobe](https://github.com/MisterRnobe) (see [Other platforms](#other-platforms)).

## LAN multiplayer

Up to 8 players over the same Wi-Fi network: in the game, choose Multiplayer, then LAN. One console creates the game, the others join it. Tested with four consoles (RG34XX-SP, GKD Pixel II, two RG351P) and a Windows PC running the GOG / Zoom version, which can host or join.

- The launcher turns off the Wi-Fi's power saving while the game runs (it delayed packets long enough to drop players), and puts it back on exit.
- **On a Windows PC:** the network must be set as private, and VPN adapters such as Radmin VPN can take the game's traffic away from your Wi-Fi: quit them before playing.
- **RG351P on dArkOS:** turn on zram (swap) in the system's options, or the console can run out of memory when a LAN race starts.
- The game uses UDP ports 23756 and 23757.

## What this port adds

- The port's version shown for the first seconds of the game. Updates come through PortMaster: the port does not look for them itself.
- A 100% save in profile slot 8, named **TEST**: every car and every event unlocked, to try the whole game at once.
- A fourth chase camera, close to the car.
- Native FMV decoding through the console's FFmpeg (no FFmpeg, no videos).
- Sparks and particles filtered to hide a rendering glitch.

## Known problems

- Online play is new in 2.3.0 and few people play FlatOut 2 online: the room lists are often empty.
- On weak Wi-Fi, a console can lose its connection during a LAN or online race.
- Small graphical glitches can appear with the sparks when cars touch.
- On RK3326 consoles, big crashes can still drop the frame rate for a moment.
- Short silences can remain in the music during loading screens.

## Roadmap

- **Graphics:** fix the spark glitches.
- **Performance:** the heaviest moments on small chips.
- More consoles and screen formats (16:9), with your reports.
- A way to change the game's language.

## Version

Current version: **2.4.0**. See the [Releases](https://github.com/badcats72/flatout2-portmaster/releases) for what changed.

## Advanced settings

Optional file `ports/flatout2/fo2.env`, one `VARIABLE=value` per line:

| Variable | Effect |
|---|---|
| `FO2_RENDER=640x480` | Render size, any shape (by default the screen's own, times the render scale) |
| `FO2_RENDER_SCALE=75` | Render scale in percent until one is chosen in the options |
| `FO2_WIDESCREEN=0` | No shape correction: the picture is 4:3 with black bars on screens of another shape (`FO2_STRETCH=1`: stretched, as up to 2.3.0) |
| `FO2_MENU_STRETCH=1` | Menus stretched to the screen until a choice is made in the options (0, the default: 4:3 with bars) |
| `FO2_MAX_FRAME_MS=0` | Game-clock cap off: in a race a slow frame brings all its game time (more physics steps) instead of at most 40 ms of it (the default; brief slow motion instead) |
| `FO2_HUD_EDGES=0` | Race HUD in the 4:3 middle of a wide or square screen instead of at its edges |
| `FO2_SWAP_ABXY=1` | Start with A/B and X/Y swapped |
| `FO2_BUTTON_LABELS=xbox` | Button letters in the menus for a console labelled like an Xbox pad (A at the bottom). `playstation` shows the PS2's symbols, `keys` the PC's keyboard keys. Default `nintendo` (B at the bottom) |
| `FO2_PAD_LAYOUT=pc` | L2 shifts down as up to 2.3.0, and the 2.x pad bindings are kept (no look back or player list on the shoulders) |
| `FO2_PORT_OPTIONS=0` | Leaves the game's options menus as they are (no Frame rate limit or Face buttons entries) |
| `FO2_KEEP_SETTINGS=1` | Keep the game's own graphics settings (the launcher otherwise forces the lowest) |
| `NFSU2_SHOW_FPS=1` | FPS counter on at launch |
| `FO2_STICK_DEADZONE=15` | Stick dead zone in percent (15 by default). Raise it if your stick drifts |
| `FO2_DPAD_RAMP_MS=150` | Time for the d-pad to reach full steering, in milliseconds (0: at once) |
| `FO2_DIRECTINPUT_PAD=0` | Keyboard controls of 1.x (digital steering) instead of the gamepad |
| `FO2_LAN=0` | LAN off |
| `FO2_ONLINE=0` | Online entry taken out of the multiplayer menu |
| `FO2_WIFI_AWAKE=0` | Leave the Wi-Fi's power saving on during LAN games |
| `FO2_NET_TRACE=1` | Logs every online connection (sent and received data) in `log.txt`, for diagnosing a network problem |
| `FO2_ANY_EXE=1` | Build from a `FlatOut2.exe` of another version than 1.2 (for testing only: it will most likely crash). Protected executables stay refused |
| `FO2_FX_CACHE=0` | Pass cache off: every effect pass runs d3dx9's own state setup again, as up to 2.3.0. Only for diagnosing a rendering problem |
| `FO2_THREADS=1` | The build's translation step on one core (less memory; it uses one by itself below 560 MB free) |
| `NFSU2_PARALLEL_THREADS=` | Empty: the sound engine's threads take turns with the game again, as in 1.0.0. Only for diagnosing a sound problem |

## Source code

The code of the port is in this repository, under the MIT license (see `LICENSE`). To change it and rebuild it, see [BUILD.md](BUILD.md). Neither the repository nor the release holds game files, code generated from the game or a program built from it: your console builds `fo2.aarch64` at the first launch, with the kit described in [kit/README.md](kit/README.md).

## Credits

Bugbear Entertainment and Empire Interactive made the game. The OpenSpy online support comes from [MisterRnobe](https://github.com/MisterRnobe). The R36S launcher profile comes from the community fix by [Coreilabs](https://github.com/coreilabs/flatout2-fix-r36s-darkosEN) (MIT). The recompilation runtime comes from the [NFSU2 recompiled port](https://github.com/manuelpllull/nfsu2-recompiled-r36s) (MIT), built with [pcrecomp](https://github.com/sp00nznet/pcrecomp) (MIT), with MojoShader (zlib) and stb (public domain or MIT). FFmpeg is the console's own. See `THIRD_PARTY_NOTICES.md`.

This project is not affiliated with or endorsed by the game's rights holders. FlatOut is a trademark of its respective owner.

## Other platforms

A native **macOS and iOS** version, based on this port, is developed by MisterRnobe in [his fork](https://github.com/MisterRnobe/flatout2-portmaster).
