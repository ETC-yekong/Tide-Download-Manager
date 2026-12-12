#!/usr/bin/env bash
# Tide 浏览器插件"连不上"诊断脚本 — 在真实终端（非沙箱）运行
# 用法: bash scripts/diagnose.sh
set -u

EXT_ID="mllhhjklgnkhiompmnnjjbplobofcchn"   # Edge 中 Tide 扩展的 ID（临时加载生成）
MANIFEST="$HOME/.config/microsoft-edge/NativeMessagingHosts/com.tide.dm.json"

echo "══════════ 1. 环境 ══════════"
echo "XDG_RUNTIME_DIR = ${XDG_RUNTIME_DIR:-<空>}"
echo "WAYLAND_DISPLAY = ${WAYLAND_DISPLAY:-<空>}"
echo "PATH = $PATH"

echo
echo "══════════ 2. host 清单 ══════════"
if [ -f "$MANIFEST" ]; then
    cat "$MANIFEST"
else
    echo "!! 清单不存在: $MANIFEST"
fi
echo
echo "清单路径指向的二进制:"
BIN_PATH=$(python3 -c "import json;print(json.load(open('$MANIFEST'))['path'])" 2>/dev/null)
echo "  $BIN_PATH"
if [ -n "$BIN_PATH" ] && [ -x "$BIN_PATH" ]; then
    echo "  → 存在且可执行 ✓"
else
    echo "  → !! 不存在或不可执行（权限: $(stat -c '%A' "$BIN_PATH" 2>/dev/null || echo N/A)）"
fi

echo
echo "══════════ 3. daemon 连通性 ══════════"
cd "$(dirname "$0")/.."
chosen_tide="$PWD/target/debug/tide"
[ -x "$chosen_tide" ] || chosen_tide="$PWD/target/release/tide"
if timeout 5 "$chosen_tide" ping 2>&1; then :; else
    echo "  → daemon 不响应（exit $?）"
fi

echo
echo "══════════ 4. 模拟 Edge 调用 native host ══════════"
if [ -n "$BIN_PATH" ] && [ -x "$BIN_PATH" ]; then
    python3 - "$BIN_PATH" "$EXT_ID" <<'PY'
import json, struct, subprocess, sys, time, select
host, ext_id = sys.argv[1], sys.argv[2]
proc = subprocess.Popen([host], stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
def send(obj):
    proc.stdin.write(struct.pack("<I", len(json.dumps(obj).encode())) + json.dumps(obj).encode())
    proc.stdin.flush()
def recv(timeout=6):
    r, _, _ = select.select([proc.stdout], [], [], timeout)
    if not r: return None
    head = proc.stdout.read(4)
    if len(head) != 4: return "EOF"
    (n,) = struct.unpack("<I", head)
    body = proc.stdout.read(n)
    try: return json.loads(body)
    except Exception as e: return f"坏JSON: {e} ({body[:100]})"
send({"type": "ping"})
r = recv()
if r is None:
    print(f"✗ host 收 ping 后 {6}s 无响应（8s 内它会尝试拉起 daemon，可能正卡在 ensure_daemon）")
    err = proc.stderr.read()[:500]
    if err: print("  host stderr:", err)
else:
    print("✓ host 响应:", r)
    if r.get("daemon") is False:
        print("  → 但 daemon 不可达（扩展会显示『守护进程未运行』）")
proc.stdin.close(); proc.kill(); proc.wait()
PY
else
    echo "✗ host 二进制不可用，无法模拟"
fi

echo
echo "══════════ 5. Edge 运行状态 ══════════"
if [ -e "$HOME/.config/microsoft-edge/SingletonLock" ]; then
    echo "Edge 正在运行（SingletonLock 存在）。"
    echo "  → 若清单刚改过，必须【完全退出 Edge】再重开才会重新读取。"
    echo "    彻底退出: pkill -f msedge ; sleep 2 ; 再次确认没有 msedge 进程"
else
    echo "Edge 未运行。"
fi

echo
echo "══════════ 6. 扩展 ID 与白名单匹配 ══════════"
if [ -f "$MANIFEST" ]; then
    if grep -q "$EXT_ID" "$MANIFEST"; then
        echo "✓ 清单 allowed_origins 包含扩展 ID $EXT_ID"
    else
        echo "✗ 不匹配！扩展 ID 是 $EXT_ID，但清单是:"
        grep -A3 allowed_origins "$MANIFEST"
        echo "  修复: tide-host install --browser edge --extension-id $EXT_ID"
    fi
fi

echo
echo "══════════ 诊断完成 ══════════"