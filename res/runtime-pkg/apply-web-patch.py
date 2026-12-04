#!/usr/bin/env python3
"""把 web-keepalive.js 打进官方 selkies-web bundle（补丁 #130）。

用法：
    python3 res/runtime-pkg/apply-web-patch.py [源 zip] [输出 zip]

默认：res/runtime-pkg/selkies-web.zip -> res/runtime-pkg/selkies-web-patched.zip

只做两件事，其余字节原样保留：
  1. 在 index.html 的 </body> 前插一行 <script src="./web-keepalive.js"></script>；
  2. 把 web-keepalive.js 放到 bundle 根目录。
重复执行不会叠加（插入前先把旧的那一行去掉，只留一条）。

zip 里用的是 Windows 反斜杠路径，这里保留原始成员名，避免二次打包后
解压工具又要处理一次分隔符问题。
"""

import re
import sys
import zipfile
from pathlib import Path

HERE = Path(__file__).resolve().parent
SRC = Path(sys.argv[1]) if len(sys.argv) > 1 else HERE / "selkies-web.zip"
DST = Path(sys.argv[2]) if len(sys.argv) > 2 else HERE / "selkies-web-patched.zip"
KEEPALIVE = HERE / "web-keepalive.js"

TAG = '<script src="./web-keepalive.js"></script>'
MARKER = "web-keepalive.js"


def norm(name: str) -> str:
    return name.replace("\\", "/")


def patch_index(html: str) -> str:
    if "</body>" not in html:
        raise SystemExit("index.html: no </body>, refusing to guess where to inject")
    html = html.replace(TAG, "")
    return html.replace("</body>", TAG + "</body>", 1)


def main() -> None:
    if not SRC.exists():
        raise SystemExit(f"missing source zip: {SRC}")
    if not KEEPALIVE.exists():
        raise SystemExit(f"missing patch script: {KEEPALIVE}")
    script = KEEPALIVE.read_text(encoding="utf-8")

    with zipfile.ZipFile(SRC) as src:
        items = [(i.filename, src.read(i)) for i in src.infolist() if not i.filename.endswith("/")]

    out = []
    index_seen = False
    keepalive_seen = False
    for name, data in items:
        n = norm(name)
        if n.endswith("index.html"):
            root = n[: -len("index.html")]
            text = data.decode("utf-8")
            text = patch_index(text)
            # TAG 里写的是 ./web-keepalive.js；bundle 根目录才放这个文件。
            out.append((name, text.encode("utf-8")))
            index_seen = True
            continue
        if n.endswith("/web-keepalive.js"):
            out.append((name, script.encode("utf-8")))
            keepalive_seen = True
            continue
        out.append((name, data))

    if not index_seen:
        raise SystemExit("source zip has no index.html")

    # keepalive 必须和 index.html 同级
    if not keepalive_seen:
        index_name = next(n for n, _ in items if norm(n).endswith("index.html"))
        sep = "\\" if "\\" in index_name else "/"
        root = index_name[: -len("index.html")]
        out.append((root + "web-keepalive.js", script.encode("utf-8")))

    with zipfile.ZipFile(DST, "w", zipfile.ZIP_DEFLATED) as dst:
        for name, data in out:
            dst.writestr(name, data)

    print(f"patched {SRC.name} -> {DST.name} ({len(out)} entries, {DST.stat().st_size} bytes)")
    print(f"injected: {TAG} + web-keepalive.js")


if __name__ == "__main__":
    main()
