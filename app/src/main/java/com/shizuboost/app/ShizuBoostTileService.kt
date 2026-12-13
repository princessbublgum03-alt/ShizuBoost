package com.shizuboost.app

import android.os.Build
import android.service.quicksettings.Tile
import android.service.quicksettings.TileService
import org.json.JSONObject
import java.net.HttpURLConnection
import java.net.URL
import java.util.concurrent.Executors

/**
 * Android Quick Settings Tile for 1-tap Performance <-> Balanced switching over any game
 * directly via the local Rust daemon (127.0.0.1:7878).
 */
class ShizuBoostTileService : TileService() {

    private val executor = Executors.newSingleThreadExecutor()

    override fun onStartListening() {
        super.onStartListening()
        executor.execute {
            val status = fetchStatus()
            updateTileState(status?.first, status?.second ?: false)
        }
    }

    override fun onClick() {
        super.onClick()
        executor.execute {
            val current = fetchStatus()
            if (current == null) {
                updateTileState(null, false)
                return@execute
            }
            val next = if (current.first == "Gaming") "balanced" else "gaming"
            val ok = postProfile(next)
            if (ok) {
                updateTileState(
                    if (next == "gaming") "Gaming" else "Balanced",
                    next == "gaming"
                )
            } else {
                val refreshed = fetchStatus()
                updateTileState(refreshed?.first, refreshed?.second ?: false)
            }
        }
    }

    override fun onDestroy() {
        executor.shutdownNow()
        super.onDestroy()
    }

    private fun fetchStatus(): Pair<String, Boolean>? {
        return try {
            val conn = (URL("http://127.0.0.1:7878/api/stats").openConnection() as HttpURLConnection).apply {
                connectTimeout = 800
                readTimeout = 1500
                requestMethod = "GET"
            }
            try {
                if (conn.responseCode != 200) return null
                val body = conn.inputStream.bufferedReader().use { it.readText() }
                val json = JSONObject(body)
                Pair(json.optString("mode", "Balanced"), json.optBoolean("manual_override", false))
            } finally {
                conn.disconnect()
            }
        } catch (_: Throwable) {
            null
        }
    }

    private fun postProfile(profile: String): Boolean {
        return try {
            val conn = (URL("http://127.0.0.1:7878/api/profile/$profile").openConnection() as HttpURLConnection).apply {
                connectTimeout = 1000
                readTimeout = 6000
                requestMethod = "POST"
                setRequestProperty("X-ShizuBoost", "1")
                doOutput = false
            }
            try {
                conn.responseCode == 200
            } finally {
                conn.disconnect()
            }
        } catch (_: Throwable) {
            false
        }
    }

    private fun updateTileState(mode: String?, manual: Boolean) {
        val tile = qsTile ?: return
        tile.label = "ShizuBoost"
        when (mode) {
            null -> {
                tile.state = Tile.STATE_UNAVAILABLE
                if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
                    tile.subtitle = ShizuI18n.t(this, "tile_stopped")
                }
            }
            "Gaming" -> {
                tile.state = Tile.STATE_ACTIVE
                if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
                    tile.subtitle = if (manual) "Performance (${ShizuI18n.t(this, "tile_manual")})" else "Performance (${ShizuI18n.t(this, "tile_auto")})"
                }
            }
            else -> {
                tile.state = Tile.STATE_INACTIVE
                if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
                    tile.subtitle = if (manual) "$mode (${ShizuI18n.t(this, "tile_manual")})" else "$mode (${ShizuI18n.t(this, "tile_auto")})"
                }
            }
        }
        tile.updateTile()
    }
}
