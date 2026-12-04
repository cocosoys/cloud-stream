#!/usr/bin/env bash
# 验证一个 Xvfb 是否具备 cloud-stream Linux 分支要的三种能力：
#   1. 运行时改尺寸（RandR CreateMode，`maximum > current` 且能切）
#   2. 假 vblank 跟随 `_FAKE_SCREEN_FPS`（Xvfb 自带的 `-fakescreenfps` 是地板）
#   3. `SELKIES-FRAMEBUFFER` 扩展在场（memfd 共享帧缓冲）
#   4. GLX 扩展在场（否则 MC 这类要 GL 的程序一起就 `Could not init GLX`）
#
# 用法：verify.sh <Xvfb 路径>       退出码 0 = 三种能力齐
set -euo pipefail
XVFB="${1:-${XVFB:-$HOME/.cache/cloud-stream/xvfb/out/Xvfb}}"
[ -x "$XVFB" ] || { echo "找不到可执行的 Xvfb：$XVFB" >&2; exit 1; }

D=:991
LOCK=/tmp/.X991-lock
pkill -f "Xvfb $D " >/dev/null 2>&1 || true
rm -f "$LOCK"
trap 'pkill -f "Xvfb $D " >/dev/null 2>&1 || true; rm -f "$LOCK"' EXIT

nohup "$XVFB" "$D" -screen 0 2560x1440x24 -nolisten tcp -fakescreenfps 30 \
  >/tmp/cs-xvfb-verify.log 2>&1 &
for _ in $(seq 1 30); do [ -S "/tmp/.X11-unix/X991" ] && break; sleep 0.2; done

export DISPLAY="$D"
fail=0

q="$(xrandr --query | head -1)"
echo "初始：$q"
max="$(sed -n 's/.*maximum \([0-9]*\) x \([0-9]*\).*/\1/p' <<<"$q")"
if [ "${max:-0}" -gt 1440 ]; then echo "  改尺寸：maximum=${max} → OK"; else echo "  改尺寸：maximum=${max} → 不可改"; fail=1; fi

if xrandr --newmode "1710x794" 46.280 1710 1758 1790 1870 794 797 802 825 2>/dev/null \
   && xrandr --addmode "$(xrandr --query | awk '/ connected /{print $1; exit}')" 1710x794 2>/dev/null; then
  out="$(xrandr --query | awk '/ connected /{print $1; exit}')"
  if xrandr --output "$out" --mode 1710x794 2>/dev/null; then
    echo "  切 1710x794：$(xrandr --query | head -1) → OK"
  else echo "  切 1710x794：失败"; fail=1; fi
else echo "  建 mode：失败"; fail=1; fi

if xdpyinfo -queryExtensions 2>/dev/null | grep -q SELKIES-FRAMEBUFFER; then
  echo "  SELKIES-FRAMEBUFFER：在场 → OK"
else echo "  SELKIES-FRAMEBUFFER：不在（是不是库存 Xvfb？）"; fail=1; fi

nanos() { xvidtune -show 2>/dev/null | awk '{print $2}'; }
before="$(nanos)"
xprop -root -f _FAKE_SCREEN_FPS 32c -set _FAKE_SCREEN_FPS 144
sleep 0.3
after="$(nanos)"
if [ -n "$before" ] && [ -n "$after" ] && [ "$before" != "$after" ]; then
  echo "  假 vblank：30 → $before MHz，144 → $after MHz → OK"
else echo "  假 vblank：不变（before=$before after=$after）"; fail=1; fi

if xdpyinfo -queryExtensions 2>/dev/null | grep -qi 'GLX'; then
  echo "  GLX：在场 → OK"
else
  echo "  GLX：不在 —— 依赖缺（libglx-dev / libgl1-mesa-dri），MC 会倒在 Could not init GLX"
  fail=1
fi

exit "$fail"
