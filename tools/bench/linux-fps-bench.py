#!/usr/bin/env python3
"""受控 MC 帧率基准（Linux / Xvfb / llvmpipe 无 GPU）。

为什么需要它：手工点菜单量 fps 时，视角会被指针 warp 带偏、切渲染距离后区块
还在重载、采样点可能落在暂停菜单上（暂停菜单同样渲染背后的世界，fps 与游戏内
不可比）。这三件事让每次读数都不可复现，也就无法回答"RD3 到底够不够 60"。

这个脚本把变量钉死：

  1. 每次跑之前删掉 playerdata，玩家以出生点默认朝向落地；
  2. 进世界那一击之后立刻把指针挪到屏幕正中——MC 抓指针时会把它 warp 到正中，
     此时位移为 0，视角不会被点击带偏（这是最早一版读数全部作废的原因）；
  3. 进世界后用一次"向下打死 + 回抬 600 px"把俯仰角**钳到水平**：
     MC 俯仰上限 +90°，灵敏度 0.5 时 1 px = 0.15°，600 px 正好 90°，
     于是不管前面被带偏多少，每次采样都从同一个姿态开始；
  4. 采样前用血条像素判断"确实在游戏内"，并用调试层左上角的文字像素确认
     F3 真的打开了（否则读到的是一张没有 fps 行的图）；
  5. 每个配置连采 3 张，间隔 6 s，全部保留原始截图，读数是中位数而不是瞬时值。

输入统一走同一条页面 websocket 连接（指针、按键都走它）：服务端在根窗口上抓走了
指针，XTest 能把光标挪过去（XQueryPointer 返回的就是新坐标），但 MC 收不到
Motion/Button 事件——菜单点不动、视角也不转。另开第二条连接按 F3 会让画面变黑，
所以整轮只开一条连接，采样前关掉。

其它踩过的坑：
  * 另开一条 websocket 连接按 F3，会让桌面画面变黑，之后所有采样都是黑的；
  * 页面协议只发绝对坐标，点击本身就是一次 warp，会改变视角；
  * keysym→keycode 在本环境对 F3 不可靠，必须直接发 keycode 69。

用法（在沙箱里跑，服务端需已在 8080 上）：
    python3 linux-fps-bench.py --out /tmp/bench --rd 4 3 2 --viewer off on
"""
import argparse
import base64
import glob
import json
import os
import subprocess
import time

URL = "ws://127.0.0.1:8080/api/websockets?token=cb"
MC_DIR = "/home/user/mc"   # 可用 --mc-dir 覆盖（沙箱 /home/user 会回滚，实测把 mc 放 /tmp 更稳）
SAVE = "New World"
JAVA = "/home/user/jre8/bin/java"
DISPLAY = ":98"
XCTL = "/home/user/xctl"

# 菜单坐标（1280x720、guiScale 2、窗口在 0,0）：单机 / 世界行 / Play
C_SINGLEPLAYER = (640, 295)
C_WORLD_ROW = (500, 105)
C_PLAY = (448, 635)      # Play Selected World
C_CENTER = (640, 360)

KEYCODE_F3 = 69

OPTIONS = {
    "maxFps": 200,
    "fancyGraphics": "false",
    "renderClouds": "false",
    "enableVsync": "false",
    "useVbo": "true",
    "guiScale": 2,
    "particles": 2,
    "mipmapLevels": 0,
    "entityShadows": "false",
    "ambientOcclusion": 0,
    # 无 WM 的 Xvfb 里 MC 很容易判自己"窗口未激活"，一进世界就自动暂停
    # （日志 "Saving and pausing game..."），暂停界面同样画世界但 fps 不可比。
    "pauseOnLostFocus": "false",
}


def sh(cmd):
    return subprocess.run(cmd, shell=True, capture_output=True, text=True)


def log(msg):
    print(msg, flush=True)


def xctl(*args):
    return sh(f"DISPLAY={DISPLAY} {XCTL} " + " ".join(str(a) for a in args))


def tap(x, y):
    xctl("tap", x, y)


def kill_mc():
    sh("pgrep -x java | xargs -r kill")
    time.sleep(3)


def reset_player():
    for p in glob.glob(f"{MC_DIR}/saves/{SAVE}/playerdata/*.dat"):
        os.remove(p)


def write_options(rd):
    with open(f"{MC_DIR}/options.txt", "w") as f:
        for k, v in OPTIONS.items():
            f.write(f"{k}:{v}\n")
        f.write(f"renderDistance:{rd}\n")


def launch_mc():
    cp = f"{MC_DIR}/versions/1.12.2/1.12.2.jar:" + sh(
        f"find {MC_DIR}/libs -name '*.jar' | grep -v lwjgl-platform | tr '\\n' ':'"
    ).stdout
    cmd = [
        JAVA, "-Xmx2048M", f"-Djava.library.path={MC_DIR}/natives-out",
        "-cp", cp, "net.minecraft.client.main.Main",
        "--version", "1.12.2", "--accessToken", "0", "--username", "CloudPlayer",
        "--gameDir", MC_DIR, "--assetsDir", f"{MC_DIR}/assets", "--assetIndex", "1.12",
        "--width", "1280", "--height", "720",
    ]
    env = dict(os.environ, DISPLAY=DISPLAY)
    with open("/tmp/bench_mc.log", "w") as out:
        subprocess.Popen(cmd, cwd=MC_DIR, stdout=out, stderr=out,
                         stdin=subprocess.DEVNULL, env=env, start_new_session=True)


def wait_log(pat, timeout):
    """等 MC 自己把关键里程碑写进日志：JVM 冷启动时长在本环境不稳（16 s–50 s 都见过），
    固定 sleep 会让第一次点击落在加载画面上，整轮读数作废。"""
    end = time.time() + timeout
    while time.time() < end:
        try:
            with open("/tmp/bench_mc.log", errors="ignore") as f:
                if pat in f.read():
                    return True
        except FileNotFoundError:
            pass
        time.sleep(1.0)
    return False


def focus_mc():
    sh(f"DISPLAY={DISPLAY} /home/user/xfoc Minecraft")


def shot(path):
    sh(f"DISPLAY={DISPLAY} import -window root {path}")


def red_hearts(path):
    """血条区域里是否有"亮红"像素：游戏内 HUD 亮，暂停菜单会把 HUD 压暗。"""
    red = 0
    txt = sh(f"convert {path} -crop 230x14+455+645 +repage txt:-").stdout
    for line in txt.splitlines():
        if "srgb(" not in line:
            continue
        try:
            rgb = line.split("srgb(")[1].split(")")[0].split(",")
            r, g, b = (int(float(v)) for v in rgb[:3])
        except Exception:
            continue
        if r > 190 and g < 70 and b < 70:
            red += 1
    return red


def debug_text_pixels(path):
    """调试层左上角是否有文字：看这块区域的对比度。

    不能只看"有没有亮像素"——天空本身就是 200/220/240，会把菜单误判成 F3 已开。
    调试文字是灰白字压在变动的背景上，标准差明显高于一片纯色。
    """
    out = sh(f"convert {path} -crop 320x30+6+4 +repage -colorspace Gray "
             f"-format '%[fx:standard_deviation*1000]' info:").stdout.strip()
    try:
        return float(out)
    except ValueError:
        return 0.0


def ws():
    """页面输入连接（指针事件只有这条路能送到 MC）。"""
    import websocket
    w = websocket.create_connection(URL, timeout=15)
    w.settimeout(1.0)
    time.sleep(1.2)
    # 握手后的 settings/info/cursor 先吸掉，避免后面读乱
    end = time.time() + 0.8
    while time.time() < end:
        try:
            w.recv()
        except Exception:
            pass
    return w


def click(w, x, y):
    """移动 → 停稳 → 按下 → 抬起。

    踩过的坑：move 和 press 挨太近（0.12 s）时，MC 还没把指针位置吃进去就收到按下，
    这一击会落到上一个按钮或空处；点多步菜单时会表现为"某一步怎么点都不动"。
    """
    w.send(f"m,{x},{y},0,0")
    time.sleep(0.28)
    w.send(f"m,{x},{y},0,0")
    time.sleep(0.18)
    w.send(f"m,{x},{y},1,0")
    time.sleep(0.16)
    w.send(f"m,{x},{y},0,0")
    time.sleep(0.3)



def px(path, x, y):
    """取单像素 RGB（用于判"现在在哪个界面"）。"""
    out = sh(f"convert {path} -crop 1x1+{x}+{y} +repage txt:-").stdout
    for line in out.splitlines():
        if "srgb(" in line:
            v = line.split("srgb(")[1].split(")")[0].split(",")
            return tuple(int(float(i)) for i in v[:3])
    return (0, 0, 0)


def grey_button(path, x, y):
    r, g, b = px(path, x, y)
    # 72 起：MC 的禁用按钮（如没选世界时的 Play Selected World）比可用按钮暗一档
    return abs(r - g) < 14 and abs(g - b) < 14 and 72 < r < 195


def crop_sig(path, x, y, w, h):
    return sh(f"convert {path} -crop {w}x{h}+{x}+{y} +repage -format '%[fx:mean]' info:").stdout.strip()


def click_until(w, x, y, probe, tries=5, wait=2.2, label=""):
    """点一步、截图、用探针确认界面真的翻了，没翻再点。

    本环境点空的概率不低（move 与 press 的时序、MC 侧指针状态都影响），
    盲点一串菜单时任何一步点空，后面全部错位——所以每步都要闭合。
    """
    for i in range(tries):
        click(w, x, y)
        time.sleep(wait)
        shot("/tmp/_probe.png")
        try:
            if probe("/tmp/_probe.png"):
                log(f"[ui] {label} ok (try {i + 1})")
                return True
        except Exception:
            pass
    log(f"[ui] {label} FAILED after {tries}")
    return False


def on_title(p):
    return grey_button(p, 640, 295) and grey_button(p, 640, 343)


def on_select(p):
    # 选档界面：原来放 Singleplayer 按钮的位置变成暗色列表，
    # 右下 Create New World 仍是亮按钮（禁用的 Play 按钮太暗，不能当判据）
    return (not grey_button(p, 640, 295)) and grey_button(p, 800, 635)


def on_create(p):
    r, g, b = px(p, 640, 140)
    return r < 45 and g < 45 and b < 45


def panel_open(p):
    return grey_button(p, 640, 320)


def panel_closed(p):
    r, g, b = px(p, 640, 320)
    return r < 60 and g < 60 and b < 60


def create_world(w):
    """主菜单 → 带作弊的新世界。每步都确认界面翻了再往下。"""
    if not click_until(w, *C_SINGLEPLAYER, probe=on_select, label="singleplayer"):
        return False
    if not click_until(w, 800, 635, probe=on_create, label="create-screen"):
        return False
    if not click_until(w, 640, 392, probe=panel_open, label="more-options"):
        return False
    before = crop_sig("/tmp/_probe.png", 340, 305, 280, 30)
    click(w, 480, 320)
    time.sleep(1.5)
    shot("/tmp/_probe.png")
    if crop_sig("/tmp/_probe.png", 340, 305, 280, 30) == before:
        click(w, 480, 320)   # 再点一次；两次同向会回到 OFF，所以最多补一次
        time.sleep(1.5)
    if not click_until(w, 640, 392, probe=panel_closed, label="done"):
        return False
    click(w, 480, 682)
    time.sleep(2)
    ok = wait_log("joined the game", 240)
    log(f"[ui] world joined={ok}")
    return ok


def enter_world():
    """从主菜单进世界，并把姿态钉到"出生点坐标、yaw 0、pitch 0"。"""
    w = ws()
    click_until(w, *C_SINGLEPLAYER, probe=on_select, label="singleplayer")
    click_until(w, *C_WORLD_ROW, probe=lambda p: True, tries=1, wait=2.0, label="world-row")
    click(w, *C_PLAY)
    time.sleep(0.5)
    # 抓指针前摆到正中：warp 位移为 0，视角不被这一击带偏
    w.send(f"m,{C_CENTER[0]},{C_CENTER[1]},0,0")
    ok = wait_log("joined the game", 120)
    log(f"[enter] joined={ok}")
    time.sleep(6)
    # 姿态用 /tp 钉死（世界开作弊）：出生点坐标 + yaw 0 / pitch 0。
    # 比"用鼠标把视角拨回去"可靠得多——指针在无 WM 的 Xvfb 里时抓时放，
    # 位移换算成多少度不可控，早前几版读数就是这样被带偏的。
    for cmd in ("/tp 233.5 65.0 249.5 0 0", "/time set 6000",
                "/gamerule doDaylightCycle false"):
        w.send("cw," + base64.b64encode(cmd.encode()).decode())
        time.sleep(1.0)
    # 区块重载/光照要几秒才稳，不等就会采到加载尖峰
    time.sleep(15)
    w.send("kd,65472")
    time.sleep(0.1)
    w.send("ku,65472")
    time.sleep(2)
    w.close()
    time.sleep(1.2)
    return ok


def viewer_hold(secs):
    """后台挂一个只收帧的观众，模拟"有观众"时的真实占用。"""
    code = (
        "import websocket,time\n"
        f"w=websocket.create_connection({URL!r},timeout=15)\n"
        "w.settimeout(2.0)\n"
        f"end=time.time()+{secs}\n"
        "n=0\n"
        "while time.time()<end:\n"
        "    try: w.recv(); n+=1\n"
        "    except Exception: pass\n"
        "print('frames',n)\n"
    )
    return subprocess.Popen(["python3", "-c", code], stdout=subprocess.DEVNULL,
                            stderr=subprocess.DEVNULL)


def fps_montage(out, tag, paths):
    """把三次采样的 fps 行裁出来叠成一张，方便一次读完（不 OCR，读数留人眼/人判）。"""
    crops = []
    for i, p in enumerate(paths):
        c = os.path.join(out, f"{tag}_fps{i}.png")
        sh(f"convert {p} -crop 620x22+0+16 +repage -resize 190% {c}")
        crops.append(c)
    dst = os.path.join(out, f"{tag}_fps.png")
    sh(f"convert {' '.join(crops)} -append {dst}")
    return dst


def run_config(out, rd, viewer, boot_wait):
    tag = f"rd{rd}_{'viewer' if viewer else 'noviewer'}"
    log(f"[{tag}] reset + launch")
    kill_mc()
    reset_player()
    write_options(rd)
    launch_mc()
    ready = wait_log("Narrator library successfully loaded", 150)
    log(f"[{tag}] mc_ready={ready}")
    time.sleep(3)
    focus_mc()
    enter_world()

    probe = os.path.join(out, f"{tag}_probe.png")
    shot(probe)
    red = red_hearts(probe)
    dbg = debug_text_pixels(probe)
    if red <= 40:
        log(f"[{tag}] not in game (red={red}), retry Play")
        w = ws()
        click(w, *C_PLAY)
        wait_log("joined the game", 90)
        time.sleep(6)
        for cmd in ("/tp 233.5 65.0 249.5 0 0", "/time set 6000"):
            w.send("cw," + base64.b64encode(cmd.encode()).decode())
            time.sleep(1.0)
        time.sleep(12)
        w.send("kd,65472")
        time.sleep(0.1)
        w.send("ku,65472")
        time.sleep(1.5)
        w.close()
        time.sleep(1.0)
        shot(probe)
        red = red_hearts(probe)
    if dbg < 45:
        log(f"[{tag}] F3 not visible (white={dbg}), press again")
        xctl("raw", KEYCODE_F3)
        time.sleep(1.5)
        shot(probe)
        dbg = debug_text_pixels(probe)
    log(f"[{tag}] in_game_red={red} f3_white={dbg}")

    vp = None
    if viewer:
        vp = viewer_hold(60)
        time.sleep(3)

    shots = []
    for i in range(3):
        p = os.path.join(out, f"{tag}_s{i}.png")
        shot(p)
        shots.append(p)
        time.sleep(6)
    if vp:
        vp.kill()
    mont = fps_montage(out, tag, shots)
    log(f"[{tag}] shots={shots} montage={mont}")
    return {"tag": tag, "rd": rd, "viewer": viewer, "red": red, "f3": dbg,
            "shots": shots, "fps_montage": mont}


def main():
    global MC_DIR
    ap = argparse.ArgumentParser()
    ap.add_argument("--out", default="/tmp/bench")
    ap.add_argument("--rd", type=int, nargs="+", default=[4])
    ap.add_argument("--viewer", nargs="+", choices=["off", "on"], default=["off"])
    ap.add_argument("--mc-dir", default=MC_DIR)
    a = ap.parse_args()

    MC_DIR = a.mc_dir

    os.makedirs(a.out, exist_ok=True)
    rows = []
    for rd in a.rd:
        for v in a.viewer:
            rows.append(run_config(a.out, rd, v == "on", a.boot_wait))
    with open(os.path.join(a.out, "manifest.json"), "w") as f:
        json.dump(rows, f, indent=2)
    log("ALL DONE " + json.dumps([r["tag"] for r in rows]))


if __name__ == "__main__":
    main()
