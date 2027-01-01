#!/usr/bin/env bash
# Shell only: no physical display. Usage: run-virtual-shm.sh binary [full|existing]
set -euo pipefail
test "$#" -ge 1 && test "$#" -le 2
BIN=$(realpath -- "$1")
test -x "$BIN"
mode=${2:-full}
case "$mode" in full|existing) ;; *) exit 2;; esac
test -r /usr/share/vulkan/icd.d/lvp_icd.json
d=$(mktemp -d /tmp/frost-kwin.XXXXXXXX)
echo "FROST_SHM_REPORT=$d"
owner_uid=$(id -u)
outer_sid=$(ps -o sid= -p $$ | tr -d '[:space:]')

# Exact fresh session and private marker; never terminate by process name.
owned_pids() {
    local sid="" pid comm
    if [[ -f "$d/sid" ]]; then read -r sid < "$d/sid" || true; fi
    if [[ "$sid" =~ ^[0-9]+$ && "$sid" != "$outer_sid" ]]; then
        ps -u "$owner_uid" -o pid=,sid=,stat= |
            awk -v sid="$sid" '$2==sid && $3 !~ /^Z/ {print $1}'
    fi
    while read -r pid comm; do
        case "$comm" in
            kwin_wayland|Xwayland|dbus-daemon|dbus-broker*|at-spi*|frost_desktop*) ;;
            *) continue ;;
        esac
        if grep -zFxq -- "FROST_SHM_TEST_DIR=$d" "/proc/$pid/environ" 2>/dev/null; then
            echo "$pid"
        fi
    done < <(ps -u "$owner_uid" -o pid=,comm=)
}
finish() {
    local rc=$? pid pending
    trap - EXIT
    set +e
    pending=$(owned_pids | sort -un)
    if [[ -n "$pending" ]]; then
        printf 'Unexpected residual owned processes after exit: %s\n' "$pending" > "$d/cleanup.log"
        for pid in $pending; do
            if owned_pids | grep -Fxq -- "$pid"; then kill -TERM "$pid" 2>/dev/null; fi
        done
        for _ in {1..10}; do
            [[ -z "$(owned_pids)" ]] && break
            sleep .1
        done
        for pid in $(owned_pids | sort -un); do
            if owned_pids | grep -Fxq -- "$pid"; then kill -KILL "$pid" 2>/dev/null; fi
        done
        sleep .1
        rc=1
    fi
    pending=$(owned_pids | sort -un)
    if [[ -n "$pending" ]]; then
        printf 'Residual owned processes still present: %s\n' "$pending" >> "$d/cleanup.log"
        rc=1
    else
        echo 'No residual private KWin/XWayland/session processes.' >> "$d/cleanup.log"
    fi
    cat "$d/cleanup.log"
    echo "FROST_SHM_EXIT=$rc"
    exit "$rc"
}
trap finish EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
cat > "$d/test" <<'FROST_TEST'
#!/bin/bash
set -euo pipefail
ulimit -c 0
test -n "$DISPLAY"
test "$DISPLAY" != "$FROST_REAL"
test "$HOME" = "$XDG_RUNTIME_DIR"
test "$HOME" = "$FROST_SHM_TEST_DIR"
case "$HOME" in /tmp/frost-kwin.*) ;; *) exit 2;; esac
# KWin starts in empty environment; require its private Wayland socket.
test -n "$WAYLAND_DISPLAY"
case "$WAYLAND_DISPLAY" in
  "$HOME"/*) socket="$WAYLAND_DISPLAY" ;;
  /*) exit 2 ;;
  *) socket="$XDG_RUNTIME_DIR/$WAYLAND_DISPLAY" ;;
esac
test -S "$socket"
printf 'private DISPLAY=%s WAYLAND_DISPLAY=%s\n' "$DISPLAY" "$WAYLAND_DISPLAY" > "$HOME/isolation.log"
run_case() {
    local name=$1 route=$2 minimum=$3
    local log="$HOME/${name}.${route}.log" count
    FROST_X11_SHM="$route" timeout -k 1s 10s "$FROST_TEST_BIN" "overlay::tests::$name" \
        --exact --ignored --test-threads=1 --nocapture > "$log" 2>&1
    grep -Fq 'test result: ok. 1 passed;' "$log"
    count=$(grep -c 'FROST_X11_CAPTURE mit-shm' "$log" || true)
    if [[ "$route" == 1 ]]; then
        test "$count" -ge "$minimum"
        if grep -Fq 'FROST_X11_CAPTURE get-image:' "$log"; then
            echo "unexpected fallback in $log" >&2
            return 1
        fi
    else
        test "$count" = 0
        if grep -Fq 'FROST_X11_CAPTURE ' "$log"; then
            echo "unexpected experimental route in $log" >&2
            return 1
        fi
    fi
    if [[ "$name" == virtual_shm_capture_parity ]]; then
        if [[ "$route" == 1 ]]; then
            grep -Fq 'FROST_SHM_PARITY route=mit-shm 401x201' "$log"
        else
            grep -Fq 'FROST_SHM_PARITY route=get-image 401x201' "$log"
        fi
    fi
    echo "$name route=$route opens=$count PASS" >> "$HOME/summary"
}
if [[ "$FROST_CASES" == full ]]; then
    run_case virtual_window_selection 0 0
    run_case virtual_shm_capture_parity 0 0
    run_case virtual_shm_capture_parity 1 1
else
    echo 'Existing tests only; odd-size parity not tested.' > "$HOME/summary"
fi
run_case virtual_capture_watchdog 1 2
run_case virtual_advanced_scaling 1 2
touch "$HOME/passed"
FROST_TEST
chmod 700 "$d/test"
cat > "$d/launch" <<'FROST_LAUNCH'
#!/bin/bash
set -euo pipefail
sid=$(ps -o sid= -p $$ | tr -d '[:space:]')
test "$sid" = "$$"
printf '%s\n' "$sid" > "$HOME/sid"
exec nice -n 19 timeout --foreground -k 2s 38s dbus-run-session -- kwin_wayland \
    --virtual --width 1440 --height 900 --no-lockscreen --no-kactivities \
    --no-global-shortcuts --xwayland --exit-with-session "$HOME/test"
FROST_LAUNCH
chmod 700 "$d/launch"
# Empty environment, software-only settings; no inherited session bus.
setsid --wait env -i HOME="$d" XDG_RUNTIME_DIR="$d" PATH=/usr/bin LANG=C.UTF-8 \
    FROST_TEST_BIN="$BIN" FROST_CASES="$mode" FROST_SHM_TEST_DIR="$d" \
    FROST_REAL="${DISPLAY:-}" FROST_VIRTUAL_TEST=1 \
    VK_DRIVER_FILES=/usr/share/vulkan/icd.d/lvp_icd.json XWAYLAND_NO_GLAMOR=1 \
    LIBGL_ALWAYS_SOFTWARE=1 LP_NUM_THREADS=1 GALLIUM_DRIVER=llvmpipe \
    QT_QUICK_BACKEND=software KWIN_COMPOSE=Q MESA_SHADER_CACHE_DISABLE=true \
    NO_AT_BRIDGE=1 "$d/launch" > "$d/kwin.log" 2>&1
test -f "$d/passed"
cat "$d/summary"
