<div align="right">

**English | [Русский](README.ru.md)**

</div>

<div align="center">

# <a href="https://github.com/princessbublgum03-alt/ShizuBoost">ShizuBoost</a>

<p>
  <strong>More control over your game. Less background noise.</strong>
</p>

<p>
  <a href="https://github.com/princessbublgum03-alt/ShizuBoost/actions"><strong>Build APK</strong></a>
  &nbsp;·&nbsp;
  <a href="https://github.com/princessbublgum03-alt/ShizuBoost/releases"><strong>Releases</strong></a>
  &nbsp;·&nbsp;
  <a href="https://github.com/princessbublgum03-alt/ShizuBoost">Source code</a>
</p>

<p>
  <strong><span style="color:#7C6EE6">RUST + KOTLIN</span></strong>
  &nbsp; / &nbsp;
  <strong><span style="color:#299D83">SHIZUKU · NO ROOT</span></strong>
  &nbsp; / &nbsp;
  <strong><span style="color:#D18A42">ANDROID 13–17</span></strong>
</p>

<p>
  <img src="https://img.shields.io/badge/version-1.4.2-7C6EE6?style=flat-square" alt="Version 1.4.2">
  <img src="https://img.shields.io/badge/platform-Android%2013%E2%80%9317-299D83?style=flat-square" alt="Android 13–17">
  <img src="https://img.shields.io/badge/architecture-ARM64-D18A42?style=flat-square" alt="ARM64">
  <img src="https://img.shields.io/badge/root-not%20required-299D83?style=flat-square" alt="Root not required">
</p>

</div>

---

**ShizuBoost** is an Android gaming performance and audio utility built with **Rust + Kotlin**. It uses **Shizuku (UID 2000)** to access supported system controls without requiring root.

The project focuses on practical, reversible changes: managing background activity, applying supported per-game settings, monitoring frame smoothness, and tuning game audio.

> **Compatibility matters.** Android commands and OEM interfaces vary across devices and firmware. A feature may be unavailable or behave differently on a particular phone. ShizuBoost does not guarantee a fixed FPS gain or identical results across devices.

## Features

### Gaming performance

- **Background app management.** Temporarily restricts or suspends selected background apps, with exclusions for essential services such as launchers, keyboards, VPNs, and messaging apps.
- **Per-game GameManager controls.** Uses Android's supported game-mode, downscaling, and FPS controls where available.
- **Power and thermal guard.** Applies supported performance-mode controls and staged responses to rising device temperature.
- **Refresh-rate management.** Coordinates display refresh settings with the active game and restores changed values when the session ends.
- **Network and Doze controls.** Temporarily limits selected background activity during gameplay to reduce avoidable interruptions.
- **Memory-aware cleanup.** Checks available memory before considering process cleanup instead of killing apps on a fixed timer.
- **ART and graphics-driver options.** Uses supported package compilation and updatable-driver settings where the device exposes them.

### Game audio

- **Native Android audio effects.** Uses DynamicsProcessing with an Equalizer fallback when supported by the device.
- **Per-game presets.** Keeps audio settings associated with individual games.
- **Device-aware behavior.** Detects audio-device changes and reports when the OEM audio stack prevents an effect from starting.

### Monitoring

- **Frame smoothness metrics.** Reads available `dumpsys gfxinfo` statistics, including jank and frame-time information.
- **Transparent status.** The interface should distinguish between a requested setting and a feature that the device actually allows.

## Designed to avoid placebo tweaks

- No attempts to write to protected `/sys` or `/proc` paths without the required privileges.
- No fake graphics properties or unsupported kernel tweaks.
- No routine cache-clearing or indiscriminate process killing.
- No claim that a command being accepted automatically means higher FPS or lower latency.
- Session changes are intended to be reversible when the game ends, the daemon stops, or the user selects **Reset**. Exact restoration depends on the Android version and OEM implementation.

## Architecture

| Component | Role |
| --- | --- |
| **Rust core (`rust-core/`)** | ARM64 Android native binary, built with release optimizations and launched through Shizuku UserService under UID 2000 |
| **Android app (`app/`)** | Kotlin application with an embedded WebView, Quick Settings tile, audio service, and configuration import/export |
| **Game detection** | Listens for relevant events from `logcat -b events` |
| **Local Web UI** | Served by the Rust process at `127.0.0.1:7878` |

## Build

The project includes a GitHub Actions workflow:

`.github/workflows/build-apk.yml`

On a push to `main` (or through manual workflow dispatch), it:

1. Sets up JDK 17 and the Android SDK/NDK.
2. Installs the Rust stable toolchain and the `aarch64-linux-android` target.
3. Compiles the Rust core for ARM64.
4. Stages the native library and app assets.
5. Builds the optimized release APK with Gradle.
6. Uploads the APK as a workflow artifact.

### Build locally

You will need:

- JDK 17
- Android SDK and NDK (the workflow uses NDK `27.2.12479018`)
- Rust stable with target `aarch64-linux-android`
- Gradle 8.10.2

The CI workflow contains the reference NDK linker configuration and build commands.

## Install and run

1. Download the APK artifact from a successful [GitHub Actions build](https://github.com/princessbublgum03-alt/ShizuBoost/actions).
2. Install the APK on an ARM64 device running Android 13–17.
3. Start **Shizuku** using wireless debugging or another supported method.
4. Grant ShizuBoost permission in Shizuku.
5. Open the app and tap **Start ShizuBoost**.

The Rust daemon is designed to continue running after the main screen is closed, subject to Android and Shizuku lifecycle restrictions.

## What's changed (1.4.0 → 1.4.1)

### Security & Authentication
- **Per-session local API token (`--require-token`).** The Rust daemon now generates a random per-session token stored with `0600` permissions and requires `X-ShizuBoost-Token` on all mutating `POST` requests as well as `AUDIO_GAME_STATE` broadcasts, preventing unauthorized local apps from spoofing game state or triggering daemon actions.
- **Automatic token synchronization.** `ShizuRuntime` syncs the active port and token across `MainActivity`, `ShizuBoostTileService`, `ShizuBoostAudioService`, and `ShizuBoostOverlayService`, and automatically clears stale tokens when the daemon is started without `--require-token` (e.g., via `run_shizuku.sh`).

### Stability & Bug Fixes
- **Android 12–16 FGS crash prevention.** `ShizuBoostOverlayService` and `ShizuBoostAudioService` now always satisfy Android's foreground-service start contract before any early exit, preventing `ForegroundServiceDidNotStartInTimeException`.
- **Android 13+ notification permission.** Added `POST_NOTIFICATIONS` permission declaration and runtime request flow so foreground service controls and Stop actions remain visible on Android 13–17.
- **Safe daemon lifecycle & PID verification.** Daemon stop routines (`ShizuBoostUserService`, `main.rs`, `run_shizuku.sh`) verify `/proc/<pid>/cmdline` before sending signals, clean up `shizuboost.pid` and `session.token` on exit, and wait for the WebUI TCP port to bind before reporting ready.
- **Safe config import & atomic writes.** `POST /api/config/import` validates that uploaded text is a plausible ShizuBoost config before overwriting `app_profiles.conf`; config writes are serialized with `CONFIG_IO_LOCK` and insert new keys cleanly under `[general]`.
- **WebView file picker, clipboard & custom port support.** Added `WebChromeClient.onShowFileChooser` for backup file import, native `ClipboardBridge`, dynamic `webui_port` resolution across all Android components, and initial `/api/stats` game-state sync for Overlay and Audio services.
- **Release build & CI hardening.** Added persistent release keystore support via environment variables in `app/build.gradle.kts`, fixed `cargo test` in CI, and verified `proguard-rules.pro` rules for all `@JavascriptInterface` bridges.

### No-Root Additions
- **Expanded game database (`gamelist.txt`).** Grew from 535 to **564 games** (+29 titles including Zenless Zone Zero, Wuthering Waves, Delta Force, Arena Breakout, Warframe, Tower of Fantasy, and more), plus **81 readable game labels** in the WebUI.
- **Optional GMS Gaming Idle (`gms_gaming_idle`).** Non-destructive no-root toggle (`am make-uid-idle` + `send-trim-memory RUNNING_LOW` for `com.google.android.gms` during active gameplay, disabled by default).
- **OEM Co-op Mode (`oem_coop_mode`).** Companion mode designed to work alongside built-in phone Game Boosters (RedMagic Game Space, iQOO/vivo Ultra Game Mode, Xiaomi Game Turbo, OnePlus/OPPO Games, Samsung Game Booster, ASUS Armoury Crate, Black Shark, Lenovo Legion): defers Hz, PowerHAL, and GameManager to the OEM booster while protecting its packages/overlays and keeping ShizuBoost's background app freezing, network guard, RAM trim, ART cancel, audio DSP, and mini-HUD active.
- **REDMAGIC Hardware Switch support.** Automatically detects the physical red switch (`gcs_need_kill_game_launcher`) on REDMAGIC devices (zero overhead on other phones) to toggle ShizuBoost Performance/Co-op mode in sync with the switch.
- **Battery Optimization Exemption shortcut.** One-tap WebUI prompt (`ShizuBattery`) to exempt ShizuBoost from aggressive OEM background killing.

### Localization
- **8 full languages with 100% key parity.** Expanded both the native Android UI (`ShizuI18n.kt`, 50 keys) and WebUI (`webui.rs`, 165 keys) to **English, Russian, Spanish, Portuguese, Indonesian, Turkish, Simplified Chinese, and Hindi**, removing remaining hardcoded Russian strings.

## Project status

**Current project version: 1.4.2**

ShizuBoost is intended for ARM64 Android devices. Validate device-dependent features on your own model and firmware. System controls can differ significantly between manufacturers, and some may be unavailable even when the Android version is supported.

---

<div align="center">

<strong><span style="color:#7C6EE6">Tune with purpose.</span> <span style="color:#299D83">Measure what changes.</span> <span style="color:#D18A42">Keep control.</span></strong>

<sub>ShizuBoost · Rust/Kotlin · Shizuku · Android</sub>

</div>
