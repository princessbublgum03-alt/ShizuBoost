<div align="center">

# S H I Z U B O O S T

**A quieter way to take control.**

An Android performance daemon for Snapdragon and MediaTek devices.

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

ShizuBoost combines per-app game profiles, Android GameManager controls, graphics hints and background process management in one Shizuku-powered daemon.

- **Game profiles** — switch between Gaming, Balanced and Powersaver behavior based on the active app.
- **GameManager** — apply Android performance mode and per-game FPS / resolution-scale interventions where the OS supports them.
- **Background control** — optionally suspend selected background apps during gameplay, then restore them afterwards.
- **Telemetry** — inspect SoC, CPU-cluster topology, thermal state, battery temperature and GPU load when exposed by the device.
- **Live controls** — edit configuration and inspect daemon logs from the app.

## Silicon-aware graphics

ShizuBoost detects the SoC vendor and selects graphics hints accordingly. These are Android graphics / driver configuration hints, not CPU or GPU overclocking.

**Qualcomm Snapdragon · Adreno**
- Selects the **Skia Vulkan (skiavk)** HWUI renderer by default.
- Enables the **UBWC** gralloc hint (debug.gralloc.enable_fb_ubwc) for supported Qualcomm graphics stacks.
- Can register configured gaming apps in Android's **Updatable Production Game Driver** opt-in list before launch.
- Optional aggressive mode sets EGL swap interval to 0 for Adreno. This is disabled by default and may increase power use or cause visual issues on some devices.

**MediaTek · Mali / Immortalis**
- Detects Dimensity flagship tiers (8xxx / 9xxx) and selects **Skia Vulkan** for them.
- Selects **Skia OpenGL (skiagl)** for mainstream MediaTek platforms by default.
- Enables the HWUI buffer-age hint (debug.hwui.use_buffer_age).

**Renderer override**

Set renderer to auto, skiavk, skiagl or keep. auto uses the vendor rules above; keep leaves the existing renderer unchanged. Startup graphics hints are applied for subsequent app launches.

## Performance & thermal policy

- **PowerHAL** — requests Android fixed-performance mode during Gaming profiles when supported; Lite Mode skips this request.
- **Thermal guard** — backs off fixed-performance mode at the configured thermal level or battery-temperature cutoff, and restores it after cooling.
- **Refresh rate** — requests the device's high refresh-rate mode when enabled.
- **Touch response** — optionally adjusts the long-press timeout while a game profile is active.
- **GameManager interventions** — per-app FPS caps and resolution downscaling can be configured where Android supports them.
- **Background workload** — can cancel background ART dexopt jobs and idle configured background packages during gameplay.

These controls depend on Android version, vendor firmware and device permissions. Unsupported vendor features are skipped; actual FPS and temperature results are device- and game-dependent.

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
