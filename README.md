<div align="center">

# TaskbarFlow

**Modern taskbar, volume mixer, audio controls, and display manager for Windows 10 & Windows 11.**

English | [Русский](README.ru.md)

[![Latest Release](https://img.shields.io/github/v/release/Mekotofeuka/TaskbarFlow?style=flat-square&color=6366F1)](https://github.com/Mekotofeuka/TaskbarFlow/releases/latest)
[![Platform](https://img.shields.io/badge/Windows-10%20%26%2011%20x64-0078D6?style=flat-square&logo=windows&logoColor=white)](https://github.com/Mekotofeuka/TaskbarFlow)
[![Lightweight](https://img.shields.io/badge/RAM-2%E2%80%938%20MB-2EA043?style=flat-square)](#lightweight-by-design)
[![License](https://img.shields.io/badge/License-MIT-F59E0B?style=flat-square)](LICENSE)

</div>

TaskbarFlow is a fast, free, all-in-one utility for **Windows 10 and Windows 11** that upgrades your taskbar, sound controls, and multi-monitor workflow without slowing down your PC. No heavy frameworks, no third-party dependencies, and every feature can be turned off with zero background load.

![TaskbarFlow Studio dark theme with Liquid Glass live preview](docs/images/studio-dark-en.png)

## What you get

- **Beautiful taskbar with zero flicker** — 7 built-in styles (Liquid Glass, Transparent, Blur, Acrylic, Tint, Solid, Windows default), centered icons with smooth motion synced to your monitor refresh rate (up to 240+ Hz), and no black flash when opening Start or pressing `Win+D`.
- **Full clickable system tray on every monitor** — mirrors your real tray icons, volume, network, keyboard layout, and clock onto secondary displays so every screen works like the main one.
- **Modern per-app Volume Mixer** — adjust each app's volume independently, route any app to headphones or speakers, lock app volume with one click, keep System Sounds pinned at the top, and rename audio devices directly in Windows.
- **Quick Microphone & Wireless Battery** — microphone mute, slider, live voice level, and game-safe mute hotkey, plus battery percentage for Bluetooth headphones, mice, and standard wireless HID devices right next to their names.
- **Mini Media Player & Sleep Timer** — compact Now Playing strip with track cover and playback buttons (hides automatically when nothing is playing) and a gradual Sleep Timer (15 / 30 / 60 min or any custom duration) that fades sound out, pauses media, and restores your volume.
- **Mouse-Wheel Volume & Middle-Click** — scroll over the volume icon (or empty taskbar) for silent volume control with a glass percentage capsule, automatic 1% precision below 10%, multi-monitor support, and fullscreen game protection; middle-click the volume icon to mute or a window preview to close it.
- **Glass Taskbar Flyouts & Fast Start Search** — matching glass panels for Volume, Clock & Calendar, Network speed, Keyboard Layout, Hidden Tray (`^`), live window previews, and instant built-in app & file search.
- **All-in-one Displays Control** — switch resolution, refresh rate, DPI scaling, HDR, multi-monitor layout (with 10-second safety revert), and native Night Light from one clean window.
- **Zero overhead when disabled** — turn off any module you don't need and it shuts down completely (0 threads, 0 hooks, 0 idle CPU).

![Live Liquid Glass taskbar with antialiased pill edge and clickable secondary tray mirror](docs/images/live-liquid-glass-mirror.png)

## Download & run (30 seconds)

1. Download `TaskbarFlow-v*-win-x64.zip` from [GitHub Releases](https://github.com/Mekotofeuka/TaskbarFlow/releases/latest).
2. Extract the `TaskbarFlow` folder to a permanent location (for example, `C:\Apps\TaskbarFlow`). Keep `TaskbarFlow.exe` and `TaskbarFlowHook.dll` together inside that folder.
3. **Double-click `TaskbarFlow.exe`** — the app starts immediately and opens the Settings window. Turn on **Start with Windows** in Settings if you want it to run quietly at login.

To uninstall: open Settings → **Stop and restore taskbar** (or right-click the tray icon → Exit), disable Start with Windows if enabled, and delete the folder.

> **Windows SmartScreen note:** TaskbarFlow is free open-source software without a paid code-signing certificate. On first launch, Windows SmartScreen may ask for confirmation (*More info* → *Run anyway*). Every release archive is built automatically by GitHub Actions with verifiable `SHA256SUMS.txt`.

## Settings Studio UI

Dark and light themes, English and Russian languages, and live preview. Closing the settings window unloads WebView2 completely — only the tiny background engine stays running.

| Light theme | Interactive motion curve |
| :---: | :---: |
| ![TaskbarFlow Studio light theme](docs/images/studio-light.png) | ![TaskbarFlow Studio custom animation curve editor](docs/images/studio-animation.png) |

![TaskbarFlow Studio Displays tab with per-monitor resolution, refresh rate, DPI, and HDR](docs/images/studio-displays.png)

## Lightweight by design

Measured on Windows 10 (dual 1080p monitors at 240 Hz + 75 Hz) with the Settings window closed:

| Mode | CPU (idle) | RAM |
| --- | --- | --- |
| Transparent | ~0.05% | 2.3 MB |
| Liquid Glass (Eco, auto) | ~0.05% | 7.3 MB |
| Liquid Glass (Static) | ~0.00% | 6.9 MB |
| Liquid Glass + Secondary Tray Mirror | ~0.17% | 8.0 MB |

## Support & License

TaskbarFlow is free and open-source under the [MIT License](LICENSE). If you enjoy using it, leaving a ⭐ on GitHub helps others discover the project!

Optional donations via [CryptoBot (Telegram)](https://t.me/send?start=IVlaFvgWdkxH) or crypto:

[<img width="140" height="140" alt="Donate via CryptoBot" src="https://github.com/user-attachments/assets/b910c839-ec45-486d-b7f0-05da8de41b74" />](https://t.me/send?start=IVlaFvgWdkxH)

| Network | Address |
| --- | --- |
| USDT (TRC20) | `TH8jwDmdRZmxZPSbWWnbT9EH6FFVdLVR5f` |
| USDT (BEP20) | `0xB15CDB4eDBC6264B70C72746ca579D0fB4Dc75F5` |
| TON (GRAM) | `UQBGHDKNsBj8nJODoEK5Pi993gU940BnNW9tvXIA15lzg22h` |
| BTC | `bc1qsrpd79gtc0ttkcxyapg5ue4x60qfm9rd54g9sc` |
| SOL (SPL) | `J2fdY6G4JimD2fEA685Upt4riTTJtPMfXfLBLc7H3zas` |

---

<details>
<summary><b>For developers, power users & AI automation (Build from source / CLI / JSON)</b></summary>

### Build from source

Requirements: Windows 10 or Windows 11 (x64), Rust toolchain (`x86_64-pc-windows-msvc`, edition 2024), Microsoft Edge WebView2 Runtime (only for Settings UI).

```powershell
git clone https://github.com/Mekotofeuka/TaskbarFlow.git
cd TaskbarFlow
cargo build --release --workspace
```

Place `target\release\TaskbarFlow.exe` and `target\release\TaskbarFlowHook.dll` in the same folder.

### CLI & headless JSON control

TaskbarFlow can be fully inspected and configured from scripts or AI assistants without GUI clicks:

```powershell
.\TaskbarFlow.exe --status --json
.\TaskbarFlow.exe --schema --json
.\TaskbarFlow.exe --get [key] --json
.\TaskbarFlow.exe --set taskbar_style=liquid_glass wheel_volume_mode=taskbar_empty --json
.\TaskbarFlow.exe --daemon   # background engine only
.\TaskbarFlow.exe --ui       # open Settings UI
.\TaskbarFlow.exe --stop     # stop engine and restore native taskbar
```

All settings are stored in `config.toml` next to `TaskbarFlow.exe` and reload automatically on file change (~120 ms, 0% idle polling).

</details>
