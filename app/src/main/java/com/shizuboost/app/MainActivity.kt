package com.shizuboost.app

import android.annotation.SuppressLint
import android.content.res.ColorStateList
import android.content.res.Configuration
import android.graphics.Color
import android.graphics.Typeface
import android.graphics.drawable.GradientDrawable
import android.graphics.drawable.RippleDrawable
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.net.Uri
import android.provider.Settings
import android.view.Gravity
import android.view.HapticFeedbackConstants
import android.view.View
import android.view.ViewGroup
import android.content.pm.ApplicationInfo
import android.webkit.JavascriptInterface
import android.webkit.WebResourceError
import android.webkit.WebResourceRequest
import android.webkit.WebView
import android.webkit.ValueCallback
import android.webkit.WebChromeClient
import android.webkit.WebViewClient
import androidx.activity.result.contract.ActivityResultContracts
import org.json.JSONObject
import android.widget.EditText
import android.widget.FrameLayout
import android.widget.LinearLayout
import android.widget.ScrollView
import android.widget.TextView
import android.widget.Toast
import androidx.appcompat.app.AlertDialog
import androidx.appcompat.app.AppCompatActivity
import androidx.core.view.ViewCompat
import androidx.core.view.WindowCompat
import androidx.core.view.WindowInsetsCompat
import java.io.File
import java.util.concurrent.Executors

/**
 * Seamless Apple HIG + Google Material 3 Android shell for ShizuBoost v1.4.0.
 * Loads the Rust dashboard with `?embedded=1` (zero double header), adds Ripple + Haptic feedback,
 * live loading states, and raw Config/Logs dialogs.
 */
class MainActivity : AppCompatActivity() {

    private val ioExecutor = Executors.newSingleThreadExecutor()
    private val mainHandler = Handler(Looper.getMainLooper())
    private lateinit var bridge: ShizukuBridge

    private lateinit var rootLayout: LinearLayout
    private lateinit var titleView: TextView
    private lateinit var statusDot: View
    private lateinit var statusPill: TextView
    private lateinit var configButton: TextView
    private lateinit var logsButton: TextView
    private lateinit var actionButton: TextView
    private lateinit var onboardingContainer: LinearLayout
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

    @SuppressLint("SetJavaScriptEnabled")
    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        WindowCompat.setDecorFitsSystemWindows(window, false)

        val isDark = (resources.configuration.uiMode and Configuration.UI_MODE_NIGHT_MASK) ==
            Configuration.UI_MODE_NIGHT_YES
        val bgColor = if (isDark) Color.parseColor("#080A0E") else Color.parseColor("#F3F5F8")
        val cardColor = if (isDark) Color.parseColor("#10141B") else Color.parseColor("#FFFFFF")
        val surfaceColor = if (isDark) Color.parseColor("#171D27") else Color.parseColor("#E6ECF4")
        val textColor = if (isDark) Color.parseColor("#F1F5F9") else Color.parseColor("#0F172A")
        val subColor = if (isDark) Color.parseColor("#7E8B9E") else Color.parseColor("#526075")
        val accentColor = if (isDark) Color.parseColor("#0EA5E9") else Color.parseColor("#0284C7")
        val borderColor = if (isDark) Color.parseColor("#222B3A") else Color.parseColor("#DCE3EC")

        WindowCompat.getInsetsController(window, window.decorView).apply {
            isAppearanceLightStatusBars = !isDark
            isAppearanceLightNavigationBars = !isDark
        }

        rootLayout = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            setBackgroundColor(bgColor)
            layoutParams = ViewGroup.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT,
                ViewGroup.LayoutParams.MATCH_PARENT
            )
        }

        // Single Seamless Native Top Bar (WebView hides its own header via ?embedded=1)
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
            text = "SHIZUBOOST"
            textSize = 16.5f
            letterSpacing = 0.08f
            setTypeface(Typeface.DEFAULT, Typeface.BOLD)
            setTextColor(textColor)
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
            setTextColor(subColor)
        }
        statusRow.addView(statusDot)
        statusRow.addView(statusPill)
        titleBlock.addView(titleView)
        titleBlock.addView(statusRow)

        configButton = TextView(this).apply {
            text = ShizuI18n.t(this@MainActivity, "config")
            textSize = 12f
            setTypeface(Typeface.DEFAULT, Typeface.BOLD)
            setTextColor(textColor)
            setPadding(dp(12), dp(8), dp(12), dp(8))
            background = ripplePill(surfaceColor, isDark)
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
            setTextColor(textColor)
            setPadding(dp(12), dp(8), dp(12), dp(8))
            background = ripplePill(surfaceColor, isDark)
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
            background = ripplePill(accentColor, isDark)
            setOnClickListener {
                it.performHapticFeedback(HapticFeedbackConstants.CONFIRM)
                handlePrimaryAction()
            }
        }

        topBar.addView(titleBlock)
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

        val card = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            setPadding(dp(24), dp(26), dp(24), dp(24))
            background = GradientDrawable().apply {
                setColor(cardColor)
                cornerRadius = dp(16).toFloat()
                setStroke(dp(1), borderColor)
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
            setTextColor(textColor)
        }
        onboardingSubtitle = TextView(this).apply {
            text = ShizuI18n.t(this@MainActivity, "ready_sub")
            textSize = 14f
            setLineSpacing(dp(3).toFloat(), 1f)
            setTextColor(subColor)
            setPadding(0, dp(10), 0, dp(22))
        }
        primaryCta = TextView(this).apply {
            text = ShizuI18n.t(this@MainActivity, "start_cta")
            textSize = 15f
            gravity = Gravity.CENTER
            setTypeface(Typeface.DEFAULT, Typeface.BOLD)
            setTextColor(Color.WHITE)
            setPadding(dp(20), dp(14), dp(20), dp(14))
            background = ripplePill(accentColor, isDark, radiusDp = 16)
            setOnClickListener {
                it.performHapticFeedback(HapticFeedbackConstants.CONFIRM)
                handlePrimaryAction()
            }
        }

        card.addView(onboardingTitle)
        card.addView(onboardingSubtitle)
        card.addView(primaryCta)
        onboardingContainer.addView(card)

        webView = WebView(this).apply {
            visibility = View.GONE
            setBackgroundColor(bgColor)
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
                            ?: android.content.Intent(android.content.Intent.ACTION_GET_CONTENT).apply {
                                type = "*/*"
                                addCategory(android.content.Intent.CATEGORY_OPENABLE)
                            }
                        fileChooserLauncher.launch(intent)
                        true
                    } catch (_: Throwable) {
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
                    val host = request?.url?.host ?: return true
                    return host != "127.0.0.1" && host != "localhost"
                }

                override fun onReceivedError(
                    view: WebView?,
                    request: WebResourceRequest?,
                    error: WebResourceError?
                ) {
                    if (request?.isForMainFrame == true && daemonRunning && webViewRetries < 5) {
                        webViewRetries++
                        mainHandler.postDelayed({
                            if (daemonRunning) view?.loadUrl("http://127.0.0.1:7878/?embedded=1")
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

        val savedTheme = getSharedPreferences("shizuboost_ui", MODE_PRIVATE).getString("theme", "auto") ?: "auto"
        if (savedTheme != "auto") applyNativeTheme(savedTheme)

        bridge = ShizukuBridge {
            runOnUiThread { refreshState() }
        }
        bridge.register()
        refreshState()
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
        bridge.unregister()
        ioExecutor.shutdownNow()
        try {
            webView.destroy()
        } catch (_: Throwable) {
        }
        super.onDestroy()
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
                runOnUiThread {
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
                    svc.startDaemon(nativePath, defaultConf, gamelist, false)
                } catch (t: Throwable) {
                    "ERR: ${t.message ?: "Shizuku IPC error"}"
                }
                runOnUiThread {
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
                "Ошибка чтения логов: ${t.message}"
            }
            runOnUiThread {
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
                svc.isDaemonRunning()
            } catch (_: Throwable) {
                false
            }
            runOnUiThread {
                daemonRunning = running
                updateUi()
            }
        }
    }

    private fun updateUi() {
        if (busy) return
        val isDark = (resources.configuration.uiMode and Configuration.UI_MODE_NIGHT_MASK) ==
            Configuration.UI_MODE_NIGHT_YES
        val accent = if (isDark) Color.parseColor("#0A84FF") else Color.parseColor("#0071E3")
        val danger = if (isDark) Color.parseColor("#FF453A") else Color.parseColor("#FF3B30")
        val green = Color.parseColor("#30D158")
        val amber = Color.parseColor("#FF9F0A")
        val gray = Color.parseColor("#8E8E93")
        val hasService = bridge.service != null

        configButton.text = ShizuI18n.t(this, "config")
        logsButton.text = ShizuI18n.t(this, "logs")
        configButton.visibility = if (hasService) View.VISIBLE else View.GONE
        logsButton.visibility = if (hasService) View.VISIBLE else View.GONE

        when {
            !bridge.isShizukuRunning() -> {
                statusDot.background = circleDrawable(amber)
                statusPill.text = ShizuI18n.t(this, "shizuku_not_running")
                actionButton.text = "Shizuku"
                actionButton.background = ripplePill(accent, isDark)
                onboardingTitle.text = ShizuI18n.t(this, "shizuku_req_title")
                onboardingSubtitle.text = ShizuI18n.t(this, "shizuku_req_sub")
                primaryCta.text = ShizuI18n.t(this, "check_again")
                showWebView(false)
            }
            !bridge.hasPermission() -> {
                statusDot.background = circleDrawable(amber)
                statusPill.text = ShizuI18n.t(this, "need_perm")
                actionButton.text = ShizuI18n.t(this, "allow")
                actionButton.background = ripplePill(accent, isDark)
                onboardingTitle.text = ShizuI18n.t(this, "perm_title")
                onboardingSubtitle.text = ShizuI18n.t(this, "perm_sub")
                primaryCta.text = ShizuI18n.t(this, "req_perm")
                showWebView(false)
            }
            daemonRunning -> {
                statusDot.background = circleDrawable(green)
                statusPill.text = ShizuI18n.t(this, "active_pill")
                actionButton.text = ShizuI18n.t(this, "stop")
                actionButton.background = ripplePill(danger, isDark)
                showWebView(true)
            }
            else -> {
                statusDot.background = circleDrawable(gray)
                statusPill.text = ShizuI18n.t(this, "stopped_pill")
                actionButton.text = ShizuI18n.t(this@MainActivity, "start")
                actionButton.background = ripplePill(accent, isDark)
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
                webView.loadUrl("http://127.0.0.1:7878/?embedded=1")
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

    /**
     * Exposes real human-readable app labels and Android CATEGORY_GAME flags from PackageManager
     * to the local WebUI (127.0.0.1:7878) so the Games tab shows proper names and prioritizes games.
     */

    private fun applyNativeTheme(theme: String) {
        val sysDark = (resources.configuration.uiMode and Configuration.UI_MODE_NIGHT_MASK) ==
            Configuration.UI_MODE_NIGHT_YES
        val effective = if (theme == "auto") (if (sysDark) "dark" else "light") else theme
        val isDark = effective == "dark" || effective == "bubblegum"

        val bgColor = when (effective) {
            "bubblegum" -> Color.parseColor("#0D0911")
            "dark" -> Color.parseColor("#080A0E")
            else -> Color.parseColor("#F3F5F8")
        }
        val surfaceColor = when (effective) {
            "bubblegum" -> Color.parseColor("#21182A")
            "dark" -> Color.parseColor("#171D27")
            else -> Color.parseColor("#E6ECF4")
        }
        val textColor = when (effective) {
            "bubblegum" -> Color.parseColor("#FAF5F9")
            "dark" -> Color.parseColor("#F1F5F9")
            else -> Color.parseColor("#0F172A")
        }
        val subColor = when (effective) {
            "bubblegum" -> Color.parseColor("#A58EB0")
            "dark" -> Color.parseColor("#7E8B9E")
            else -> Color.parseColor("#526075")
        }
        val accentColor = when (effective) {
            "bubblegum" -> Color.parseColor("#F472B6")
            "dark" -> Color.parseColor("#0EA5E9")
            else -> Color.parseColor("#0284C7")
        }

        rootLayout.setBackgroundColor(bgColor)
        webView.setBackgroundColor(bgColor)
        titleView.text = "SHIZUBOOST"
        titleView.setTextColor(textColor)
        statusPill.setTextColor(subColor)
        configButton.setTextColor(textColor)
        logsButton.setTextColor(textColor)
        configButton.background = ripplePill(surfaceColor, isDark)
        logsButton.background = ripplePill(surfaceColor, isDark)
        if (!daemonRunning) {
            actionButton.background = ripplePill(accentColor, isDark)
        }
        WindowCompat.getInsetsController(window, window.decorView).apply {
            isAppearanceLightStatusBars = !isDark
            isAppearanceLightNavigationBars = !isDark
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
            mainHandler.post { applyNativeTheme(clean) }
        }
    }

    private inner class AppMetaBridge {
        @JavascriptInterface
        fun getAppMetaJson(): String {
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
                out.toString()
            } catch (_: Throwable) {
                "{}"
            }
        }
    }

    /**
     * Exposes live zero-latency DynamicsProcessing Gaming Audio engine status & controls to WebUI.
     */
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

    /**
     * Exposes 4-language (RU / EN / ZH / HI) automatic & manual localization to the local WebUI.
     */
    private inner class I18nBridge {
        @JavascriptInterface
        fun getLangSetting(): String = ShizuI18n.getSavedSetting(applicationContext)

        @JavascriptInterface
        fun getResolvedLang(): String = ShizuI18n.resolveLang(applicationContext)

        @JavascriptInterface
        fun setLang(lang: String) {
            ShizuI18n.setSavedSetting(applicationContext, lang)
            runOnUiThread { updateUi() }
        }
    }

    /**
     * Exposes RedMagic-style Crosshair & Floating Mini-HUD overlay controls to WebUI.
     */
    private inner class OverlayBridge {
        @JavascriptInterface
        fun hasPermission(): Boolean = ShizuBoostOverlayService.canDraw(applicationContext)

        @JavascriptInterface
        fun requestPermission() {
            runOnUiThread {
                try {
                    val i = android.content.Intent(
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
            return ShizuBoostOverlayService.updateConfig(
                applicationContext, crosshair, style, color, size, hud, gameOnly
            )
        }
    }
}
