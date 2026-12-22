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
import android.graphics.Canvas
import android.graphics.Color
import android.graphics.Paint
import android.graphics.PixelFormat
import android.graphics.Typeface
import android.graphics.drawable.GradientDrawable
import android.os.Build
import android.os.Handler
import android.os.IBinder
import android.os.Looper
import android.os.PowerManager
import android.provider.Settings
import android.view.Gravity
import android.view.MotionEvent
import android.view.View
import android.view.WindowManager
import android.text.SpannableStringBuilder
import android.text.Spanned
import android.text.style.ForegroundColorSpan
import android.widget.TextView
import org.json.JSONObject
import java.net.HttpURLConnection
import java.net.URL
import java.util.concurrent.Executors

/**
 * RedMagic-inspired Gaming Overlay Foreground Service (No-Root, zero memory injection):
 * 1) Non-touchable centered Crosshair Overlay (dot / cross / circle_dot, 4 colors, 3 sizes)
 * 2) Draggable Floating Mini-HUD pill showing Mode, Battery °C, and Max Hz from local daemon
 * 3) Optional "Games Only" mode driven by the Rust Shizuku daemon (`com.shizuboost.AUDIO_GAME_STATE`)
 *    with initial `/api/stats` sync so enabling overlay mid-game works immediately.
 */
class ShizuBoostOverlayService : Service() {

    companion object {
        const val PREFS_NAME = "shizuboost_overlay"
        const val KEY_CROSSHAIR = "crosshair"
        const val KEY_STYLE = "style"
        const val KEY_COLOR = "color"
        const val KEY_SIZE = "size"
        const val KEY_HUD = "hud"
        const val KEY_GAME_ONLY = "game_only"

        const val ACTION_STOP = "com.shizuboost.OVERLAY_STOP"
        private const val CHANNEL_ID = "shizuboost_overlay_channel"
        private const val NOTIF_ID = 7880

        @Volatile var isRunning: Boolean = false
            private set
        @Volatile var inGameState: Boolean = false
            private set

        fun canDraw(context: Context): Boolean = Settings.canDrawOverlays(context)

        fun getStateJson(context: Context): String {
            val p = context.getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE)
            return JSONObject().apply {
                put("hasPermission", canDraw(context))
                put("running", isRunning)
                put("crosshair", p.getBoolean(KEY_CROSSHAIR, false))
                put("style", p.getString(KEY_STYLE, "cross") ?: "cross")
                put("color", p.getString(KEY_COLOR, "green") ?: "green")
                put("size", p.getString(KEY_SIZE, "medium") ?: "medium")
                put("hud", p.getBoolean(KEY_HUD, false))
                put("gameOnly", p.getBoolean(KEY_GAME_ONLY, false))
                put("inGame", inGameState)
            }.toString()
        }

        fun updateConfig(
            context: Context,
            crosshair: Boolean,
            style: String,
            color: String,
            size: String,
            hud: Boolean,
            gameOnly: Boolean
        ): Boolean {
            val cleanStyle = if (style in setOf("dot", "cross", "circle_dot")) style else "cross"
            val cleanColor = if (color in setOf("green", "red", "cyan", "yellow")) color else "green"
            val cleanSize = if (size in setOf("small", "medium", "large")) size else "medium"

            context.getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE).edit()
                .putBoolean(KEY_CROSSHAIR, crosshair)
                .putString(KEY_STYLE, cleanStyle)
                .putString(KEY_COLOR, cleanColor)
                .putString(KEY_SIZE, cleanSize)
                .putBoolean(KEY_HUD, hud)
                .putBoolean(KEY_GAME_ONLY, gameOnly)
                .apply()

            val intent = Intent(context, ShizuBoostOverlayService::class.java)
            return if (!crosshair && !hud) {
                context.stopService(intent)
                isRunning = false
                true
            } else if (!canDraw(context)) {
                false
            } else {
                try {
                    context.startForegroundService(intent)
                    true
                } catch (_: Throwable) {
                    false
                }
            }
        }
    }

    private lateinit var wm: WindowManager
    private val mainHandler = Handler(Looper.getMainLooper())
    private val ioExecutor = Executors.newSingleThreadExecutor()

    private var crosshairView: CrosshairView? = null
    private var hudView: TextView? = null
    private var hudParams: WindowManager.LayoutParams? = null
    private var receiverRegistered = false

    private var crosshairEnabled = false
    private var style = "cross"
    private var colorName = "green"
    private var sizeName = "medium"
    private var hudEnabled = false
    private var gameOnly = false
    private var screenInteractive = true

    private val gameStateReceiver = object : BroadcastReceiver() {
        override fun onReceive(context: Context?, intent: Intent?) {
            when (intent?.action) {
                ShizuBoostAudioService.ACTION_GAME_STATE -> {
                    if (!ShizuRuntime.isAuthorizedBroadcast(applicationContext, intent)) return
                    inGameState = intent.getBooleanExtra(ShizuBoostAudioService.EXTRA_IN_GAME, false)
                    refreshVisibility()
                    updateNotification()
                }
                Intent.ACTION_SCREEN_OFF -> {
                    screenInteractive = false
                    refreshVisibility()
                }
                Intent.ACTION_SCREEN_ON -> {
                    screenInteractive = true
                    refreshVisibility()
                }
            }
        }
    }

    private val hudPollRunnable = object : Runnable {
        override fun run() {
            if (!isRunning || !hudEnabled || !screenInteractive || (gameOnly && !inGameState)) return
            val self = this
            if (!ioExecutor.isShutdown) {
                try {
                    ioExecutor.execute {
                        val text = fetchHudText()
                        mainHandler.post {
                            if (!isRunning || !hudEnabled || !screenInteractive || (gameOnly && !inGameState)) {
                                return@post
                            }
                            hudView?.text = formatHudPill(text)
                            mainHandler.removeCallbacks(self)
                            mainHandler.postDelayed(self, 3000L)
                        }
                    }
                } catch (_: Throwable) {
                }
            }
        }
    }

    override fun onBind(intent: Intent?): IBinder? = null

    override fun onCreate() {
        super.onCreate()
        wm = getSystemService(WindowManager::class.java)
        try {
            val filter = IntentFilter(ShizuBoostAudioService.ACTION_GAME_STATE).apply {
                addAction(Intent.ACTION_SCREEN_OFF)
                addAction(Intent.ACTION_SCREEN_ON)
            }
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
            getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE).edit()
                .putBoolean(KEY_CROSSHAIR, false)
                .putBoolean(KEY_HUD, false)
                .apply()
            shutdownCleanly()
            return START_NOT_STICKY
        }

        if (!startAsForegroundSafe()) {
            shutdownCleanly()
            return START_NOT_STICKY
        }

        if (!canDraw(this)) {
            shutdownCleanly()
            return START_NOT_STICKY
        }
        val p = getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE)
        crosshairEnabled = p.getBoolean(KEY_CROSSHAIR, false)
        style = p.getString(KEY_STYLE, "cross") ?: "cross"
        colorName = p.getString(KEY_COLOR, "green") ?: "green"
        sizeName = p.getString(KEY_SIZE, "medium") ?: "medium"
        hudEnabled = p.getBoolean(KEY_HUD, false)
        gameOnly = p.getBoolean(KEY_GAME_ONLY, false)

        if (!crosshairEnabled && !hudEnabled) {
            shutdownCleanly()
            return START_NOT_STICKY
        }

        inGameState = ShizuBoostAudioService.inGameState
        screenInteractive = getSystemService(PowerManager::class.java)?.isInteractive ?: true
        isRunning = true
        syncViews()
        updateNotification()

        // Sync initial inGameState directly from the Rust daemon so enabling overlay mid-game
        // (or when AudioService is off) works immediately without waiting for the next broadcast.
        if (gameOnly && !ioExecutor.isShutdown) {
            try {
                ioExecutor.execute {
                    val gamingNow = fetchIsGamingNow()
                    if (gamingNow != null && gamingNow != inGameState) {
                        inGameState = gamingNow
                        mainHandler.post {
                            if (isRunning) {
                                refreshVisibility()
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
        isRunning = false
        mainHandler.removeCallbacksAndMessages(null)
        ioExecutor.shutdownNow()
        if (receiverRegistered) {
            try {
                unregisterReceiver(gameStateReceiver)
            } catch (_: Throwable) {
            }
            receiverRegistered = false
        }
        removeCrosshair()
        removeHud()
        super.onDestroy()
    }

    private fun shutdownCleanly() {
        isRunning = false
        removeCrosshair()
        removeHud()
        try {
            stopForeground(STOP_FOREGROUND_REMOVE)
        } catch (_: Throwable) {
        }
        stopSelf()
    }

    private fun ensureNotificationChannel() {
        val nm = getSystemService(NotificationManager::class.java) ?: return
        if (nm.getNotificationChannel(CHANNEL_ID) == null) {
            val ch = NotificationChannel(
                CHANNEL_ID,
                "ShizuBoost Gaming Overlay",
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

        val statusText = if (gameOnly && !inGameState) {
            ShizuI18n.t(this, "overlay_notif_waiting")
        } else {
            ShizuI18n.t(this, "overlay_notif_active")
        }

        val openIntent = Intent(this, MainActivity::class.java).apply {
            flags = Intent.FLAG_ACTIVITY_SINGLE_TOP or Intent.FLAG_ACTIVITY_CLEAR_TOP
        }
        val openPending = PendingIntent.getActivity(
            this,
            11,
            openIntent,
            PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE
        )

        val stopIntent = Intent(this, ShizuBoostOverlayService::class.java).apply {
            action = ACTION_STOP
        }
        val stopPending = PendingIntent.getService(
            this,
            12,
            stopIntent,
            PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE
        )

        return Notification.Builder(this, CHANNEL_ID)
            .setContentTitle(ShizuI18n.t(this, "overlay_notif_title"))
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
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.UPSIDE_DOWN_CAKE) {
                startForeground(NOTIF_ID, notif, ServiceInfo.FOREGROUND_SERVICE_TYPE_SPECIAL_USE)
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

    private fun shouldShowNow(): Boolean = screenInteractive && (!gameOnly || inGameState)

    private fun refreshVisibility() {
        val show = shouldShowNow()
        crosshairView?.visibility = if (show && crosshairEnabled) View.VISIBLE else View.GONE
        hudView?.visibility = if (show && hudEnabled) View.VISIBLE else View.GONE
        mainHandler.removeCallbacks(hudPollRunnable)
        if (show && hudEnabled) {
            mainHandler.post(hudPollRunnable)
        }
    }

    private fun syncViews() {
        val show = shouldShowNow()
        if (crosshairEnabled) {
            if (crosshairView == null) {
                val v = CrosshairView(this)
                val boxPx = (64 * resources.displayMetrics.density).toInt()
                val params = WindowManager.LayoutParams(
                    boxPx,
                    boxPx,
                    WindowManager.LayoutParams.TYPE_APPLICATION_OVERLAY,
                    WindowManager.LayoutParams.FLAG_NOT_TOUCHABLE or
                        WindowManager.LayoutParams.FLAG_NOT_FOCUSABLE or
                        WindowManager.LayoutParams.FLAG_LAYOUT_IN_SCREEN or
                        WindowManager.LayoutParams.FLAG_LAYOUT_NO_LIMITS,
                    PixelFormat.TRANSLUCENT
                ).apply {
                    gravity = Gravity.CENTER
                }
                try {
                    wm.addView(v, params)
                    crosshairView = v
                } catch (_: Throwable) {
                }
            }
            crosshairView?.apply {
                reticleStyle = style
                reticleColor = when (colorName) {
                    "red" -> Color.parseColor("#FF453A")
                    "cyan" -> Color.parseColor("#00E5FF")
                    "yellow" -> Color.parseColor("#FFD60A")
                    else -> Color.parseColor("#30D158")
                }
                reticleSize = sizeName
                visibility = if (show) View.VISIBLE else View.GONE
                invalidate()
            }
        } else {
            removeCrosshair()
        }

        if (hudEnabled) {
            if (hudView == null) {
                val d = resources.displayMetrics.density
                val tv = TextView(this).apply {
                    text = "● ShizuBoost"
                    textSize = 11f
                    letterSpacing = 0.02f
                    setTypeface(Typeface.MONOSPACE, Typeface.BOLD)
                    setTextColor(Color.parseColor("#F1F5F9"))
                    setPadding((11 * d).toInt(), (5 * d).toInt(), (12 * d).toInt(), (5 * d).toInt())
                    elevation = 6f * d
                    background = GradientDrawable().apply {
                        setColor(Color.parseColor("#DC0E1218"))
                        cornerRadius = 999f
                        setStroke((1 * d).coerceAtLeast(1f).toInt(), Color.parseColor("#38FFFFFF"))
                    }
                }
                val params = WindowManager.LayoutParams(
                    WindowManager.LayoutParams.WRAP_CONTENT,
                    WindowManager.LayoutParams.WRAP_CONTENT,
                    WindowManager.LayoutParams.TYPE_APPLICATION_OVERLAY,
                    WindowManager.LayoutParams.FLAG_NOT_FOCUSABLE or
                        WindowManager.LayoutParams.FLAG_LAYOUT_IN_SCREEN,
                    PixelFormat.TRANSLUCENT
                ).apply {
                    gravity = Gravity.TOP or Gravity.START
                    x = (16 * d).toInt()
                    y = (42 * d).toInt()
                }
                tv.setOnTouchListener(object : View.OnTouchListener {
                    private var startX = 0
                    private var startY = 0
                    private var touchX = 0f
                    private var touchY = 0f

                    override fun onTouch(v: View?, event: MotionEvent): Boolean {
                        when (event.actionMasked) {
                            MotionEvent.ACTION_DOWN -> {
                                startX = params.x
                                startY = params.y
                                touchX = event.rawX
                                touchY = event.rawY
                                return true
                            }
                            MotionEvent.ACTION_MOVE -> {
                                params.x = startX + (event.rawX - touchX).toInt()
                                params.y = startY + (event.rawY - touchY).toInt()
                                try {
                                    wm.updateViewLayout(tv, params)
                                } catch (_: Throwable) {
                                }
                                return true
                            }
                        }
                        return false
                    }
                })
                try {
                    wm.addView(tv, params)
                    hudView = tv
                    hudParams = params
                } catch (_: Throwable) {
                }
            }
            hudView?.visibility = if (show) View.VISIBLE else View.GONE
            mainHandler.removeCallbacks(hudPollRunnable)
            if (show) mainHandler.post(hudPollRunnable)
        } else {
            mainHandler.removeCallbacks(hudPollRunnable)
            removeHud()
        }
    }

    private fun removeCrosshair() {
        crosshairView?.let {
            try {
                wm.removeView(it)
            } catch (_: Throwable) {
            }
        }
        crosshairView = null
    }

    private fun removeHud() {
        hudView?.let {
            try {
                wm.removeView(it)
            } catch (_: Throwable) {
            }
        }
        hudView = null
        hudParams = null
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

    private fun fetchHudText(): String {
        return try {
            val url = "${ShizuRuntime.baseUrl(applicationContext)}/api/stats"
            val conn = (URL(url).openConnection() as HttpURLConnection).apply {
                connectTimeout = 600
                readTimeout = 1000
                requestMethod = "GET"
            }
            try {
                if (conn.responseCode != 200) return "ShizuBoost • Off"
                val json = JSONObject(conn.inputStream.bufferedReader().use { it.readText() })
                val mode = when (json.optString("mode", "Balanced")) {
                    "Gaming" -> "Perf"
                    "Powersaver" -> "Save"
                    else -> "Bal"
                }
                val temp = if (json.isNull("temp_c")) "" else " • ${json.optDouble("temp_c", 0.0)}°C"
                val hz = json.optInt("max_hz", 60)
                val jank = if (json.isNull("jank_pct")) "" else " • J:${json.optDouble("jank_pct", 0.0)}%"
                "$mode$temp • ${hz}Hz$jank"
            } finally {
                conn.disconnect()
            }
        } catch (_: Throwable) {
            "Idle"
        }
    }

    private fun formatHudPill(raw: String): CharSequence {
        val dotColor = when {
            raw.startsWith("Perf") -> Color.parseColor("#F59E0B")
            raw.startsWith("Save") -> Color.parseColor("#10B981")
            raw.startsWith("Bal") -> Color.parseColor("#38BDF8")
            else -> Color.parseColor("#94A3B8")
        }
        return SpannableStringBuilder("● $raw").apply {
            setSpan(ForegroundColorSpan(dotColor), 0, 1, Spanned.SPAN_EXCLUSIVE_EXCLUSIVE)
        }
    }

    private class CrosshairView(context: Context) : View(context) {
        var reticleStyle: String = "cross"
        var reticleColor: Int = Color.parseColor("#30D158")
        var reticleSize: String = "medium"

        private val outlinePaint = Paint(Paint.ANTI_ALIAS_FLAG).apply {
            color = Color.argb(170, 0, 0, 0)
            style = Paint.Style.STROKE
            strokeCap = Paint.Cap.ROUND
        }
        private val fillPaint = Paint(Paint.ANTI_ALIAS_FLAG).apply {
            style = Paint.Style.STROKE
            strokeCap = Paint.Cap.ROUND
        }
        private val dotPaint = Paint(Paint.ANTI_ALIAS_FLAG).apply {
            style = Paint.Style.FILL
        }
        private val bgDotPaint = Paint(Paint.ANTI_ALIAS_FLAG).apply {
            color = Color.argb(180, 0, 0, 0)
            style = Paint.Style.FILL
        }
        private val crossPaints = arrayOf(outlinePaint, fillPaint)

        override fun onDraw(canvas: Canvas) {
            super.onDraw(canvas)
            val cx = width / 2f
            val cy = height / 2f
            val d = resources.displayMetrics.density
            val scale = when (reticleSize) {
                "small" -> 0.75f
                "large" -> 1.35f
                else -> 1.0f
            }

            fillPaint.color = reticleColor
            dotPaint.color = reticleColor
            val stroke = 2.0f * d
            fillPaint.strokeWidth = stroke
            outlinePaint.strokeWidth = stroke + 1.6f * d

            when (reticleStyle) {
                "dot" -> {
                    val r = 2.8f * d * scale
                    canvas.drawCircle(cx, cy, r + 1.1f * d, bgDotPaint)
                    canvas.drawCircle(cx, cy, r, dotPaint)
                }
                "circle_dot" -> {
                    val r = 9.5f * d * scale
                    canvas.drawCircle(cx, cy, r, outlinePaint)
                    canvas.drawCircle(cx, cy, r, fillPaint)
                    canvas.drawCircle(cx, cy, 2.0f * d * scale, dotPaint)
                }
                else -> {
                    val gap = 3.5f * d * scale
                    val arm = 8.5f * d * scale
                    for (p in crossPaints) {
                        canvas.drawLine(cx - gap - arm, cy, cx - gap, cy, p)
                        canvas.drawLine(cx + gap, cy, cx + gap + arm, cy, p)
                        canvas.drawLine(cx, cy - gap - arm, cx, cy - gap, p)
                        canvas.drawLine(cx, cy + gap, cx, cy + gap + arm, p)
                    }
                    canvas.drawCircle(cx, cy, 1.4f * d, dotPaint)
                }
            }
        }
    }
}
