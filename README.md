# ShizuBoost

**English** | [Русский](README.ru.md)

A lightweight Android performance and gaming-audio utility for Android 13–17, built with **Rust and Kotlin** and designed to work through **Shizuku (UID 2000, no root required)**.

- No ads or background analytics.
- No fake `setprop` tweaks.
- No attempts to modify protected kernel or SELinux settings without root.
- Changes are designed to be reversible when a game session ends or the user resets the app.

> **Compatibility note:** Available controls and their effects depend on the Android version, device manufacturer, firmware, and audio HAL. Performance gains are not guaranteed. The app should report when an OEM restriction prevents a feature from starting.

---

## Features

| Feature | Implementation | Purpose |
|---|---|---|
| Background app suspension | Android background-execution controls, `am force-stop`, and `pm suspend`, with exclusions for critical apps | Reduces background activity during a game without uninstalling apps or deleting their data |
| Per-game GameManager controls | Android GameManager commands, including performance mode and supported downscaling/FPS options | Applies supported per-game graphics settings |
| Power and thermal guard | Power HAL performance-mode control with staged thermal responses | Adjusts performance behavior as device temperature changes |
| Refresh-rate management | Android refresh-rate settings and selected OEM-specific keys, with restoration | Coordinates display refresh rate with the active game where firmware permits |
| Background network limits | Temporary background-data restriction and Doze allowlisting for the active game | Reduces interruptions from background transfers during play |
| Memory-aware cleanup | Reads `/proc/meminfo`; only considers `am kill-all` when available memory is low | Avoids frequent, indiscriminate process killing |
| ART and graphics-driver controls | Supported ART compilation commands and the Android updatable-driver opt-in setting | Helps prepare selected games and use supported driver options |
| Game audio processing | Android audio effects such as DynamicsProcessing, with Equalizer fallback and per-game presets | Provides equalization and dynamic-range control without an audio loopback pipeline |
| Smoothness metrics | Reads `dumpsys gfxinfo` frame statistics | Shows frame-jank and frame-time measurements when available |

The table describes the intended mechanisms. Some commands are OEM- or OS-dependent and may be unavailable on a particular device. ShizuBoost should not treat a command being accepted as proof of a measurable FPS or latency improvement.

---

## Safety and reversibility

- Does not attempt privileged writes to protected `/sys` or `/proc` paths.
- Avoids placeholder graphics properties and unsupported kernel tweaks.
- Does not run memory cleanup on a fixed timer.
- Reports when the device firmware or audio HAL blocks an audio feature.
- Restores settings changed for a gaming session when the session ends, the daemon stops, or the user selects **Reset**. Restoration depends on the relevant Android/OEM interface remaining available.

---

## Architecture

- **Rust core (`rust-core/`)**: builds as an `aarch64-linux-android` native binary. It runs through the Shizuku UserService under UID 2000, listens for game-related events from `logcat -b events`, and serves a local Web UI at `127.0.0.1:7878`.
- **Android app (`app/`)**: Kotlin application with an embedded WebView, a Quick Settings tile (`ShizuBoostTileService`), a native audio service (`ShizuBoostAudioService`), and configuration export/import.

---

## Build

The GitHub Actions workflow at `.github/workflows/build-apk.yml`:

1. Sets up JDK 17, Android SDK/NDK, and the Rust Android ARM64 target.
2. Builds the Rust core for `aarch64-linux-android`.
3. Stages the native library and configuration assets into the Android app.
4. Builds the optimized release APK with Gradle and uploads it as a workflow artifact.

To build locally, install JDK 17, Android SDK/NDK, Rust stable with the `aarch64-linux-android` target, and Gradle 8.10.2. Then build the Rust core and run `gradle assembleRelease` from the repository root using the same NDK linker configuration as the workflow.

## Install and run

1. Download the APK from the successful **Build ShizuBoost APK** GitHub Actions run.
2. Install ShizuBoost on an Android 13–17 device.
3. Start Shizuku (wireless debugging or another supported method) and grant ShizuBoost permission.
4. Open ShizuBoost and select **Start ShizuBoost**.

The Rust daemon can continue running after the app's main screen is closed, subject to Android background-service and Shizuku lifecycle rules.

---

## Project status

ShizuBoost is intended for ARM64 Android devices. Device-specific behavior must be validated on the target phone and firmware. Back up important data before testing system-level controls, and disable any feature that behaves unexpectedly on your device.
