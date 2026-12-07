#!/usr/bin/env python3
"""把运行时补丁脚本的 <script> 标签打进 selkies-web bundle。

用法：
    python3 res/runtime-pkg/apply-web-patch.py [源 zip] [输出 zip]

默认：res/runtime-pkg/selkies-web.zip -> res/runtime-pkg/selkies-web-patched.zip

做三件事，其余字节原样保留：
  1. 在 index.html 的 </body> 前按固定顺序插入若干 <script src>；
  2. 补齐 bundle 里缺的脚本文件（只补本机有的那几个）；
  3. 重复执行不会叠加：插之前先按文件名把所有旧的那几行去掉，只留一套。

**脚本来源分两种，这是本脚本唯一需要动脑的地方：**

  * `web-binding.js` 属于前端 UI，源码在
    `cloud-stream-web:addons/selkies-dashboard/src/overlays/`，构建后落到
    bundle 的 `overlays/` 目录里。所以它**优先从 bundle 自身取** —— 这个仓库
    不再保存第二份源码，避免"改了前端忘了改这里"的分裂。
  * `web-keepalive.js` 不属于 UI：它接管重连协议，和 stream-server 的会话生命周期
    绑在一起，所以仍由本仓库提供、由本脚本塞进 bundle 根目录。

画质档位（原来也是这里注入的 `web-quality.js`）已经并入前端 Video Settings 的
radio 组（`Sidebar.jsx: QUALITY_TIERS`），跟着 app chunk 一起出包，不再是补丁脚本。
所以清单里没有它：继续注入会和面板里的那一组构成"两个入口管一件事"。

脚本清单是**显式**的，不是"目录里有什么就注入什么"：哪天有人在同目录放了
一个调试脚本，自动注入会把它带进生产包，而这种事只在浏览器控制台里看得出来。

zip 里用的是 Windows 反斜杠路径，这里保留原始成员名，避免二次打包后
解压工具又要处理一次分隔符问题。
"""

import sys
import zipfile
from pathlib import Path

HERE = Path(__file__).resolve().parent
SRC = Path(sys.argv[1]) if len(sys.argv) > 1 else HERE / "selkies-web.zip"
DST = Path(sys.argv[2]) if len(sys.argv) > 2 else HERE / "selkies-web-patched.zip"

# 顺序即注入顺序：keepalive 必须在最前（它要尽可能早地接管重连），其余谁先谁后
# 只影响 DOM 里的位置，不影响行为。
SCRIPTS = ["web-keepalive.js", "web-binding.js"]

# 由前端构建产出、位于 bundle 的 overlays/ 下的脚本。
OVERLAY_DIR = "overlays"

# 不属于前端、由本仓库提供并注入到 bundle 根目录的脚本。
LOCAL_SCRIPTS = {"web-keepalive.js"}


def norm(name: str) -> str:
    return name.replace("\\", "/")


def tag(src: str) -> str:
    return f'<script src="./{src}"></script>'


def patch_index(html: str, srcs) -> str:
    if "</body>" not in html:
        raise SystemExit("index.html: no </body>, refusing to guess where to inject")
    # 幂等：先移除所有已知脚本的旧标签（根目录与 overlays/ 两种写法都算，
    # 因为上一版注入的是根目录路径）。
    for name in SCRIPTS:
        for src in (name, f"{OVERLAY_DIR}/{name}"):
            html = html.replace(tag(src), "")
    injected = "".join(tag(s) for s in srcs)
    return html.replace("</body>", injected + "</body>", 1)


def main() -> None:
    if not SRC.exists():
        raise SystemExit(f"missing source zip: {SRC}")

    with zipfile.ZipFile(SRC) as src:
        items = [(i.filename, src.read(i)) for i in src.infolist() if not i.filename.endswith("/")]

    # bundle 里已有的 overlays/xxx.js：这是新版前端的产物，直接用它。
    in_bundle = {}
    for name, data in items:
        n = norm(name)
        for script in SCRIPTS:
            if n.endswith(f"{OVERLAY_DIR}/{script}"):
                in_bundle[script] = f"{OVERLAY_DIR}/{script}"
                break

    srcs = []
    contents = {}
    for script in SCRIPTS:
        if script in in_bundle:
            srcs.append(in_bundle[script])
            continue
        local = HERE / script
        if local.exists():
            srcs.append(script)
            contents[script] = local.read_text(encoding="utf-8")
            if script not in LOCAL_SCRIPTS:
                print(
                    f"legacy: {script} 不在 bundle 内，退回本仓库副本"
                    "（前端需要重新构建才会带上 overlays/）"
                )
            continue
        # 两边都没有 = 这个包缺一个功能，不能静默跳过：
        # 少一个 <script> 的结果是"面板不见了"，而日志里一切正常。
        raise SystemExit(
            f"missing {script}: neither in bundle ({OVERLAY_DIR}/{script}) nor in {HERE}"
        )

    out = []
    index_seen = False
    placed = set()
    for name, data in items:
        n = norm(name)
        if n.endswith("index.html"):
            text = data.decode("utf-8")
            text = patch_index(text, srcs)
            out.append((name, text.encode("utf-8")))
            index_seen = True
            continue
        # 旧包里已经带过的同名本地脚本（keepalive）：直接换成当前版本。
        hit = next((s for s in contents if n.endswith("/" + s) or n == s), None)
        if hit:
            out.append((name, contents[hit].encode("utf-8")))
            placed.add(hit)
            continue
        out.append((name, data))

    if not index_seen:
        raise SystemExit("source zip has no index.html")

    # 本地脚本必须和 index.html 同级。
    index_name = next(n for n, _ in items if norm(n).endswith("index.html"))
    sep = "\\" if "\\" in index_name else "/"
    root = index_name[: -len("index.html")]
    for script, text in contents.items():
        if script not in placed:
            out.append((root + script, text.encode("utf-8")))

    with zipfile.ZipFile(DST, "w", zipfile.ZIP_DEFLATED) as dst:
        for name, data in out:
            dst.writestr(name, data)

    print(f"patched {SRC.name} -> {DST.name} ({len(out)} entries, {DST.stat().st_size} bytes)")
    print("injected: " + ", ".join(srcs))


if __name__ == "__main__":
    main()
