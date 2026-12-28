#!/usr/bin/env bash
# emulator-remote.sh —— 通过 SSH 控制远端 Windows 上的 Android 模拟器（开发验证工具，非产品代码）
#
# 背景：远端验证机（装有 Android Studio 与 x86_64 AVD，支持 WHPX 加速）通过 SSH 暴露
# 模拟器与 adb server。脚本把「启动模拟器 → adb 控制 → 截图/语义树/点击/日志」整条链路
# 收成单入口，供 Linux 侧开发者对 novel-reader 的 Android 版本做功能验证。
# 主机地址与 AVD 名属于本机配置，不写进版本库：通过环境变量或 `.env.local` 提供。
#
# 三个已实测的必要条件（缺一不可）：
#   1. 远端默认 shell 是 cmd.exe → 所有远端命令走 PowerShell -EncodedCommand（UTF-16LE Base64）；
#   2. SSH 会话结束会回收子进程 → 模拟器必须由 CIM（Win32_Process.Create）委派启动才能存活；
#   3. 本机 adb 客户端通过 SSH 端口转发连远端 adb server（ADB_SERVER_SOCKET），
#      判定成功的唯一依据是 `adb devices` 里出现 emulator-<port>。
#
# 用法：
#   bash scripts/emulator-remote.sh up                 # 建隧道 + 启动模拟器 + 等待开机完成
#   bash scripts/emulator-remote.sh status             # 设备与应用进程
#   bash scripts/emulator-remote.sh shot [out.png]     # 截图到本机（默认 ./emulator-<时间>.png）
#   bash scripts/emulator-remote.sh tap <x> <y>        # 点击注入
#   bash scripts/emulator-remote.sh dump [out.xml]     # 语义树（uiautomator）+ 打印可见文本/描述
#   bash scripts/emulator-remote.sh logs [grep 正则]   # logcat -d（可过滤）
#   bash scripts/emulator-remote.sh install <apk>      # 安装 APK
#   bash scripts/emulator-remote.sh start <组件>       # 启动 Activity，如 com.novelreader.android/.MainActivity
#   bash scripts/emulator-remote.sh shell <命令...>    # adb shell 透传
#   bash scripts/emulator-remote.sh down               # 结束模拟器 + 关隧道
#
# 环境变量（可写入被忽略的 .env.local，由 scripts/load-local-env.sh 加载）：
#   NR_EMU_HOST        必填：远端 SSH 目标，例如 user@example-host
#   NR_EMU_AVD         AVD 名（默认 Medium_Phone_API_37.0）
#   NR_EMU_TUNNEL_PORT 本机转发端口（默认 15037；避开本机 adb 默认 5037）
#   NR_EMU_SDK         远端 SDK 路径（默认 %LOCALAPPDATA%\Android\Sdk）
#   NR_ADB             本机 adb 可执行文件
#
# 退出码：0 成功；1 操作失败（含超时）；2 环境/前提缺失
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
# 本机配置（NR_EMU_HOST 等）来自被忽略的 .env.local。
source "$ROOT/scripts/load-local-env.sh"
HOST="${NR_EMU_HOST:-}"
AVD="${NR_EMU_AVD:-Medium_Phone_API_37.0}"
PORT="${NR_EMU_TUNNEL_PORT:-15037}"
SDK_WIN="${NR_EMU_SDK:-}"
BOOT_TIMEOUT="${NR_EMU_BOOT_TIMEOUT:-240}"

STATE_DIR="${XDG_RUNTIME_DIR:-/tmp}/nr-emulator-remote"
TUNNEL_PID_FILE="$STATE_DIR/tunnel.pid"
DUMP_REMOTE="/sdcard/nr-emulator-ui.xml"

# ---------- 基础工具 ----------

die() { echo "[FAIL] $*" >&2; exit 1; }
need() { command -v "$1" >/dev/null 2>&1 || die "缺少命令: $1"; }

resolve_adb() {
    if [ -n "${NR_ADB:-}" ]; then
        [ -x "${NR_ADB}" ] || die "NR_ADB 不可执行: ${NR_ADB}"
        printf '%s' "${NR_ADB}"
        return 0
    fi
    local cand="/opt/dev-tools/android-sdk/platform-tools/adb"
    if [ -x "$cand" ]; then
        printf '%s' "$cand"
        return 0
    fi
    local found
    found="$(command -v adb 2>/dev/null || true)"
    [ -n "$found" ] || die "未找到 adb（请设 NR_ADB 或把 platform-tools 加进 PATH）"
    printf '%s' "$found"
}

# 远端 PowerShell：cmd.exe 默认 shell 下唯一可靠的传参方式。
remote_ps() {
    local script="$1"
    local encoded
    encoded="$(printf '%s' "$script" | iconv -f UTF-8 -t UTF-16LE | base64 -w0)"
    ssh -o BatchMode=yes -o ConnectTimeout=10 -o ServerAliveInterval=15 "$HOST" \
        "powershell -NoProfile -NonInteractive -EncodedCommand $encoded" 2>/dev/null | tr -d '\r'
}

# 远端 SDK 前缀（PowerShell 表达式片段）
sdk_expr() {
    if [ -n "$SDK_WIN" ]; then
        printf '"%s"' "$SDK_WIN"
    else
        printf '"$env:LOCALAPPDATA\\Android\\Sdk"'
    fi
}

# ---------- 隧道管理（用 PID 文件，避免 pkill -f 误伤调用方 shell） ----------

tunnel_alive() {
    [ -f "$TUNNEL_PID_FILE" ] || return 1
    local pid
    pid="$(cat "$TUNNEL_PID_FILE" 2>/dev/null || true)"
    [ -n "$pid" ] || return 1
    kill -0 "$pid" 2>/dev/null
}

ensure_tunnel() {
    if tunnel_alive; then
        export ADB_SERVER_SOCKET="tcp:127.0.0.1:$PORT"
        return 0
    fi
    mkdir -p "$STATE_DIR"
    rm -f "$TUNNEL_PID_FILE"
    ssh -o BatchMode=yes -o ExitOnForwardFailure=yes -o ConnectTimeout=10 -N \
        -L "$PORT:127.0.0.1:5037" "$HOST" &
    local pid=$!
    echo "$pid" > "$TUNNEL_PID_FILE"
    local i
    for i in $(seq 1 40); do
        if (exec 3<>"/dev/tcp/127.0.0.1/$PORT") 2>/dev/null; then
            exec 3>&-
            export ADB_SERVER_SOCKET="tcp:127.0.0.1:$PORT"
            return 0
        fi
        if ! kill -0 "$pid" 2>/dev/null; then
            rm -f "$TUNNEL_PID_FILE"
            die "SSH 隧道启动失败（远端 sshd 或端口 $PORT 不可用）"
        fi
        sleep 0.25
    done
    kill "$pid" 2>/dev/null || true
    rm -f "$TUNNEL_PID_FILE"
    die "SSH 隧道 10s 内未就绪"
}

drop_tunnel() {
    if tunnel_alive; then
        local pid
        pid="$(cat "$TUNNEL_PID_FILE")"
        kill "$pid" 2>/dev/null || true
        wait "$pid" 2>/dev/null || true
    fi
    rm -f "$TUNNEL_PID_FILE"
}

adb_remote() {
    ensure_tunnel
    "$LOCAL_ADB" "$@"
}

# ---------- 远端状态 ----------

remote_emulator_procs() {
    remote_ps "\$ProgressPreference='SilentlyContinue'
@(Get-Process | Where-Object { \$_.Name -like 'emulator*' -or \$_.Name -like 'qemu*' } |
  ForEach-Object { \"\$(\$_.Name):\$(\$_.Id)\" }) -join ','"
}

remote_devices() {
    local sdk
    sdk="$(sdk_expr)"
    remote_ps "\$ProgressPreference='SilentlyContinue'
\$Sdk=$sdk
(& \"\$Sdk\\platform-tools\\adb.exe\" devices 2>&1) -join '|'"
}

# ---------- 子命令 ----------

cmd_up() {
    ensure_tunnel
    local procs
    procs="$(remote_emulator_procs || true)"
    if [ -n "$procs" ]; then
        echo "[ OK ] 模拟器进程已在运行: $procs"
    else
        local sdk
        sdk="$(sdk_expr)"
        echo "[ .. ] 通过 CIM 委派启动 AVD: $AVD（headless / swiftshader）"
        local spawned
        spawned="$(remote_ps "\$ProgressPreference='SilentlyContinue'
\$Sdk=$sdk
\$exe=Join-Path \$Sdk 'emulator\\emulator.exe'
if(-not (Test-Path \$exe)){ Write-Output 'NO_EMULATOR'; exit 1 }
\$args='-avd $AVD -no-window -no-audio -no-boot-anim -gpu swiftshader_indirect -no-snapshot-load'
\$cmd='\"' + \$exe + '\" ' + \$args
\$r=Invoke-CimMethod -ClassName Win32_Process -MethodName Create -Arguments @{CurrentDirectory=(Split-Path \$exe); CommandLine=\$cmd}
if(\$r.ReturnValue -ne 0){ Write-Output \"SPAWN_FAILED:\$(\$r.ReturnValue)\"; exit 1 }
Write-Output \"SPAWNED:\$(\$r.ProcessId)\"")"
        case "$spawned" in
            SPAWNED:*) echo "[ OK ] 模拟器进程已创建 (${spawned#SPAWNED:})" ;;
            *) die "模拟器启动失败: $spawned" ;;
        esac
    fi

    echo "[ .. ] 等待开机完成（最长 ${BOOT_TIMEOUT}s）"
    local waited=0
    while [ "$waited" -lt "$BOOT_TIMEOUT" ]; do
        local boot
        boot="$("$LOCAL_ADB" shell getprop sys.boot_completed 2>/dev/null | tr -d '\r' || true)"
        if [ "$boot" = "1" ]; then
            echo "[ OK ] sys.boot_completed=1（等待 ${waited}s）"
            echo "[ .. ] Launcher/状态栏还需 20–40s 才绘制完成"
            echo "[ .. ] 注意：i3 级 CPU + 软件渲染下，冷启动后 SystemUI 可能弹 \"System UI isn't responding\"，"
            echo "       dump 会先抓到该对话框；点 Wait（或再等 ~20s）即可，非应用崩溃。"
            return 0
        fi
        sleep 3
        waited=$((waited + 3))
    done
    die "开机未在 ${BOOT_TIMEOUT}s 内完成（headless 软件渲染在 i3 级 CPU 上偏慢，可重试或加大 NR_EMU_BOOT_TIMEOUT）"
}

cmd_down() {
    echo "[ .. ] 结束远端模拟器进程"
    local out
    out="$(remote_ps "\$ProgressPreference='SilentlyContinue'
\$t=@(Get-Process | Where-Object { \$_.Name -like 'emulator*' -or \$_.Name -like 'qemu*' })
if(\$t.Count -gt 0){ \$t | Stop-Process -Force -ErrorAction SilentlyContinue }
Start-Sleep -Seconds 4
\$left=@(Get-Process | Where-Object { \$_.Name -like 'emulator*' -or \$_.Name -like 'qemu*' } |
  ForEach-Object { \"\$(\$_.Name):\$(\$_.Id)\" }) -join ','
if(\$left){ \"LEFT:\$left\" } else { 'GONE' }" || true)"
    echo "[ .. ] 模拟器: $out"
    drop_tunnel
    echo "[ OK ] 隧道已关闭"
}

cmd_status() {
    ensure_tunnel
    echo "== devices =="
    "$LOCAL_ADB" devices -l || true
    echo "== 远端进程 =="
    remote_emulator_procs || true
    echo "== 应用进程 =="
    "$LOCAL_ADB" shell pidof com.novelreader.android 2>/dev/null | tr -d '\r' || echo "(未运行)"
}

cmd_shot() {
    local out="${1:-emulator-$(date +%Y%m%d-%H%M%S).png}"
    adb_remote exec-out screencap -p > "$out"
    [ -s "$out" ] || die "截图为空（模拟器可能未就绪）"
    echo "[ OK ] 截图: $out ($(file -b "$out" 2>/dev/null || echo PNG))"
}

cmd_tap() {
    [ $# -ge 2 ] || die "用法: tap <x> <y>"
    adb_remote shell input tap "$1" "$2"
    echo "[ OK ] 已点击 ($1,$2)"
}

cmd_dump() {
    local out="${1:-ui.xml}"
    adb_remote shell uiautomator dump "$DUMP_REMOTE" >/dev/null 2>&1 || true
    adb_remote pull "$DUMP_REMOTE" "$out" >/dev/null 2>&1 || die "语义树拉取失败（系统界面可能未就绪，稍后重试）"
    echo "[ OK ] 语义树: $out"
    python3 - "$out" <<'PY'
import sys
import xml.etree.ElementTree as ET

tree = ET.parse(sys.argv[1])
rows = []
for node in tree.iter('node'):
    desc = (node.get('text') or '').strip() or (node.get('content-desc') or '').strip()
    if desc:
        rows.append(f"{desc}  {node.get('bounds')}")
for row in rows:
    print("  - " + row)
print(f"[{len(rows)} 个文本/描述节点]")
PY
}

cmd_logs() {
    local pattern="${1:-}"
    if [ -n "$pattern" ]; then
        adb_remote logcat -d | grep -E "$pattern" || true
    else
        adb_remote logcat -d
    fi
}

cmd_install() {
    [ $# -ge 1 ] || die "用法: install <apk>"
    adb_remote install -r "$1"
}

cmd_start() {
    [ $# -ge 1 ] || die "用法: start <package/activity>"
    adb_remote shell am start -W -n "$1"
}

cmd_shell() {
    [ $# -ge 1 ] || die "用法: shell <命令...>"
    adb_remote shell "$@"
}

# ---------- 入口 ----------

need ssh
need iconv
need base64
LOCAL_ADB="$(resolve_adb)"

action="${1:-}"
[ $# -gt 0 ] && shift || true

case "$action" in
    ""|-h|--help|help)
        sed -n '2,/^set -euo pipefail/p' "${BASH_SOURCE[0]}" | sed '$d' | sed 's/^# \{0,1\}//'
        exit 0
        ;;
esac

[ -n "$HOST" ] || die "缺少 NR_EMU_HOST（远端 SSH 目标；可在环境变量或 .env.local 中设置）"

case "$action" in
    up)      cmd_up "$@" ;;
    down)    cmd_down "$@" ;;
    status)  cmd_status "$@" ;;
    shot)    cmd_shot "$@" ;;
    tap)     cmd_tap "$@" ;;
    dump)    cmd_dump "$@" ;;
    logs)    cmd_logs "$@" ;;
    install) cmd_install "$@" ;;
    start)   cmd_start "$@" ;;
    shell)   cmd_shell "$@" ;;
    *)       die "未知子命令: $action（可用: up|down|status|shot|tap|dump|logs|install|start|shell）" ;;
esac
