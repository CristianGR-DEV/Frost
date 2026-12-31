#!/usr/bin/env bash
# Capture-only microbenchmark. Usage: run-capture-microbench.sh binary
set -euo pipefail
test "$#" -eq 1
BIN=$(realpath -- "$1")
test -x "$BIN"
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
run_block() {
    local block=$1 route=$2 log="$HOME/$1.log" count
    FROST_X11_SHM="$route" timeout -k 1s 10s "$FROST_TEST_BIN" overlay::tests::virtual_shm_capture_microbench \
        --exact --ignored --test-threads=1 --nocapture > "$log" 2>&1
    grep -Fq 'test result: ok. 1 passed;' "$log"
    count=$(grep -c 'FROST_X11_CAPTURE mit-shm' "$log" || true)
    if [[ "$route" == 1 ]]; then
        test "$count" = 1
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
}
run_block A1 0
run_block B1 1
run_block B2 1
run_block A2 0
python3 "$HOME/analyze.py" "$HOME" > "$HOME/summary"
touch "$HOME/passed"
FROST_TEST
chmod 700 "$d/test"
cat > "$d/analyze.py" <<'FROSTPY'
#!/usr/bin/env python3
"""Aggregate capture A/B microbench data, not presented FPS."""
import json, math, statistics, sys
from pathlib import Path

root = Path(sys.argv[1])
blocks = [
    ("A1", "get-image"),
    ("B1", "mit-shm"),
    ("B2", "mit-shm"),
    ("A2", "get-image"),
]
metrics = ("wall_ms", "capture_ms", "readback_ms", "convert_ms")

def read_marker(lines, marker):
    return [json.loads(line.split(marker, 1)[1]) for line in lines if marker in line]

def describe(values):
    return {
        "n": len(values),
        "median_ms": statistics.median(values),
        "p95_ms": sorted(values)[math.ceil(.95 * len(values)) - 1],
    }

def fmt(t):
    return f"{t['median_ms']:.3f}/{t['p95_ms']:.3f}"

all_samples = {}
result = {"scope": "720p sequential capture only; private software XWayland; not FPS",
          "order": "A1 B1 B2 A2", "blocks": {}, "routes": {}}
print("Capture microbenchmark: 1280x720, 8 warmups + 32 timed samples per block.")
print("A1 B1 B2 A2 (A=GetImage, B=MIT-SHM); median/p95 ms, app-side HWM KiB.")
for name, route in blocks:
    lines = (root / f"{name}.log").read_text().splitlines()
    meta, = read_marker(lines, "FROST_SHM_BENCH_META ")
    samples = read_marker(lines, "FROST_SHM_BENCH_SAMPLE ")
    if (meta["route"], meta["width"], meta["height"], meta["warmup"], meta["samples"]) != (route,1280,720,8,32):
        raise ValueError(f"{name}: wrong declared block configuration")
    if len(samples) != 32 or [x["index"] for x in samples] != list(range(32)):
        raise ValueError(f"{name}: missing or duplicate sample")
    for s in samples:
        if not all(math.isfinite(s[k]) and s[k] > 0 for k in metrics):
            raise ValueError(f"{name}: invalid timing")
    if meta["hwm_after_kib"] < meta["hwm_before_kib"]:
        raise ValueError(f"{name}: invalid peak RSS")
    timing = {k: describe([s[k] for s in samples]) for k in metrics}
    result["blocks"][name] = {"meta": meta, "timing": timing}
    all_samples.setdefault(route, []).extend(samples)
    print(f"{name:2s} {route:9s} wall {fmt(timing['wall_ms'])}, capture {fmt(timing['capture_ms'])}, "
          f"readback {fmt(timing['readback_ms'])}, convert {fmt(timing['convert_ms'])}; "
          f"RSS before/after {meta['rss_before_kib']}/{meta['rss_after_kib']}, "
          f"HWM before/after {meta['hwm_before_kib']}/{meta['hwm_after_kib']}")
print("Combined 64 samples per route:")
for route, samples in all_samples.items():
    timing = {k: describe([s[k] for s in samples]) for k in metrics}
    memory = [b["meta"]["hwm_after_kib"] for b in result["blocks"].values() if b["meta"]["route"] == route]
    result["routes"][route] = {"timing": timing, "hwm_kib_per_block": memory}
    print(f"  {route:9s} wall {fmt(timing['wall_ms'])}, capture {fmt(timing['capture_ms'])}, "
          f"readback {fmt(timing['readback_ms'])}, convert {fmt(timing['convert_ms'])}; HWM blocks {memory}")
def wall(name):
    return result["blocks"][name]["timing"]["wall_ms"]["median_ms"]
ratios = [wall("A1") / wall("B1"), wall("A2") / wall("B2")]
result["paired_wall_median_get_image_over_shm"] = ratios
print(f"Paired wall-median ratio A/B: AB={ratios[0]:.3f}x, BA={ratios[1]:.3f}x.")
if (ratios[0] > 1) != (ratios[1] > 1):
    print("Pair direction disagrees; do not infer a robust speed improvement.")
print("RSS is test-process high-water mark, not compositor/server memory/PSS. No output or FG measured.")
(root / "results.json").write_text(json.dumps(result, indent=2) + "\n")
FROSTPY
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
    FROST_TEST_BIN="$BIN" FROST_SHM_TEST_DIR="$d" \
    FROST_REAL="${DISPLAY:-}" FROST_VIRTUAL_TEST=1 \
    VK_DRIVER_FILES=/usr/share/vulkan/icd.d/lvp_icd.json XWAYLAND_NO_GLAMOR=1 \
    LIBGL_ALWAYS_SOFTWARE=1 LP_NUM_THREADS=1 GALLIUM_DRIVER=llvmpipe \
    QT_QUICK_BACKEND=software KWIN_COMPOSE=Q MESA_SHADER_CACHE_DISABLE=true \
    NO_AT_BRIDGE=1 "$d/launch" > "$d/kwin.log" 2>&1
test -f "$d/passed"
cat "$d/summary"
