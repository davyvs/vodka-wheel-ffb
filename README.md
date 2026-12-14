# VODKA Wheel + Force Feedback (stuur-ffb) 0.4.2

**Download:** the latest zip is on the [Releases page](https://github.com/davyvs/vodka-wheel-ffb/releases/latest).

Play VODKA with a racing wheel and pedals, with force feedback calculated from what your car does:

- **Steering:** your wheel and pedals show up in the game as a controller called "Stuur (FFB)". The game's stick dead zone is compensated, so the car reacts to the smallest turn of the wheel.
- **Force feedback:**
  - **Centring:** the wheel centres once the car rolls.
  - **Corners:** weight builds with the sideways g-force.
  - **Grip:** the wheel goes light when the front tyres slide (understeer), and follows a slide when you need to countersteer.
- **Details:**
  - **Road:** small kicks and buzz from the car rolling and pitching over the surface, plus a faint road feel that grows with speed.
  - **Understeer:** a scrub vibration from the front tyres.
  - **Knocks:** on bumps, landings and crashes.
  - **Game vibration:** the game's own controller vibration comes through on the wheel.

Forces are updated 100 times a second and glide to new values, so they feel smooth even though the game itself runs at about 30 frames a second.

This is an early version, tested on one Fanatec ClubSport wheel base. Keep your hands on the wheel the first time you drive with it.

## Requirements

- **[VODKA](https://github.com/skuza-oss/vodka/releases/latest)** with the game build 1.0.2.1. Tested on VODKA 0.7.0 and 0.7.2.
- **[VISE](https://github.com/letilav0/VISE/releases/latest)**: it loads the plugin, and its ViceHook gives the plugin the car data for the force feedback.
  - VODKA 0.7.0 or newer: install it in the launcher under **Mods → VISE**.
  - Older VODKA: download `VISE-Runner-Bundle-<version>-windows-x64.zip` from the link above, extract it and double-click `Install-VISE.cmd`. It finds your VODKA folder by itself.
  - Afterwards `xinput1_4.dll`, `vise_core.dll` and `ViceHook.dll` are next to `vodka.exe`. More on the [VISE website](https://letilav0.github.io/VISE/).
- **SDL3**: install it in the VODKA launcher under **Runtimes → SDL3**. To do it by hand, download `SDL3-3.4.20-win32-x64.zip` from the [SDL 3.4.20 release](https://github.com/libsdl-org/SDL/releases/tag/release-3.4.20) (the version VODKA uses) and put `SDL3.dll` next to `vodka.exe`.
- A wheel with force feedback that works through DirectInput (most Fanatec, Logitech, Thrustmaster and Moza wheels do).
- Pedals connected to the wheel base, or on their own USB connection (for example Fanatec ClubSport Pedals over USB). The setup finds them either way.

## Install

1. Close VODKA and the launcher.
2. Open the `VODKA-Wheel-FFB-0.4.2` folder in the zip and copy what is inside it into your VODKA folder (the folder with `vodka.exe`):
   - `plugins\stuur-ffb.asi` goes into `plugins\`.
   - The `stuur` folder goes next to `vodka.exe`.
3. Run `stuur\Setup wheel.cmd` and follow the steps: centre, turn left, throttle, brake, then pick a wheel button for each Xbox button. The setup writes `stuur\mapping.txt`.
4. Start VODKA with the normal launcher. That's it.

Do **not** set `SDL_GAMECONTROLLERCONFIG` for your wheel and do not use other wheel-to-controller tools at the same time: the game would then get your wheel twice.

## Recommended wheel base settings

- **Rotation (SEN):** 900° works. 540° feels quicker; the force feedback adapts.
- **FF:** 100. Turn the strength down in `ffb.ini` instead.
- **Fanatec SPR and DPR:** 100. The plugin uses spring and damper effects, and with these at 0 or OFF you feel almost nothing.

## Tuning: `stuur\ffb.ini`

Changes are picked up within a second, also while you drive.

| Setting | Default | What it does |
|---|---|---|
| `strength` | 0.35 | Overall strength; everything scales with it |
| `cornering` | 0.6 | Weight in corners |
| `grip_peak_deg` | 7 | Lower = the wheel goes light earlier when understeering |
| `scrub` | 0.4 | Vibration of sliding front tyres |
| `road_detail` | 0.6 | Kicks and buzz from the road surface |
| `road_texture` | 0.3 | Faint steady road feel, grows with speed |
| `road_bumps` | 0.6 | Knocks on bumps and landings |
| `collisions` | 0.7 | Knocks in crashes |
| `game_rumble` | 0.5 | The game's own controller vibration |
| `damping` | 0.3 | Steering weight and calm (higher = heavier, slower) |
| `friction` | 0.1 | Friction (mostly at a standstill) |
| `steer_anti_deadzone` | 0.22 | Raise if small wheel movements do nothing, lower if the car darts around the centre |
| `steer_gain` | 1.0 | Quicker steering (prefer lowering the rotation on the base) |
| `enabled` | 1 | 0 = force feedback off; steering still works |

## Troubleshooting

- **`stuur\ffb.log`** tells you what the plugin found:
  - `wheel found`
  - `force feedback ready`
  - `virtual pad "Stuur (FFB)" added`
  - every 2 seconds while driving, a line with the car's data.
- **The game does not react to the wheel:** check that `ffb.log` says `virtual pad ... added`. If it says `no wheel yet`, run the setup again with the wheel on and in PC mode.
- **No force feedback:**
  - Check that `ffb.log` says `force feedback ready`.
  - Check that VISE is installed.
  - Check the SPR/DPR/FF settings on your base.
- **Uninstall:** delete `plugins\stuur-ffb.asi`. Your controller works as before.

## How it works

`stuur-ffb.asi` is a plugin that VISE loads.

- **Input:** it opens your wheel through SDL3, which VODKA already uses, and adds a virtual gamepad that the game drives with.
- **Force feedback:** every game tick it reads the player's car through ViceHook: speed, velocity, yaw, body rotation, front wheel angle, in the air. A separate output thread turns that into spring, damper, friction and vibration effects on the wheel through DirectInput, 100 times a second.
- **Safety:** it never uses a constant pushing force, so a wrong value can at most hold the wheel near a point, not spin it to full lock. All forces drop to zero when the game stops ticking.

The full source is in this repository (and in the zip's `source\` folder). Build it with Rust: `cargo build --release`, then copy `target\release\stuur_ffb.dll` to `plugins\stuur-ffb.asi`. With the Windows SDK installed the build also adds version information to the file. `cargo test` runs the force model on a simulated wheel and car, including the return to centre and stability at speed. `scripts\package.ps1` builds the release zip into `dist\`.

## License

GPL-3.0-or-later, see [LICENSE](LICENSE). This project is independent and not affiliated with VODKA, VISE, Fanatec or the game's developer and publisher; it contains no game files.

## Antivirus warnings

The plugin is an unsigned DLL that is loaded into the game, and `Setup wheel.cmd` starts PowerShell with `-ExecutionPolicy Bypass`. Some antivirus programs flag that kind of file without a known threat behind it (Windows Defender names ending in `!ml` are such machine-learning guesses). The source is all here; build it yourself if you prefer.

---

## Kort in het Nederlands

1. Sluit VODKA.
2. Kopieer wat in de map `VODKA-Wheel-FFB-0.4.2` in de zip staat naar je VODKA-map (waar `vodka.exe` staat).
3. Start `stuur\Setup wheel.cmd` en volg de stappen.
4. Start VODKA gewoon via de launcher.

Je hebt [VISE](https://github.com/letilav0/VISE/releases/latest) nodig (in VODKA 0.7+ via **Mods → VISE**, anders `Install-VISE.cmd` uit de zip) en SDL3 (in de VODKA-launcher onder **Runtimes**). Pedalen mogen op de stuurbasis zitten of los via USB. Bijstellen doe je in `stuur\ffb.ini`. Bij problemen kijk je in `stuur\ffb.log`.
