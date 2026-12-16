package com.shizuboost.app

import android.content.Context
import android.content.Intent

/**
 * App-private runtime configuration shared across MainActivity, TileService, AudioService,
 * and OverlayService (active daemon WebUI port and per-session authentication token).
 */
object ShizuRuntime {
    private const val PREFS = "shizuboost_runtime"
    private const val KEY_PORT = "webui_port"
    private const val KEY_TOKEN = "session_token"
    const val DEFAULT_PORT = 7878
    const val EXTRA_TOKEN = "token"

    fun save(context: Context, port: Int, token: String) {
        val validPort = if (port in 1024..65535) port else DEFAULT_PORT
        context.getSharedPreferences(PREFS, Context.MODE_PRIVATE)
            .edit()
            .putInt(KEY_PORT, validPort)
            .putString(KEY_TOKEN, token.trim())
            .apply()
    }

    fun clearToken(context: Context) {
        context.getSharedPreferences(PREFS, Context.MODE_PRIVATE)
            .edit()
            .remove(KEY_TOKEN)
            .apply()
    }

    fun getPort(context: Context): Int {
        val p = context.getSharedPreferences(PREFS, Context.MODE_PRIVATE)
            .getInt(KEY_PORT, DEFAULT_PORT)
        return if (p in 1024..65535) p else DEFAULT_PORT
    }

    fun getToken(context: Context): String {
        return context.getSharedPreferences(PREFS, Context.MODE_PRIVATE)
            .getString(KEY_TOKEN, "") ?: ""
    }

    fun baseUrl(context: Context): String = "http://127.0.0.1:${getPort(context)}"

    /**
     * Validates that an incoming `AUDIO_GAME_STATE` broadcast carries the active daemon token
     * when token-based auth is enabled (prevents third-party apps from spoofing game state).
     */
    fun isAuthorizedBroadcast(context: Context, intent: Intent?): Boolean {
        val expected = getToken(context)
        if (expected.isEmpty()) return true
        val received = intent?.getStringExtra(EXTRA_TOKEN) ?: ""
        return received == expected
    }
}
