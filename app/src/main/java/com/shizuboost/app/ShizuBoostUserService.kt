package com.shizuboost.app

import java.io.File
import java.net.InetSocketAddress
import java.net.Socket
import java.util.concurrent.TimeUnit
import kotlin.system.exitProcess

/**
 * Runs inside Shizuku's privileged shell process (UID 2000, NO ROOT).
 * Manages the lifecycle of the native Rust `shizuboost` daemon without needing Termux or `rish`.
 */
class ShizuBoostUserService : IShizuBoostService.Stub() {

    companion object {
        private const val WORK_DIR = "/data/local/tmp/shizuboost"
        private const val BIN_PATH = "$WORK_DIR/shizuboost"
        private const val CONF_PATH = "$WORK_DIR/app_profiles.conf"
        private const val CONF_TMP = "$WORK_DIR/app_profiles.conf.tmp"
        private const val GAMELIST_PATH = "$WORK_DIR/gamelist.txt"
        private const val PID_PATH = "$WORK_DIR/shizuboost.pid"
        private const val TOKEN_PATH = "$WORK_DIR/session.token"
        private const val LOG_PATH = "$WORK_DIR/daemon.log"
        private const val DEFAULT_WEBUI_PORT = 7878
    }

    override fun destroy() {
        exitProcess(0)
    }

    private fun isShizuBoostPid(pid: Int): Boolean {
        if (pid <= 1) return false
        return try {
            val cmdlineFile = File("/proc/$pid/cmdline")
            if (!cmdlineFile.exists()) return false
            val bytes = cmdlineFile.readBytes()
            if (bytes.isEmpty()) return false
            String(bytes, Charsets.UTF_8).contains("shizuboost")
        } catch (_: Throwable) {
            false
        }
    }

    override fun isDaemonRunning(): Boolean {
        val pidFile = File(PID_PATH)
        if (!pidFile.exists()) return false
        val pid = pidFile.readText().trim().toIntOrNull() ?: return false
        return isShizuBoostPid(pid)
    }

    override fun getSessionToken(): String {
        val tokenFile = File(TOKEN_PATH)
        if (!tokenFile.exists()) return ""
        return try {
            tokenFile.readText().trim()
        } catch (_: Throwable) {
            ""
        }
    }

    override fun getWebUiPort(): Int {
        val confFile = File(CONF_PATH)
        if (!confFile.exists()) return DEFAULT_WEBUI_PORT
        return try {
            for (raw in confFile.readLines()) {
                val line = raw.substringBefore('#').trim()
                val idx = line.indexOf('=')
                if (idx <= 0) continue
                val key = line.substring(0, idx).trim()
                if (key.equals("webui_port", ignoreCase = true)) {
                    val port = line.substring(idx + 1).trim().toIntOrNull()
                    if (port != null && port in 1024..65535) return port
                }
            }
            DEFAULT_WEBUI_PORT
        } catch (_: Throwable) {
            DEFAULT_WEBUI_PORT
        }
    }

    override fun startDaemon(
        nativeBinaryPath: String,
        configContent: String,
        gamelistContent: String,
        overwriteConfig: Boolean
    ): String {
        return try {
            val dir = File(WORK_DIR)
            if (!dir.exists()) dir.mkdirs()

            stopDaemonInternal()

            val srcBin = File(nativeBinaryPath)
            if (!srcBin.exists()) {
                return "ERR: Rust binary not found at $nativeBinaryPath"
            }

            // Skip copying if the installed daemon binary matches the APK copy
            val dstBin = File(BIN_PATH)
            val needsCopy = !dstBin.exists() ||
                dstBin.length() != srcBin.length() ||
                dstBin.lastModified() < srcBin.lastModified()
            if (needsCopy) {
                // Unlink previous binary inode first to prevent ETXTBSY
                if (dstBin.exists()) dstBin.delete()
                srcBin.inputStream().use { input ->
                    dstBin.outputStream().use { output ->
                        input.copyTo(output)
                    }
                }
                dstBin.setLastModified(srcBin.lastModified())
                dstBin.setExecutable(true, false)
                execShell("chmod 755 '$BIN_PATH'")
            }

            val confFile = File(CONF_PATH)
            if (overwriteConfig || !confFile.exists()) {
                confFile.writeText(configContent)
            }
            val gamelistFile = File(GAMELIST_PATH)
            if (overwriteConfig || !gamelistFile.exists()) {
                gamelistFile.writeText(gamelistContent)
            }

            // Remove stale PID and token files; the Rust daemon writes fresh ones on startup
            File(PID_PATH).delete()
            File(TOKEN_PATH).delete()

            val port = getWebUiPort()

            // Detach into its own session via `setsid` (fallback to `nohup`) so closing the APK
            // and unbinding UserService never kills the background Rust daemon on Android 14-17.
            val launchCmd =
                "if command -v setsid >/dev/null 2>&1; then " +
                    "setsid '$BIN_PATH' daemon --config '$CONF_PATH' --webui --require-token > '$LOG_PATH' 2>&1 </dev/null & " +
                    "else " +
                    "nohup '$BIN_PATH' daemon --config '$CONF_PATH' --webui --require-token > '$LOG_PATH' 2>&1 </dev/null & " +
                    "fi"
            val code = execShell(launchCmd)
            if (code != 0) {
                return "ERR: failed to launch daemon (exit=$code)"
            }

            // Wait up to 3.5s for the Rust WebUI port to bind before returning OK
            val portReady = waitForLocalPort(port, timeoutMs = 3500)
            if (isDaemonRunning() && portReady) {
                "OK"
            } else if (isDaemonRunning()) {
                val tail = readLogs()
                "ERR: daemon running, but WebUI port $port did not bind:\n$tail"
            } else {
                val tail = readLogs()
                "ERR: daemon exited early:\n$tail"
            }
        } catch (t: Throwable) {
            "ERR: ${t.message ?: t.javaClass.simpleName}"
        }
    }

    override fun stopDaemon(): String {
        return try {
            stopDaemonInternal()
            "OK"
        } catch (t: Throwable) {
            "ERR: ${t.message ?: t.javaClass.simpleName}"
        }
    }

    override fun readLogs(): String {
        val logFile = File(LOG_PATH)
        if (!logFile.exists()) return "No logs yet."
        return try {
            logFile.readLines().takeLast(60).joinToString("\n")
        } catch (t: Throwable) {
            "Failed to read logs: ${t.message}"
        }
    }

    override fun readConfig(): String {
        val confFile = File(CONF_PATH)
        if (!confFile.exists()) return ""
        return try {
            confFile.readText()
        } catch (_: Throwable) {
            ""
        }
    }

    override fun saveConfig(content: String): String {
        return try {
            val dir = File(WORK_DIR)
            if (!dir.exists()) dir.mkdirs()
            val tmp = File(CONF_TMP)
            tmp.writeText(content)
            val dst = File(CONF_PATH)
            if (!tmp.renameTo(dst)) {
                dst.writeText(content)
                tmp.delete()
            }
            "OK"
        } catch (t: Throwable) {
            "ERR: ${t.message ?: t.javaClass.simpleName}"
        }
    }

    private fun waitForLocalPort(port: Int, timeoutMs: Long): Boolean {
        val deadline = System.currentTimeMillis() + timeoutMs
        while (System.currentTimeMillis() < deadline) {
            try {
                Socket().use { socket ->
                    socket.connect(InetSocketAddress("127.0.0.1", port), 150)
                    return true
                }
            } catch (_: Throwable) {
                Thread.sleep(150)
            }
        }
        return false
    }

    private fun stopDaemonInternal() {
        val pidFile = File(PID_PATH)
        if (pidFile.exists()) {
            val pid = pidFile.readText().trim().toIntOrNull()
            if (pid != null && isShizuBoostPid(pid)) {
                execShell("kill -TERM $pid 2>/dev/null")
                var attempts = 0
                while (attempts < 20 && isShizuBoostPid(pid)) {
                    Thread.sleep(200)
                    attempts++
                }
                if (isShizuBoostPid(pid)) {
                    execShell("kill -KILL $pid 2>/dev/null")
                }
            }
            pidFile.delete()
        }
        File(TOKEN_PATH).delete()
    }

    private fun execShell(cmd: String): Int {
        val proc = ProcessBuilder("/system/bin/sh", "-c", cmd)
            .redirectErrorStream(true)
            .start()
        val drainer = Thread {
            try {
                proc.inputStream.bufferedReader().use { it.readText() }
            } catch (_: Throwable) {
            }
        }.apply {
            isDaemon = true
            start()
        }
        val finished = proc.waitFor(5, TimeUnit.SECONDS)
        if (!finished) {
            proc.destroyForcibly()
            return -1
        }
        try {
            drainer.join(250)
        } catch (_: Throwable) {
        }
        return proc.exitValue()
    }
}
