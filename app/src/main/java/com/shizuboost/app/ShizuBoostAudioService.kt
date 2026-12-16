package com.shizuboost.app

import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.Service
import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.content.IntentFilter
import android.content.pm.ServiceInfo
import android.media.AudioDeviceCallback
import android.media.AudioDeviceInfo
import android.media.AudioManager
import android.media.audiofx.DynamicsProcessing
import android.media.audiofx.Equalizer
import android.os.Build
import android.os.Handler
import android.os.IBinder
import android.os.Looper
import org.json.JSONObject
import java.net.HttpURLConnection
import java.net.URL
import java.util.concurrent.Executors

/**
 * Zero-latency hardware/HAL-level Gaming Audio Engine using Android DynamicsProcessing
 * (10-band PreEq + 3-band Multi-Band Compressor + Input Headroom + Brickwall Limiter)
 * on global audio session 0 (priority 100, with frequency-interpolated Equalizer fallback).
 */
class ShizuBoostAudioService : Service() {

    companion object {
        const val PREFS_NAME = "shizuboost_audio"
        const val KEY_PRESET = "audio_preset"
        const val KEY_AUTO_GAME_ONLY = "audio_auto_game_only"
        const val EXTRA_PRESET = "preset"
        const val EXTRA_AUTO_GAME_ONLY = "auto_game_only"

        const val ACTION_STOP = "com.shizuboost.AUDIO_STOP"
        const val ACTION_GAME_STATE = "com.shizuboost.AUDIO_GAME_STATE"
        const val EXTRA_IN_GAME = "in_game"

        private const val CHANNEL_ID = "shizuboost_audio_channel"
        private const val NOTIF_ID = 7879
        private const val EFFECT_PRIORITY = 100

        // 10-band ISO upper-edge cutoffs (Hz) for DynamicsProcessing.EqBand
        private val EQ_CUTOFFS_HZ = floatArrayOf(
            60f, 150f, 350f, 700f, 1400f, 2800f, 4800f, 8000f, 12000f, 20000f
        )
        // Approximate band centers (Hz) for frequency-accurate Equalizer fallback interpolation
        private val EQ_CENTERS_HZ = floatArrayOf(
            45f, 100f, 230f, 500f, 1000f, 2000f, 3700f, 6200f, 10000f, 15500f
        )
        // 3-band Multi-Band Compressor cutoffs (Hz): Low (<=250), Mid (250..2200), High (2200..20k)
        private val MBC_CUTOFFS_HZ = floatArrayOf(250f, 2200f, 20000f)

        @Volatile var isServiceRunning: Boolean = false
            private set
        @Volatile var activePreset: String = "off"
            private set
        @Volatile var activeEngine: String = "off"
            private set
        @Volatile var hasControl: Boolean = false
            private set
        @Volatile var inGameState: Boolean = false
            private set
        @Volatile var dspCurrentlyEnabled: Boolean = false
            private set
        @Volatile var lastError: String = ""
            private set

        fun getSavedPreset(context: Context): String {
            return context.getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE)
                .getString(KEY_PRESET, "off") ?: "off"
        }

        fun isAutoGameOnly(context: Context): Boolean {
            return context.getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE)
                .getBoolean(KEY_AUTO_GAME_ONLY, false)
        }

        fun getLivePreset(): String = if (isServiceRunning) activePreset else "off"

        fun getStatusJson(context: Context): String {
            val saved = getSavedPreset(context)
            val autoOnly = isAutoGameOnly(context)
            val obj = JSONObject()
            obj.put("running", isServiceRunning)
            obj.put("preset", if (isServiceRunning) activePreset else "off")
            obj.put("savedPreset", saved)
            obj.put("engine", if (isServiceRunning) activeEngine else if (lastError.isNotEmpty()) "unsupported" else "off")
            obj.put("hasControl", isServiceRunning && hasControl)
            obj.put("autoGameOnly", autoOnly)
            obj.put("inGame", inGameState)
            obj.put("dspActive", isServiceRunning && dspCurrentlyEnabled)
            obj.put("error", lastError)
            return obj.toString()
        }

        fun setAutoGameOnly(context: Context, enabled: Boolean): Boolean {
            context.getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE)
                .edit()
                .putBoolean(KEY_AUTO_GAME_ONLY, enabled)
                .apply()
            if (isServiceRunning && activePreset != "off") {
                val intent = Intent(context, ShizuBoostAudioService::class.java).apply {
                    putExtra(EXTRA_PRESET, activePreset)
                    putExtra(EXTRA_AUTO_GAME_ONLY, enabled)
                }
                return try {
                    context.startForegroundService(intent)
                    true
                } catch (_: Throwable) {
                    false
                }
            }
            return true
        }

        fun applyPreset(context: Context, preset: String): Boolean {
            val clean = when (preset) {
                "footsteps", "bass", "clarity" -> preset
                else -> "off"
            }
            lastError = ""
            context.getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE)
                .edit()
                .putString(KEY_PRESET, clean)
                .apply()

            val intent = Intent(context, ShizuBoostAudioService::class.java).apply {
                putExtra(EXTRA_PRESET, clean)
                putExtra(EXTRA_AUTO_GAME_ONLY, isAutoGameOnly(context))
            }
            return try {
                if (clean == "off") {
                    context.stopService(intent)
                    isServiceRunning = false
                    activePreset = "off"
                    activeEngine = "off"
                    hasControl = false
                    dspCurrentlyEnabled = false
                } else {
                    context.startForegroundService(intent)
                }
                true
            } catch (t: Throwable) {
                lastError = t.message ?: t.javaClass.simpleName
                false
            }
        }
    }

    private data class MbcBandSpec(
        val preGainDb: Float,
        val thresholdDb: Float,
        val ratio: Float,
        val attackMs: Float,
        val releaseMs: Float,
        val noiseGateDb: Float,
        val expanderRatio: Float,
        val postGainDb: Float
    )

    private data class AudioPresetProfile(
        val inputGainDb: Float,
        val eqGainsDb: FloatArray,
        val mbcBands: List<MbcBandSpec>
    )

    private val mainHandler = Handler(Looper.getMainLooper())
    private val ioExecutor = Executors.newSingleThreadExecutor()
    private var dp: DynamicsProcessing? = null
    private var fallbackEq: Equalizer? = null
    private var audioManager: AudioManager? = null
    private var currentPreset: String = "off"
    private var gameOverridePreset: String? = null
    private var autoGameOnly: Boolean = false
    private var receiverRegistered: Boolean = false

    private val reattachRunnable = Runnable {
        if (isServiceRunning && currentPreset != "off") {
            val eff = effectivePreset()
            if (eff != "off") applyAudioFx(eff)
        }
    }

    private val deviceCallback = object : AudioDeviceCallback() {
        override fun onAudioDevicesAdded(addedDevices: Array<out AudioDeviceInfo>?) {
            scheduleReattach()
        }

        override fun onAudioDevicesRemoved(removedDevices: Array<out AudioDeviceInfo>?) {
            scheduleReattach()
        }
    }

    private val gameStateReceiver = object : BroadcastReceiver() {
        override fun onReceive(context: Context?, intent: Intent?) {
            if (intent?.action != ACTION_GAME_STATE) return
            if (!ShizuRuntime.isAuthorizedBroadcast(applicationContext, intent)) return
            val inGame = intent.getBooleanExtra(EXTRA_IN_GAME, false)
            val reqPreset = intent.getStringExtra(EXTRA_PRESET)
            inGameState = inGame
            val cleanGamePreset = when (reqPreset) {
                "footsteps", "bass", "clarity", "off" -> reqPreset
                else -> null
            }
            val prevEffective = effectivePreset()
            gameOverridePreset = if (inGame) cleanGamePreset else null
            val nextEffective = effectivePreset()
            if (isServiceRunning && currentPreset != "off") {
                if (nextEffective != prevEffective && nextEffective != "off") {
                    applyAudioFx(nextEffective)
                } else {
                    updateEffectEnabledState()
                }
                updateNotification()
            }
        }
    }

    private fun effectivePreset(): String {
        return if (inGameState && gameOverridePreset != null) gameOverridePreset!! else currentPreset
    }

    override fun onBind(intent: Intent?): IBinder? = null

    override fun onCreate() {
        super.onCreate()
        audioManager = getSystemService(AudioManager::class.java)
        try {
            audioManager?.registerAudioDeviceCallback(deviceCallback, mainHandler)
        } catch (_: Throwable) {
        }
        try {
            val filter = IntentFilter(ACTION_GAME_STATE)
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
                registerReceiver(gameStateReceiver, filter, Context.RECEIVER_EXPORTED)
            } else {
                @Suppress("UnspecifiedRegisterReceiverFlag")
                registerReceiver(gameStateReceiver, filter)
            }
            receiverRegistered = true
        } catch (_: Throwable) {
        }
    }

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        if (intent?.action == ACTION_STOP) {
            getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE)
                .edit()
                .putString(KEY_PRESET, "off")
                .apply()
            shutdownCleanly()
            return START_NOT_STICKY
        }

        val preset = intent?.getStringExtra(EXTRA_PRESET) ?: getSavedPreset(this)
        autoGameOnly = intent?.getBooleanExtra(EXTRA_AUTO_GAME_ONLY, isAutoGameOnly(this))
            ?: isAutoGameOnly(this)

        currentPreset = preset
        if (!startAsForegroundSafe()) {
            lastError = ShizuI18n.t(this, "audio_err_fgs")
            shutdownCleanly()
            return START_NOT_STICKY
        }

        if (preset == "off") {
            shutdownCleanly()
            return START_NOT_STICKY
        }

        val ok = applyAudioFx(preset)
        if (!ok) {
            // Zero placebo: if HAL rejected both DynamicsProcessing and Equalizer, stop immediately
            getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE)
                .edit()
                .putString(KEY_PRESET, "off")
                .apply()
            shutdownCleanly()
            return START_NOT_STICKY
        }

        isServiceRunning = true
        activePreset = preset
        updateNotification()

        // Sync live inGameState from the daemon in case a game is already running
        if (autoGameOnly && !ioExecutor.isShutdown) {
            try {
                ioExecutor.execute {
                    val gamingNow = fetchIsGamingNow()
                    if (gamingNow != null && gamingNow != inGameState) {
                        inGameState = gamingNow
                        mainHandler.post {
                            if (isServiceRunning && currentPreset != "off") {
                                updateEffectEnabledState()
                                updateNotification()
                            }
                        }
                    }
                }
            } catch (_: Throwable) {
            }
        }
        return START_NOT_STICKY
    }

    override fun onDestroy() {
        mainHandler.removeCallbacks(reattachRunnable)
        ioExecutor.shutdownNow()
        try {
            audioManager?.unregisterAudioDeviceCallback(deviceCallback)
        } catch (_: Throwable) {
        }
        if (receiverRegistered) {
            try {
                unregisterReceiver(gameStateReceiver)
            } catch (_: Throwable) {
            }
            receiverRegistered = false
        }
        releaseEffects()
        isServiceRunning = false
        activePreset = "off"
        activeEngine = "off"
        hasControl = false
        dspCurrentlyEnabled = false
        super.onDestroy()
    }

    private fun fetchIsGamingNow(): Boolean? {
        return try {
            val url = "${ShizuRuntime.baseUrl(applicationContext)}/api/stats"
            val conn = (URL(url).openConnection() as HttpURLConnection).apply {
                connectTimeout = 600
                readTimeout = 1000
                requestMethod = "GET"
            }
            try {
                if (conn.responseCode != 200) return null
                val json = JSONObject(conn.inputStream.bufferedReader().use { it.readText() })
                if (json.has("token_required") && !json.optBoolean("token_required", true)) {
                    ShizuRuntime.clearToken(applicationContext)
                }
                json.optString("mode", "") == "Gaming"
            } finally {
                conn.disconnect()
            }
        } catch (_: Throwable) {
            null
        }
    }

    private fun scheduleReattach() {
        if (!isServiceRunning || currentPreset == "off") return
        mainHandler.removeCallbacks(reattachRunnable)
        mainHandler.postDelayed(reattachRunnable, 350L)
    }

    private fun shutdownCleanly() {
        releaseEffects()
        isServiceRunning = false
        activePreset = "off"
        if (lastError.isEmpty()) activeEngine = "off"
        hasControl = false
        dspCurrentlyEnabled = false
        try {
            stopForeground(STOP_FOREGROUND_REMOVE)
        } catch (_: Throwable) {
        }
        stopSelf()
    }

    private fun shouldEnableDspNow(): Boolean {
        if (inGameState && gameOverridePreset == "off") return false
        return !autoGameOnly || inGameState
    }

    private fun updateEffectEnabledState() {
        val wantEnabled = shouldEnableDspNow()
        var applied = false
        try {
            dp?.let {
                it.enabled = wantEnabled
                applied = it.enabled
            }
        } catch (_: Throwable) {
        }
        try {
            fallbackEq?.let {
                it.enabled = wantEnabled
                applied = it.enabled
            }
        } catch (_: Throwable) {
        }
        dspCurrentlyEnabled = wantEnabled && applied
    }

    private fun ensureNotificationChannel() {
        val nm = getSystemService(NotificationManager::class.java) ?: return
        if (nm.getNotificationChannel(CHANNEL_ID) == null) {
            val ch = NotificationChannel(
                CHANNEL_ID,
                "ShizuBoost Gaming Audio",
                NotificationManager.IMPORTANCE_LOW
            ).apply {
                setShowBadge(false)
                setSound(null, null)
            }
            nm.createNotificationChannel(ch)
        }
    }

    private fun buildNotification(): Notification {
        ensureNotificationChannel()

        val label = when (effectivePreset()) {
            "footsteps" -> ShizuI18n.t(this, "audio_footsteps")
            "bass" -> ShizuI18n.t(this, "audio_bass")
            "clarity" -> ShizuI18n.t(this, "audio_clarity")
            else -> currentPreset
        }

        val statusText = when {
            autoGameOnly && !inGameState -> "${ShizuI18n.t(this, "audio_waiting")} • $label"
            autoGameOnly && inGameState -> "${ShizuI18n.t(this, "audio_in_game")}: $label • $activeEngine"
            else -> "$label • $activeEngine"
        }

        val openIntent = Intent(this, MainActivity::class.java).apply {
            flags = Intent.FLAG_ACTIVITY_SINGLE_TOP or Intent.FLAG_ACTIVITY_CLEAR_TOP
        }
        val openPending = PendingIntent.getActivity(
            this,
            1,
            openIntent,
            PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE
        )

        val stopIntent = Intent(this, ShizuBoostAudioService::class.java).apply {
            action = ACTION_STOP
        }
        val stopPending = PendingIntent.getService(
            this,
            2,
            stopIntent,
            PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE
        )

        return Notification.Builder(this, CHANNEL_ID)
            .setContentTitle(ShizuI18n.t(this, "audio_notif_title"))
            .setContentText(statusText)
            .setSmallIcon(R.drawable.ic_launcher_foreground)
            .setContentIntent(openPending)
            .addAction(
                Notification.Action.Builder(null, ShizuI18n.t(this, "audio_off"), stopPending).build()
            )
            .setOngoing(true)
            .build()
    }

    private fun startAsForegroundSafe(): Boolean {
        return try {
            val notif = buildNotification()
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
                startForeground(NOTIF_ID, notif, ServiceInfo.FOREGROUND_SERVICE_TYPE_MEDIA_PLAYBACK)
            } else {
                startForeground(NOTIF_ID, notif)
            }
            true
        } catch (_: Throwable) {
            false
        }
    }

    private fun updateNotification() {
        try {
            val nm = getSystemService(NotificationManager::class.java)
            nm?.notify(NOTIF_ID, buildNotification())
        } catch (_: Throwable) {
        }
    }

    private fun profileFor(preset: String): AudioPresetProfile? = when (preset) {
        "footsteps" -> AudioPresetProfile(
            inputGainDb = -2.0f,
            eqGainsDb = floatArrayOf(-3.0f, -2.0f, -1.0f, -0.5f, 0.5f, 3.5f, 4.5f, 3.0f, 1.5f, 0.5f),
            mbcBands = listOf(
                MbcBandSpec(-1.0f, -24.0f, 3.0f, 3.0f, 90.0f, -70.0f, 1.0f, 0.0f),
                MbcBandSpec(0.0f, -20.0f, 2.0f, 5.0f, 80.0f, -70.0f, 1.0f, 0.0f),
                MbcBandSpec(2.5f, -26.0f, 3.5f, 2.0f, 65.0f, -65.0f, 1.0f, 0.5f)
            )
        )
        "bass" -> AudioPresetProfile(
            inputGainDb = -2.5f,
            eqGainsDb = floatArrayOf(5.0f, 4.0f, 1.5f, 0.0f, 0.0f, 0.5f, 1.5f, 2.0f, 2.5f, 1.5f),
            mbcBands = listOf(
                MbcBandSpec(0.5f, -18.0f, 2.2f, 6.0f, 110.0f, -75.0f, 1.0f, 0.0f),
                MbcBandSpec(0.0f, -18.0f, 1.5f, 8.0f, 100.0f, -75.0f, 1.0f, 0.0f),
                MbcBandSpec(0.5f, -18.0f, 1.6f, 5.0f, 80.0f, -75.0f, 1.0f, 0.0f)
            )
        )
        "clarity" -> AudioPresetProfile(
            inputGainDb = -1.0f,
            eqGainsDb = floatArrayOf(1.0f, 0.5f, -1.0f, -0.5f, 1.0f, 2.0f, 2.5f, 2.0f, 1.5f, 1.0f),
            mbcBands = listOf(
                MbcBandSpec(0.0f, -20.0f, 1.8f, 6.0f, 100.0f, -75.0f, 1.0f, 0.0f),
                MbcBandSpec(0.5f, -20.0f, 1.8f, 5.0f, 85.0f, -75.0f, 1.0f, 0.0f),
                MbcBandSpec(0.5f, -20.0f, 1.8f, 4.0f, 75.0f, -75.0f, 1.0f, 0.0f)
            )
        )
        else -> null
    }

    private fun applyAudioFx(preset: String): Boolean {
        releaseEffects()
        val profile = profileFor(preset) ?: return false
        val wantEnabled = shouldEnableDspNow()

        var dpError = ""
        val appliedDp = try {
            val config = DynamicsProcessing.Config.Builder(
                DynamicsProcessing.VARIANT_FAVOR_FREQUENCY_RESOLUTION,
                2,
                true, EQ_CUTOFFS_HZ.size,
                true, MBC_CUTOFFS_HZ.size,
                false, 0,
                true
            ).build()

            config.setInputGainAllChannelsTo(profile.inputGainDb)

            val eq = DynamicsProcessing.Eq(true, true, EQ_CUTOFFS_HZ.size)
            for (i in EQ_CUTOFFS_HZ.indices) {
                eq.setBand(i, DynamicsProcessing.EqBand(true, EQ_CUTOFFS_HZ[i], profile.eqGainsDb[i]))
            }
            config.setPreEqAllChannelsTo(eq)

            val mbc = DynamicsProcessing.Mbc(true, true, MBC_CUTOFFS_HZ.size)
            for (i in MBC_CUTOFFS_HZ.indices) {
                val spec = profile.mbcBands[i]
                mbc.setBand(
                    i,
                    DynamicsProcessing.MbcBand(
                        true,
                        MBC_CUTOFFS_HZ[i],
                        spec.attackMs,
                        spec.releaseMs,
                        spec.ratio,
                        spec.thresholdDb,
                        6.0f,
                        spec.noiseGateDb,
                        spec.expanderRatio,
                        spec.preGainDb,
                        spec.postGainDb
                    )
                )
            }
            config.setMbcAllChannelsTo(mbc)

            val limiter = DynamicsProcessing.Limiter(
                true, true, 0, 1.0f, 60.0f, 15.0f, -1.5f, 0.0f
            )
            config.setLimiterAllChannelsTo(limiter)

            val instance = DynamicsProcessing(EFFECT_PRIORITY, 0, config)
            instance.setControlStatusListener { _, controlGranted ->
                hasControl = controlGranted
                if (!controlGranted) {
                    activeEngine = "control_lost"
                } else if (dp != null) {
                    activeEngine = "DP 10-band + MBC"
                }
                updateNotification()
            }
            instance.enabled = wantEnabled
            val verified = !wantEnabled || instance.enabled
            if (!verified) {
                instance.release()
                dpError = ShizuI18n.t(this, "audio_err_dp")
                false
            } else {
                dp = instance
                hasControl = instance.hasControl()
                activeEngine = if (hasControl) "DP 10-band + MBC" else "control_lost"
                dspCurrentlyEnabled = wantEnabled && instance.enabled
                lastError = ""
                true
            }
        } catch (t: Throwable) {
            dpError = t.message ?: t.javaClass.simpleName
            false
        }

        if (appliedDp) return true

        return try {
            val eq = Equalizer(EFFECT_PRIORITY, 0)
            val bands = eq.numberOfBands.toInt()
            val range = eq.bandLevelRange
            val minMb = range[0].toInt()
            val maxMb = range[1].toInt()
            for (b in 0 until bands) {
                val centerHz = eq.getCenterFreq(b.toShort()) / 1000f
                val targetDb = interpolateGainDb(centerHz, profile.eqGainsDb)
                val targetMb = (targetDb * 100f).toInt().coerceIn(minMb, maxMb)
                eq.setBandLevel(b.toShort(), targetMb.toShort())
            }
            eq.setControlStatusListener { _, controlGranted ->
                hasControl = controlGranted
                if (!controlGranted) {
                    activeEngine = "control_lost"
                } else if (fallbackEq != null) {
                    activeEngine = "Equalizer (Fallback)"
                }
                updateNotification()
            }
            eq.enabled = wantEnabled
            val verified = !wantEnabled || eq.enabled
            if (!verified) {
                eq.release()
                lastError = "${ShizuI18n.t(this, "audio_err_hal")} ($dpError)"
                activeEngine = "unsupported"
                false
            } else {
                fallbackEq = eq
                hasControl = eq.hasControl()
                activeEngine = if (hasControl) "Equalizer (Fallback)" else "control_lost"
                dspCurrentlyEnabled = wantEnabled && eq.enabled
                lastError = ""
                true
            }
        } catch (t: Throwable) {
            lastError = "${ShizuI18n.t(this, "audio_err_hal")}: ${t.message ?: dpError}"
            activeEngine = "unsupported"
            false
        }
    }

    private fun interpolateGainDb(freqHz: Float, gains: FloatArray): Float {
        if (freqHz <= EQ_CENTERS_HZ.first()) return gains.first()
        if (freqHz >= EQ_CENTERS_HZ.last()) return gains.last()
        for (i in 0 until EQ_CENTERS_HZ.lastIndex) {
            val f0 = EQ_CENTERS_HZ[i]
            val f1 = EQ_CENTERS_HZ[i + 1]
            if (freqHz in f0..f1) {
                val t = (freqHz - f0) / (f1 - f0)
                return gains[i] + t * (gains[i + 1] - gains[i])
            }
        }
        return 0f
    }

    private fun releaseEffects() {
        try {
            dp?.enabled = false
            dp?.release()
        } catch (_: Throwable) {
        }
        dp = null

        try {
            fallbackEq?.enabled = false
            fallbackEq?.release()
        } catch (_: Throwable) {
        }
        fallbackEq = null
    }
}
