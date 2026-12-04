#!/usr/bin/env bash
# 带 Selkies 七个补丁的 XLibre Xvfb 构建脚本（Linux 分支的显示层前置）。
#
# 为什么 cloud-stream 要自己带一个 X server：
#   库存 Xvfb 的 RandR `maximum` 恒等于 `current`，`--newmode` 被静默丢弃，
#   `--addmode` 报 `cannot find mode` —— 于是"把桌面改成客户端尺寸"这条铁律
#   在 Linux 上不成立，只能退化成"固定分辨率 + 缩放"，指针偏移与静止屏 0 fps
#   都是那条退化路线的产物。上游 selkies 在 Linux 上能跑，靠的就是这套补丁。
#
# 七个补丁各管什么（对应上游 addons/base/patches）：
#   1 gpu-screen-pixmap        screen pixmap 放 GPU；**framebuffer 尺寸由 RandR
#                              screen 决定**（运行时改分辨率的前提）
#   2 hotplug-outputs          预留 output + 独立 CRTC，按 Connected 属性热插拔
#   3 syncobj-present          DRI3 1.4 timeline syncobj，显式同步 present
#   4 vblank-rate              假 vblank 跑在采集帧率上（_FAKE_SCREEN_FPS）
#   5 vidmode                  XFree86-VidModeExtension 按 vblank 速率回答刷新率
#   6 zero-copy-semaphore      blit 后发 GPU 信号量，编码队列直接排在其后
#   7 zero-copy-shared-framebuffer  屏幕放 memfd，只读共享 + tile 位图 + eventfd
#
# 用法：
#   build.sh                 构建到 $CACHE/out/Xvfb（默认 ~/.cache/cloud-stream/xvfb）
#   SKIP_DEPS=1 build.sh     构建机已经装好依赖时跳过 apt
# 退出码：0 成功；1 构建失败（stderr 有 meson/ninja 的原始报错）。
set -euo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
CACHE="${CACHE:-$HOME/.cache/cloud-stream/xvfb}"
ROOT="${ROOT:-$CACHE}"
SRC="$ROOT/src"
PATCHES="${PATCHES:-$HERE/patches}"
OUT="${OUT:-$ROOT/out}"
PROTO_DIR="$ROOT/proto"
DRM_DIR="$ROOT/drm"

XL_TAG="xlibre-xserver-25.2.2"
XL_SHA="3c1f07f4b5f8a483473097be4b964ee97a2b92adde9de6c0d8d9d7217a382810"
XORGPROTO_TAG="xorgproto-2024.1"
XORGPROTO_SHA="372225fd40815b8423547f5d890c5debc72e88b91088fbfb13158c20495ccb59"
LIBDRM_TAG="libdrm-2.4.125"
LIBDRM_SHA="d4bae92797a50f81a93524762e0410a49cd84cfa0f997795bc0172ac8fb1d96a"

mkdir -p "$ROOT" "$OUT"

say() { printf '%s\n' "$*" >&2; }

# --- 1. 构建依赖（Debian/Ubuntu） -------------------------------------------
if [ "${SKIP_DEPS:-0}" != "1" ]; then
  NEED_PKGS=(
    build-essential meson ninja-build pkg-config bison flex python3
    libpixman-1-dev libdrm-dev libgbm-dev libepoxy-dev libegl-dev libgl-dev
    # GLX 的运行时依赖：只有 libgl-dev 时 meson 的 -Dglx=true 会被降级成 no，
    # 编出来的 Xvfb 没有 GLX 扩展，MC 这类要 GL 的程序一启动就
    # `LWJGLException: Could not init GLX`。libglx-dev（glvnd）+ mesa 的
    # swrast DRI 驱动必须一起在，GLX 才是真的可用而不是只存在于编译期。
    libglx-dev libopengl-dev libgl1-mesa-dri libglx-mesa0
    # `dri.pc` 与 DRI 接口头在 mesa-common-dev 里（不是 libdrm-dev）；缺它时
    # `-Dglx_dri=true` 直接报 "dri.pc was not found"，于是又退回没有 GLX 的构建。
    mesa-common-dev libgl1-mesa-dev
    libxshmfence-dev libfontenc-dev libfreetype-dev libxkbcommon-dev libxkbfile-dev
    xtrans-dev x11proto-dev libxau-dev libxdmcp-dev
    libx11-dev libxext-dev libxi-dev libxtst-dev libxrender-dev libxfixes-dev
    libxres-dev libxcvt-dev libtirpc-dev libbsd-dev libmd-dev
    libxcb1-dev libxcb-glx0-dev libxcb-shm0-dev libxcb-sync-dev
    libxcb-dri2-0-dev libxcb-dri3-dev libxcb-present-dev libxcb-xfixes0-dev
    libxcb-randr0-dev libxcb-xkb-dev libxcb-shape0-dev
    x11-xserver-utils x11-utils
  )
  MISSING=()
  for p in "${NEED_PKGS[@]}"; do
    dpkg -s "$p" >/dev/null 2>&1 || MISSING+=("$p")
  done
  # `libxfont-dev`（提供 xfont2.pc）与上面不是同一个包名陷阱，单独判。
  dpkg -s libxfont-dev >/dev/null 2>&1 || MISSING+=(
    build-essential meson ninja-build pkg-config libxfont-dev
  )
  if [ "${#MISSING[@]}" -gt 0 ]; then
    say "== 安装构建依赖（${#MISSING[@]} 个包）"
    SUDO=""
    [ "$(id -u)" = "0" ] || SUDO="sudo -n"
    DEBIAN_FRONTEND=noninteractive $SUDO apt-get update -qq >/dev/null 2>&1 || true
    DEBIAN_FRONTEND=noninteractive $SUDO apt-get install -y -qq --no-install-recommends \
      "${MISSING[@]}" >/dev/null
  fi
fi

fetch() { # fetch <url> <sha256> <dir>
  local url="$1" sha="$2" dir="$3"
  local tgz="$dir/$(basename "$url")"
  [ -f "$tgz" ] || curl -fsSL -o "$tgz" "$url"
  echo "$sha  $tgz" | sha256sum -c - >/dev/null
  printf '%s' "$tgz"
}

meson_install() { # meson_install <srcdir> <prefix> [opts...]
  local dir="$1" prefix="$2"; shift 2
  ( cd "$dir"
    [ -d build ] || meson setup build --prefix="$prefix" "$@" >/dev/null
    ninja -C build >/dev/null
    SUDO=""; [ "$(id -u)" = "0" ] || SUDO="sudo -n"
    $SUDO ninja -C build install >/dev/null )
}

# --- 2. xorgproto：presentproto >= 1.4（DRI3/Present 的 syncobj 版本） -------
if ! pkg-config --exists 'presentproto >= 1.4' 2>/dev/null; then
  say "== 自建 $XORGPROTO_TAG（发行版的 presentproto 太旧）"
  mkdir -p "$PROTO_DIR"
  tgz="$(fetch "https://xorg.freedesktop.org/archive/individual/proto/$XORGPROTO_TAG.tar.xz" "$XORGPROTO_SHA" "$PROTO_DIR")"
  [ -d "$PROTO_DIR/$XORGPROTO_TAG" ] || tar xJf "$tgz" -C "$PROTO_DIR"
  meson_install "$PROTO_DIR/$XORGPROTO_TAG" /usr/local
fi

# --- 3. libdrm：drmSyncobjEventfd（补丁 3 用到） ----------------------------
if ! grep -qs drmSyncobjEventfd "$(pkg-config --variable=includedir libdrm)/xf86drm.h" \
   && ! grep -qs drmSyncobjEventfd /usr/local/include/xf86drm.h; then
  say "== 自建 $LIBDRM_TAG（发行版缺 drmSyncobjEventfd）"
  mkdir -p "$DRM_DIR"
  tgz="$(fetch "https://dri.freedesktop.org/libdrm/$LIBDRM_TAG.tar.xz" "$LIBDRM_SHA" "$DRM_DIR")"
  [ -d "$DRM_DIR/$LIBDRM_TAG" ] || tar xJf "$tgz" -C "$DRM_DIR"
  meson_install "$DRM_DIR/$LIBDRM_TAG" /usr/local \
    -Dintel=disabled -Dradeon=disabled -Damdgpu=disabled -Dnouveau=disabled \
    -Dvmwgfx=disabled -Dfreedreno=disabled -Dvc4=disabled -Detnaviv=disabled \
    -Dtests=false -Dman-pages=disabled -Dvalgrind=disabled -Dcairo-tests=disabled -Dudev=false
fi

# --- 4. XLibre + 七个补丁 --------------------------------------------------
if [ ! -d "$SRC" ] || [ "${FRESH:-1}" = "1" ]; then
  say "== 取 $XL_TAG"
  tgz="$(fetch "https://github.com/X11Libre/xserver/archive/refs/tags/$XL_TAG.tar.gz" "$XL_SHA" "$ROOT")"
  rm -rf "$SRC"; mkdir -p "$SRC"
  tar xzf "$tgz" -C "$SRC" --strip-components=1
fi

cd "$SRC"
for p in "$PATCHES"/xvfb-*.patch "$PATCHES"/xlibre-*.patch; do
  printf '%-46s ' "$(basename "$p")" >&2
  if patch -p1 -N -f -s < "$p" >/tmp/cs-xvfb-patch.log 2>&1; then
    say OK
  elif grep -qs "Reversed (or previously applied)" /tmp/cs-xvfb-patch.log; then
    say ALREADY
  else
    say FAIL; head -20 /tmp/cs-xvfb-patch.log >&2; exit 1
  fi
done
find . \( -name '*.rej' -o -name '*.orig' \) -print | head >&2

# `glx_dri` 必须显式 true：它的默认值是 auto，而 auto 在本机解析成 false（缺
# 一些 DRI 开发依赖时静默降级）。glx_dri=false 时服务器里只剩下 glvnd 那套
# vendor 分发路径，Xvfb 起来后 GLX 扩展根本注册不上（`xdpyinfo` 24 个扩展里
# 没有 GLX，MC 一启动就 `Could not init GLX`）。第一次构建就踩了这个坑。
MESON_OPTS=(
  --buildtype=release -Db_lto=false -Dwerror=false
  -Dxvfb=true -Dxorg=false -Dxnest=false -Dxephyr=false -Dxfbdev=false
  -Dxwin=false -Dxquartz=false
  -Dglamor=true -Dglx=true -Dglx_dri=true -Dgbm=true -Ddri3=true -Ddri2=true -Dint10=false
)
if [ -d "$ROOT/build" ]; then
  say "== meson reconfigure（已有 build 目录，参数变了必须重配）"
  meson setup --reconfigure "$ROOT/build" "$SRC" "${MESON_OPTS[@]}" >&2
else
  say "== meson setup"
  meson setup "$ROOT/build" "$SRC" "${MESON_OPTS[@]}" >&2

  # `-Dglx=true` 不等于"编出来带 GLX"：X server 的 meson 在缺 glvnd/mesa 开发包
  # 时会把该特性降级成 no 而不报错（我们第一版就是这样，编出的 Xvfb 没有 GLX，
  # 页面能串流、MC 一起就倒在 Could not init GLX）。这里把它变成硬门禁。
  if ! (cd "$ROOT/build" && meson configure 2>/dev/null | grep -qiE '^ *glx +true'); then
    say "== GLX 未启用（meson 把 -Dglx=true 降级了）：检查 libglx-dev / libgl1-mesa-dri / libopengl-dev"
    exit 1
  fi
fi
say "== ninja"
ninja -C "$ROOT/build" >&2

cp -f "$ROOT/build/hw/vfb/Xvfb" "$OUT/Xvfb"
say "== 产物：$OUT/Xvfb"
ls -l "$OUT/Xvfb" >&2
