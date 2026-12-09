<div align="center">

# S H I Z U B O O S T

**Android performance profiles · Rust + Kotlin · Shizuku**

An Android utility for game profiles and selected system controls without Root. The Rust daemon runs through Shizuku with shell privileges (UID 2000); the Android app is written in Kotlin.

<sub><a href="README.md">English</a> | <a href="README.ru.md">Русский</a></sub>

</div>

---

## Modules

### 1. Background app suspension

**Mechanism**
- <code>cmd appops set --user 0 PACKAGE RUN_ANY_IN_BACKGROUND ignore</code>
- <code>am force-stop --user 0 PACKAGE</code>
- <code>pm suspend --user 0 PACKAGE</code>
- On profile exit or daemon shutdown: <code>pm unsuspend</code> and AppOps rollback.

**What it does**
- Suspends packages listed in <code>freeze_during_game</code>; the active game is skipped.
- Does not uninstall or disable the package, so app data and launcher entries remain.
- Has a built-in protection list for Android core components, several launchers, input methods, Google Play, Google services and Shizuku.

**Limits**
- This is package suspension, not a universal background-process freezer. VPNs and messengers are not automatically protected by category; review the package list before enabling this module.
- Android or OEM policy may reject suspension. The daemon logs failures and attempts rollback.

### 2. Per-game Android GameManager

**Mechanism**
- Android 13+: <code>cmd game set --mode performance --fps VALUE --downscale RATIO PACKAGE</code> when per-app values are configured.
- Android 12L+: <code>cmd game mode performance PACKAGE</code>.

**What it does**
- Sends per-game FPS and render-scale requests from <code>app_profiles.conf</code>.
- Clamps requested FPS to the detected display refresh rate (with a 60 Hz floor); accepts downscale ratios from 0.30 to 1.00.

**Limits**
- These are GameManager requests. Whether they take effect depends on the game, Android version, device configuration and OEM implementation.
- No measured FPS uplift is claimed. A configured value such as 120 FPS does not prove that a game renders at 120 FPS.

### 3. PowerHAL and thermal backoff

**Mechanism**
- Gaming can call <code>cmd power set-fixed-performance-mode-enabled true</code>.
- Thermal monitoring reads <code>dumpsys thermalservice</code> and battery temperature.
- At a configured thermal level or battery-temperature cutoff, ShizuBoost requests Fixed Performance Mode off; after cooling, it may request it again.

**What it does**
- Provides a configurable backoff for the Fixed Performance Mode request.

**Limits**
- It does not control a fan, cool the phone or prevent OEM thermal throttling.
- There are no hard-coded S1/S2 stages at 43°C/46°C in the current implementation. Thresholds come from configuration and Android thermal status.
- PowerHAL support varies by device; a successful command does not establish a benchmarked performance gain.

### 4. Display refresh-rate profile

**Mechanism**
- Reads available display modes through <code>dumpsys display</code>.
- Gaming can write <code>peak_refresh_rate</code> and <code>min_refresh_rate</code>, plus vendor settings for Xiaomi, Samsung, OPPO/OnePlus/BBK and Transsion.
- Original values are saved and restored. If a value was absent, rollback uses <code>settings delete</code>.

**What it does**
- Requests the highest detected panel refresh rate in Gaming and can request 60 Hz in power-saving mode.

**Limits**
- The ROM may ignore or override these settings. LTPO/adaptive behavior depends on the original settings and OEM implementation; the requested rate is not guaranteed in every game.

### 5. Qualcomm game-driver opt-in

**Mechanism**
- On Qualcomm devices, configured Gaming-profile packages can be added to <code>updatable_driver_production_opt_in_apps</code>.
- The previous setting is retained for restoration.

**What it does**
- Requests Android's updatable production graphics-driver path for selected games.

**Limits**
- It does not install a driver or prove that a newer Adreno driver is active. Availability depends on firmware and installed driver packages.

### 6. ART background-job control

**Mechanism**
- Android 14+: tries <code>pm art cancel</code>.
- Fallback / earlier versions: <code>cmd package bg-dexopt-job --cancel</code>.

**What it does**
- Requests cancellation of the background ART dexopt job while the Gaming profile is active.

**Limits**
- The current code does not run <code>cmd package compile -m speed-profile</code> or compile games in a dedicated worker thread.

### 7. SoC and device monitoring

**Mechanism**
- Reads Android system properties to identify SoC vendor and model.
- Reads CPU topology where exposed by the kernel.
- Reads thermal status, battery telemetry and GPU-load interfaces where available.

**What it does**
- Displays detected device information and available telemetry in the local WebUI.

**Limits**
- Some kernel interfaces are unavailable or restricted on certain ROMs. Missing readings are reported as unavailable, not inferred.

## Not implemented in the current source

The following features are not implemented in the current code and are not advertised as working:

- Audio engine using DynamicsProcessing, 10-band EQ, multiband compression or limiter.
- Per-game audio presets, AudioDeviceCallback or audio-session fallback chain.
- Game-session controls using <code>cmd netpolicy set restrict-background</code> and <code>deviceidle tempwhitelist</code>.
- RAM cleaner based on <code>/proc/meminfo</code> or conditional <code>am kill-all</code>.
- Live Jank percentage / 95th-percentile frame-time measurement through <code>dumpsys gfxinfo</code>.
- Two-stage thermal policy with fixed 43°C / 46°C thresholds and refresh-rate step-down.
- Guaranteed FPS gains such as +15–35%.

## What the app does not claim

- Root access is not requested; the service uses Shizuku shell privileges (UID 2000).
- CPU/GPU overclocking is not implemented.
- Graphics properties such as <code>debug.hwui.*</code>, <code>debug.gralloc.*</code> and optional Adreno <code>debug.egl.swapinterval</code> are best-effort hints. Firmware may ignore them; writing a property does not prove that a driver feature became active.
- Universal compatibility or performance uplift is not promised. Behavior depends on Android, OEM firmware, permissions and each game.

## Architecture

- **<code>rust-core/</code>** — ARM64 Android native daemon for profiles, monitoring, GameManager, PowerHAL, display settings and app suspension.
- **<code>app/</code>** — Kotlin Android shell for Shizuku authorization, UserService lifecycle and the WebView interface.
- **Local WebUI** — served by the daemon at <code>127.0.0.1:7878</code>.

## Build

GitHub Actions builds the Android package. Open the [Actions page](https://github.com/princessbublgum03-alt/ShizuBoost/actions) and download the APK from **Artifacts** after a successful run.

