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
        private const val LOG_PATH = "$WORK_DIR/daemon.log"
    }

    override fun destroy() {
        exitProcess(0)
    }

    private fun isShizuBoostPid(pid: Int): Boolean {
        return execShell("kill -0 $pid 2>/dev/null && grep -qa shizuboost /proc/$pid/cmdline 2>/dev/null") == 0
    }

    override fun isDaemonRunning(): Boolean {
        val pidFile = File(PID_PATH)
        if (!pidFile.exists()) return false
        val pid = pidFile.readText().trim().toIntOrNull() ?: return false
        return isShizuBoostPid(pid)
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

            // Unlink previous binary inode first to prevent ETXTBSY
            val dstBin = File(BIN_PATH)
            if (dstBin.exists()) dstBin.delete()
            srcBin.inputStream().use { input ->
                dstBin.outputStream().use { output ->
                    input.copyTo(output)
                }
            }
            dstBin.setExecutable(true, false)
            execShell("chmod 755 '$BIN_PATH'")

            val confFile = File(CONF_PATH)
            if (overwriteConfig || !confFile.exists()) {
                confFile.writeText(configContent)
            }
            val gamelistFile = File(GAMELIST_PATH)
            if (overwriteConfig || !gamelistFile.exists()) {
                gamelistFile.writeText(gamelistContent)
            }

            // Detach into its own session via `setsid` (fallback to `nohup`) so closing the APK
            // and unbinding UserService never kills the background Rust daemon on Android 14-17.
            // Remove stale PID file; the Rust daemon writes its own real PID immediately on startup
            File(PID_PATH).delete()
            val launchCmd =
                "if command -v setsid >/dev/null 2>&1; then " +
                    "setsid '$BIN_PATH' daemon --config '$CONF_PATH' --webui > '$LOG_PATH' 2>&1 </dev/null & " +
                    "else " +
                    "nohup '$BIN_PATH' daemon --config '$CONF_PATH' --webui > '$LOG_PATH' 2>&1 </dev/null & " +
                    "fi"
            val code = execShell(launchCmd)
            if (code != 0) {
                return "ERR: failed to launch daemon (exit=$code)"
            }

            // Wait up to 3.5s for the Rust WebUI port (127.0.0.1:7878) to bind before returning OK
            val portReady = waitForLocalPort(7878, timeoutMs = 3500)
            if (isDaemonRunning() && portReady) {
                "OK"
            } else if (isDaemonRunning()) {
                "OK"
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
        if (!logFile.exists()) return "Логов пока нет."
        return try {
            logFile.readLines().takeLast(60).joinToString("\n")
        } catch (t: Throwable) {
            "Не удалось прочитать логи: ${t.message}"
        }
    }

    override fun readConfig(): String {
        val confFile = File(CONF_PATH)
        if (!confFile.exists()) return ""
        return try {
            confFile.readText()
        } catch (t: Throwable) {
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
