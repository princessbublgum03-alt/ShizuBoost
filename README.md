<div align="center">

# S H I Z U B O O S T

**A quieter way to take control.**

An Android game-performance daemon with Qualcomm and MediaTek-specific tuning hints.

<br />

<a href="https://github.com/princessbublgum03-alt/ShizuBoost/actions"><strong>VIEW BUILDS ↗</strong></a>

<br />
<br />

<sub>English | <a href="README.ru.md">Русский</a></sub>

<br />

<sub>Less noise. More control.</sub>

</div>

---

## The control layer

ShizuBoost combines per-app game profiles, Android GameManager commands, graphics-property hints and background-app management in a Shizuku-powered daemon.

- **Game profiles** — apply Gaming, Balanced or Powersaver behavior for configured apps.
- **GameManager** — request performance mode and per-game FPS / resolution-scale interventions on supported Android versions.
- **Background control** — optionally restrict, force-stop and suspend selected background apps during gameplay; the daemon attempts to restore them afterwards.
- **Telemetry** — read SoC details, CPU-cluster topology, Android thermal status, battery temperature and GPU load where the device exposes the required interfaces.
- **Live controls** — edit configuration and inspect daemon logs from the app.

## SoC-aware graphics hints

At startup, ShizuBoost identifies the SoC vendor and writes Android graphics properties. These are configuration hints: the device firmware may ignore them, and setting a property does not prove that a renderer or driver feature became active. This is not CPU or GPU overclocking.

**Qualcomm Snapdragon · Adreno**
- Requests the HWUI **Skia Vulkan (skiavk)** renderer for subsequent app launches.
- Sets the **UBWC** gralloc property (debug.gralloc.enable_fb_ubwc=1).
- Can add configured Gaming-profile packages to Android's Qualcomm **Updatable Production Game Driver** opt-in list.
- Optional aggressive mode sets debug.egl.swapinterval=0 for Adreno. It is disabled by default unless enabled in the config or per-app rule; it may increase power use or cause visual issues.

**MediaTek**
- Identifies selected Dimensity families / platform IDs (including listed 8xxx and 9xxx models) as the flagship tier and requests **Skia Vulkan**.
- For other detected MediaTek platforms, requests **Skia OpenGL (skiagl)**.
- Sets the HWUI buffer-age property (debug.hwui.use_buffer_age=true).

The current implementation classifies MediaTek tiers from SoC model / platform strings. It does **not** independently detect the installed GPU architecture or benchmark Vulkan support.

**Renderer override**

The renderer setting accepts auto, skiavk, skiagl or keep. auto follows the vendor rules above; keep skips the renderer property write. Startup hints are written for later app launches, not injected into an already-running game.

## Performance & thermal controls

- **PowerHAL** — requests Android fixed-performance mode in Gaming profiles when enabled and supported; Lite Mode skips the request.
- **Thermal guard** — disables that fixed-performance request at the configured Android thermal level or battery-temperature cutoff, and can request it again after cooling.
- **Refresh rate** — writes the detected panel's peak / minimum refresh-rate settings for Gaming, where the ROM allows it.
- **Touch response** — optionally changes Android's long-press timeout while a game profile is active.
- **GameManager interventions** — sends configured per-app FPS caps and render downscale values through Android's cmd game interface.
- **Background workload** — can request cancellation of background ART dexopt jobs and idle or suspend configured background packages during gameplay.

These are best-effort system requests, not guaranteed performance gains. Availability and behavior depend on Android version, vendor firmware, permissions and device implementation. ShizuBoost does not guarantee higher FPS, lower temperatures or compatibility with every game.

## Requirements

- Android 13 or newer
- ARM64 device
- Shizuku installed and running

## Build

APK builds are handled by GitHub Actions. Open the workflow to see the latest run. After a successful run, download the APK from its **Artifacts** section.

---

<div align="center">
<sub>SHIZUBOOST · LESS NOISE, MORE CONTROL</sub>
</div>
