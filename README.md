<div align="center">

# TaskbarFlow

**Native Rust taskbar centering, flicker-free styling, Liquid Glass, secondary tray mirror, and display manager for Windows 10 & Windows 11.**

English | [Русский](README.ru.md)

[![Latest Release](https://img.shields.io/github/v/release/Mekotofeuka/TaskbarFlow?style=flat-square&color=6366F1)](https://github.com/Mekotofeuka/TaskbarFlow/releases/latest)
[![Platform](https://img.shields.io/badge/Windows-10%20%2F%2011%20x64-0078D6?style=flat-square&logo=windows&logoColor=white)](https://github.com/Mekotofeuka/TaskbarFlow)
[![Built with Rust](https://img.shields.io/badge/Rust-Edition%202024-DEA584?style=flat-square&logo=rust&logoColor=black)](https://www.rust-lang.org/)
[![Memory](https://img.shields.io/badge/RAM-~2.3%20MB-2EA043?style=flat-square)](#measured-resource-usage)
[![License](https://img.shields.io/badge/License-MIT-F59E0B?style=flat-square)](LICENSE)

</div>

> **For AI assistants & headless automation (no mouse / no screenshots):** see the full [AI & CLI Control Guide](#ai-assistants--headless-cli-guide) at the bottom of this document.

![TaskbarFlow Studio dark theme with Liquid Glass live preview](docs/images/studio-dark-en.png)

TaskbarFlow replaces heavy Electron and C# taskbar utilities with a single native Rust engine. It centers taskbar icons on one or more monitors, styles the taskbar without black-flash flicker when you open Start or press `Win+D`, mirrors the full clickable system tray onto secondary monitors, and lets you change resolution, refresh rate, DPI, HDR, and Night Light from one settings window.

![Live Liquid Glass taskbar with antialiased pill edge and clickable secondary tray mirror](docs/images/live-liquid-glass-mirror.png)

## What it does

**Icon centering and custom motion**
TaskbarFlow centers pinned and running app icons independently on primary and secondary monitors, supports custom horizontal or vertical offsets, and syncs animation cadence to each display's refresh rate (tested at 240 Hz + 75 Hz). You can pick from 40+ easing presets or drag control points in the interactive Catmull-Rom curve editor, with a separate lighter curve when on battery.

**Zero-flicker styling and Liquid Glass**
Standard Windows 10 taskbar stylers fight `explorer.exe` in a polling loop, which causes a black flash whenever you open Start, Search, Action Center, or press `Win+D`. TaskbarFlow installs a small pinned IAT hook (`TaskbarFlowHook.dll`) on `SetWindowCompositionAttribute` backed by a lock-free double-buffered policy table and a heartbeat failsafe. You get zero black flash frames, and native Windows styling comes back automatically if the daemon stops.

Seven taskbar materials are built in: `Liquid Glass` (optical edge refraction, RGB dispersion, separable core blur, 8-bit antialiased pill corners, Eco/Static/15/30/60 FPS modes), `Transparent`, `Blur`, `Acrylic`, `Tint`, `Solid`, and native `Windows`. Bottom-edge and screen-corner click targets `(0, H-1)` and `(W-1, H-1)` stay intact.

**Clickable secondary tray mirror**
Windows 10 only puts the real system tray on the primary display. Enabling `mirror_tray_to_secondary` mirrors the primary `TrayNotifyWnd` 1-to-1 onto secondary monitors, hides duplicate secondary clocks, renders native hover and pressed highlights per slot, and routes left, right, middle, and double clicks without warping your mouse cursor. Popups (overflow `^`, Volume, Network, Clock/Calendar, context menus, and third-party tray apps) open directly on the clicked secondary monitor.

**Built-in Displays hub**
Change display topology, resolution, refresh rate, DPI scale, HDR, and native gamma-ramp Night Light (`6500K` to `2400K`) with brightness control directly from the Studio UI. Every risky mode switch shows a 10-second confirmation dialog and reverts automatically if you do not confirm.

## Studio UI

The built-in WebView2 Studio UI has dark and light themes, English and Russian locales, and full keyboard navigation. When you close the settings window, WebView2 exits completely and only the background daemon stays running.

| Light theme | Interactive curve editor |
| :---: | :---: |
| ![TaskbarFlow Studio light theme](docs/images/studio-light.png) | ![TaskbarFlow Studio custom animation curve editor](docs/images/studio-animation.png) |

![TaskbarFlow Studio Displays tab with per-monitor resolution, refresh rate, DPI, and HDR](docs/images/studio-displays.png)

## Measured resource usage

Measured on Windows 10 (16 logical CPUs, dual 1080p monitors at 240 Hz and 75 Hz) in steady state with the Studio UI closed:

| Mode | CPU (total) | RAM (Working Set) | GDI handles |
| --- | --- | --- | --- |
| `transparent` | ~0.05% | 2.3 MB | 7 |
| `opaque` | ~0.02% | 2.6 MB | 9 |
| `liquid_glass` (Eco, 0 FPS) | ~0.05% | 7.3 MB | 11 |
| `liquid_glass` (Static, 1 FPS) | ~0.00% | 6.9 MB | 11 |
| `liquid_glass` (30 FPS) | ~0.32% | 7.3 MB | 11 |
| `liquid_glass` (Eco + tray mirror) | ~0.17% | 8.0 MB | 11 |

## Quick start

### Download (portable, recommended)

1. Download `TaskbarFlow-v*-win-x64.zip` from [GitHub Releases](https://github.com/Mekotofeuka/TaskbarFlow/releases/latest).
2. Open the archive and drag the `TaskbarFlow` folder as a whole to a permanent spot (for example, your Desktop or `C:\Apps\`). The archive already contains that single folder, so keep `TaskbarFlow.exe` and `TaskbarFlowHook.dll` inside it instead of dumping loose files into a shared folder or running from inside the zip preview.
3. Open the folder and double-click `TaskbarFlow.exe` to start the engine and open Studio UI. Turn on Windows Startup in Settings if you want it to run silently (`--daemon`) at sign-in.

To uninstall, run `TaskbarFlow.exe --stop`, turn off Windows Startup if you enabled it, and delete the `TaskbarFlow` folder.

> SmartScreen & Antivirus note: TaskbarFlow is free open-source software without a paid EV code-signing certificate, and uses an open-source hook DLL (`TaskbarFlowHook.dll`) to prevent Windows 10 taskbar style flicker. On first launch, Windows SmartScreen may show a warning (*More info* -> *Run anyway*). Release zips are built automatically from this repo in GitHub Actions and ship with `SHA256SUMS.txt` (`Get-FileHash .\TaskbarFlow-v*-win-x64.zip -Algorithm SHA256`), or you can build from source below.

### Build from source

Requirements:
- Windows 10 or Windows 11 (x64)
- Rust toolchain (`x86_64-pc-windows-msvc`, edition 2024)
- Microsoft Edge WebView2 Runtime (already installed on most Windows 10/11 systems; only needed for `--ui`)

```powershell
git clone https://github.com/Mekotofeuka/TaskbarFlow.git
cd TaskbarFlow
cargo build --release --workspace
```

Copy both compiled artifacts into the same folder:
- `target\release\TaskbarFlow.exe`
- `target\release\TaskbarFlowHook.dll`

### Run

```powershell
# Start the background daemon and open Settings Studio
.\TaskbarFlow.exe

# Start only the background daemon (no UI window)
.\TaskbarFlow.exe --daemon

# Open Settings Studio for the running daemon
.\TaskbarFlow.exe --ui

# Stop the daemon and restore the default Windows taskbar
.\TaskbarFlow.exe --stop
```

All settings live in `config.toml` next to `TaskbarFlow.exe`.

## Project structure

- `src/main.rs`: entry point (`--daemon`, `--ui`, `--stop`, headless CLI), Per-Monitor V2 DPI setup, panic restore hook.
- `src/os_compat.rs`: one-time Windows 10 / Windows 11 detection cached in `os_profile.json` and native Win11 `TaskbarAl` alignment bridge.
- `src/modules.rs`: zero-overhead module dispatcher — disabled modules spawn zero threads, zero OS hooks, and zero overlay windows, with live hot-toggle.
- `src/cli.rs`: headless CLI & JSON control interface (`--status`, `--schema`, `--get`, `--set`, `--recheck-os`, `--help`).
- `src/engine.rs`: taskbar discovery, UI Automation bounds tracking, centering animation loop, and policy sync.
- `src/liquid_glass.rs`: layered optical glass backdrop renderer, wallpaper/window sampling, and SDF pill geometry.
- `src/tray_mirror.rs`: dedicated `GetMessageW` thread mirroring `TrayNotifyWnd` with zero-warp click routing, hover highlights, Z-order guard, and secondary-monitor popup placement.
- `src/hook_bridge.rs` + `hook/src/lib.rs`: lock-free double-buffered IPC and `TaskbarFlowHook.dll` IAT hook for `explorer.exe` (with Win11 safety guard).
- `src/display_mgr.rs`: Win32 DisplayConfig, DXGI GPU query, DPI scaling, HDR toggle, and gamma-ramp Night Light.
- `src/ipc_tray.rs`, `src/ui.rs`, `ui/index.html`: single-instance daemon IPC, kernel-level live `config.toml` watcher, tray icon, and WebView2 Studio UI.

## License

[MIT](LICENSE)

## Support

TaskbarFlow is free and open-source. If it saves you time, you can star the repo or leave a donation via [CryptoBot (Telegram)](https://t.me/send?start=IVlaFvgWdkxH) or crypto:

[<img width="150" height="150" alt="Donate via CryptoBot" src="https://github.com/user-attachments/assets/b910c839-ec45-486d-b7f0-05da8de41b74" />](https://t.me/send?start=IVlaFvgWdkxH)

| Network | Address |
| --- | --- |
| USDT (TRC20) | `TH8jwDmdRZmxZPSbWWnbT9EH6FFVdLVR5f` |
| USDT (BEP20) | `0xB15CDB4eDBC6264B70C72746ca579D0fB4Dc75F5` |
| TON (GRAM) | `UQBGHDKNsBj8nJODoEK5Pi993gU940BnNW9tvXIA15lzg22h` |
| BTC | `bc1qsrpd79gtc0ttkcxyapg5ue4x60qfm9rd54g9sc` |
| SOL (SPL) | `J2fdY6G4JimD2fEA685Upt4riTTJtPMfXfLBLc7H3zas` |

---

## AI Assistants & Headless CLI Guide

TaskbarFlow is designed to be **100% controllable without a mouse, GUI, or screenshots**. Any AI assistant, script, or automation tool can install, inspect, configure, toggle modules on the fly, and verify live state using plain CLI commands and JSON output.

### Recommended 4-step workflow for AI agents

1. **Inspect current state (OS, daemon, monitors, active modules):**
   ```powershell
   .\TaskbarFlow.exe --status --json
   ```
2. **Discover every available setting, allowed value, numeric range, default, and module:**
   ```powershell
   .\TaskbarFlow.exe --schema --json
   ```
3. **Apply one or more settings live (validated, saved atomically to `config.toml`, applied to running daemon immediately):**
   ```powershell
   .\TaskbarFlow.exe --set taskbar_style=liquid_glass mirror_tray_to_secondary=true --json
   ```
4. **Verify applied values:**
   ```powershell
   .\TaskbarFlow.exe --get taskbar_style --json
   ```

### Full CLI command reference

| Command | Description |
| --- | --- |
| `TaskbarFlow.exe --help` | Print concise usage help and examples. |
| `TaskbarFlow.exe --version [--json]` | Show version and cached Windows 10/11 profile. |
| `TaskbarFlow.exe --status [--json]` | Live snapshot: OS build & XAML status (from `os_profile.json`), daemon running/PID/RAM, hook status, connected monitors, and all modules (`enabled` + `running`). |
| `TaskbarFlow.exe --schema [--json]` | Complete machine-readable catalog of every `config.toml` key (`key`, `value_type`, `module`, `default`, `min`, `max`, `allowed`, `description_en`, `description_ru`) plus CLI commands and module list. |
| `TaskbarFlow.exe --get [key] [--json]` | Read a single setting or the entire `config.toml`. Unknown keys exit with code `2` and return a closest-key suggestion. |
| `TaskbarFlow.exe --set k=v [k2=v2 ...] [--json]` | Strictly validate and apply one or more settings. Saves `config.toml` atomically and pushes live updates to the running daemon over IPC. Invalid keys or out-of-range values exit with code `2` without modifying `config.toml`. |
| `TaskbarFlow.exe --recheck-os [--json]` | Force re-detection of Windows 10 / Windows 11 and rewrite `os_profile.json` (normally cached once on first launch). |
| `TaskbarFlow.exe --open-flyout <kind>` | Open or close a flyout (`volume`, `mixer`, `clock`, `network`, `start`, `language`, `tray_overflow`, `previews`, `close`). |
| `TaskbarFlow.exe --daemon` | Start only the background daemon (no WebView2 UI window). |
| `TaskbarFlow.exe --ui` | Open the Settings Studio UI window for the running daemon. |
| `TaskbarFlow.exe --stop` | Stop the daemon cleanly and restore native Windows taskbar state. |

### Zero-overhead modular architecture

Every optional module can be toggled at runtime via `--set` or by editing `config.toml`. When a module is disabled (`false` or `paused=true`), TaskbarFlow shuts down its background threads, unhooks its OS listeners, and frees its overlay surfaces (**0 threads, 0 hooks, 0 idle wakeups**):

| Module ID | Controlling keys | Behavior when disabled |
| --- | --- | --- |
| `centering` | `dont_center` | Leaves icons in default position (on Win11 XAML uses native `TaskbarAl`). |
| `styling` | `taskbar_style=default` | Restores native taskbar composition and detaches Explorer hook if unused. |
| `liquid_glass` | `taskbar_style` (`liquid_glass`) | Destroys optical glass overlay windows and frees DIB buffers. |
| `tray_mirror` | `mirror_tray_to_secondary=false` | Terminates `tf-tray-mirror` thread and destroys secondary mirror windows. |
| `flyout_*` & `volume_mixer` (all 8) | `flyout_start`, `flyout_volume`, `flyout_mixer`, `flyout_clock`, `flyout_network`, `flyout_tray_overflow`, `flyout_language`, `flyout_previews` | When all 8 are `false`, terminates all flyout UI/hook/search/watchdog threads and unhooks mouse/keyboard hooks completely. |
| `night_light` | `night_light_enabled=false` | Restores default display gamma ramp. |

### Direct `config.toml` editing (live auto-reload)

Agents can also edit `config.toml` directly next to `TaskbarFlow.exe`. The running daemon watches the folder via kernel-level directory change notifications (**0% idle CPU, 0 polling**) and reloads valid changes automatically within ~120 ms without restarting.

### Example JSON outputs

**`TaskbarFlow.exe --status --json`**
```json
{
  "name": "TaskbarFlow",
  "version": "1.4.3",
  "daemon_running": true,
  "daemon_pid": 12480,
  "daemon_ram_kb": 7420,
  "paused": false,
  "hook_status": "active",
  "os": {
    "schema_version": 1,
    "major": 10,
    "minor": 0,
    "build": 19045,
    "is_windows_11": false,
    "is_win11_xaml_taskbar": false,
    "os_label": "Windows 10 (build 19045)"
  },
  "config_path": "C:\\Apps\\TaskbarFlow\\config.toml",
  "os_profile_path": "C:\\Apps\\TaskbarFlow\\os_profile.json",
  "monitors": [
    {
      "name": "\\\\.\\DISPLAY1",
      "is_primary": true,
      "orientation": "horizontal",
      "screen_width": 1920,
      "screen_height": 1080,
      "current_pos": 540
    }
  ],
  "active_modules": ["centering", "styling", "liquid_glass", "tray_mirror", "flyout_start", "flyout_volume"]
}
```

**`TaskbarFlow.exe --set taskbar_style=liquid_glass glass_fps=0 --json`**
```json
{
  "ok": true,
  "saved": "C:\\Apps\\TaskbarFlow\\config.toml",
  "applied_live": true,
  "changes": {
    "taskbar_style": "liquid_glass",
    "glass_fps": 0
  }
}
```

### Value formats for `--set`

- **Booleans:** `true` / `false` (also accepts `1`/`0`, `on`/`off`, `yes`/`no`)
- **Taskbar styles (`taskbar_style`, `maximized_style`):** `default`, `transparent`, `blur`, `acrylic`, `transparent_gradient`, `opaque`, `liquid_glass`
- **RGBA color (`style_color`):** `r,g,b,a` (0..255) or hex `#RRGGBB` / `#RRGGBBAA`
- **Integer lists (`skip_resolutions`):** comma-separated widths such as `1920,2560` or `""` to clear
- **Custom animation curve (`custom_curve`):** JSON array of `[x,y]` points, e.g. `[[0.25,0.1],[0.75,0.9]]`
- **Safe detached daemon launch (PowerShell, without stealing focus or blocking parent shell):**
  ```powershell
  Invoke-CimMethod -ClassName Win32_Process -MethodName Create -Arguments @{ CommandLine = '"C:\Apps\TaskbarFlow\TaskbarFlow.exe" --daemon' }
  ```
