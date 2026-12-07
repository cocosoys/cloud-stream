#!/usr/bin/env python3
"""把本仓库的运行时补丁脚本打进官方 selkies-web bundle。

用法：
    python3 res/runtime-pkg/apply-web-patch.py [源 zip] [输出 zip]

默认：res/runtime-pkg/selkies-web.zip -> res/runtime-pkg/selkies-web-patched.zip

做三件事，其余字节原样保留：
  1. 在 index.html 的 </body> 前按固定顺序插入若干 <script src="./xxx.js">；
  2. 把这些脚本文件放到 bundle 根目录（与 index.html 同级）；
  3. 重复执行不会叠加：插之前先按文件名把所有旧的那几行去掉，只留一套。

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
SCRIPTS = ["web-keepalive.js", "web-binding.js", "web-quality.js"]


def norm(name: str) -> str:
    return name.replace("\\", "/")


def tag(script: str) -> str:
    return f'<script src="./{script}"></script>'


def patch_index(html: str, scripts) -> str:
    if "</body>" not in html:
        raise SystemExit("index.html: no </body>, refusing to guess where to inject")
    # 幂等：先移除所有已知脚本的旧标签（不管上次注入了几条、顺序如何）。
    for script in SCRIPTS:
        html = html.replace(tag(script), "")
    injected = "".join(tag(s) for s in scripts)
    return html.replace("</body>", injected + "</body>", 1)


def main() -> None:
    if not SRC.exists():
        raise SystemExit(f"missing source zip: {SRC}")

    present = [s for s in SCRIPTS if (HERE / s).exists()]
    missing = [s for s in SCRIPTS if s not in present]
    if not present:
        raise SystemExit(f"no patch scripts found under {HERE}")
    if missing:
        print(f"skip (not present): {', '.join(missing)}")

    contents = {s: (HERE / s).read_text(encoding="utf-8") for s in present}

    with zipfile.ZipFile(SRC) as src:
        items = [(i.filename, src.read(i)) for i in src.infolist() if not i.filename.endswith("/")]

    out = []
    index_seen = False
    placed = set()
    for name, data in items:
        n = norm(name)
        if n.endswith("index.html"):
            text = data.decode("utf-8")
            text = patch_index(text, present)
            out.append((name, text.encode("utf-8")))
            index_seen = True
            continue
        # 旧包里已经带过的同名脚本：直接换成当前版本。
        hit = next((s for s in present if n.endswith("/" + s) or n == s), None)
        if hit:
            out.append((name, contents[hit].encode("utf-8")))
            placed.add(hit)
            continue
        out.append((name, data))

    if not index_seen:
        raise SystemExit("source zip has no index.html")

    # 脚本必须和 index.html 同级。
    index_name = next(n for n, _ in items if norm(n).endswith("index.html"))
    sep = "\\" if "\\" in index_name else "/"
    root = index_name[: -len("index.html")]
    for script in present:
        if script not in placed:
            out.append((root + script, contents[script].encode("utf-8")))

    with zipfile.ZipFile(DST, "w", zipfile.ZIP_DEFLATED) as dst:
        for name, data in out:
            dst.writestr(name, data)

    print(f"patched {SRC.name} -> {DST.name} ({len(out)} entries, {DST.stat().st_size} bytes)")
    print("injected: " + ", ".join(present))


if __name__ == "__main__":
    main()
