<div align="center">

# TaskbarFlow

**Лёгкий движок на Rust для Windows 10 и Windows 11: центрирование панели задач, стили без мерцания, Liquid Glass, кликабельное зеркало трея на доп. мониторах и управление экранами.**

[English](README.md) | Русский

[![Последний релиз](https://img.shields.io/github/v/release/Mekotofeuka/TaskbarFlow?style=flat-square&color=6366F1&label=Release)](https://github.com/Mekotofeuka/TaskbarFlow/releases/latest)
[![Платформа](https://img.shields.io/badge/Windows-10%20%2F%2011%20x64-0078D6?style=flat-square&logo=windows&logoColor=white)](https://github.com/Mekotofeuka/TaskbarFlow)
[![Rust](https://img.shields.io/badge/Rust-Edition%202024-DEA584?style=flat-square&logo=rust&logoColor=black)](https://www.rust-lang.org/)
[![Память](https://img.shields.io/badge/RAM-~2.3%20%D0%9C%D0%91-2EA043?style=flat-square)](#замеры-потребления-ресурсов)
[![Лицензия](https://img.shields.io/badge/License-MIT-F59E0B?style=flat-square)](LICENSE)

</div>

> **Для ИИ-помощников и автоматизации (без мышки и скриншотов):** подробная инструкция находится в разделе [Управление через консоль для ИИ-помощников](#управление-через-консоль-для-ии-помощников) внизу документа.

![TaskbarFlow Studio в тёмной теме на русском языке с предпросмотром Liquid Glass](docs/images/studio-dark-ru.png)

TaskbarFlow написан на чистом Rust без Electron и .NET. Он центрирует иконки панели задач на одном или нескольких мониторах, меняет вид панели без чёрных вспышек при открытии Пуска и нажатии `Win+D`, переносит рабочий системный трей на дополнительные экраны и даёт управлять настройками мониторов из одного окна.

![Живая панель задач Windows 10 в стиле Liquid Glass с гладкими капсулами и зеркалом трея на втором мониторе](docs/images/live-liquid-glass-mirror.png)

## Что умеет программа

**Центрирование и плавная анимация**
Иконки центрируются отдельно на основном и дополнительных мониторах. Можно задать смещение, выбрать вертикальную или горизонтальную панель, взять один из 40+ пресетов движения или нарисовать свою кривую в редакторе (Catmull-Rom). Частота шагов анимации подстраивается под герцовку каждого экрана (проверено на связке 240 Гц + 75 Гц), а для работы от батареи можно задать отдельный экономный режим.

**Стилизация без чёрных вспышек и Liquid Glass**
Обычные утилиты для прозрачной панели спорят с `explorer.exe` в цикле, из-за чего панель чернеет на пару кадров при открытии Пуска, Поиска, Центра уведомлений или по `Win+D`. TaskbarFlow ставит небольшой IAT-хук (`TaskbarFlowHook.dll`) на `SetWindowCompositionAttribute` с двойной буферизацией и проверкой пульса: чёрных вспышек нет совсем, а при остановке движка система сама возвращается к стандартной панели.

Встроено семь материалов: `Liquid Glass` (оптическое преломление краёв, RGB-дисперсия, размытие ядра, гладкое 8-битное скругление капсул, режимы Эко / Статика / 15 / 30 / 60 FPS), `Прозрачная`, `Размытие`, `Акрил`, `Тинт`, `Заливка` и стандартный `Windows`. Клики по самой нижней кромке и углам экрана `(0, H-1)` и `(W-1, H-1)` работают как в чистой Windows.

**Кликабельное зеркало трея на доп. мониторах**
В Windows 10 системный трей есть только на основном экране. Опция `mirror_tray_to_secondary` копирует `TrayNotifyWnd` 1-в-1 на дополнительные мониторы, скрывает дублирующие часы, подсвечивает каждую иконку при наведении и пробрасывает ЛКМ, ПКМ, СКМ и двойной клик без прыжков курсора. Всплывающие окна (ёлочка `^`, Громкость, Сеть, Часы и календарь, контекстные меню и сторонние значки) открываются прямо на том мониторе, где вы кликнули.

**Встроенная вкладка «Экраны»**
В одном окне можно сменить топологию мониторов, разрешение, герцовку, масштаб DPI, HDR и включить нативный Ночной свет (`6500K–2400K`) с регулировкой яркости через гамма-рампу. При смене режима появляется подтверждение на 10 секунд: если не нажать ОК, настройки откатятся сами.

## Окно настроек Studio UI

Окно настроек работает на встроенном WebView2: есть тёмная и светлая темы, русский и английский языки и управление с клавиатуры. Закрываете окно, и процесс WebView2 выгружается полностью; в фоне остаётся только лёгкий демон.

| Светлая тема | Редактор кривой анимации |
| :---: | :---: |
| ![TaskbarFlow Studio в светлой теме](docs/images/studio-light.png) | ![Редактор кастомной кривой анимации в TaskbarFlow Studio](docs/images/studio-animation.png) |

![Вкладка Экраны в TaskbarFlow Studio с настройкой разрешения, герцовки, масштаба и HDR](docs/images/studio-displays.png)

## Замеры потребления ресурсов

Снято на Windows 10 (16 потоков CPU, два монитора 1080p на 240 Гц и 75 Гц) в спокойном режиме с закрытым окном настроек:

| Режим | CPU (общий) | RAM (Working Set) | GDI-хэндлы |
| --- | --- | --- | --- |
| `transparent` | ~0.05% | 2.3 МБ | 7 |
| `opaque` | ~0.02% | 2.6 МБ | 9 |
| `liquid_glass` (Эко, 0 FPS) | ~0.05% | 7.3 МБ | 11 |
| `liquid_glass` (Статика, 1 FPS) | ~0.00% | 6.9 МБ | 11 |
| `liquid_glass` (30 FPS) | ~0.32% | 7.3 МБ | 11 |
| `liquid_glass` (Эко + зеркало трея) | ~0.17% | 8.0 МБ | 11 |

## Скачать и запустить

### Готовая сборка (рекомендуется)

1. Скачайте `TaskbarFlow-v*-win-x64.zip` со страницы [GitHub Releases](https://github.com/Mekotofeuka/TaskbarFlow/releases/latest).
2. Откройте архив и перетащите папку `TaskbarFlow` целиком туда, где она будет лежать постоянно (например, на Рабочий стол или в `C:\Apps\`). Внутри архива уже лежит готовая папка: не высыпайте файлы по одному в общую папку и не запускайте `.exe` прямо из окна архиватора, потому что `TaskbarFlow.exe` и `TaskbarFlowHook.dll` должны лежать вместе.
3. Откройте папку и запустите `TaskbarFlow.exe`. Стартует движок и откроется окно настроек Studio UI, где можно включить автозапуск Windows (в фоне через `--daemon`).

Чтобы удалить программу, выполните `TaskbarFlow.exe --stop`, снимите галочку автозапуска (если включали) и удалите папку `TaskbarFlow`.

> Про SmartScreen и антивирус: проект бесплатный и не подписан платным EV-сертификатом, а для работы без чёрных вспышек использует открытую библиотеку `TaskbarFlowHook.dll`. При первом запуске Windows SmartScreen может показать предупреждение («Подробнее» -> «Выполнить в любом случае»). Релизные архивы собираются автоматически в GitHub Actions и идут с `SHA256SUMS.txt` (`Get-FileHash .\TaskbarFlow-v*-win-x64.zip -Algorithm SHA256`), либо вы можете собрать программу сами из исходников ниже.

### Сборка из исходников

Понадобятся Windows 10 или Windows 11 (x64), тулчейн Rust (`x86_64-pc-windows-msvc`, edition 2024) и WebView2 Runtime (обычно уже есть в системе; нужен только для окна `--ui`).

```powershell
git clone https://github.com/Mekotofeuka/TaskbarFlow.git
cd TaskbarFlow
cargo build --release --workspace
```

Положите оба собранных файла в одну папку:
- `target\release\TaskbarFlow.exe`
- `target\release\TaskbarFlowHook.dll`

Команды запуска:

```powershell
.\TaskbarFlow.exe          # запустить движок и открыть окно настроек
.\TaskbarFlow.exe --daemon # запуск только в фоне
.\TaskbarFlow.exe --ui     # открыть окно настроек для работающего движка
.\TaskbarFlow.exe --stop   # остановить движок и вернуть стандартную панель
```

Настройки лежат в `config.toml` рядом с `TaskbarFlow.exe`.

## Устройство проекта

- `src/main.rs` — точка входа (`--daemon`, `--ui`, `--stop`, консольные команды), Per-Monitor V2 DPI и восстановление панели при аварийном выходе.
- `src/os_compat.rs` — разовая проверка версии Windows 10 / Windows 11 с сохранением в `os_profile.json` и родное переключение позиции панели на Win11.
- `src/modules.rs` — диспетчер модулей с нулевой нагрузкой при выключении: выключенный блок не запускает потоки, не держит системных подписок и не занимает память; включение/выключение работает на лету.
- `src/cli.rs` — консольное управление и JSON-интерфейс для ИИ и скриптов (`--status`, `--schema`, `--get`, `--set`, `--recheck-os`, `--help`).
- `src/engine.rs` — поиск панелей задач, расчёт границ иконок через UI Automation, цикл анимации и синхронизация политики хука.
- `src/liquid_glass.rs` — рендер оптического стекла, захват фона и сглаженная геометрия капсул.
- `src/tray_mirror.rs` — отдельный поток `GetMessageW` для зеркала трея: проброс кликов без сдвига мыши, подсветка слотов при наведении, удержание Z-порядка и перенос всплывающих окон на второй монитор.
- `src/hook_bridge.rs` и `hook/src/lib.rs` — lock-free IPC с двойной буферизацией и IAT-хук `TaskbarFlowHook.dll` для `explorer.exe` (с защитой для Windows 11).
- `src/display_mgr.rs` — Win32 DisplayConfig, опрос GPU через DXGI, масштаб DPI, HDR и гамма-рампа Ночного света.
- `src/ipc_tray.rs`, `src/ui.rs`, `ui/index.html` — IPC единственного экземпляра, тихий системный наблюдатель `config.toml`, иконка в трее и интерфейс Studio UI.

## Лицензия

[MIT](LICENSE)

## Поддержать проект

TaskbarFlow бесплатный и с открытым кодом. Если программа пригодилась, можно поставить звезду репозиторию или закинуть донат через [CryptoBot в Telegram](https://t.me/send?start=IVlaFvgWdkxH) либо напрямую на криптокошельки:

[<img width="150" height="150" alt="Поддержать через CryptoBot" src="https://github.com/user-attachments/assets/b910c839-ec45-486d-b7f0-05da8de41b74" />](https://t.me/send?start=IVlaFvgWdkxH)

| Сеть | Адрес |
| --- | --- |
| USDT (TRC20) | `TH8jwDmdRZmxZPSbWWnbT9EH6FFVdLVR5f` |
| USDT (BEP20) | `0xB15CDB4eDBC6264B70C72746ca579D0fB4Dc75F5` |
| TON (GRAM) | `UQBGHDKNsBj8nJODoEK5Pi993gU940BnNW9tvXIA15lzg22h` |
| BTC | `bc1qsrpd79gtc0ttkcxyapg5ue4x60qfm9rd54g9sc` |
| SOL (SPL) | `J2fdY6G4JimD2fEA685Upt4riTTJtPMfXfLBLc7H3zas` |

---

## Управление через консоль для ИИ-помощников

TaskbarFlow полностью управляется **без мышки, окна настроек и скриншотов**. Любая нейросеть или скрипт может установить программу, узнать текущее состояние, получить полный список всех настроек с допустимыми значениями, включить или выключить любые модули на лету и проверить результат.

### Простой порядок работы за 4 команды

1. **Проверить состояние (версия Windows 10/11, запущен ли демон, мониторы, активные модули):**
   ```powershell
   .\TaskbarFlow.exe --status --json
   ```
2. **Получить полный каталог всех настроек (имя, тип, диапазон, допустимые значения, модуль, описание на EN/RU):**
   ```powershell
   .\TaskbarFlow.exe --schema --json
   ```
3. **Изменить одну или несколько настроек на лету (проверка значений + сохранение в `config.toml` + мгновенное применение в работающем демоне):**
   ```powershell
   .\TaskbarFlow.exe --set taskbar_style=liquid_glass mirror_tray_to_secondary=true --json
   ```
4. **Прочитать и перепроверить настройку:**
   ```powershell
   .\TaskbarFlow.exe --get taskbar_style --json
   ```

### Все консольные команды

| Команда | Что делает |
| --- | --- |
| `TaskbarFlow.exe --help` | Краткая справка и примеры команд. |
| `TaskbarFlow.exe --version [--json]` | Версия программы и закэшированная версия Windows 10/11. |
| `TaskbarFlow.exe --status [--json]` | Текущее состояние: версия Windows из `os_profile.json`, запущен ли демон (PID и RAM), статус хука, список мониторов и всех модулей (`enabled` / `running`). |
| `TaskbarFlow.exe --schema [--json]` | Полная машиночитаемая схема всех параметров `config.toml` (`key`, `value_type`, `module`, `default`, `min`, `max`, `allowed`, `description_en`, `description_ru`), список команд и модулей. |
| `TaskbarFlow.exe --get [ключ] [--json]` | Прочитать один параметр или весь `config.toml`. При опечатке в имени ключа возвращает код возврата `2` и подсказку ближайшего имени. |
| `TaskbarFlow.exe --set к=з [к2=з2 ...] [--json]` | Проверить значения, атомарно сохранить `config.toml` и сразу применить настройки в работающем демоне. При ошибке в ключе или диапазоне ничего не портит и возвращает код `2`. |
| `TaskbarFlow.exe --recheck-os [--json]` | Принудительно перепроверить версию Windows 10/11 и обновить файл `os_profile.json` (в обычной работе проверка идёт только 1 раз при первом запуске). |
| `TaskbarFlow.exe --open-flyout <имя>` | Открыть или закрыть всплывающее окно (`volume`, `mixer`, `clock`, `network`, `start`, `language`, `tray_overflow`, `previews`, `close`). |
| `TaskbarFlow.exe --daemon` | Запустить только фоновый движок без окна настроек. |
| `TaskbarFlow.exe --ui` | Открыть окно настроек Studio UI для уже работающего движка. |
| `TaskbarFlow.exe --stop` | Корректно остановить движок и вернуть стандартную панель Windows. |

### Модули и нулевая нагрузка при выключении

Каждый модуль можно включать и выключать на лету через `--set` или правкой `config.toml`. Выключенный блок полностью завершает свои фоновые потоки, снимает системные подписки и освобождает окна (**0 потоков, 0 подписок, 0 пробуждений в простое**):

| Модуль | Ключи управления | Что происходит при выключении |
| --- | --- | --- |
| `centering` | `dont_center` | Возвращает стандартную позицию иконок (на Windows 11 использует системную настройку `TaskbarAl`). |
| `styling` | `taskbar_style=default` | Возвращает стандартный вид панели и отключает хук Проводника, если он больше никому не нужен. |
| `liquid_glass` | `taskbar_style` (`liquid_glass`) | Удаляет стеклянные слои и освобождает графические буферы. |
| `tray_mirror` | `mirror_tray_to_secondary=false` | Полностью останавливает поток зеркала трея и закрывает окна на доп. мониторах. |
| `flyout_*` и `volume_mixer` (все 8) | `flyout_start`, `flyout_volume`, `flyout_mixer`, `flyout_clock`, `flyout_network`, `flyout_tray_overflow`, `flyout_language`, `flyout_previews` | Если выключены все 8 — полностью закрываются все фоновые потоки всплывающих окон, поиска и перехвата кликов. |
| `night_light` | `night_light_enabled=false` | Сбрасывает цветовую гамму мониторов в стандарт. |

### Прямое редактирование `config.toml` (автоподхват на лету)

ИИ-помощник или пользователь может отредактировать файл `config.toml` рядом с `TaskbarFlow.exe` напрямую. Работающий демон отслеживает изменения папки через системное уведомление ядра Windows (**0% CPU в простое, без опроса по таймеру**) и сам применяет новые настройки за ~120 мс без перезапуска.

### Примеры JSON-ответов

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

### Формат значений для `--set`

- **Логические флаги:** `true` / `false` (также понимает `1`/`0`, `on`/`off`, `yes`/`no`)
- **Стили панели (`taskbar_style`, `maximized_style`):** `default`, `transparent`, `blur`, `acrylic`, `transparent_gradient`, `opaque`, `liquid_glass`
- **Цвет (`style_color`):** `r,g,b,a` (0..255) или `#RRGGBB` / `#RRGGBBAA`
- **Список ширин (`skip_resolutions`):** через запятую (`1920,2560`) или пустая строка `""` для очистки
- **Кривая анимации (`custom_curve`):** JSON-массив точек `[[0.25,0.1],[0.75,0.9]]`
- **Безопасный фоновый запуск демона (PowerShell, без перехвата фокуса и зависания консоли):**
  ```powershell
  Invoke-CimMethod -ClassName Win32_Process -MethodName Create -Arguments @{ CommandLine = '"C:\Apps\TaskbarFlow\TaskbarFlow.exe" --daemon' }
  ```
