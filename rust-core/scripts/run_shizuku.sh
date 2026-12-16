#!/system/bin/sh
# ShizuBoost v1.4.1 Launcher via Shizuku `rish` (Android 13-17, UID 2000, NO ROOT)
# Safely streams binary, app_profiles.conf, and 564-game gamelist.txt via stdin.
# Waits for graceful SIGTERM exit and unlinks old binary before deploy (prevents ETXTBSY).
#
# Usage:
#   sh scripts/run_shizuku.sh start [--webui]
#   sh scripts/run_shizuku.sh stop
#   sh scripts/run_shizuku.sh status
#   sh scripts/run_shizuku.sh logs

ACTION="${1:-start}"
EXTRA_FLAG="${2:-}"
DST_DIR="/data/local/tmp/shizuboost"
PID_FILE="$DST_DIR/shizuboost.pid"
LOG_FILE="$DST_DIR/daemon.log"

find_binary() {
    if [ -f "./target/release/shizuboost" ]; then
        echo "./target/release/shizuboost"
    elif [ -f "./target/aarch64-linux-android/release/shizuboost" ]; then
        echo "./target/aarch64-linux-android/release/shizuboost"
    else
        echo ""
    fi
}

stop_daemon_remote() {
    rish -c "
    if [ -f '$PID_FILE' ]; then
        OLD_PID=\$(cat '$PID_FILE')
        if [ -n \"\$OLD_PID\" ] && kill -0 \"\$OLD_PID\" 2>/dev/null && tr '\\0' ' ' < \"/proc/\$OLD_PID/cmdline\" 2>/dev/null | grep -q shizuboost; then
            kill -TERM \"\$OLD_PID\" 2>/dev/null
            i=0
            while [ \$i -lt 25 ] && kill -0 \"\$OLD_PID\" 2>/dev/null; do
                sleep 0.2
                i=\$((i + 1))
            done
            if kill -0 \"\$OLD_PID\" 2>/dev/null; then
                kill -KILL \"\$OLD_PID\" 2>/dev/null
            fi
            echo \"Stopped ShizuBoost (PID \$OLD_PID)\"
        else
            echo 'Stale PID file removed (process was not shizuboost).'
        fi
        rm -f '$PID_FILE' '$DST_DIR/session.token'
    else
        echo 'No PID file found.'
    fi
    "
}

case "$ACTION" in
    stop)
        stop_daemon_remote
        ;;
    status)
        rish -c "
        if [ -f '$PID_FILE' ]; then
            OLD_PID=\$(cat '$PID_FILE')
            if [ -n \"\$OLD_PID\" ] && kill -0 \"\$OLD_PID\" 2>/dev/null && tr '\\0' ' ' < \"/proc/\$OLD_PID/cmdline\" 2>/dev/null | grep -q shizuboost; then
                echo \"ShizuBoost is RUNNING (PID \$OLD_PID)\"
                '$DST_DIR/shizuboost' -s
            else
                echo 'ShizuBoost is NOT running (stale PID file).'
            fi
        else
            echo 'ShizuBoost is NOT running.'
        fi
        "
        ;;
    logs)
        rish -c "tail -n 40 '$LOG_FILE' 2>/dev/null || echo 'No logs yet.'"
        ;;
    start | --webui)
        if [ "$ACTION" = "--webui" ]; then
            EXTRA_FLAG="--webui"
        fi
        BIN_SRC="$(find_binary)"
        if [ -z "$BIN_SRC" ]; then
            echo "Binary not found. Build first: ./scripts/build_android.sh"
            exit 1
        fi

        rish -c "mkdir -p '$DST_DIR'"
        stop_daemon_remote >/dev/null 2>&1 || true

        # Unlink old binary first to guarantee zero ETXTBSY errors on deploy
        cat "$BIN_SRC" | rish -c "rm -f '$DST_DIR/shizuboost' && cat > '$DST_DIR/shizuboost' && chmod 755 '$DST_DIR/shizuboost'"
        if [ -f "./app_profiles.conf" ]; then
            cat "./app_profiles.conf" | rish -c "cat > '$DST_DIR/app_profiles.conf'"
        fi
        if [ -f "./gamelist.txt" ]; then
            cat "./gamelist.txt" | rish -c "cat > '$DST_DIR/gamelist.txt'"
        fi

        rish -c "
        if command -v setsid >/dev/null 2>&1; then
            setsid '$DST_DIR/shizuboost' daemon --config '$DST_DIR/app_profiles.conf' $EXTRA_FLAG > '$LOG_FILE' 2>&1 </dev/null &
        else
            nohup '$DST_DIR/shizuboost' daemon --config '$DST_DIR/app_profiles.conf' $EXTRA_FLAG > '$LOG_FILE' 2>&1 </dev/null &
        fi
        NEW_PID=\$!
        sleep 0.3
        if [ -f '$PID_FILE' ]; then
            NEW_PID=\$(cat '$PID_FILE')
        fi
        echo \"ShizuBoost v1.4.1 started in background (PID \$NEW_PID)\"
        "
        if [ "$EXTRA_FLAG" = "--webui" ]; then
            echo "WebUI available at: http://127.0.0.1:7878"
        fi
        ;;
    *)
        echo "Usage: sh scripts/run_shizuku.sh [start [--webui] | stop | status | logs]"
        exit 1
        ;;
esac
