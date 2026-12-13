package com.shizuboost.app

import android.content.Context
import java.util.Locale

/**
 * Zero-bloat 4-language localization helper (Russian, English, Simplified Chinese, Hindi)
 * with automatic Android system locale detection and optional manual override.
 */
object ShizuI18n {
    private const val PREFS = "shizuboost_prefs"
    private const val KEY_LANG = "lang"

    fun getSavedSetting(context: Context): String {
        return context.getSharedPreferences(PREFS, Context.MODE_PRIVATE)
            .getString(KEY_LANG, "auto") ?: "auto"
    }

    fun setSavedSetting(context: Context, lang: String) {
        val clean = when (lang.lowercase(Locale.ROOT)) {
            "ru", "en", "zh", "hi" -> lang.lowercase(Locale.ROOT)
            else -> "auto"
        }
        context.getSharedPreferences(PREFS, Context.MODE_PRIVATE)
            .edit()
            .putString(KEY_LANG, clean)
            .apply()
    }

    fun resolveLang(context: Context): String {
        val saved = getSavedSetting(context)
        if (saved in setOf("ru", "en", "zh", "hi")) return saved
        return when (Locale.getDefault().language.lowercase(Locale.ROOT)) {
            "ru", "uk", "be", "kk" -> "ru"
            "zh" -> "zh"
            "hi" -> "hi"
            else -> "en"
        }
    }

    fun t(context: Context, key: String): String {
        val lang = resolveLang(context)
        return when (lang) {
            "ru" -> RU[key] ?: EN[key] ?: key
            "zh" -> ZH[key] ?: EN[key] ?: key
            "hi" -> HI[key] ?: EN[key] ?: key
            else -> EN[key] ?: key
        }
    }

    private val EN = mapOf(
        "checking_shizuku" to "Checking Shizuku...",
        "config" to "Config",
        "logs" to "Logs",
        "start" to "Start",
        "stop" to "Stop",
        "stopping" to "Stopping…",
        "starting" to "Starting…",
        "starting_core" to "Starting Rust core…",
        "ready_title" to "Ready to optimize",
        "ready_sub" to "Rust core runs via Shizuku (UID 2000, No-Root) on Android 13–17. You can close this app after starting — the optimizer keeps running in the background.",
        "start_cta" to "Start ShizuBoost",
        "shizuku_not_running" to "Shizuku not running",
        "shizuku_req_title" to "Shizuku Required",
        "shizuku_req_sub" to "Start Shizuku via Wireless Debugging (No-Root), then return to ShizuBoost.",
        "check_again" to "Check again",
        "need_perm" to "Permission needed",
        "allow" to "Allow",
        "perm_title" to "Shizuku Access",
        "perm_sub" to "Allow ShizuBoost to run via Shizuku (UID 2000) for GameManager, PowerHAL, refresh rate, and safe app freezing.",
        "req_perm" to "Request permission",
        "active_pill" to "Active • Shizuku UID 2000",
        "stopped_pill" to "Stopped • Shizuku ready",
        "ready_launch_title" to "Ready to start",
        "ready_launch_sub" to "Snapdragon Adreno Driver, 536+ games, Lite Mode, Thermal Guard, 0-ms Audio DSP & Hail auto-freeze. You can close the app after starting.",
        "toast_start_shizuku" to "Start the Shizuku app first",
        "toast_binding" to "Connecting to Shizuku service...",
        "toast_stopped" to "ShizuBoost stopped, settings restored",
        "toast_connect_first" to "Connect Shizuku first",
        "save" to "Save",
        "cancel" to "Cancel",
        "close" to "Close",
        "toast_conf_saved" to "Config saved (hot-reloads automatically)",
        "logs_title" to "Rust Daemon Logs",
        "tile_stopped" to "Stopped",
        "tile_manual" to "Manual",
        "tile_auto" to "Auto",
        "audio_off" to "Off",
        "audio_footsteps" to "Shooters / Footsteps",
        "audio_bass" to "Bass / Immersive",
        "audio_clarity" to "Clear Sound",
        "audio_waiting" to "Waiting for game",
        "audio_in_game" to "In game"
    )

    private val RU = mapOf(
        "checking_shizuku" to "Проверка Shizuku...",
        "config" to "Конфиг",
        "logs" to "Логи",
        "start" to "Запустить",
        "stop" to "Остановить",
        "stopping" to "Остановка…",
        "starting" to "Запуск…",
        "starting_core" to "Запуск Rust-ядра…",
        "ready_title" to "Готов к оптимизации",
        "ready_sub" to "Ядро на Rust работает через Shizuku (UID 2000, без Root) на Android 13–17. После запуска приложение можно закрыть — оптимизатор продолжит работу в фоне.",
        "start_cta" to "Запустить ShizuBoost",
        "shizuku_not_running" to "Shizuku не запущен",
        "shizuku_req_title" to "Требуется Shizuku",
        "shizuku_req_sub" to "Запустите Shizuku через беспроводную отладку (без Root), затем вернитесь в ShizuBoost.",
        "check_again" to "Проверить снова",
        "need_perm" to "Нужно разрешение",
        "allow" to "Разрешить",
        "perm_title" to "Доступ через Shizuku",
        "perm_sub" to "Разрешите ShizuBoost работать через Shizuku (UID 2000) для управления GameManager, PowerHAL, герцовкой и безопасной заморозкой.",
        "req_perm" to "Запросить разрешение",
        "active_pill" to "Активен • Shizuku UID 2000",
        "stopped_pill" to "Остановлен • Shizuku готов",
        "ready_launch_title" to "Готов к запуску",
        "ready_launch_sub" to "Snapdragon Adreno Driver, 536+ игр, Lite Mode, Thermal Guard, звук 0 мс и автозаморозка (Hail). После старта приложение можно закрыть.",
        "toast_start_shizuku" to "Сначала запустите приложение Shizuku",
        "toast_binding" to "Подключение к службе Shizuku...",
        "toast_stopped" to "ShizuBoost остановлен, настройки восстановлены",
        "toast_connect_first" to "Сначала подключите Shizuku",
        "save" to "Сохранить",
        "cancel" to "Отмена",
        "close" to "Закрыть",
        "toast_conf_saved" to "Конфиг сохранён (подхватится на лету)",
        "logs_title" to "Логи Rust-демона",
        "tile_stopped" to "Остановлен",
        "tile_manual" to "Ручной",
        "tile_auto" to "Auto",
        "audio_off" to "Выкл",
        "audio_footsteps" to "Шутеры / Шаги",
        "audio_bass" to "Бас / Иммерсив",
        "audio_clarity" to "Чистый звук",
        "audio_waiting" to "Ожидание игры",
        "audio_in_game" to "В игре"
    )

    private val ZH = mapOf(
        "checking_shizuku" to "正在检查 Shizuku...",
        "config" to "配置",
        "logs" to "日志",
        "start" to "启动",
        "stop" to "停止",
        "stopping" to "正在停止…",
        "starting" to "正在启动…",
        "starting_core" to "正在启动 Rust 核心…",
        "ready_title" to "准备优化",
        "ready_sub" to "Rust 核心通过 Shizuku (UID 2000，免 Root) 在 Android 13–17 上运行。启动后可关闭应用，后台持续优化。",
        "start_cta" to "启动 ShizuBoost",
        "shizuku_not_running" to "Shizuku 未运行",
        "shizuku_req_title" to "需要 Shizuku",
        "shizuku_req_sub" to "请先通过无线调试启动 Shizuku（免 Root），然后返回 ShizuBoost。",
        "check_again" to "重新检查",
        "need_perm" to "需要授权",
        "allow" to "授权",
        "perm_title" to "Shizuku 权限",
        "perm_sub" to "允许 ShizuBoost 通过 Shizuku (UID 2000) 管理 GameManager、PowerHAL、刷新率与安全冻结。",
        "req_perm" to "请求权限",
        "active_pill" to "运行中 • Shizuku UID 2000",
        "stopped_pill" to "已停止 • Shizuku 就绪",
        "ready_launch_title" to "准备启动",
        "ready_launch_sub" to "骁龙 Adreno 驱动、536+ 游戏、Lite 模式、温控保护、0ms 游戏音效与自动冻结。启动后可关闭应用。",
        "toast_start_shizuku" to "请先启动 Shizuku 应用",
        "toast_binding" to "正在连接 Shizuku 服务...",
        "toast_stopped" to "ShizuBoost 已停止，设置已恢复",
        "toast_connect_first" to "请先连接 Shizuku",
        "save" to "保存",
        "cancel" to "取消",
        "close" to "关闭",
        "toast_conf_saved" to "配置已保存（自动热重载）",
        "logs_title" to "Rust 守护进程日志",
        "tile_stopped" to "已停止",
        "tile_manual" to "手动",
        "tile_auto" to "自动",
        "audio_off" to "关闭",
        "audio_footsteps" to "射击 / 脚步声",
        "audio_bass" to "低音 / 沉浸",
        "audio_clarity" to "清晰人声",
        "audio_waiting" to "等待游戏",
        "audio_in_game" to "游戏中"
    )

    private val HI = mapOf(
        "checking_shizuku" to "Shizuku की जाँच हो रही है...",
        "config" to "कॉन्फ़िग",
        "logs" to "लॉग्स",
        "start" to "शुरू करें",
        "stop" to "रोकें",
        "stopping" to "रुक रहा है…",
        "starting" to "शुरू हो रहा है…",
        "starting_core" to "Rust कोर शुरू हो रहा है…",
        "ready_title" to "ऑप्टिमाइज़ेशन के लिए तैयार",
        "ready_sub" to "Rust कोर Android 13–17 पर Shizuku (UID 2000, बिना Root) के ज़रिए चलता है। शुरू करने के बाद ऐप बंद किया जा सकता है।",
        "start_cta" to "ShizuBoost शुरू करें",
        "shizuku_not_running" to "Shizuku चालू नहीं है",
        "shizuku_req_title" to "Shizuku आवश्यक है",
        "shizuku_req_sub" to "पहले वायरलेस डीबगिंग (बिना Root) से Shizuku चालू करें, फिर ShizuBoost पर लौटें।",
        "check_again" to "फिर से जाँचें",
        "need_perm" to "अनुमति आवश्यक",
        "allow" to "अनुमति दें",
        "perm_title" to "Shizuku अनुमति",
        "perm_sub" to "GameManager, PowerHAL, रिफ्रेश रेट और सुरक्षित ऑटो-फ़्रीज़ के लिए Shizuku (UID 2000) की अनुमति दें।",
        "req_perm" to "अनुमति मांगें",
        "active_pill" to "सक्रिय • Shizuku UID 2000",
        "stopped_pill" to "रुका हुआ • Shizuku तैयार",
        "ready_launch_title" to "शुरू करने के लिए तैयार",
        "ready_launch_sub" to "Snapdragon Adreno ड्राइवर, 536+ गेम्स, Lite मोड, थर्मल गार्ड, 0ms गेमिंग ऑडियो और ऑटो-फ़्रीज़।",
        "toast_start_shizuku" to "पहले Shizuku ऐप चालू करें",
        "toast_binding" to "Shizuku सेवा से जुड़ रहा है...",
        "toast_stopped" to "ShizuBoost रुका, सेटिंग्स बहाल हुईं",
        "toast_connect_first" to "पहले Shizuku कनेक्ट करें",
        "save" to "सहेजें",
        "cancel" to "रद्द करें",
        "close" to "बंद करें",
        "toast_conf_saved" to "कॉन्फ़िग सहेजा गया (तुरंत लागू होगा)",
        "logs_title" to "Rust डीमन लॉग्स",
        "tile_stopped" to "रुका हुआ",
        "tile_manual" to "मैनुअल",
        "tile_auto" to "ऑटो",
        "audio_off" to "बंद",
        "audio_footsteps" to "शूटर / फ़ुटस्टेप्स",
        "audio_bass" to "बास / इमर्सिव",
        "audio_clarity" to "क्लियर साउंड",
        "audio_waiting" to "गेम की प्रतीक्षा",
        "audio_in_game" to "गेम में"
    )
}
