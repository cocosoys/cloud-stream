#!/usr/bin/env python3
"""云机画质/视距档位切换器。

用法:  mc-quality.py [high|balanced|turbo|show]

三档均为 1280x720 下的实测档位（E2B 8C8G，4 物理核 @2.6GHz，llvmpipe）：
  high      画质优先  RD4 + 平滑光照 + 高品质 + mipmap4   ~35 fps
  balanced  均衡      RD4 + 快速画质(fancy/ao/mipmap 全关) ~55 fps   [默认推荐]
  turbo     高帧      RD3 + 快速画质                       ~85-95 fps

只改写 options.txt 中受管的 4 个键，其余玩家设置保持原样。
"""
import os
import sys

TIERS = {
    "high": {
        "renderDistance": "4",
        "fancyGraphics": "true",
        "ao": "true",
        "mipmapLevels": "4",
    },
    "balanced": {
        "renderDistance": "4",
        "fancyGraphics": "false",
        "ao": "false",
        "mipmapLevels": "0",
    },
    "turbo": {
        "renderDistance": "3",
        "fancyGraphics": "false",
        "ao": "false",
        "mipmapLevels": "0",
    },
}
GAME_DIR = os.environ.get("MC_GAME_DIR", "/home/user/mc")
OPTIONS = os.path.join(GAME_DIR, "options.txt")
KEY = "mcQualityTier"


def read_lines(path):
    try:
        with open(path, "r", encoding="utf-8", errors="replace") as f:
            return f.read().split("\n")
    except FileNotFoundError:
        return []


def write_lines(path, lines):
    with open(path, "w", encoding="utf-8") as f:
        f.write("\n".join(lines).rstrip("\n") + "\n")


def main():
    tier = sys.argv[1] if len(sys.argv) > 1 else "show"
    lines = read_lines(OPTIONS)

    if tier in ("show", "-s", "--show"):
        cur = {}
        for line in lines:
            if ":" in line:
                k, v = line.split(":", 1)
                cur[k] = v
        print("tier      :", cur.get(KEY, "(unset)"))
        for k, v in TIERS["balanced"].items():
            print(f"{k:13s}: {cur.get(k, '(default)')}")
        print("available :", " ".join(TIERS))
        return 0

    if tier not in TIERS:
        print(f"unknown tier: {tier}\navailable: {' '.join(TIERS)}", file=sys.stderr)
        return 2

    if not os.path.exists(OPTIONS):
        print(
            f"找不到客户端配置: {OPTIONS}（MC_GAME_DIR={GAME_DIR}）；请把 MC_GAME_DIR 指向真实客户端的 gameDir",
            file=sys.stderr,
        )
        return 3

    want = dict(TIERS[tier])
    want[KEY] = tier
    out, seen = [], set()
    for line in lines:
        if ":" in line:
            k = line.split(":", 1)[0]
            if k in want:
                out.append(f"{k}:{want[k]}")
                seen.add(k)
                continue
        if line.strip():
            out.append(line)
    for k, v in want.items():
        if k not in seen:
            out.append(f"{k}:{v}")

    write_lines(OPTIONS, out)
    print(f"tier -> {tier}: " + ", ".join(f"{k}={v}" for k, v in TIERS[tier].items()))
    print("重启客户端生效（options.txt 只在启动时读取）")
    return 0


if __name__ == "__main__":
    sys.exit(main())
