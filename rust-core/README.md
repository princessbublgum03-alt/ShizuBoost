# ShizuBoost v1.4.0 (Rust + Shizuku | Android 13–17, без Root)

Нативный игровой оптимизатор и безопасный заморозчик приложений на **Rust** (0 внешних крейтов, 16 КБ ELF page alignment для Android 15–17) строго под **Shizuku / беспроводную или USB-отладку (UID 2000, без Root)** для **Qualcomm Snapdragon (Adreno)** и **MediaTek (Dimensity/Helio)**.

## Возможности v1.4.0

- **Совместимость с Android 13–17 (SDK 33–37+):**
  - Поддержка `preview_sdk`, 16 КБ выравнивания ELF (`-Wl,-z,max-page-size=16384`) и `--user 0` (Private Space / клоны).
  - Отмена фоновой компиляции ART (`pm art cancel` на Android 14–17 с откатом на `cmd package bg-dexopt-job --cancel` на Android 13).
  - Событийный мониторинг `logcat -b events` (`wm_set_resumed_activity`, `power_screen_state`) с проверкой локскрина, фильтром оверлеев Google Play Games / GMS / биллинга и автопереподключением.
- **Оптимизация под Snapdragon и MediaTek (без Root):**
  - **Snapdragon Updatable Game Driver:** при старте демона регистрирует установленные игры в `updatable_driver_production_opt_in_apps` (до запуска процесса игры, чтобы `GraphicsEnvironment` применил драйвер) и откатывает при выходе демона.
  - **База 536+ игр (`gamelist.txt`)** + горячая перезагрузка `app_profiles.conf` без перезапуска демона.
  - **Lite Mode (`lite_mode=true` или `;lite=1`)** — динамическая работа без постоянного `fixed-performance-mode` для снижения нагрева.
  - **GameManager API + PowerHAL + герцовка:** `cmd game set` (с клампингом `--fps` к реальному `max_hz`), `cmd game mode performance`, откат LTPO-герцовки через `settings delete`, двойной Thermal Guard (`thermalservice` + температура батареи), безопасный игровой DND (не выключает пользовательский DND).
- **Безопасная автозаморозка приложений (метод Hail `pm suspend`):**
  - Приложения из `[freeze_during_game]` переводятся в `pm suspend --user 0` с запретом фона (`RUN_ANY_IN_BACKGROUND ignore`) — иконки, виджеты и данные остаются целы.
  - Автоматическая разморозка при выходе из игры, остановке демона или после сбоя (атомарный `frozen_state.txt`). Защита лаунчеров, Play Store, GMS, Termux и Shizuku.
  - CLI-команды: `freeze <pkg>`, `unfreeze [pkg]`, `launch <pkg>` (через `am start`), `save-logs` (выгрузка отчёта в `/sdcard/Download/`).
- **Офлайн Material You 3 WebUI (`http://127.0.0.1:7878`):**
  - Переключение профилей, счётчик замороженных приложений, кнопка экстренной разморозки, защита CSRF (`X-ShizuBoost: 1`) и лимит соединений.

## Сборка и запуск

```bash
# В Termux на смартфоне (после экспорта rish из Shizuku):
pkg install rust
./scripts/build_android.sh
sh scripts/run_shizuku.sh start --webui

# Управление фоновым демоном:
sh scripts/run_shizuku.sh status
sh scripts/run_shizuku.sh logs
sh scripts/run_shizuku.sh stop
```
