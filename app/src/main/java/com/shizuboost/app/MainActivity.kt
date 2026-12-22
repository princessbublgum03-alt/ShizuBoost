package com.shizuboost.app

import android.Manifest
import android.annotation.SuppressLint
import android.content.ClipData
import android.content.ComponentName
import android.content.ClipboardManager
import android.content.Intent
import android.content.pm.ApplicationInfo
import android.content.pm.PackageManager
import android.content.res.ColorStateList
import android.content.res.Configuration
import android.graphics.Color
import android.graphics.Typeface
import android.graphics.drawable.GradientDrawable
import android.graphics.drawable.RippleDrawable
import android.net.Uri
import android.os.Build
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.os.PowerManager
import android.provider.Settings
import android.view.Gravity
import android.view.HapticFeedbackConstants
import android.view.View
import android.view.ViewGroup
import android.webkit.JavascriptInterface
import android.webkit.ValueCallback
import android.webkit.WebChromeClient
import android.webkit.WebResourceError
import android.webkit.WebResourceRequest
import android.webkit.WebView
import android.webkit.WebViewClient
import android.widget.EditText
import android.widget.FrameLayout
import android.widget.LinearLayout
import android.widget.ScrollView
import android.widget.TextView
import android.widget.Toast
import androidx.activity.result.contract.ActivityResultContracts
import androidx.appcompat.app.AlertDialog
import androidx.appcompat.app.AppCompatActivity
import androidx.core.content.ContextCompat
import androidx.core.view.ViewCompat
import androidx.core.view.WindowCompat
import androidx.core.view.WindowInsetsCompat
import org.json.JSONObject
import java.io.File
import java.util.concurrent.Executors

/**
 * Seamless Apple HIG + Google Material 3 Android shell for ShizuBoost.
 * Loads the Rust dashboard with `?embedded=1` (zero double header), adds Ripple + Haptic feedback,
 * live loading states, per-session token authentication, and raw Config/Logs dialogs.
 */
class MainActivity : AppCompatActivity() {

    private data class NativePalette(
        val isDark: Boolean,
        val bg: Int,
        val card: Int,
        val surface: Int,
        val text: Int,
        val sub: Int,
        val accent: Int,
        val border: Int,
        val danger: Int
    )

    private val ioExecutor = Executors.newSingleThreadExecutor()
    private val mainHandler = Handler(Looper.getMainLooper())
    private lateinit var bridge: ShizukuBridge

    private lateinit var rootLayout: LinearLayout
    private lateinit var titleView: TextView
    private lateinit var statusDot: View
    private lateinit var statusPill: TextView
    private lateinit var langButton: TextView
    private lateinit var updateButton: TextView
    private lateinit var configButton: TextView
    private lateinit var logsButton: TextView
    private lateinit var actionButton: TextView
    private lateinit var onboardingContainer: LinearLayout
    private lateinit var onboardingCard: LinearLayout
    private lateinit var onboardingTitle: TextView
    private lateinit var onboardingSubtitle: TextView
    private lateinit var primaryCta: TextView
    private lateinit var webView: WebView

    private var daemonRunning = false
    private var busy = false
    private var webViewLoaded = false
    private var webViewRetries = 0
    private var filePathCallback: ValueCallback<Array<Uri>>? = null

    private val fileChooserLauncher = registerForActivityResult(
        ActivityResultContracts.StartActivityForResult()
    ) { result ->
        val cb = filePathCallback
        filePathCallback = null
        if (cb == null) return@registerForActivityResult
        val uri = if (result.resultCode == RESULT_OK) result.data?.data else null
        cb.onReceiveValue(if (uri != null) arrayOf(uri) else null)
    }

    private val notifPermLauncher = registerForActivityResult(
        ActivityResultContracts.RequestPermission()
    ) { _ -> }

    private fun resolvePalette(themeOverride: String? = null): NativePalette {
        val saved = themeOverride
            ?: getSharedPreferences("shizuboost_ui", MODE_PRIVATE).getString("theme", "auto")
            ?: "auto"
        val sysDark = (resources.configuration.uiMode and Configuration.UI_MODE_NIGHT_MASK) ==
            Configuration.UI_MODE_NIGHT_YES
        val effective = if (saved == "auto") (if (sysDark) "dark" else "light") else saved
        val isDark = effective == "dark" || effective == "bubblegum"
        return when (effective) {
            "bubblegum" -> NativePalette(
                isDark = true,
                bg = Color.parseColor("#0D0911"),
                card = Color.parseColor("#16101C"),
                surface = Color.parseColor("#21182A"),
                text = Color.parseColor("#FAF5F9"),
                sub = Color.parseColor("#A58EB0"),
                accent = Color.parseColor("#F472B6"),
                border = Color.parseColor("#2E223A"),
                danger = Color.parseColor("#FB7185")
            )
            "dark" -> NativePalette(
                isDark = true,
                bg = Color.parseColor("#080A0E"),
                card = Color.parseColor("#10141B"),
                surface = Color.parseColor("#171D27"),
                text = Color.parseColor("#F1F5F9"),
                sub = Color.parseColor("#7E8B9E"),
                accent = Color.parseColor("#0EA5E9"),
                border = Color.parseColor("#222B3A"),
                danger = Color.parseColor("#EF4444")
            )
            else -> NativePalette(
                isDark = false,
                bg = Color.parseColor("#F3F5F8"),
                card = Color.parseColor("#FFFFFF"),
                surface = Color.parseColor("#E6ECF4"),
                text = Color.parseColor("#0F172A"),
                sub = Color.parseColor("#526075"),
                accent = Color.parseColor("#0284C7"),
                border = Color.parseColor("#DCE3EC"),
                danger = Color.parseColor("#DC2626")
            )
        }
    }

    private fun requestPostNotificationsIfNeeded() {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
            val granted = ContextCompat.checkSelfPermission(
                this,
                Manifest.permission.POST_NOTIFICATIONS
            ) == PackageManager.PERMISSION_GRANTED
            if (!granted) {
                try {
                    notifPermLauncher.launch(Manifest.permission.POST_NOTIFICATIONS)
                } catch (_: Throwable) {
                }
            }
        }
    }

    @SuppressLint("SetJavaScriptEnabled")
    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        WindowCompat.setDecorFitsSystemWindows(window, false)

        val pal = resolvePalette()

        WindowCompat.getInsetsController(window, window.decorView).apply {
            isAppearanceLightStatusBars = !pal.isDark
            isAppearanceLightNavigationBars = !pal.isDark
        }

        rootLayout = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            setBackgroundColor(pal.bg)
            layoutParams = ViewGroup.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT,
                ViewGroup.LayoutParams.MATCH_PARENT
            )
        }

        val topBar = LinearLayout(this).apply {
            orientation = LinearLayout.HORIZONTAL
            gravity = Gravity.CENTER_VERTICAL
            setPadding(dp(18), dp(12), dp(18), dp(10))
        }

        val titleBlock = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            layoutParams = LinearLayout.LayoutParams(0, ViewGroup.LayoutParams.WRAP_CONTENT, 1f)
        }
        titleView = TextView(this).apply {
            text = "SHIZUBOOST v${BuildConfig.VERSION_NAME}"
            textSize = 15.5f
            letterSpacing = 0.06f
            setTypeface(Typeface.DEFAULT, Typeface.BOLD)
            setTextColor(pal.text)
            maxLines = 1
        }
        val statusRow = LinearLayout(this).apply {
            orientation = LinearLayout.HORIZONTAL
            gravity = Gravity.CENTER_VERTICAL
            setPadding(0, dp(2), 0, 0)
        }
        statusDot = View(this).apply {
            layoutParams = LinearLayout.LayoutParams(dp(7), dp(7)).apply { marginEnd = dp(6) }
            background = circleDrawable(Color.parseColor("#8E8E93"))
        }
        statusPill = TextView(this).apply {
            text = ShizuI18n.t(this@MainActivity, "checking_shizuku")
            textSize = 12f
            setTextColor(pal.sub)
        }
        statusRow.addView(statusDot)
        statusRow.addView(statusPill)
        titleBlock.addView(titleView)
        titleBlock.addView(statusRow)

        langButton = TextView(this).apply {
            text = ShizuI18n.resolveLang(this@MainActivity).uppercase()
            textSize = 11.5f
            setTypeface(Typeface.DEFAULT, Typeface.BOLD)
            setTextColor(pal.accent)
            setPadding(dp(10), dp(7), dp(10), dp(7))
            background = ripplePill(pal.surface, pal.isDark)
            layoutParams = LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.WRAP_CONTENT,
                ViewGroup.LayoutParams.WRAP_CONTENT
            ).apply { marginEnd = dp(5) }
            setOnClickListener {
                it.performHapticFeedback(HapticFeedbackConstants.KEYBOARD_TAP)
                openLanguageDialog()
            }
        }

        updateButton = TextView(this).apply {
            text = "↻"
            textSize = 13.5f
            setTypeface(Typeface.DEFAULT, Typeface.BOLD)
            setTextColor(pal.text)
            setPadding(dp(10), dp(6), dp(10), dp(6))
            background = ripplePill(pal.surface, pal.isDark)
            layoutParams = LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.WRAP_CONTENT,
                ViewGroup.LayoutParams.WRAP_CONTENT
            ).apply { marginEnd = dp(5) }
            setOnClickListener {
                it.performHapticFeedback(HapticFeedbackConstants.KEYBOARD_TAP)
                ShizuUpdater.checkForUpdates(this@MainActivity, manual = true)
            }
        }

        configButton = TextView(this).apply {
            text = ShizuI18n.t(this@MainActivity, "config")
            textSize = 12f
            setTypeface(Typeface.DEFAULT, Typeface.BOLD)
            setTextColor(pal.text)
            setPadding(dp(12), dp(8), dp(12), dp(8))
            background = ripplePill(pal.surface, pal.isDark)
            layoutParams = LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.WRAP_CONTENT,
                ViewGroup.LayoutParams.WRAP_CONTENT
            ).apply { marginEnd = dp(6) }
            setOnClickListener {
                it.performHapticFeedback(HapticFeedbackConstants.KEYBOARD_TAP)
                openConfigDialog()
            }
        }

        logsButton = TextView(this).apply {
            text = ShizuI18n.t(this@MainActivity, "logs")
            textSize = 12f
            setTypeface(Typeface.DEFAULT, Typeface.BOLD)
            setTextColor(pal.text)
            setPadding(dp(12), dp(8), dp(12), dp(8))
            background = ripplePill(pal.surface, pal.isDark)
            layoutParams = LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.WRAP_CONTENT,
                ViewGroup.LayoutParams.WRAP_CONTENT
            ).apply { marginEnd = dp(6) }
            setOnClickListener {
                it.performHapticFeedback(HapticFeedbackConstants.KEYBOARD_TAP)
                openLogsDialog()
            }
        }

        actionButton = TextView(this).apply {
            text = ShizuI18n.t(this@MainActivity, "start")
            textSize = 12f
            setTypeface(Typeface.DEFAULT, Typeface.BOLD)
            setTextColor(Color.WHITE)
            setPadding(dp(14), dp(8), dp(14), dp(8))
            background = ripplePill(pal.accent, pal.isDark)
            setOnClickListener {
                it.performHapticFeedback(HapticFeedbackConstants.CONFIRM)
                handlePrimaryAction()
            }
        }

        topBar.addView(titleBlock)
        topBar.addView(langButton)
        topBar.addView(updateButton)
        topBar.addView(configButton)
        topBar.addView(logsButton)
        topBar.addView(actionButton)
        rootLayout.addView(topBar)

        val contentFrame = FrameLayout(this).apply {
            layoutParams = LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT,
                0,
                1f
            )
        }

        onboardingContainer = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            gravity = Gravity.CENTER
            setPadding(dp(22), dp(22), dp(22), dp(48))
        }

        onboardingCard = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            setPadding(dp(24), dp(26), dp(24), dp(24))
            background = GradientDrawable().apply {
                setColor(pal.card)
                cornerRadius = dp(16).toFloat()
                setStroke(dp(1), pal.border)
            }
            layoutParams = LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT,
                ViewGroup.LayoutParams.WRAP_CONTENT
            )
        }

        onboardingTitle = TextView(this).apply {
            text = ShizuI18n.t(this@MainActivity, "ready_title")
            textSize = 22f
            setTypeface(Typeface.DEFAULT, Typeface.BOLD)
            setTextColor(pal.text)
        }
        onboardingSubtitle = TextView(this).apply {
            text = ShizuI18n.t(this@MainActivity, "ready_sub")
            textSize = 14f
            setLineSpacing(dp(3).toFloat(), 1f)
            setTextColor(pal.sub)
            setPadding(0, dp(10), 0, dp(22))
        }
        primaryCta = TextView(this).apply {
            text = ShizuI18n.t(this@MainActivity, "start_cta")
            textSize = 15f
            gravity = Gravity.CENTER
            setTypeface(Typeface.DEFAULT, Typeface.BOLD)
            setTextColor(Color.WHITE)
            setPadding(dp(20), dp(14), dp(20), dp(14))
            background = ripplePill(pal.accent, pal.isDark, radiusDp = 16)
            setOnClickListener {
                it.performHapticFeedback(HapticFeedbackConstants.CONFIRM)
                handlePrimaryAction()
            }
        }

        onboardingCard.addView(onboardingTitle)
        onboardingCard.addView(onboardingSubtitle)
        onboardingCard.addView(primaryCta)
        onboardingContainer.addView(onboardingCard)

        webView = WebView(this).apply {
            visibility = View.GONE
            setBackgroundColor(pal.bg)
            setLayerType(View.LAYER_TYPE_HARDWARE, null)
            overScrollMode = View.OVER_SCROLL_NEVER
            settings.javaScriptEnabled = true
            settings.domStorageEnabled = true
            settings.cacheMode = android.webkit.WebSettings.LOAD_NO_CACHE
            addJavascriptInterface(AppMetaBridge(), "ShizuAppMeta")
            addJavascriptInterface(AudioBridge(), "ShizuAudio")
            addJavascriptInterface(I18nBridge(), "ShizuI18n")
            addJavascriptInterface(OverlayBridge(), "ShizuOverlay")
            addJavascriptInterface(ThemeBridge(), "ShizuTheme")
            addJavascriptInterface(AuthBridge(), "ShizuAuth")
            addJavascriptInterface(ClipboardBridge(), "ShizuClipboard")
            addJavascriptInterface(BatteryBridge(), "ShizuBattery")
            webChromeClient = object : WebChromeClient() {
                override fun onShowFileChooser(
                    webView: WebView?,
                    filePathCallback: ValueCallback<Array<Uri>>?,
                    fileChooserParams: FileChooserParams?
                ): Boolean {
                    this@MainActivity.filePathCallback?.onReceiveValue(null)
                    this@MainActivity.filePathCallback = filePathCallback
                    return try {
                        val intent = fileChooserParams?.createIntent()
                            ?: Intent(Intent.ACTION_GET_CONTENT).apply {
                                type = "*/*"
                                addCategory(Intent.CATEGORY_OPENABLE)
                            }
                        fileChooserLauncher.launch(intent)
                        true
                    } catch (_: Throwable) {
                        this@MainActivity.filePathCallback?.onReceiveValue(null)
                        this@MainActivity.filePathCallback = null
                        false
                    }
                }
            }
            webViewClient = object : WebViewClient() {
                override fun shouldOverrideUrlLoading(
                    view: WebView?,
                    request: WebResourceRequest?
                ): Boolean {
                    val uri = request?.url ?: return true
                    val host = uri.host ?: return true
                    if (host == "127.0.0.1" || host == "localhost") {
                        return false
                    }
                    // Open external https/http links (e.g. GPU Driver Advisor GitHub releases) in system browser
                    if (uri.scheme == "https" || uri.scheme == "http") {
                        try {
                            startActivity(Intent(Intent.ACTION_VIEW, uri))
                        } catch (_: Throwable) {
                        }
                    }
                    return true
                }

                override fun onReceivedError(
                    view: WebView?,
                    request: WebResourceRequest?,
                    error: WebResourceError?
                ) {
                    if (request?.isForMainFrame == true && daemonRunning && webViewRetries < 5) {
                        webViewRetries++
                        val url = "${ShizuRuntime.baseUrl(applicationContext)}/?embedded=1"
                        mainHandler.postDelayed({
                            if (!isFinishing && !isDestroyed && daemonRunning) {
                                view?.loadUrl(url)
                            }
                        }, 500)
                    }
                }
            }
        }

        contentFrame.addView(onboardingContainer)
        contentFrame.addView(webView)
        rootLayout.addView(contentFrame)

        ViewCompat.setOnApplyWindowInsetsListener(rootLayout) { view, insets ->
            val bars = insets.getInsets(WindowInsetsCompat.Type.systemBars())
            view.setPadding(bars.left, bars.top, bars.right, bars.bottom)
            insets
        }

        setContentView(rootLayout)

        bridge = ShizukuBridge {
            runOnUiThread {
                if (!isFinishing && !isDestroyed) refreshState()
            }
        }
        bridge.register()
        refreshState()
        mainHandler.postDelayed({
            if (!isFinishing && !isDestroyed) {
                ShizuUpdater.checkForUpdates(this, manual = false)
            }
        }, 1800L)
    }

    override fun onPause() {
        try {
            webView.onPause()
            webView.pauseTimers()
        } catch (_: Throwable) {
        }
        super.onPause()
    }

    override fun onResume() {
        super.onResume()
        try {
            webView.resumeTimers()
            webView.onResume()
        } catch (_: Throwable) {
        }
        refreshState()
    }

    override fun onDestroy() {
        mainHandler.removeCallbacksAndMessages(null)
        filePathCallback?.onReceiveValue(null)
        filePathCallback = null
        bridge.unregister()
        ioExecutor.shutdownNow()
        try {
            webView.destroy()
        } catch (_: Throwable) {
        }
        super.onDestroy()
    }

    private fun syncRuntimeFromService(svc: IShizuBoostService) {
        try {
            val port = svc.webUiPort
            val token = svc.sessionToken ?: ""
            ShizuRuntime.save(applicationContext, port, token)
        } catch (_: Throwable) {
        }
    }

    private fun handlePrimaryAction() {
        if (busy) return
        if (!bridge.isShizukuRunning()) {
            Toast.makeText(this, ShizuI18n.t(this, "toast_start_shizuku"), Toast.LENGTH_LONG).show()
            return
        }
        if (!bridge.hasPermission()) {
            bridge.requestPermission()
            return
        }
        val svc = bridge.service
        if (svc == null) {
            bridge.bindService()
            Toast.makeText(this, ShizuI18n.t(this, "toast_binding"), Toast.LENGTH_SHORT).show()
            return
        }

        busy = true
        actionButton.isEnabled = false
        primaryCta.isEnabled = false

        if (daemonRunning) {
            actionButton.text = ShizuI18n.t(this, "stopping")
            ioExecutor.execute {
                val res = try {
                    svc.stopDaemon()
                } catch (t: Throwable) {
                    "ERR: ${t.message ?: "Shizuku IPC error"}"
                }
                if (res == "OK") {
                    ShizuRuntime.clearToken(applicationContext)
                }
                runOnUiThread {
                    if (isFinishing || isDestroyed) return@runOnUiThread
                    busy = false
                    actionButton.isEnabled = true
                    primaryCta.isEnabled = true
                    if (res == "OK") {
                        daemonRunning = false
                        webViewLoaded = false
                        webViewRetries = 0
                        Toast.makeText(this, ShizuI18n.t(this, "toast_stopped"), Toast.LENGTH_SHORT).show()
                    } else {
                        Toast.makeText(this, res, Toast.LENGTH_LONG).show()
                    }
                    updateUi()
                }
            }
        } else {
            actionButton.text = ShizuI18n.t(this, "starting")
            primaryCta.text = ShizuI18n.t(this, "starting_core")
            val nativePath = File(applicationInfo.nativeLibraryDir, "libshizuboost.so").absolutePath
            ioExecutor.execute {
                val res = try {
                    val defaultConf = assets.open("app_profiles.conf").bufferedReader().use { it.readText() }
                    val gamelist = assets.open("gamelist.txt").bufferedReader().use { it.readText() }
                    val startRes = svc.startDaemon(nativePath, defaultConf, gamelist, false)
                    if (startRes == "OK") {
                        syncRuntimeFromService(svc)
                    }
                    startRes
                } catch (t: Throwable) {
                    "ERR: ${t.message ?: "Shizuku IPC error"}"
                }
                runOnUiThread {
                    if (isFinishing || isDestroyed) return@runOnUiThread
                    busy = false
                    actionButton.isEnabled = true
                    primaryCta.isEnabled = true
                    if (res == "OK") {
                        daemonRunning = true
                        webViewRetries = 0
                    } else {
                        Toast.makeText(this, res, Toast.LENGTH_LONG).show()
                    }
                    updateUi()
                }
            }
        }
    }

    private fun openLanguageDialog() {
        val options = listOf(
            "auto" to "Auto (System)",
            "en" to "English",
            "ru" to "Русский",
            "es" to "Español",
            "pt" to "Português",
            "id" to "Bahasa Indonesia",
            "tr" to "Türkçe",
            "zh" to "简体中文",
            "hi" to "हिन्दी"
        )
        val current = ShizuI18n.getSavedSetting(this)
        val checkedIdx = options.indexOfFirst { it.first == current }.coerceAtLeast(0)
        val labels = options.map { it.second }.toTypedArray()

        AlertDialog.Builder(this)
            .setTitle("Language / Язык")
            .setSingleChoiceItems(labels, checkedIdx) { dialog, which ->
                val chosen = options[which].first
                ShizuI18n.setSavedSetting(this, chosen)
                langButton.text = ShizuI18n.resolveLang(this).uppercase()
                updateUi()
                val resolved = ShizuI18n.resolveLang(this)
                if (webViewLoaded) {
                    webView.evaluateJavascript(
                        "if (typeof changeLanguage === 'function') { changeLanguage('$resolved'); }",
                        null
                    )
                }
                dialog.dismiss()
            }
            .setNegativeButton(ShizuI18n.t(this, "close"), null)
            .show()
    }

    private fun openConfigDialog() {
        val svc = bridge.service
        if (svc == null) {
            Toast.makeText(this, ShizuI18n.t(this, "toast_connect_first"), Toast.LENGTH_SHORT).show()
            return
        }
        ioExecutor.execute {
            val currentConf = try {
                val existing = svc.readConfig()
                if (existing.isNullOrBlank()) {
                    assets.open("app_profiles.conf").bufferedReader().use { it.readText() }
                } else {
                    existing
                }
            } catch (_: Throwable) {
                ""
            }
            runOnUiThread {
                if (isFinishing || isDestroyed) return@runOnUiThread
                val editor = EditText(this).apply {
                    setText(currentConf)
                    textSize = 12f
                    typeface = Typeface.MONOSPACE
                    setPadding(dp(14), dp(12), dp(14), dp(12))
                }
                val scroll = ScrollView(this).apply { addView(editor) }
                AlertDialog.Builder(this)
                    .setTitle("app_profiles.conf (Hot-Reload)")
                    .setView(scroll)
                    .setPositiveButton(ShizuI18n.t(this, "save")) { _, _ ->
                        val updated = editor.text.toString()
                        ioExecutor.execute {
                            val res = try {
                                svc.saveConfig(updated)
                            } catch (t: Throwable) {
                                "ERR: ${t.message}"
                            }
                            runOnUiThread {
                                if (isFinishing || isDestroyed) return@runOnUiThread
                                val msg = if (res == "OK") {
                                    ShizuI18n.t(this, "toast_conf_saved")
                                } else {
                                    res
                                }
                                Toast.makeText(this, msg, Toast.LENGTH_SHORT).show()
                            }
                        }
                    }
                    .setNegativeButton(ShizuI18n.t(this, "cancel"), null)
                    .show()
            }
        }
    }

    private fun openLogsDialog() {
        val svc = bridge.service
        if (svc == null) {
            Toast.makeText(this, ShizuI18n.t(this, "toast_connect_first"), Toast.LENGTH_SHORT).show()
            return
        }
        ioExecutor.execute {
            val logs = try {
                svc.readLogs()
            } catch (t: Throwable) {
                "${ShizuI18n.t(this, "logs_err")}: ${t.message}"
            }
            runOnUiThread {
                if (isFinishing || isDestroyed) return@runOnUiThread
                val tv = TextView(this).apply {
                    text = logs
                    textSize = 11f
                    typeface = Typeface.MONOSPACE
                    setTextIsSelectable(true)
                    setPadding(dp(16), dp(12), dp(16), dp(12))
                }
                val scroll = ScrollView(this).apply { addView(tv) }
                AlertDialog.Builder(this)
                    .setTitle(ShizuI18n.t(this, "logs_title"))
                    .setView(scroll)
                    .setPositiveButton(ShizuI18n.t(this, "close"), null)
                    .show()
            }
        }
    }

    private fun refreshState() {
        val svc = bridge.service
        if (svc == null) {
            daemonRunning = false
            updateUi()
            return
        }
        ioExecutor.execute {
            val running = try {
                val isUp = svc.isDaemonRunning()
                if (isUp) {
                    syncRuntimeFromService(svc)
                }
                isUp
            } catch (_: Throwable) {
                false
            }
            runOnUiThread {
                if (isFinishing || isDestroyed) return@runOnUiThread
                daemonRunning = running
                updateUi()
            }
        }
    }

    private fun updateUi() {
        if (busy) return
        val pal = resolvePalette()
        val green = Color.parseColor("#30D158")
        val amber = Color.parseColor("#FF9F0A")
        val gray = Color.parseColor("#8E8E93")
        val hasService = bridge.service != null

        langButton.text = ShizuI18n.resolveLang(this).uppercase()
        configButton.text = ShizuI18n.t(this, "config")
        logsButton.text = ShizuI18n.t(this, "logs")
        configButton.visibility = if (hasService) View.VISIBLE else View.GONE
        logsButton.visibility = if (hasService) View.VISIBLE else View.GONE

        when {
            !bridge.isShizukuRunning() -> {
                statusDot.background = circleDrawable(amber)
                statusPill.text = ShizuI18n.t(this, "shizuku_not_running")
                actionButton.text = "Shizuku"
                actionButton.background = ripplePill(pal.accent, pal.isDark)
                onboardingTitle.text = ShizuI18n.t(this, "shizuku_req_title")
                onboardingSubtitle.text = ShizuI18n.t(this, "shizuku_req_sub")
                primaryCta.text = ShizuI18n.t(this, "check_again")
                showWebView(false)
            }
            !bridge.hasPermission() -> {
                statusDot.background = circleDrawable(amber)
                statusPill.text = ShizuI18n.t(this, "need_perm")
                actionButton.text = ShizuI18n.t(this, "allow")
                actionButton.background = ripplePill(pal.accent, pal.isDark)
                onboardingTitle.text = ShizuI18n.t(this, "perm_title")
                onboardingSubtitle.text = ShizuI18n.t(this, "perm_sub")
                primaryCta.text = ShizuI18n.t(this, "req_perm")
                showWebView(false)
            }
            daemonRunning -> {
                statusDot.background = circleDrawable(green)
                statusPill.text = ShizuI18n.t(this, "active_pill")
                actionButton.text = ShizuI18n.t(this, "stop")
                actionButton.background = ripplePill(pal.danger, pal.isDark)
                showWebView(true)
            }
            else -> {
                statusDot.background = circleDrawable(gray)
                statusPill.text = ShizuI18n.t(this, "stopped_pill")
                actionButton.text = ShizuI18n.t(this@MainActivity, "start")
                actionButton.background = ripplePill(pal.accent, pal.isDark)
                onboardingTitle.text = ShizuI18n.t(this, "ready_launch_title")
                onboardingSubtitle.text = ShizuI18n.t(this, "ready_launch_sub")
                primaryCta.text = ShizuI18n.t(this@MainActivity, "start_cta")
                showWebView(false)
            }
        }
    }

    private fun showWebView(show: Boolean) {
        if (show) {
            onboardingContainer.visibility = View.GONE
            webView.visibility = View.VISIBLE
            if (!webViewLoaded) {
                webViewLoaded = true
                webViewRetries = 0
                val url = "${ShizuRuntime.baseUrl(applicationContext)}/?embedded=1"
                webView.loadUrl(url)
            }
        } else {
            webViewLoaded = false
            webView.visibility = View.GONE
            onboardingContainer.visibility = View.VISIBLE
        }
    }

    private fun ripplePill(color: Int, isDark: Boolean, radiusDp: Int = 999): RippleDrawable {
        val content = GradientDrawable().apply {
            setColor(color)
            cornerRadius = dp(radiusDp).toFloat()
        }
        val rippleColor = if (isDark) Color.parseColor("#33FFFFFF") else Color.parseColor("#22000000")
        return RippleDrawable(ColorStateList.valueOf(rippleColor), content, content)
    }

    private fun circleDrawable(color: Int): GradientDrawable =
        GradientDrawable().apply {
            shape = GradientDrawable.OVAL
            setColor(color)
        }

    private fun dp(value: Int): Int = (value * resources.displayMetrics.density).toInt()

    private fun applyNativeTheme(theme: String) {
        val pal = resolvePalette(theme)
        rootLayout.setBackgroundColor(pal.bg)
        webView.setBackgroundColor(pal.bg)
        titleView.text = "SHIZUBOOST v${BuildConfig.VERSION_NAME}"
        titleView.setTextColor(pal.text)
        statusPill.setTextColor(pal.sub)
        configButton.setTextColor(pal.text)
        logsButton.setTextColor(pal.text)
        configButton.background = ripplePill(pal.surface, pal.isDark)
        logsButton.background = ripplePill(pal.surface, pal.isDark)
        onboardingCard.background = GradientDrawable().apply {
            setColor(pal.card)
            cornerRadius = dp(20).toFloat()
            setStroke(dp(1), pal.border)
        }
        onboardingTitle.setTextColor(pal.text)
        onboardingSubtitle.setTextColor(pal.sub)
        primaryCta.background = ripplePill(pal.accent, pal.isDark, radiusDp = 16)
        actionButton.background = ripplePill(if (daemonRunning) pal.danger else pal.accent, pal.isDark)
        WindowCompat.getInsetsController(window, window.decorView).apply {
            isAppearanceLightStatusBars = !pal.isDark
            isAppearanceLightNavigationBars = !pal.isDark
        }
    }

    private inner class ThemeBridge {
        @JavascriptInterface
        fun setTheme(theme: String?) {
            val clean = when (theme) {
                "dark", "light", "bubblegum", "auto" -> theme
                else -> "auto"
            }
            getSharedPreferences("shizuboost_ui", MODE_PRIVATE).edit().putString("theme", clean).apply()
            mainHandler.post {
                if (!isFinishing && !isDestroyed) applyNativeTheme(clean)
            }
        }
    }

    private inner class AuthBridge {
        @JavascriptInterface
        fun getToken(): String = ShizuRuntime.getToken(applicationContext)
    }

    private inner class ClipboardBridge {
        @JavascriptInterface
        fun copy(text: String?): Boolean {
            if (text == null) return false
            return try {
                val cm = getSystemService(ClipboardManager::class.java) ?: return false
                cm.setPrimaryClip(ClipData.newPlainText("ShizuBoost Config", text))
                true
            } catch (_: Throwable) {
                false
            }
        }
    }

    private inner class BatteryBridge {
        @JavascriptInterface
        fun isIgnoringBatteryOptimizations(): Boolean {
            return try {
                val pm = getSystemService(PowerManager::class.java) ?: return true
                pm.isIgnoringBatteryOptimizations(packageName)
            } catch (_: Throwable) {
                true
            }
        }

        @JavascriptInterface
        fun requestIgnoreBatteryOptimizations() {
            runOnUiThread {
                if (isFinishing || isDestroyed) return@runOnUiThread
                try {
                    startActivity(Intent(Settings.ACTION_IGNORE_BATTERY_OPTIMIZATION_SETTINGS))
                } catch (_: Throwable) {
                    try {
                        startActivity(
                            Intent(
                                Settings.ACTION_APPLICATION_DETAILS_SETTINGS,
                                Uri.parse("package:$packageName")
                            )
                        )
                    } catch (_: Throwable) {
                    }
                }
            }
        }
    }

    @Volatile private var cachedAppMetaJson: String = ""
    @Volatile private var cachedAppMetaAt: Long = 0L

    private inner class AppMetaBridge {
        @JavascriptInterface
        fun getAppMetaJson(): String {
            val now = android.os.SystemClock.elapsedRealtime()
            val prev = cachedAppMetaJson
            if (prev.isNotEmpty() && now - cachedAppMetaAt < 60_000L) {
                return prev
            }
            return try {
                val pm = packageManager
                val apps = pm.getInstalledApplications(0)
                val out = JSONObject()
                for (info in apps) {
                    if ((info.flags and ApplicationInfo.FLAG_SYSTEM) != 0) continue
                    val pkg = info.packageName ?: continue
                    val label = try {
                        pm.getApplicationLabel(info)?.toString()?.trim().orEmpty()
                    } catch (_: Throwable) {
                        ""
                    }
                    val isGame = info.category == ApplicationInfo.CATEGORY_GAME
                    val item = JSONObject()
                    item.put("label", if (label.isNotEmpty()) label else pkg)
                    item.put("game", isGame)
                    out.put(pkg, item)
                }
                val serialized = out.toString()
                cachedAppMetaJson = serialized
                cachedAppMetaAt = now
                serialized
            } catch (_: Throwable) {
                prev.ifEmpty { "{}" }
            }
        }
    }

    private inner class AudioBridge {
        @JavascriptInterface
        fun getPreset(): String {
            return try {
                ShizuBoostAudioService.getLivePreset()
            } catch (_: Throwable) {
                "off"
            }
        }

        @JavascriptInterface
        fun getStatusJson(): String {
            return try {
                ShizuBoostAudioService.getStatusJson(applicationContext)
            } catch (_: Throwable) {
                "{\"running\":false,\"preset\":\"off\",\"engine\":\"off\"}"
            }
        }

        @JavascriptInterface
        fun setPreset(preset: String): Boolean {
            if (preset != "off") {
                runOnUiThread {
                    if (!isFinishing && !isDestroyed) requestPostNotificationsIfNeeded()
                }
            }
            return try {
                ShizuBoostAudioService.applyPreset(applicationContext, preset)
            } catch (_: Throwable) {
                false
            }
        }

        @JavascriptInterface
        fun setAutoGameOnly(enabled: Boolean): Boolean {
            return try {
                ShizuBoostAudioService.setAutoGameOnly(applicationContext, enabled)
            } catch (_: Throwable) {
                false
            }
        }
    }

    private inner class I18nBridge {
        @JavascriptInterface
        fun getLangSetting(): String = ShizuI18n.getSavedSetting(applicationContext)

        @JavascriptInterface
        fun getResolvedLang(): String = ShizuI18n.resolveLang(applicationContext)

        @JavascriptInterface
        fun setLang(lang: String) {
            ShizuI18n.setSavedSetting(applicationContext, lang)
            runOnUiThread {
                if (!isFinishing && !isDestroyed) updateUi()
            }
        }
    }

    private inner class OverlayBridge {
        @JavascriptInterface
        fun hasPermission(): Boolean = ShizuBoostOverlayService.canDraw(applicationContext)

        @JavascriptInterface
        fun requestPermission() {
            runOnUiThread {
                if (isFinishing || isDestroyed) return@runOnUiThread
                try {
                    val i = Intent(
                        Settings.ACTION_MANAGE_OVERLAY_PERMISSION,
                        Uri.parse("package:$packageName")
                    )
                    startActivity(i)
                } catch (_: Throwable) {
                }
            }
        }

        @JavascriptInterface
        fun getStateJson(): String = ShizuBoostOverlayService.getStateJson(applicationContext)

        @JavascriptInterface
        fun updateConfig(
            crosshair: Boolean,
            style: String,
            color: String,
            size: String,
            hud: Boolean,
            gameOnly: Boolean
        ): Boolean {
            if (crosshair || hud) {
                runOnUiThread {
                    if (!isFinishing && !isDestroyed) requestPostNotificationsIfNeeded()
                }
            }
            return ShizuBoostOverlayService.updateConfig(
                applicationContext, crosshair, style, color, size, hud, gameOnly
            )
        }
    }
}
