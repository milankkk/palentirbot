#!/usr/bin/env bash
# Manage palentirbot & replay fileserver (again.py) in detached GNU screen sessions
# with built-in auto-restart-on-crash loops and HTTP/Discord-gateway health checks.
#
# Usage:
#   ./bot.sh                    # Start any crashed/stopped session (safe if already running)
#   ./bot.sh start [target]     # Ensure sessions/containers are running & healthy
#   ./bot.sh restart [target]   # Cleanly restart target (all|bot|serve|searxng)
#   ./bot.sh stop [target]      # Cleanly stop target (all|bot|serve|searxng)
#   ./bot.sh status             # Show screen sessions, PIDs, and live health/queue status
#   ./bot.sh watchdog           # Non-interactive health check (used by cron every 2 minutes)

set -uo pipefail

SCRIPT_DIR="$(cd -- "$(dirname -- "$(readlink -f -- "${BASH_SOURCE[0]}")")" && pwd)"
BOT_DIR="${BOT_DIR:-${SCRIPT_DIR}}"
BOT_BIN="${BOT_BIN:-${BOT_DIR}/target/release/palentirbot}"
PARENT_DIR="$(cd -- "${BOT_DIR}/.." && pwd)"
if [ -z "${SERVE_DIR:-}" ]; then
    if [ -f "${PARENT_DIR}/palentir-web/fileserver/again.py" ]; then
        SERVE_DIR="${PARENT_DIR}/palentir-web/fileserver"
        SERVE_SCRIPT="${SERVE_SCRIPT:-${SERVE_DIR}/again.py}"
    elif [ -f "${PARENT_DIR}/fileserver/again.py" ]; then
        SERVE_DIR="${PARENT_DIR}/fileserver"
        SERVE_SCRIPT="${SERVE_SCRIPT:-${SERVE_DIR}/again.py}"
    else
        SERVE_DIR="${BOT_DIR}/fileserver"
        SERVE_SCRIPT="${SERVE_SCRIPT:-${SERVE_DIR}/upload.py}"
    fi
fi
SERVE_SCRIPT="${SERVE_SCRIPT:-${SERVE_DIR}/again.py}"
SERVE_BASENAME="$(basename -- "${SERVE_SCRIPT}")"

BOT_SCREEN="palentirbot"
SERVE_SCREEN="serve"
SEARXNG_CONTAINER="palentirbot-searxng"

read_dotenv_var() {
    local key="$1"
    local env_file="${BOT_DIR}/.env"
    [ -r "$env_file" ] || return 1
    local line val
    line="$(grep -E "^[[:space:]]*${key}[[:space:]]*=" "$env_file" 2>/dev/null | tail -n 1 || true)"
    [ -n "$line" ] || return 1
    val="${line#*=}"
    # Trim surrounding whitespace and optional matching quotes
    val="$(printf '%s' "$val" | sed -E 's/^[[:space:]]+//; s/[[:space:]]+$//; s/^"(.*)"$/\1/; s/^'\''(.*)'\''$/\1/')"
    printf '%s' "$val"
}

SEARXNG_PORT_ENV="${SEARXNG_PORT:-$(read_dotenv_var SEARXNG_PORT || true)}"
SEARXNG_URL_ENV="${SEARXNG_URL:-$(read_dotenv_var SEARXNG_URL || true)}"
SEARXNG_URL_RESOLVED="${SEARXNG_URL_ENV:-http://127.0.0.1:${SEARXNG_PORT_ENV:-8888}}"
SEARXNG_URL_RESOLVED="${SEARXNG_URL_RESOLVED%/}"

RUNTIME_DIR="${BOT_DIR}/.run"
mkdir -p -m 0700 "$RUNTIME_DIR"
BOT_STOP_FLAG="${RUNTIME_DIR}/palentirbot_stop.flag"
SERVE_STOP_FLAG="${RUNTIME_DIR}/palentir_serve_stop.flag"
LOCK_FILE="${RUNTIME_DIR}/palentirbot_ctl.lock"

export PATH="/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin:/home/linuxbrew/.linuxbrew/bin:${PATH:-}"

escape_ere() {
    printf '%s' "$1" | sed 's/[.[\\^$*+?(){}|]/\\&/g'
}

has_screen() {
    local name="$1"
    local out
    out="$(screen -ls 2>/dev/null || true)"
    grep -qE "[0-9]+\.${name}[[:space:]].*\((Detached|Attached)\)" <<< "$out"
}

quit_screens() {
    local name="$1"
    local out sid
    out="$(screen -ls 2>/dev/null || true)"
    while IFS= read -r sid; do
        [ -n "$sid" ] || continue
        screen -S "$sid" -X quit >/dev/null 2>&1 || true
    done < <(grep -oE "[0-9]+\.${name}" <<< "$out" || true)
    screen -wipe >/dev/null 2>&1 || true
}

serve_healthy() {
    curl -fsS --max-time 4 "http://127.0.0.1:5555/health" >/dev/null 2>&1
}

bot_healthy() {
    curl -fsS --max-time 4 "http://127.0.0.1:5556/api/web-render/health" >/dev/null 2>&1
}

searxng_container_engine() {
    if command -v podman >/dev/null 2>&1 && podman container exists "$SEARXNG_CONTAINER" >/dev/null 2>&1; then
        echo "podman"
        return 0
    fi
    if command -v docker >/dev/null 2>&1 && docker container inspect "$SEARXNG_CONTAINER" >/dev/null 2>&1; then
        echo "docker"
        return 0
    fi
    return 1
}

searxng_healthy() {
    curl -fsS --max-time 3 "${SEARXNG_URL_RESOLVED}/healthz" >/dev/null 2>&1
}

wait_searxng_healthy() {
    for _ in $(seq 1 20); do
        if searxng_healthy; then
            echo "[searxng] Ready (${SEARXNG_URL_RESOLVED})"
            return 0
        fi
        sleep 0.5
    done
    return 1
}

start_searxng() {
    if searxng_healthy; then
        echo "[searxng] Already running and healthy (${SEARXNG_URL_RESOLVED})."
        return 0
    fi
    local eng
    if ! eng="$(searxng_container_engine)"; then
        echo "[searxng] WARNING: Container '${SEARXNG_CONTAINER}' not found (checked podman/docker)."
        return 1
    fi
    echo "[searxng] Starting container '${SEARXNG_CONTAINER}' via ${eng}..."
    "$eng" start "$SEARXNG_CONTAINER" 9>&- >/dev/null 2>&1 || true
    if wait_searxng_healthy; then
        return 0
    fi
    echo "[searxng] WARNING: Started '${SEARXNG_CONTAINER}', but ${SEARXNG_URL_RESOLVED}/healthz did not respond yet."
    return 1
}

restart_searxng() {
    local eng
    if ! eng="$(searxng_container_engine)"; then
        echo "[searxng] ERROR: Container '${SEARXNG_CONTAINER}' not found (checked podman/docker)."
        return 1
    fi
    echo "[searxng] Restarting container '${SEARXNG_CONTAINER}' via ${eng}..."
    "$eng" restart "$SEARXNG_CONTAINER" 9>&- >/dev/null 2>&1 || true
    if wait_searxng_healthy; then
        return 0
    fi
    echo "[searxng] WARNING: Restarted '${SEARXNG_CONTAINER}', but ${SEARXNG_URL_RESOLVED}/healthz did not respond yet."
    return 1
}

stop_searxng() {
    local eng
    if eng="$(searxng_container_engine)"; then
        "$eng" stop "$SEARXNG_CONTAINER" 9>&- >/dev/null 2>&1 || true
    fi
}

ensure_searxng() {
    if searxng_healthy; then
        return 0
    fi
    if searxng_container_engine >/dev/null 2>&1; then
        start_searxng || true
    fi
    return 0
}

bot_is_rendering() {
    local out
    out="$(curl -sS --max-time 3 "http://127.0.0.1:5556/api/web-render/queue" 2>/dev/null || true)"
    grep -q '"status":"rendering"' <<< "$out"
}

retire_legacy_systemd_units() {
    # Ensure user systemd units don't fight the screen sessions for ports 5555/5556
    if command -v systemctl >/dev/null 2>&1; then
        systemctl --user disable --now palentirbot-watchdog.timer palentirbot.service serve.service >/dev/null 2>&1 || true
    fi
}

stop_serve() {
    local serve_pat="^(/usr/bin/)?python3 ($(escape_ere "${SERVE_SCRIPT}")|$(escape_ere "${SERVE_BASENAME}"))$"
    touch "$SERVE_STOP_FLAG"
    pkill -u "$UID" -TERM -f "$serve_pat" 2>/dev/null || true
    for _ in $(seq 1 15); do
        if ! pgrep -u "$UID" -f "$serve_pat" >/dev/null 2>&1; then
            break
        fi
        sleep 0.3
    done
    quit_screens "$SERVE_SCREEN"
    pkill -u "$UID" -KILL -f "$serve_pat" 2>/dev/null || true
}

stop_bot() {
    touch "$BOT_STOP_FLAG"
    pkill -u "$UID" -TERM -x "palentirbot" 2>/dev/null || true
    for _ in $(seq 1 25); do
        if ! pgrep -u "$UID" -x "palentirbot" >/dev/null 2>&1; then
            break
        fi
        sleep 0.4
    done
    quit_screens "$BOT_SCREEN"
    pkill -u "$UID" -KILL -x "palentirbot" 2>/dev/null || true
}

start_serve() {
    if has_screen "$SERVE_SCREEN" && serve_healthy; then
        rm -f "$SERVE_STOP_FLAG"
        echo "[serve] Already running on screen '${SERVE_SCREEN}' and healthy (127.0.0.1:5555)."
        return 0
    fi

    stop_serve
    rm -f "$SERVE_STOP_FLAG"
    echo "[serve] Starting detached screen '${SERVE_SCREEN}'..."
    screen -dmS "$SERVE_SCREEN" /bin/bash -c '
        cd "$1" || exit 1
        export PYTHONUNBUFFERED=1
        export PATH="$4"
        while [ ! -f "$3" ]; do
            echo "[$(date "+%F %T")] Starting $5 on 127.0.0.1:5555..."
            /usr/bin/python3 "$2"
            code=$?
            if [ -f "$3" ]; then
                break
            fi
            echo "[$(date "+%F %T")] $5 exited (code ${code}); restarting in 3s..."
            sleep 3
        done
    ' _ "$SERVE_DIR" "$SERVE_SCRIPT" "$SERVE_STOP_FLAG" "$PATH" "$SERVE_BASENAME" 9>&-

    for _ in $(seq 1 20); do
        if serve_healthy; then
            echo "[serve] Ready -> $(curl -fsS --max-time 2 http://127.0.0.1:5555/health)"
            return 0
        fi
        sleep 0.5
    done
    echo "[serve] WARNING: Started screen '${SERVE_SCREEN}', but 127.0.0.1:5555/health did not respond yet. Check: screen -r ${SERVE_SCREEN}"
    return 1
}

start_bot() {
    if [ ! -x "$BOT_BIN" ]; then
        echo "[palentirbot] ERROR: Binary not found at ${BOT_BIN}. Run 'cargo build --release' first."
        return 1
    fi

    if has_screen "$BOT_SCREEN" && bot_healthy; then
        rm -f "$BOT_STOP_FLAG"
        echo "[palentirbot] Already running on screen '${BOT_SCREEN}' and healthy (127.0.0.1:5556)."
        return 0
    fi

    stop_bot
    rm -f "$BOT_STOP_FLAG"
    echo "[palentirbot] Starting detached screen '${BOT_SCREEN}'..."
    screen -dmS "$BOT_SCREEN" /bin/bash -c '
        cd "$1" || exit 1
        export PATH="$4"
        while [ ! -f "$3" ]; do
            echo "[$(date "+%F %T")] Starting palentirbot..."
            "$2"
            code=$?
            if [ -f "$3" ]; then
                break
            fi
            echo "[$(date "+%F %T")] palentirbot exited (code ${code}); restarting in 5s..."
            sleep 5
        done
    ' _ "$BOT_DIR" "$BOT_BIN" "$BOT_STOP_FLAG" "$PATH" 9>&-

    for _ in $(seq 1 30); do
        if bot_healthy; then
            echo "[palentirbot] Ready -> $(curl -fsS --max-time 2 http://127.0.0.1:5556/api/web-render/health)"
            return 0
        fi
        sleep 0.5
    done
    echo "[palentirbot] WARNING: Started screen '${BOT_SCREEN}', but 127.0.0.1:5556 did not respond yet. Check: screen -r ${BOT_SCREEN}"
    return 1
}

show_status() {
    echo "=== Detached Screen Sessions ==="
    screen -ls 2>/dev/null | grep -E "${BOT_SCREEN}|${SERVE_SCREEN}" || echo "  (no palentirbot/serve screens running)"
    echo ""
    echo "=== Live Health ==="
    echo -n "  serve       (127.0.0.1:5555): "
    curl -fsS --max-time 3 "http://127.0.0.1:5555/health" 2>/dev/null || echo "DOWN"
    echo ""
    echo -n "  palentirbot (127.0.0.1:5556): "
    curl -fsS --max-time 3 "http://127.0.0.1:5556/api/web-render/health" 2>/dev/null || echo "DOWN"
    echo ""
    echo -n "  searxng     (${SEARXNG_URL_RESOLVED}): "
    if searxng_healthy; then
        echo '{"ok":true}'
    else
        echo "DOWN"
    fi
    echo -n "  render queue                : "
    curl -fsS --max-time 3 "http://127.0.0.1:5556/api/web-render/queue" 2>/dev/null || echo "UNAVAILABLE"
    echo ""
    echo ""
    echo "Attach logs:  screen -r ${BOT_SCREEN}   |   screen -r ${SERVE_SCREEN}   (detach: Ctrl+A then D)"
}

run_watchdog() {
    if ! searxng_healthy && searxng_container_engine >/dev/null 2>&1; then
        logger -t palentir-watchdog "searxng unhealthy (${SEARXNG_URL_RESOLVED}); recovering via bot.sh"
        ensure_searxng >/dev/null 2>&1 || true
    fi

    # Retry 3x before restarting in case of a momentary spike
    local ok_serve=0
    for _ in 1 2 3; do
        if has_screen "$SERVE_SCREEN" && serve_healthy; then ok_serve=1; break; fi
        sleep 2
    done
    if [ "$ok_serve" -eq 0 ]; then
        logger -t palentir-watchdog "serve screen missing or unhealthy; recovering via bot.sh"
        start_serve >/dev/null 2>&1
    fi

    local ok_bot=0
    for _ in 1 2 3; do
        if has_screen "$BOT_SCREEN" && bot_healthy; then ok_bot=1; break; fi
        sleep 3
    done
    if [ "$ok_bot" -eq 0 ]; then
        if has_screen "$BOT_SCREEN" && bot_is_rendering; then
            logger -t palentir-watchdog "palentirbot gateway stale during active GPU render; deferring restart"
            return 0
        fi
        logger -t palentir-watchdog "palentirbot screen missing or unhealthy; recovering via bot.sh"
        start_bot >/dev/null 2>&1
    fi
}

ACTION="${1:-start}"
TARGET="${2:-all}"

if [ "$ACTION" = "status" ]; then
    show_status
    exit 0
fi

exec 9>"$LOCK_FILE"
if [ "$ACTION" = "watchdog" ]; then
    flock -n 9 || exit 0
else
    if ! flock -w 30 9; then
        echo "Another bot.sh operation is currently in progress."
        exit 1
    fi
fi

case "$ACTION" in
    start|ensure)
        retire_legacy_systemd_units
        case "$TARGET" in
            serve) start_serve ;;
            bot|palentirbot) ensure_searxng; start_bot ;;
            searxng) start_searxng ;;
            *) ensure_searxng; start_serve; start_bot ;;
        esac
        ;;
    restart)
        retire_legacy_systemd_units
        case "$TARGET" in
            serve) stop_serve; start_serve ;;
            bot|palentirbot) ensure_searxng; stop_bot; start_bot ;;
            searxng) restart_searxng ;;
            *) ensure_searxng; stop_bot; stop_serve; start_serve; start_bot ;;
        esac
        ;;
    stop)
        retire_legacy_systemd_units
        case "$TARGET" in
            serve) stop_serve; echo "[serve] Stopped." ;;
            bot|palentirbot) stop_bot; echo "[palentirbot] Stopped." ;;
            searxng) stop_searxng; echo "[searxng] Stopped." ;;
            *) stop_bot; stop_serve; echo "Stopped both '${BOT_SCREEN}' and '${SERVE_SCREEN}' screens." ;;
        esac
        ;;
    watchdog)
        run_watchdog
        ;;
    *)
        echo "Usage: $0 {start|restart|stop|status|watchdog} [all|bot|serve|searxng]"
        exit 1
        ;;
esac
