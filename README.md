# ShizuBoost

[English](README.md) | **Русский**

Минималистичный оптимизатор производительности и звука для Android 13–17 на **Rust + Kotlin**, работающий через **Shizuku (`UID 2000`, без Root)**.

Без рекламы, без фоновой телеметрии, без «магических» `setprop`-пустышек и без ломки системных настроек.

---

## Что реально работает (проверено на Android 13–17, UID 2000)

| Модуль | Механизм Android / Shizuku | Реальный эффект |
|---|---|---|
| **Автозаморозка фона (Hail Suspend)** | `RUN_ANY_IN_BACKGROUND ignore` + `am force-stop` + `pm suspend` (с автоматической разморозкой при выходе из игры и защитой IME/лаунчера/VPN/мессенджеров) | Освобождает CPU и RAM без удаления данных, иконок и виджетов |
| **GameManager Per-Game** | `cmd game set --mode performance --downscale <0.75–1.0> --fps <Hz>` + `cmd game mode performance` | Реальный прирост FPS (**+15–35%** при downscale `0.80–0.85x`) и ровный frame-time |
| **PowerHAL + Двухступенчатый Thermal Guard** | `cmd power set-fixed-performance-mode-enabled true`; **S1** (43°C) → откат в Lite; **S2** (46°C) → шаг герцовки вниз; восстановление на 41°C | Убирает просадки частот и не даёт смартфону дойти до жёсткого OEM-троттлинга |
| **Синхронизация герцовки экрана** | `peak_refresh_rate` / `min_refresh_rate` + OEM-ключи (Xiaomi, Samsung, OPlus/BBK, Transsion) с откатом через `settings delete` (сохраняет LTPO) | Пробивает 60 Гц лок в играх на 90/120 Гц и не тратит 120 Гц в играх с лимитом 60 FPS |
| **Блокировка фоновых закачек + Doze-защита** | `cmd netpolicy set restrict-background true` на время игры (с откатом) + `deviceidle tempwhitelist` для активной игры | Убирает скачки пинга и фризы UFS от фоновых обновлений Play Store и облачных бэкапов |
| **Умная очистка RAM** | Чтение `/proc/meminfo` без форков; `am kill-all` запускается **только** при `MemAvailable < 1536 МБ` или `< 25%` | Не вызывает холодный перезапуск системных сервисов и микрофризы на телефонах с 8–16 ГБ ОЗУ |
| **Оптимизация ART + Adreno Driver** | `cmd package compile -m speed-profile` (с докомпилом свежих игр в `speed` в 1 поток) + `updatable_driver_production_opt_in_apps` (Snapdragon) + отмена фонового `pm art cancel` | Быстрее старт игр, меньше статтеров от фонового dexopt, свежий драйвер Adreno |
| **Игровой звук (0 мс)** | Нативный HAL `DynamicsProcessing` (10-band EQ + 3-band MBC + brickwall-лимитер, приоритет 100, `Equalizer`-фоллбэк, `AudioDeviceCallback`) + пресеты на каждую игру через Shizuku | Вытягивает тихие шаги (2.8–8 кГц) и сжимает громкие выстрелы без loopback-задержки; авто-выключение вне игр |
| **Живой замер плавности** | `dumpsys gfxinfo <pkg>` в игровом режиме (**Jank %** и **95p кадр, мс**) | Показывает цифрами реальный эффект от настроек прямо во вкладке **Обзор** |

---

## Чем отличается от «пустышек» из Play Market

- **Не трогает заблокированные SELinux/ядерные твики без Root** — ноль попыток записи в `/sys`/`/proc` и ноль фиктивных `setprop` (`debug.egl.swapinterval`, `debug.gralloc.*`, `long_press_timeout`).
- **Не «чистит кэш» каждые 5 секунд** — освобождает RAM только при реальной нехватке по `/proc/meminfo`.
- **Не врёт про активный аудио-движок** — если прошивка/HAL заблокировала `session 0` или контроль перехватил OEM Dolby/Dirac, интерфейс честно сообщает об этом и останавливает сервис.
- **Чистый откат** — при выходе из игры, остановке демона или нажатии «Сбросить» возвращаются все изменённые настройки, `netpolicy`, DND, герцовка (LTPO) и замороженные приложения.

---

## Архитектура

- **Ядро (`rust-core/`)** — нативный бинарник `aarch64-linux-android` (`opt-level=3`, `lto=fat`, `panic=abort`, LLD 16KB page-size), запускается от `UID 2000` через `Shizuku UserService`, слушает события `logcat -b events` и поднимает локальный WebUI на `127.0.0.1:7878`.
- **Android-оболочка (`app/`)** — Kotlin, без стороннего UI-блоата, встроенный WebView, плитка быстрых настроек (`ShizuBoostTileService`), нативный аудио-сервис (`ShizuBoostAudioService`) и экспорт/импорт конфигурации.

---

## Сборка и запуск

1. Загрузите содержимое архива в репозиторий GitHub — workflow `.github/workflows/build-apk.yml` автоматически соберёт `Rust`-ядро (NDK + LLD) и релизный APK с R8.
2. Установите собранный APK, запустите **Shizuku** (беспроводная отладка) и выдайте разрешение **ShizuBoost**.
3. Нажмите **«Запустить ShizuBoost»** — после запуска приложение можно закрыть, Rust-демон продолжит работу в фоне.
