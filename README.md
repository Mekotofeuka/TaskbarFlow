# TaskbarFlow

Lightweight native Rust engine for Windows 10 that centers taskbar icons, styles the taskbar with zero black-flash flicker, mirrors the system tray across monitors, and manages displays from a single WebView2 Studio UI.

[Русская версия ниже](#русская-версия)

## Features

- **Centering and smooth motion:** Centers icons on primary and secondary monitors independently, supports offsets, per-monitor toggles, horizontal/vertical taskbars, 40+ easing presets, and an interactive custom Catmull-Rom curve editor. Adapts animation step rate to each monitor's refresh rate.
- **Zero-flicker styling:** Uses a small pinned `SetWindowCompositionAttribute` IAT hook (`TaskbarFlowHook.dll`) with a lock-free double-buffered shared policy table and heartbeat timeout. Opening Start, Search, Action Center, or pressing `Win+D` produces 0 black taskbar flash frames.
- **Taskbar materials:** `Liquid Glass` (optical edge refraction, RGB dispersion, separable blur, smooth 8-bit antialiased pill corners, Eco/Static/15/30/60 FPS modes), `Transparent`, `Blur`, `Acrylic`, `Tint`, `Solid`, and native `Windows`. Preserves Fitts's Law clickability along the bottom edge and corners `(0, H-1)` / `(W-1, H-1)`.
- **Clickable secondary tray mirror:** Mirrors the primary `TrayNotifyWnd` 1-to-1 onto secondary monitors (`mirror_tray_to_secondary`), hides duplicate secondary clocks, and forwards left, right, middle, and double clicks natively.
- **Built-in display controls:** Topology switcher, per-display resolution, refresh rate, DPI scale, HDR toggle, and native gamma-ramp Night Light (`6500K-2400K`) + brightness with a 10-second revert confirmation dialog.
- **Low footprint:** Written in Rust with static CRT (`+crt-static`) and zero background polling when idle.

## Measured resource usage

Measured on Windows 10 (16 logical CPUs, dual 1080p monitors at 240 Hz + 75 Hz) in steady state:

| Mode | CPU (total) | RAM (Working Set) | GDI handles |
| --- | --- | --- | --- |
| `transparent` | ~0.05% | 2.3 MB | 7 |
| `opaque` | ~0.02% | 2.6 MB | 9 |
| `liquid_glass` (Eco, 0 FPS) | ~0.05% | 7.3 MB | 11 |
| `liquid_glass` (Static, 1 FPS) | ~0.00% | 6.9 MB | 11 |
| `liquid_glass` (30 FPS) | ~0.32% | 7.3 MB | 11 |
| `liquid_glass` (Eco + tray mirror) | ~0.17% | 8.0 MB | 11 |

## Architecture

- `src/main.rs`: Process entry point (`--daemon`, `--ui`, `--stop`, Per-Monitor V2 DPI, emergency restore panic hook).
- `src/engine.rs`: Taskbar discovery, UI Automation bounds measurement, centering animation loop, and style policy sync.
- `src/liquid_glass.rs`: Layered optical backdrop renderer, wallpaper/window composition, and smooth pill geometry.
- `src/tray_mirror.rs`: Dedicated `GetMessageW` thread mirroring the primary tray onto secondary monitors with click forwarding.
- `src/hook_bridge.rs` + `hook/src/lib.rs`: Lock-free double-buffered policy IPC and `TaskbarFlowHook.dll` IAT hook for `explorer.exe`.
- `src/display_mgr.rs`: Win32 DisplayConfig, DXGI GPU query, DPI scaling, HDR, and gamma-ramp Night Light.
- `src/ipc_tray.rs`, `src/ui.rs`, `ui/index.html`: Single-instance daemon IPC, tray icon, and WebView2 Studio UI (Dark/Light, EN/RU, full keyboard navigation).

## Build from source

Requirements:
- Windows 10 (x64)
- Rust toolchain (`x86_64-pc-windows-msvc`, edition 2024)
- Microsoft Edge WebView2 Runtime (only needed when opening `--ui`)

```powershell
cargo build --release --workspace
```

Build outputs:
- `target\release\TaskbarFlow.exe`
- `target\release\TaskbarFlowHook.dll`

Place both files in the same folder.

## Usage

```powershell
# Start daemon and open Settings Studio
.\TaskbarFlow.exe

# Start background daemon only
.\TaskbarFlow.exe --daemon

# Open Settings Studio for a running daemon
.\TaskbarFlow.exe --ui

# Stop daemon and restore default Windows taskbar
.\TaskbarFlow.exe --stop
```

Settings are stored in `config.toml` next to `TaskbarFlow.exe`.

## License

[MIT](LICENSE)

---

## Русская версия

Лёгкий нативный движок на Rust для Windows 10: центрирование иконок панели задач, стилизация без чёрных вспышек, кликабельное зеркало системного трея на дополнительных мониторах и управление экранами в одном окне Studio UI.

### Возможности

- **Центрирование и плавная анимация:** раздельная настройка основного и дополнительных мониторов, смещение, горизонтальная и вертикальная ориентация, 40+ кривых анимации и интерактивный редактор кастомной кривой (Catmull-Rom) с подстройкой под частоту обновления каждого экрана.
- **Стилизация без мерцания:** компактный IAT-хук `SetWindowCompositionAttribute` (`TaskbarFlowHook.dll`) с lock-free двойной буферизацией и heartbeat-таймаутом: открытие Пуска, Поиска, Центра уведомлений и `Win+D` дают 0 кадров чёрной вспышки.
- **Материалы панели:** `Liquid Glass` (оптическое преломление краёв, RGB-дисперсия, размытие, гладкое 8-битное скругление капсул, режимы Эко / Статика / 15 / 30 / 60 FPS), `Прозрачная`, `Размытие`, `Акрил`, `Тинт`, `Заливка` и стандартный `Windows`. Полностью сохранена кликабельность по нижней кромке и углам экрана (закон Фиттса).
- **Кликабельное зеркало трея:** копирует системный трей 1-в-1 на дополнительные мониторы (`mirror_tray_to_secondary`), скрывает дублирующие часы и пробрасывает ЛКМ, ПКМ, СКМ и двойной клик.
- **Управление экранами:** переключение топологии, разрешение, герцовка, масштаб DPI, HDR и нативный Ночной свет (`6500K-2400K`) + яркость с подтверждением за 10 секунд и автоматическим откатом.
- **Минимальное потребление:** в прозрачном режиме ~2.3 МБ RAM и ~0.05% CPU, в Liquid Glass (Эко) ~7.3 МБ RAM и ~0.05% CPU, без утечек GDI-дескрипторов.

### Сборка и запуск

```powershell
cargo build --release --workspace
```

Скопируйте `target\release\TaskbarFlow.exe` и `target\release\TaskbarFlowHook.dll` в одну папку:

```powershell
.\TaskbarFlow.exe          # запустить движок и открыть окно настроек
.\TaskbarFlow.exe --daemon # запуск только в фоне
.\TaskbarFlow.exe --ui     # открыть окно настроек
.\TaskbarFlow.exe --stop   # остановить движок и вернуть стандартную панель
```

Конфигурация сохраняется в `config.toml` рядом с `TaskbarFlow.exe`. Лицензия: [MIT](LICENSE).
