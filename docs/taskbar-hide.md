# 任务栏：串流期间把被控端那条开始菜单藏起来

> 一句话：`taskbar = auto|always|never` 决定"有人在看画面时藏不藏任务栏"。
> 只切可见性，不碰分辨率、不碰工作区、不碰用户自己的设置，退出时按账本还原。

## 一、这条需求从哪来

被控端的 MC 是 `fullscreen:true`，实测是个 `WS_POPUP` 的 `0,0` 屏宽×屏高窗口，
**已经铺满整屏**。但 Windows 的任务栏带 `WS_EX_TOPMOST`，永远压在它上面；
DXGI 采的是桌面合成结果，于是画面底部恒有一条开始菜单/时钟。玩家看到的
"没按 F11 的样子"，其实是任务栏比全屏窗口更"顶层"，不是游戏没全屏。

所以这里要做的不是"让游戏全屏"（`display.model = exclusive` 已经做了），
而是**在串流期间把任务栏藏掉**。

## 二、配置

```toml
# auto = 跟着 kiosk（默认，等价于历史行为）；always = 有画面就藏；never = 从不藏
taskbar = 'auto'
```

命令行同名开关：`--taskbar auto|always|never`、简写 `--taskbar-hide` /
`--no-taskbar-hide`。拼错保留默认并告警，与 `--input-policy` 同一套约定。

为什么独立成键而不是塞进 `kiosk`：任务栏是**画面**问题，kiosk 是**输入**问题。
一台只想要画面干净的机器不该为了藏一条黑边去锁键盘；一台锁了键盘的机器也可
能想保留任务栏给人看时钟。`auto` 让老配置升级后行为完全不变。

## 三、实现要点（`crates/stream-server/src/platform/taskbar.rs`）

1. **不写死任何分辨率**。模块只调 `ShowWindow`，不读也不写桌面尺寸。桌面是
   1280×720 还是 2560×1440 与它无关；用户中途改分辨率只会重建任务栏窗口，
   下一次巡查按类名重新枚举就接上了。
2. **两个类名都收**：主屏 `Shell_TrayWnd`，勾了「在所有显示器上显示任务栏」
   时每块副屏一个 `Shell_SecondaryTrayWnd`。游戏落在哪块屏由 `display` 配置
   决定，不是这台机器出生时就定的。
3. **每次操作都重新枚举**。`EnumWindows` + `GetClassNameW`，不缓存句柄：
   Explorer 重启、显示器热插拔、改分辨率都会换掉句柄，缓存只会藏到一个已经
   不存在的窗口上。
4. **只还原自己藏过的**。藏之前记下句柄，恢复只针对那张表。一台把任务栏设成
   自动隐藏的机器，退出串流时被强制弹出来，那就是我们在改别人的设置 ——
   所以"存在但本来不可见"的窗口一律不碰，只在 `health.taskbar.auto_hide`
   里留个记号。
5. **强杀兜底**。账本落盘到 `logs/taskbar-hidden.json`；进程被 `Stop-Process`
   带走时 `Drop` 跑不到，下次启动 `restore()` 按账本补显示，账本里没有的窗口
   一个都不动。
6. **巡查**。Explorer 在焦点变化时会把它重新显示出来（实测 40 秒内出现过
   1 秒），所以后台线程每 500ms 复核一次，`rehidings` 记录补藏次数。

## 四、挂在哪

两个串流入口各挂一个守卫，跟着连接走：

| 入口 | 位置 | 说明 |
|---|---|---|
| WebSocket 画面 | `http/ws_media.rs`（`run_media` 开头） | 12 字节头 + 裸码流那条线 |
| WebRTC 信令 | `http/server.rs`（`Route::Signaling` 分支） | 页面走 PeerConnection 的那条线 |

> 历史坑：守卫最早只挂在 WebSocket 那条线，信令那条一直漏着。同一个页面切到
> WebRTC 时任务栏就回来了 —— 而 health 里 `clients[].client_type` 只说明
> "是哪条线"，不说明"藏没藏"，于是这个漏挂看起来像"任务栏功能坏了"。

## 五、怎么验证（跨设备可复用）

`/api/v1/health` 新增：

```json
"taskbar": {
  "mode": "auto",          // 配置值
  "enabled": true,         // 这台机器这个配置下会不会藏（auto 时 = kiosk）
  "active": true,          // 此刻有没有守卫
  "targets": 1,            // 枚举到的任务栏窗口数（含不可见）
  "secondary": 0,          // 其中副屏的
  "hidden": 1,             // 正藏着的
  "rehidings": 3,          // 巡查补藏次数；很大 = Explorer 一直在抢
  "auto_hide": false,      // 检测到"本来就没显示"（用户开了自动隐藏）
  "since_unix": 1796000000,
  "error": null            // 找不到任务栏 / 句柄拒绝隐藏
}
```

`game` 段的两组尺寸也改了口径：

* `display_width/height` —— 现在报**实际**桌面（`EnumDisplaySettingsW`）。
* `display_target_width/height` —— 启动时按实例配置算的目标尺寸。

以前只报目标，一台 1366×768 的机器会把 1920×1080 写进 health，人一看
"窗口 1366×768 / 显示 1920×1080"就去查一个不存在的缩放问题。

矩阵（每项看三件事：`taskbar.hidden` 是否为 1、画面底部有没有条、退出后是否
恢复原样）：

- 桌面 1920×1080 / 1280×720 / 2560×1440
- DPI 100% / 125% / 150%
- 任务栏在底部 / 顶部 / 左侧（竖栏宽度完全不同）
- 任务栏自动隐藏 开 / 关 —— 关的那次必须"退出后仍是自动隐藏"，不能被我们弹出来
- 双显示器 —— 副屏任务栏计数进 `secondary`

## 六、覆盖自检（只记日志）

`health` 每次被轮询时（同一个 pid 只记一次）比较游戏窗口 rect 与桌面尺寸：
不一致就打一条 `game: 窗口没有铺满桌面 —— window=… desktop=… model=…`。

**不自动 `SetWindowPos`**：MC 会把窗口尺寸记进内存状态并在退出时整份写回
`options.txt`，我们纠一次，下一次启动就按"纠正后"的尺寸起来；在分辨率又变过
的机器上，它变成一个更难查的错值。
