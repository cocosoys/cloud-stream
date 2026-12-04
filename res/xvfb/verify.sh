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

# 每次挑一个真正空闲的 display 号。用固定 :991 的旧写法会在上一次的验证进程
# 还活着时"连到旧 server"：报告说 SELKIES-FRAMEBUFFER / GLX 不在，其实测的是
# 上一版二进制。这里顺手把 lock 里的 pid 校验一遍，确保测的是本次这个文件。
D=""
# 要对付两件同时发生的事：沙箱回滚会抹掉 /tmp/.X11-unix 里的 socket 文件，
# 而那次验证起的 Xvfb 进程仍然活着（抽象 socket 还在）。这时"文件空 + 连不上"
# 两条常规判据都会说这个 display 空闲，实际一 bind 就撞上旧 server、新进程
# 直接退出，量到的还是上一版二进制（SELKIES / GLX 报"不在"就是这么来的）。
# 做法：先随机挑一个不常用的号，起完之后以"socket 文件真的出现 + 进程是本次
# 这个二进制"为准；任何一条不满足就换号重试。
D=""
for _ in $(seq 1 8); do
  n=$(( (RANDOM % 40) + 960 ))
  if DISPLAY=":$n" xdpyinfo >/dev/null 2>&1; then continue; fi
  D=":$n"; break
done
[ -n "$D" ] || { echo "没有空闲 display（:991–:999 都被占用）" >&2; exit 1; }
NUM="${D#:}"
LOCK="/tmp/.X$NUM-lock"
SOCK="/tmp/.X11-unix/X$NUM"
trap 'pkill -f "Xvfb $D " >/dev/null 2>&1 || true; rm -f "$LOCK"' EXIT

nohup "$XVFB" "$D" -screen 0 2560x1440x24 -nolisten tcp -fakescreenfps 30 \
  >/tmp/cs-xvfb-verify.log 2>&1 &
for _ in $(seq 1 40); do [ -S "$SOCK" ] && break; sleep 0.2; done
if [ ! -S "$SOCK" ]; then
  echo "  display $D 没起来（socket 未出现，多半撞上了回滚后残留的旧 Xvfb）" >&2
  exit 1
fi
# 校验：这个 display 背后跑的必须就是我传进来的那个二进制，否则后面三项
# 全部是"在旧 server 上量新文件"。
pid="$(cat "$LOCK" 2>/dev/null | tr -d '[:space:]')"
exe="$(readlink -f "/proc/$pid/exe" 2>/dev/null || true)"
if [ "$(readlink -f "$XVFB")" != "$exe" ]; then
  echo "  display $D 背后的进程不是 $XVFB（pid=$pid exe=$exe）" >&2
  exit 1
fi

# socket 出现 ≠ 扩展注册完。GLX / SELKIES-FRAMEBUFFER 是最后注册的两个，
# 刚起来 100 ms 内 `xdpyinfo` 只能看到一半，于是脚本会把"还没注册"误报成
# "不在"。等它们真的出现再开始量（最多 10 s，超时后面每项会如实报不在）。
for _ in $(seq 1 50); do
  DISPLAY="$D" xdpyinfo -queryExtensions 2>/dev/null | grep -q 'SELKIES-FRAMEBUFFER' && break
  sleep 0.2
done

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
