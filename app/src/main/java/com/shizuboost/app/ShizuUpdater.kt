package com.shizuboost.app

import android.app.Activity
import android.content.Intent
import android.net.Uri
import android.os.Build
import android.provider.Settings
import android.view.Gravity
import android.view.ViewGroup
import android.widget.LinearLayout
import android.widget.ProgressBar
import android.widget.TextView
import android.widget.Toast
import androidx.appcompat.app.AlertDialog
import androidx.core.content.FileProvider
import org.json.JSONObject
import java.io.File
import java.io.FileOutputStream
import java.net.HttpURLConnection
import java.net.URL
import java.util.concurrent.Executors

object ShizuUpdater {
    private const val REPO = "princessbublgum03-alt/ShizuBoost"
    private const val LATEST_API = "https://api.github.com/repos/$REPO/releases/latest"
    private const val RELEASES_PAGE = "https://github.com/$REPO/releases/latest"
    private val executor = Executors.newSingleThreadExecutor()

    data class ReleaseInfo(
        val version: String,
        val tagName: String,
        val notes: String,
        val apkUrl: String,
        val apkName: String
    )

    fun checkForUpdates(activity: Activity, manual: Boolean) {
        if (manual) {
            Toast.makeText(activity, msgChecking(activity), Toast.LENGTH_SHORT).show()
        }
        executor.execute {
            try {
                val conn = (URL(LATEST_API).openConnection() as HttpURLConnection).apply {
                    requestMethod = "GET"
                    connectTimeout = 8000
                    readTimeout = 8000
                    setRequestProperty("Accept", "application/vnd.github+json")
                    setRequestProperty("User-Agent", "ShizuBoost/${BuildConfig.VERSION_NAME}")
                }
                val code = conn.responseCode
                if (code !in 200..299) {
                    conn.disconnect()
                    if (manual) {
                        activity.runOnUiThread {
                            if (!activity.isFinishing && !activity.isDestroyed) {
                                Toast.makeText(activity, msgUpToDate(activity), Toast.LENGTH_SHORT).show()
                            }
                        }
                    }
                    return@execute
                }
                val body = conn.inputStream.bufferedReader().use { it.readText() }
                conn.disconnect()

                val json = JSONObject(body)
                val tag = json.optString("tag_name", "").trim()
                val version = tag.removePrefix("v").removePrefix("V").trim()
                if (version.isEmpty()) return@execute

                if (!isNewerVersion(version, BuildConfig.VERSION_NAME)) {
                    if (manual) {
                        activity.runOnUiThread {
                            if (!activity.isFinishing && !activity.isDestroyed) {
                                Toast.makeText(activity, msgUpToDate(activity), Toast.LENGTH_SHORT).show()
                            }
                        }
                    }
                    return@execute
                }

                val assets = json.optJSONArray("assets")
                var apkUrl = ""
                var apkName = "ShizuBoost-$version.apk"
                if (assets != null) {
                    for (i in 0 until assets.length()) {
                        val a = assets.getJSONObject(i)
                        val name = a.optString("name", "")
                        if (name.endsWith(".apk", ignoreCase = true)) {
                            apkUrl = a.optString("browser_download_url", "")
                            apkName = name
                            break
                        }
                    }
                }
                if (apkUrl.isEmpty()) {
                    if (manual) {
                        activity.runOnUiThread {
                            if (!activity.isFinishing && !activity.isDestroyed) {
                                Toast.makeText(activity, msgUpToDate(activity), Toast.LENGTH_SHORT).show()
                            }
                        }
                    }
                    return@execute
                }

                val notes = json.optString("body", "").trim().take(600)
                val info = ReleaseInfo(version, tag, notes, apkUrl, apkName)
                activity.runOnUiThread {
                    if (!activity.isFinishing && !activity.isDestroyed) {
                        showUpdateDialog(activity, info)
                    }
                }
            } catch (_: Throwable) {
                if (manual) {
                    activity.runOnUiThread {
                        if (!activity.isFinishing && !activity.isDestroyed) {
                            Toast.makeText(activity, msgError(activity), Toast.LENGTH_SHORT).show()
                        }
                    }
                }
            }
        }
    }

    private fun isNewerVersion(remote: String, local: String): Boolean {
        val r = remote.split(".").map { it.filter { ch -> ch.isDigit() }.toIntOrNull() ?: 0 }
        val l = local.split(".").map { it.filter { ch -> ch.isDigit() }.toIntOrNull() ?: 0 }
        val maxLen = maxOf(r.size, l.size)
        for (i in 0 until maxLen) {
            val rv = r.getOrElse(i) { 0 }
            val lv = l.getOrElse(i) { 0 }
            if (rv != lv) return rv > lv
        }
        return false
    }

    private fun showUpdateDialog(activity: Activity, info: ReleaseInfo) {
        val isRu = ShizuI18n.resolveLang(activity) == "ru"
        val title = if (isRu) "Доступно обновление ${info.tagName}" else "Update available: ${info.tagName}"
        val bodyText = buildString {
            append(
                if (isRu) "Текущая версия: v${BuildConfig.VERSION_NAME}\nНовая версия: v${info.version}"
                else "Current version: v${BuildConfig.VERSION_NAME}\nNew version: v${info.version}"
            )
            if (info.notes.isNotEmpty()) {
                append("\n\n")
                append(info.notes)
            }
        }

        AlertDialog.Builder(activity)
            .setTitle(title)
            .setMessage(bodyText)
            .setPositiveButton(if (isRu) "Обновить" else "Update") { _, _ ->
                downloadAndInstall(activity, info)
            }
            .setNeutralButton("GitHub") { _, _ ->
                runCatching {
                    activity.startActivity(Intent(Intent.ACTION_VIEW, Uri.parse(RELEASES_PAGE)))
                }
            }
            .setNegativeButton(if (isRu) "Позже" else "Later", null)
            .show()
    }

    private fun downloadAndInstall(activity: Activity, info: ReleaseInfo) {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O &&
            !activity.packageManager.canRequestPackageInstalls()
        ) {
            val isRu = ShizuI18n.resolveLang(activity) == "ru"
            Toast.makeText(
                activity,
                if (isRu) "Разрешите установку из этого источника" else "Allow installing from this source",
                Toast.LENGTH_LONG
            ).show()
            runCatching {
                val intent = Intent(
                    Settings.ACTION_MANAGE_UNKNOWN_APP_SOURCES,
                    Uri.parse("package:${activity.packageName}")
                )
                activity.startActivity(intent)
            }
            return
        }

        val isRu = ShizuI18n.resolveLang(activity) == "ru"
        val density = activity.resources.displayMetrics.density
        fun dp(v: Int) = (v * density).toInt()

        val box = LinearLayout(activity).apply {
            orientation = LinearLayout.VERTICAL
            setPadding(dp(22), dp(18), dp(22), dp(12))
            gravity = Gravity.CENTER_HORIZONTAL
        }
        val progress = ProgressBar(activity, null, android.R.attr.progressBarStyleHorizontal).apply {
            isIndeterminate = false
            max = 100
            layoutParams = LinearLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.WRAP_CONTENT)
        }
        val status = TextView(activity).apply {
            text = if (isRu) "Загрузка ${info.apkName}..." else "Downloading ${info.apkName}..."
            textSize = 13f
            setPadding(0, dp(10), 0, 0)
        }
        box.addView(progress)
        box.addView(status)

        val dialog = AlertDialog.Builder(activity)
            .setTitle(if (isRu) "Загрузка обновления" else "Downloading update")
            .setView(box)
            .setCancelable(false)
            .show()

        executor.execute {
            var conn: HttpURLConnection? = null
            var targetFile: File? = null
            try {
                val updatesDir = File(activity.cacheDir, "updates").apply {
                    mkdirs()
                    listFiles()?.forEach { f ->
                        if (f.isFile && f.name.endsWith(".apk", ignoreCase = true)) {
                            f.delete()
                        }
                    }
                }
                val safeName = File(info.apkName).name.ifBlank { "ShizuBoost-${info.version}.apk" }
                val dest = File(updatesDir, safeName)
                targetFile = dest
                conn = (URL(info.apkUrl).openConnection() as HttpURLConnection).apply {
                    instanceFollowRedirects = true
                    connectTimeout = 15000
                    readTimeout = 30000
                    setRequestProperty("User-Agent", "ShizuBoost/${BuildConfig.VERSION_NAME}")
                }
                val code = conn.responseCode
                if (code !in 200..299) {
                    throw IllegalStateException("HTTP $code")
                }
                val total = conn.contentLengthLong
                var downloaded = 0L
                var lastPct = -1
                conn.inputStream.use { input ->
                    FileOutputStream(dest).use { output ->
                        val buf = ByteArray(16 * 1024)
                        while (true) {
                            val n = input.read(buf)
                            if (n <= 0) break
                            output.write(buf, 0, n)
                            downloaded += n
                            if (total > 0) {
                                val pct = ((downloaded * 100L) / total).toInt().coerceIn(0, 100)
                                if (pct != lastPct) {
                                    lastPct = pct
                                    activity.runOnUiThread {
                                        if (!activity.isFinishing && !activity.isDestroyed) {
                                            progress.progress = pct
                                            status.text = "$pct%"
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
                activity.runOnUiThread {
                    if (!activity.isFinishing && !activity.isDestroyed) {
                        runCatching { dialog.dismiss() }
                        installApk(activity, dest)
                    }
                }
            } catch (_: Throwable) {
                targetFile?.delete()
                activity.runOnUiThread {
                    if (!activity.isFinishing && !activity.isDestroyed) {
                        runCatching { dialog.dismiss() }
                        Toast.makeText(activity, msgError(activity), Toast.LENGTH_LONG).show()
                    }
                }
            } finally {
                conn?.disconnect()
            }
        }
    }

    private fun installApk(activity: Activity, apkFile: File) {
        val uri = FileProvider.getUriForFile(
            activity,
            "${activity.packageName}.fileprovider",
            apkFile
        )
        val intent = Intent(Intent.ACTION_VIEW).apply {
            setDataAndType(uri, "application/vnd.android.package-archive")
            addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION)
            addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
        }
        runCatching { activity.startActivity(intent) }
    }

    private fun msgChecking(a: Activity) =
        if (ShizuI18n.resolveLang(a) == "ru") "Проверка обновлений..." else "Checking for updates..."

    private fun msgUpToDate(a: Activity) =
        if (ShizuI18n.resolveLang(a) == "ru") "Установлена последняя версия" else "You're on the latest version"

    private fun msgError(a: Activity) =
        if (ShizuI18n.resolveLang(a) == "ru") "Не удалось проверить обновления" else "Could not check for updates"
}
