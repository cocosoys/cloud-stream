# WebGame 云游戏 · 完整安装教程

> 面向：第一次部署这套系统的人（MC 服管理员 / 运维）。
> 读完能做到：**MC 服务器装好 WebGame 插件 → ERP 里接入并管理云机 → Windows 云机装好 cloud-stream → 玩家在浏览器里点一下就能看到云机里的 MC 客户端自动启动并进入服务器**。
>
> 适用版本：WebGame `master ≥ e2bae1c`（含「ERP 下发 Java 运行时与运行参数 / 保存并重启遮罩」，以及 `tunnel.public-base` 留空自动探测内网 IPv4、`cloud.probe.trust-all` 默认 `true`），cloud-stream `web-game ≥ 393f2c8`（含 `cloud-session-agent` 与 JDK 下发）。
> 更细的云机原理与排障：cloud-stream 仓库 `docs/deploy-new-host.md`、`docs/operations-install.md`、`docs/runtime-assets.md`、`docs/game-hosting.md`、`docs/binding-and-quality.md`、`docs/configuration.md`。

---

## 快速路径（先看这 6 步）

1. **MC 服务器**：把 `WebGame-*.jar` + `SOYSHTTPOverMC-*.jar` 放进 `plugins/`，重启服务器；首次启动后按 §2.1 把 `plugins/SOYSHTTPOverMC/gateway/policies/tls.yml` 的 `enabled` 改成 `false` 再重启一次（否则云机绑定回调会被挡在 HTTP 426）。
2. **云机**：双击 `cloud-stream-setup.exe` 装好（默认 `C:\Program Files\cloud-stream`）。
3. **ERP**：「客户端管理」上传两个制品——「云游戏客户端」zip、对应主版本的「Java 运行时」zip。
4. **ERP**：「云游戏设备 → 新增」填 `设备地址 = https://<云机IP>:8080` 并选客户端包，**保存即自动绑定**。
5. **ERP**：「云游戏设备 → 更多操作」→「下发更新」推客户端包；「运行参数 → 下发安装到云机」装 JDK。
6. **玩家**：打开 `http://<MC地址>:<端口>/web/plugins/WebGame/cloud/` → 选设备 → 进入云游戏。

---

## 0. 先看懂：角色与一次会话的链路

| 角色 | 是什么 | 干什么 |
| --- | --- | --- |
| **MC 服务器** | Spigot / Paper 服务端 + **WebGame** 插件 + **SOYSHTTPOverMC**（硬依赖）+ **MCERP**（可选，提供 ERP 菜单） | 页面与玩家入口、云游戏会话编排（prepare / 进度 / 揭幕）、设备健康探针、同端口转播 |
| **ERP** | MCERP 网页控制台里的「网页游戏」菜单组（WebGame 注册的 ERP 扩展） | 管理云游戏设备、客户端包与 Java 运行时制品、运行参数 / 显示参数 / 机器参数、下发更新 |
| **云机** | Windows 10/11 x64 + cloud-stream：`stream-server.exe`（:8080）+ `cloud-session-agent.exe`（:8090） | 抓屏 / 编码 / 推流；按 ERP 下发的参数选 Java、起 MC 客户端、看护进程 |
| **玩家** | Chrome / Edge 浏览器 | 打开云游戏页面，选设备，进服，看画面 |
| **制品** | ERP「客户端管理」里的记录 | 云游戏客户端 zip、Java 运行时（JDK）zip |

一次「进入云游戏」发生了什么：

1. 玩家打开 `/web/plugins/WebGame/cloud/`（或门牌 `/cloud/<别名>` / 池 `/cloud/pool/<池名>` / 唯一入口 `/cloud/auto/`），选一台设备点进入。
2. WebGame 校验设备「在线 + 健康 + 空闲 + 口令一致」，向云机 agent 发 `POST http://<云机>:8090/session/prepare`，**带上 ERP 里的运行参数与显示参数**（Java 主版本、堆、JVM/游戏参数、窗口形态等）。
3. agent 按参数从 `<安装根>\resources\game\minecraft\java\jdk-<主版本>\` 选 Java（缺失就拒绝并报 `java_missing`），写 `options.txt` 与实例 display，启动 `resources\game\minecraft\clients\<版本目录>\` 里的 MC 客户端。
4. 客户端自动进服；`stream-server.exe` 抓屏编码；浏览器在「同端口转播」的页面里看直播流。
5. WebGame 以「**来源 IP = 该云机 IP 的进服事件**」为揭开画面的依据（不靠时间猜），遮罩揭开即进入游戏。

---

## 1. 准备清单

### 1.1 MC 服务器

| 项 | 要求 |
| --- | --- |
| 服务端 | Spigot / Paper（插件编译依赖 spigot-api 1.12.2；已在 **1.6.4 / 1.7.10 / 1.12.2 / 1.16.5 / 1.20.1 / 1.21.11 / 26.4** 七档服务端上回归通过） |
| Java | 按服务端版本要求（如 1.12.2 用 Java 8，1.20.1 用 Java 17） |
| 插件 | `WebGame-1.0-SNAPSHOT.jar` + **`SOYSHTTPOverMC-1_12-<x.y.z>.jar`**（硬依赖，缺了 WebGame 不加载）+ `MCERP-*.jar`（可选，要 ERP 菜单就装） |
| 页面端口 | 玩家浏览器能访问 MC 服务器的游戏端口（页面、WS、云游戏转播全走同一个端口） |
| 网络 | **云机 → MC 服务器**的端口放通（云机里的 MC 客户端要进服、云机要回调绑定与上报） |

### 1.2 云机

| 项 | 要求 / 检查方式 |
| --- | --- |
| 系统 | Windows 10 / 11 **x64** |
| 硬件基线 | 4 vCPU / 8 GB 起（见 `docs/density-budget.md`：一台 Windows = 一个实例，CPU 是天花板） |
| 显卡 / 显示 | VMware SVGA 3D 或物理显示器；**分辨率设成要推的尺寸**（默认 1920×1080），显示缩放 100% |
| 交互式桌面 | **必须有一个已登录的桌面会话**：`quser` 能看到 `console` 且状态为「运行中 / Active」。建议配置自动登录；不要停在锁屏。ssh / 服务（session 0）抓不到桌面 |
| VC++ 运行库 | `Test-Path C:\Windows\System32\vcruntime140.dll` 必须为 `True`；缺了装「VC++ 2015-2022 x64 运行库」 |
| 电源 | 关闭睡眠 / 休眠：`powercfg /change standby-timeout-ac 0`、`powercfg /change hibernate-timeout-ac 0` |
| 网络 | 云机能访问 MC 服务器端口；MC 服务器与玩家浏览器能访问云机的 8080 端口 |

### 1.3 ERP 账号

- MCERP 网页控制台可登录；
- 账号为 OP，或被授予 `webgame.erp.*` 权限（见 §2.4）。

### 1.4 端口一览

| 端口 | 方向 | 用途 | 谁来放行 |
| --- | --- | --- | --- |
| **TCP 8080** | 玩家浏览器 / MC 服务器 → 云机 | HTTPS：页面、WS 信令、文件传输、`/api/v1/health` 探针与云端控制面 | 安装器自动建规则 `cloud-stream 8080` |
| **TCP 8090** | MC 服务器 → 云机 | `cloud-session-agent`：会话 prepare / end、客户端与 JDK 下发 | 安装器自动建规则 `cloud-stream agent 8090` + URL ACL |
| UDP 40000–40049 | 浏览器 → 云机 | WebRTC 媒体（`app = 'webrtc'` 时；默认 `mode = 'websockets'` 走 8080，不需要） | 安装器自动建规则 |
| MC 服务器端口 | 云机 → MC 服务器；浏览器 → MC 服务器 | 进服；页面与同端口转播 | 服务器防火墙自行放行 |

### 1.5 产物清单：每个产物做什么、装到哪台设备、装到什么位置

判位置先记三条规则：**插件类 → MC 服务器 `plugins/` 根下；云机端安装包 / 运行文件 → 云机「安装根」（含 `stream-server.exe` 的那一层）；客户端 zip 与 JDK zip 不是直接拷到设备的 → 先传到 ERP「客户端管理」，由 ERP 下发给云机**。玩家端**不需要安装任何东西**，只用浏览器。

#### 1.5.1 需要手工拷到设备上的产物

| 产物 | 做什么用 | 装到哪台设备 | 安装位置（是否固定） |
| --- | --- | --- | --- |
| `WebGame-1.0-SNAPSHOT.jar`（约 18 MB，已内嵌前端 dist） | **WebGame 主插件**：玩家云游戏页 `/web/plugins/WebGame/cloud/` 与 `/cloud/*` 入口、会话编排（prepare / 进度 / 揭幕）、设备健康探针、同端口转播、ERP「网页游戏」后端接口。由 WebGame 仓库构建（见附录 A） | **MC 服务器** | **固定**：`<MC服务器>/plugins/` 根下（`plugins/WebGame-1.0-SNAPSHOT.jar`），不要放进子目录 |
| `SOYSHTTPOverMC-1_12-<版本>.jar`（约 5.9 MB，本轮 1.5.2） | **硬依赖（depend）**：`/erp/*` 网关、同端口转播、HTTP-over-MC 通道。缺了它 WebGame 拒绝加载。来自 WebGame 仓库 `libs/`（版本与 `pom.xml` 的 `soys.version` 一致）或 SOYS 发布 | **MC 服务器** | **固定**：`<MC服务器>/plugins/` 根下，与 WebGame 同级；文件名保留 `SOYSHTTPOverMC-1_12-<版本>.jar` 不要改 |
| `MCERP-1.0-SNAPSHOT.jar`（约 2.8 MB，**可选**） | **可选（softdepend）**：MCERP 网页控制台本体 + 左侧「网页游戏」菜单组。不装时云游戏页与会话端点照常工作，只是没有 ERP 菜单。来自 WebGame 仓库 `libs/` | **MC 服务器**（要 ERP 才装） | **固定**：`<MC服务器>/plugins/` 根下 |
| `cloud-stream-setup.exe`（向导版，**主推**） | **云机端安装包（向导外壳，内含整包）**：自带 `stream-server.exe`、`stream-setting.exe`、`resources\web\selkies-web\` 前端、根目录 `cloud-session-agent.exe`、`ViGEmClient.dll`、`resources\config\stream-config.toml` 模板；向导走完 = 铺文件 + 建防火墙规则 + 建计划任务 + 启动 + 自检。来自 cloud-stream 仓库 `target\output\` | **云机**（Windows 10/11 x64） | **安装根 = 含 `stream-server.exe` 的那一层**。向导里可选，默认 `C:\Program Files\cloud-stream`。下文 `<安装根>` 都指它（`resources\game\minecraft\clients`、`resources\game\minecraft\java` 等相对路径都挂在它下面），**装完不要挪目录/改名** |
| `stream-setting.exe`（便携单文件，约 9 MB，自带整包） | **两个用途**：① 不走向导直接安装（窗口里点「安装 / 修复」或 `--install --yes --dir ...`）；② 装完后的**云机本地工具箱**（查状态 / 修复安装 / 改配置 / 诊断 / 卸载 / 入站规则）。来自 cloud-stream 仓库 `target\output\` | **云机** | 便携单文件本身放哪都行（拷过去双击即可）；**装出来的安装根**默认 `%LOCALAPPDATA%\cloud-stream`（`C:\Users\<当前账户>\AppData\Local\cloud-stream`），`--dir` 可指定任意目录（如 `D:\cloud-stream`）。装完安装器还会把它自己复制成 `<安装根>\stream-setting.exe` |
| `cloud-stream.msi`（批量 / 静默用） | **MSI 外壳**（同一份整包）：`msiexec /qn INSTALLDIR=...` 静默装，适合组策略 / SCCM 批量推送与 msiexec 统一升级卸载。来自 cloud-stream 仓库 `target\output\` | **云机** | 默认安装根 `C:\Program Files\cloud-stream`；`INSTALLDIR=` 指定安装根（如 `INSTALLDIR="D:\Tools\cloud-stream"`，它就是安装根本身，不再追加子目录） |
| `cloud-stream.zip` / `target\output\cloud-stream\`（整包目录 = 运行根） | **手工部署 / 已有安装换文件用的整包**：目录里的内容就是安装根的文件（根目录 `stream-server.exe`、`vcruntime140.dll`、`cloud-session-agent.exe`、`ViGEmClient.dll`、`README.txt`，其余资源都在 `resources\config|web|game|state|logs|diagnostics\` 与 `resources\manifest.json` 下）。**不含 `stream-setting.exe`**（控制台 exe 由安装器铺进安装根）。来自 cloud-stream 仓库 `target\output\` | **云机** | 把包内容铺到**已有**安装根（如 `C:\Program Files\cloud-stream`）并覆盖同名文件；铺之前先停 `MCStreamSrv` / `MCStreamAgent` 两个计划任务。zip 解包出来的顶层就是安装根内容（没有外层目录） |

#### 1.5.2 由安装器 / ERP 自动落位的文件（不用手拷，列出来是为了核对路径）

| 产物 / 文件 | 做什么用 | 在哪台设备 | 位置（固定） |
| --- | --- | --- | --- |
| `<安装根>\cloud-session-agent.exe` | **会话代理（:8090）**：会话 prepare / status / end；按 ERP 下发的参数选 Java、写 `options.txt` 与 display；接收客户端包与 JDK 下发并校验解包 | 云机（安装器自动放，包内自带） | **固定**：`<安装根>\cloud-session-agent.exe`，由计划任务 `MCStreamAgent` 启动 |
| `<安装根>\ViGEmClient.dll` | 虚拟手柄驱动 DLL；`stream-server.exe` 启动时 `LoadLibrary`，**必须与 stream-server.exe 同目录**（缺了只是手柄不可用，服务端会降级） | 云机（安装器自动放，包内自带） | **固定**：`<安装根>\ViGEmClient.dll`（与 `stream-server.exe` 同级） |
| `<安装根>\resources\web\selkies-web\` | 前端静态根：云机直连页（`https://<云机>:8080/`）的页面与信令脚本 | 云机（安装器自动放，包内自带） | **固定**：`<安装根>\resources\web\selkies-web\` |
| `<安装根>\resources\config\stream-config.toml` | 云机配置（端口、分辨率、编码器、kiosk、`auth_token`、`mc_report_*`…键表见 §3.6） | 云机（安装器放模板，之后由 ERP 机器参数 / 绑定流程写入） | **固定**：`<安装根>\resources\config\stream-config.toml` |
| `<安装根>\resources\config\cert.pem` / `<安装根>\resources\config\key.pem` | 云机 HTTPS 自签证书，首次启动自动生成（不用手拷） | 云机（自动生成） | `<安装根>\resources\config\cert.pem`、`<安装根>\resources\config\key.pem` |
| ERP 制品「**云游戏客户端**」zip | MC 客户端包（`versions\`、`libraries\`、`assets\`、`mods\` 等）。**不是直接拷进设备的**：在 ERP「客户端管理」上传 / 填直链 →「云游戏设备 → 更多操作 → 下发更新」由云机 agent 拉取解包 | 上传到 **ERP（MC 服务器上）**，由 ERP 下发落到**云机** | 云机解包到 `<安装根>\resources\game\minecraft\clients\<解包目录>\`（「解包目录」= ERP 里填的目录名，建议 = MC 版本号，如 `1.12.2` / `1.20.1`）；解包后自举生成 `resources\game\minecraft\instances\<id>.json`。单包 > 200 MB 时改走「公网直链」或 ssh 手工放到同一目录 |
| ERP 制品「**Java 运行时**」zip（JDK 8 / 17 / 21 / 25…） | JDK 运行时 zip（含 `release` 与 `bin\javaw.exe`，顶层 `jdk-<主版本>\` 或一层包装目录）。同样 **先上传 ERP** →「运行参数 → 检测云机 Java / 下发安装到云机」下发 | 上传到 **ERP（MC 服务器上）**，由 ERP 下发落到**云机** | 云机解包到**固定路径** `<安装根>\resources\game\minecraft\java\jdk-<主版本>\`。agent 只认这个目录（不认系统 JDK，也不退用更高版本），缺了就报 `java_missing` |
| 玩家端 | 无 | **玩家电脑**（不安装任何东西） | 浏览器访问 `http://<MC地址>:<端口>/web/plugins/WebGame/cloud/` 即可 |

---

## 2. 在 MC 服务器安装 WebGame 插件

### 2.1 放置 jar 并重启

```
<MC服务器>/plugins/
  WebGame-1.0-SNAPSHOT.jar
  SOYSHTTPOverMC-1_12-<版本>.jar     ← 硬依赖
  MCERP-1.0-SNAPSHOT.jar             ← 可选
```

- `SOYSHTTPOverMC` 是 **depend（硬依赖）**：没有它就没有 `/erp/*` 网关与同端口转播，插件不会启动。
- `MCERP` 是 **softdepend**：不装时页面与会话端点照常工作，只是 ERP 左侧不会多出「网页游戏」菜单。
- 替换 jar 后**完整重启**服务器（不要 `/reload`）。
- **SOYS 网关的 TLS 强制策略要关掉**（默认开着会把云机的绑定回调挡在 `HTTP 426 Upgrade Required`）：
  1. 首次启动让 SOYS 生成 `plugins/SOYSHTTPOverMC/gateway/` 后，打开 `gateway/policies/tls.yml`；
  2. 把 `enabled: true` 改成 `enabled: false`（保存）；
  3. 完整重启一次服务器。
  - 原因：云机绑定 / 拉配置 / 上报只走明文 `http://`（`POST /api/plugins/WebGame/cloud/bind`、`GET /cloud/profile`、`POST /cloud/report`），只带 `X-Cloud-Key` 不带 SOYS 登录态；SOYS 默认的 TLS 策略对「未认证 + 明文」请求一律回 `426` 并把地址改写成 https。表现是云机响应里 `sync_error = 同步口令失败/被拒：HTTP 426 {"msg":"Upgrade Required..."}`，ERP 台账 `cloud-bindings.yml` 没有记录、设备记录 `cloud_key` 为空、agent 日志反复刷 `progress push failed ... (426)`。

### 2.2 验证插件已加载

- 控制台 / `logs/latest.log` 出现 WebGame enabled；
- 生成 `plugins/WebGame/config.yml`；
- 生成 `plugins/WebGame/data/` 目录（`cloud-clients.yml`、`cloud-bindings.yml`、`cloud-runtime.yml`、`cloud-display.yml` 等，首次保存时写入）。

### 2.3 `config.yml`：先确认这几项（默认值通常够用）

| 键 | 默认 | 说明 |
| --- | --- | --- |
| `tunnel.public-base` | `""` | 对外访问基址（反代 / CDN / 外网域名时填，如 `https://game.example.com`）。**留空时自动探测本机内网 IPv4**：`server-ip` 为空 / `0.0.0.0` / `::` 时取路由出口网卡地址（取不到再枚举 site-local IPv4，如 `http://192.168.59.129:25574`），都取不到才回退 `127.0.0.1`。启动日志会打印「未配置 tunnel.public-base：…实际对外主机：x.x.x.x」，云机回调就是打到这个地址，首次绑定前先看一眼 |
| `cloud.heartbeat-seconds` / `cloud.ttl-seconds` | 90 / 270 | 设备健康探针周期 / 判离线阈值 |
| `cloud.session-agent-port` | 8090 | 云机上 cloud-session-agent 的端口（改了要同步改云机防火墙） |
| `cloud.same-port-relay` | true | 同端口转播（玩家只访问 MC 端口，不必给云机单独做映射）；关闭则跳转到设备地址 |
| `cloud.probe.trust-all` | true | 默认 **true**：云机自签证书的 SAN 只有本机名 / `127.0.0.1`，不含内网 IP，首次探测用系统信任库必然报 `PKIX path building failed`。开着时探针不校验证书链；等云机上报证书指纹后（见 §4.3 第 5 条）探针自动切为按指纹 pin，不再依赖 trust-all。要严格校验就改 `false` 并配 `trust-store` |
| `cloud.reveal.startup-timeout-seconds` | 180 | 客户端起来后等「云机进服」的兜底超时 |
| `cloud.reveal.min-hold-seconds` | 15 | 进服后至少再压多久才揭幕 |
| `cloud.heartbeat.timeout-seconds` | 30 | 浏览器心跳超时（玩家关页判离）；页面切后台会被节流，觉得误杀就调到 90–120 |
| `cloud.allow-player-select` | true | 玩家是否能在 `/cloud/` 自选设备；false = 直接进排第一的可用设备 |
| `auto-join.enabled` | true | 浏览器里记住过用户名就直接进服，不再弹框 |

### 2.4 权限与指令

- 权限节点（OP 默认放行）：
  - `webgame.erp`（总）、`webgame.erp.cloudclients.list / edit / delete / refresh / force-end / restart`（云游戏设备页）
  - `webgame.cloud.admin`（指令 `/webgame cloud ...`）
- 指令：

```
/webgame cloud status [id]          查看云游戏设备状态
/webgame cloud refresh <id|all>     立即刷新设备探针
/webgame cloud key <id> <key>       手工登记某设备的共享密钥（一般不用，绑定会自动回写）
```

### 2.5 两个页面入口

| 入口 | 地址 | 给谁 |
| --- | --- | --- |
| ERP 管理面 | 登录 MCERP 网页控制台 → 左侧「**网页游戏**」→ 会话监控 / 客户端（客户端管理、Eagler 客户端、云游戏设备）/ 插件配置（核心配置） | 管理员 |
| 玩家云游戏页 | `http://<MC地址>:<端口>/web/plugins/WebGame/cloud/` | 玩家 |

> 玩家还可以用更短的「门牌」入口：`/cloud/<别名>`（别名在 ERP 里给设备配）、`/cloud/pool/<共享设备组名>`（池，自动挑一台空闲）、`/cloud/auto/`（整个集群给我一台空闲的）。

---

## 3. 在云机安装 cloud-stream

### 3.1 云机预检（装之前先过一遍）

```powershell
systeminfo | findstr /C:"OS 名称" /C:"系统类型"     # Windows 10/11 x64
Test-Path C:\Windows\System32\vcruntime140.dll       # 必须 True
quser                                                # 必须看到 console 会话，状态 运行中/Active
Get-NetConnectionProfile | Select-Object InterfaceAlias,NetworkCategory
```

- `vcruntime140.dll` 不存在 → 装 VC++ 2015-2022 x64 运行库（不然双击窗口一闪即退，日志一行都没有）。
- 分辨率：设置 → 系统 → 显示 → `1920×1080`，缩放 `100%`。
- 已登录桌面、未锁屏；建议配置自动登录。

### 3.2 安装（三种方式任选其一）

> 三种外壳（`cloud-stream-setup.exe` / `stream-setting.exe` / `cloud-stream.msi`）装出来的是同一份东西：**安装根**（含 `stream-server.exe` 的目录）。各产物分别装到哪台设备、要放什么位置，见 **§1.5**。

**A. 向导版 `cloud-stream-setup.exe`（第一次装推荐）**

1. 把 `cloud-stream-setup.exe` 拷到云机。
2. 如果文件来自 IM / 网页，先解锁：右键属性 → 勾「解除锁定」，或 PowerShell：
   ```powershell
   Unblock-File .\cloud-stream-setup.exe
   ```
3. 双击，按向导走：选安装目录（默认 `C:\Program Files\cloud-stream`）→ 安装 → 完成后自动执行系统集成（会自己弹一次 UAC）。
4. 装完后不再提供 `stream-setting.exe` 图形工具箱：维护统一走 `cloud-session-agent` 承载的**网页维护中心**——浏览器打开 `http://<云机IP>:8090/admin`（配置 TLS 后为 `https://`），或在 ERP「网页游戏 → 云机 → 更多操作 → 网页维护」中直接操作。首次访问未绑定且未配置 `auth_token` 时开放；绑定或配置令牌后需 `?token=<令牌>`（随后自动换 Cookie）。`stream-setting.exe` 仅保留在安装根供卸载与内部 `--service` 命令调用。

**B. 便携单文件 `stream-setting.exe`**（单文件约 9 MB，整个运行包嵌在里面）

```powershell
.\stream-setting.exe --plan      # 只读预演：看看它打算做什么，不动任何文件（不需要管理员）
# 然后双击 stream-setting.exe → 窗口里点「安装 / 修复」
```

默认装到 `%LOCALAPPDATA%\cloud-stream`（`%LOCALAPPDATA%` 即 `C:\Users\<当前账户>\AppData\Local`），`--dir` 可改：

```powershell
.\stream-setting.exe --install --yes --dir D:\cloud-stream
```

**C. 纯命令行 / 没有桌面的机器（ssh 等）**

```powershell
.\stream-setting.exe --install --yes --dir "C:\Program Files\cloud-stream"
```

安装只针对**当前登录桌面的账户**建交互式任务（不需要输入账户密码，空密码账户也能用）；不要用「另一个管理员身份」去跑 ssh 安装——任务必须落在控制台桌面那个账户上。

### 3.3 安装器替你做了什么

1. 把整包解到 `<安装根>`，并复制 `stream-setting.exe` 自己一份到 `<安装根>`；
2. 放行入站：TCP 8080、ICMP、UDP 40000–40049 及 `stream-server.exe` 程序规则；agent 的 8090 防火墙规则 + `http://+:8090/` URL ACL；
3. 建计划任务 **MCStreamSrv**：`<安装根>\stream-server.exe --run`（交互式令牌；登录时启动 + 每 1 分钟看门狗）；
4. 立刻启动一次，最多等 60 秒，把 `[ok]` / `[fail]` 写进窗口日志面板和 `%ProgramData%\cloud-stream\last-install.txt`；
5. 建计划任务 **MCStreamAgent**：`<安装根>\cloud-session-agent.exe --config ...`，等 8090 应答（日志 `resources\logs\agent.log`）；
6. 跑 `stream-server.exe --selfcheck`，把逐项 PASS / WARN / FAIL 并入安装报告。

### 3.4 装好后的目录（`<安装根>`，每个文件做什么见 §1.5.2）

```
<安装根>\
  stream-server.exe            抓屏 / 编码 / 信令 / HTTP / 文件传输（一个进程）
  stream-setting.exe           工具箱：状态 / 安装修复 / 改配置 / 诊断 / 卸载
  cloud-session-agent.exe      会话代理（:8090）
  ViGEmClient.dll / vcruntime140.dll
  resources\
    config\stream-config.toml  配置（见 §3.6）
    config\cert.pem  key.pem   TLS 自签证书
    web\selkies-web\           前端静态根
    game\minecraft\clients\     MC 客户端（ERP 下发解包到这里）
    game\minecraft\instances\   实例描述（下发客户端后自举生成）
    game\minecraft\java\jdk-<主版本>\  JDK（ERP 下发解包到这里）
    state\binding.json         绑定状态
    logs\stream-server.log / watchdog.log / agent.log
    diagnostics\cloud-stream-facts.txt
    manifest.json
```

其它位置：`%ProgramData%\cloud-stream\last-install.txt`（安装报告）、`%ProgramData%\cloud-stream\uninstall-backup\`（卸载时保存的机器身份：配置 / 证书 / 默认录音设备原值）。

### 3.5 装完自检

```powershell
cd <安装根>
.\stream-server.exe --selfcheck      # 逐项 PASS / WARN / FAIL；有 FAIL 退出码 1，否则 0
curl.exe -sk -o NUL -w "%{http_code}`n" https://127.0.0.1:8080/api/status     # 期望 200
Get-Content .\resources\logs\watchdog.log -Tail 6      # 期望看到 PREFLIGHT listening on 8080 after N probe(s)
(Get-Process stream-server).SessionId        # 必须是 1（交互桌面会话），不能是 0
```

- 全新装完、**还没在 ERP 里绑定/下发客户端**之前，`--selfcheck` 出现几条 FAIL（如 `game_instance 为空`、`clients\ 下还没有客户端`）是**预期**的——继续第 4 节，完成后再跑一次应为 `0 FAIL`。
- 浏览器打开 `https://<云机IP>:8080/`：自签证书会提示「不安全」，点「高级 → 继续前往」；能看到桌面即推流正常。
- 绑定之后可再验 agent：`curl.exe -H "X-Cloud-Key: <共享密钥>" http://<云机IP>:8090/session/status`。`<共享密钥>` 取自云机 `resources\state\binding.json` 的 `token` 字段（同一串也回写在 ERP 设备记录的 `cloud_key`）。绑定成功后即刻生效，**不写回** `stream-config.toml`。

### 3.6 `stream-config.toml` 常用键

| 键 | 模板默认 | 说明 |
| --- | --- | --- |
| `host` / `port` | `0.0.0.0` / `8080` | 监听；8080 也上 HTTPS（同一端口先嗅探再握手） |
| `width` / `height` | 1920 / 1080 | 推流分辨率（以实例为准） |
| `fps` | 60 | 帧率（VMware 虚拟显卡建议 30，见 §3.6 末尾提示） |
| `bitrate` | 2500 | kbps |
| `video_codec` | `'vp9'` | `vp9` / `vp8` |
| `mode` | `'websockets'` | 媒体走 WS（只用 8080）；`webrtc` 才需要 UDP 段 |
| `app` | `'webrtc'` | 页面/信令形态 |
| `tune` | `'tuned'` | 编码器实时参数组 |
| `game` | true | 开游戏托管（`/game/*` 端点）；false 时 ERP 点启动 404 |
| `game_root` | `'games'` | 游戏根（相对安装根） |
| `game_autostart` | false | 服务启动时自动拉客户端；默认关闭，玩家点进入时才起 |
| `taskbar` | `'auto'` | 任务栏：`auto` 跟 kiosk / `always` 有画面就藏 / `never` 不动 |
| `kiosk` / `kiosk_autolock` / `kiosk_policy` / `kiosk_hook` | true | 锁桌面（kiosk）四件套 |
| `tls_cert` / `tls_key` | `cert.pem` / `key.pem` | 自签证书；换机器 IP 后重签（见 `deploy-new-host.md` §3.0） |
| `auth_token` | （绑定后生效，不写回文件） | 共享密钥。WebGame 探针与控制用它，即 `X-Cloud-Key` / `Authorization: Bearer`。绑定时生成后运行时直接接管（文件里那行保持注释即可）；如果文件里手工写了值，则以文件为准 |
| `mc_report` | true | 云机主动向 MC 服务器报到（启动上报） |
| `mc_report_url` / `mc_report_key` | （绑定后写入） | **不要手写**：绑定时 `mc_report_url` 自动改写为 `<服务器地址>/api/plugins/WebGame/cloud/report`；`mc_report_key` 留空时回退用绑定口令 |
| `game_instance` | （自举） | 实例 id；ERP 下发客户端后自举生成，一般不用手改 |

- **绑定后要重启一次 stream-server**：启动上报（版本 / 是否 https / 证书指纹 → WebGame）只在进程启动时跑一次；绑定前起的进程当时 `mc_report_url` 还是空，会跳过上报。绑定成功后重启一次即可补报，设备记录随之补上 `tls_cert_sha256` / `tls_cert_subject`，探针从 trust-all 改走指纹 pin：
  ```powershell
  schtasks /End /TN MCStreamSrv ; schtasks /Run /TN MCStreamSrv
  ```
  验证：`stream-server.log` 出现 `启动上报成功：.../api/plugins/WebGame/cloud/report -> HTTP 200`，或 ERP 设备记录的 `last_report` / `tls_cert_sha256` 已有值。
- 修改方式：ERP「云游戏设备 → 更多操作 → 机器参数」可直接读写（布局类 `dist` / 证书 / 游戏根 与派生类 `mc_report_url` 只读）；或直接编辑 `stream-config.toml`。
- 改完要重启任务才生效：
  ```powershell
  schtasks /End /TN MCStreamSrv ; schtasks /Run /TN MCStreamSrv
  # 或
  .\stream-setting.exe --service stop ; .\stream-setting.exe --service start
  ```
- **画质提示（虚拟机）**：VMware SVGA 3D 没有硬编，DXGI 读回就要 16–18 ms/帧。`fps = 60` + `vp9` 在 4 核虚拟机上跑不满（实测 23–37 fps）。纯 VMware 虚拟机建议把 `fps` 改 30、`video_codec` 改 `vp8`；详见 `docs/roadmap-future.md §9`。

### 3.7 卸载 / 重装 / 清空环境

- 卸载：控制面板「应用和功能」→ cloud-stream → 卸载（向导版）；或 `<安装根>\stream-setting.exe --uninstall`。
- 只读预演：`stream-setting.exe --uninstall --plan`。
- 卸载会：停任务 → 杀进程 → 还默认录音设备 → 删防火墙规则 → 把机器身份存到 `%ProgramData%\cloud-stream\uninstall-backup\` → 删目录。
- 「清空云机环境（重测/重装前）」= 卸载 + 确认 `<安装根>` 已删除 + 重启一次。注意卸载**会连 `resources\game\minecraft\clients\` 与 `resources\game\minecraft\java\` 一起删掉**（它们在安装根里），重装后要重新下发客户端与 JDK。
- 升级：把新版 `cloud-stream-setup.exe` / `stream-setting.exe` 覆盖装到原目录即可（配置与任务保留）。

---

## 4. 在 ERP 里接入云机与资源

> 下面的菜单都在 MCERP 控制台左侧「**网页游戏**」下。
> 建议顺序：**先传制品（4.1 / 4.2）→ 再新增设备并绑定（4.3）→ 再下发（4.4 / 4.5）→ 最后调参数（4.6）**。

### 4.1 上传「云游戏客户端」制品

「网页游戏 → 客户端 → **客户端管理**」→ 点「上传制品」：

| 字段 | 填什么 |
| --- | --- |
| 制品类型 | **云游戏客户端**（保存后不可改，换类型要重新上传） |
| 云游戏来源 | 「上传文件」（zip）或「公网直链」（云机自己下载，不受上传体积限制；首次下载成功后自动回填 sha256） |
| 客户端文件 / 直链地址 | 客户端 zip；直链就填 URL（可选「发布源」`latest.json`，按它自动发现新版本） |
| 名称 / 版本 | 如「1.12.2 整合包」/ 版本号（直链可留空由上游内容派生） |
| 解包目录 | 解包到云机的目录名，如 `1.12.2`；**建议与 `versions\` 下的版本目录同名**（约定 `clients\<ver>\versions\<ver>\`）；填错也能用，首包会按 zip 实际布局校正 |
| 备注 | 随意 |

要点：

- 客户端 zip 根下应是客户端目录内容（`versions\`、`libraries\`、`assets\`、`mods\` 等）。agent 认不出没有 `mods\` 也没有 `versions\` 的包，会拒绝解包。
- ERP 列表里设备行的「MC 版本」取客户端制品的「版本」，没填时回退成「解包目录」。**把「版本」和「解包目录」都填成真实的 MC 版本号**（如 `1.12.2` / `1.20.1` / `26.4`），§4.6 的 Java 主版本自动推荐才准。
- **大包**：单包 > **200 MB** 时 ERP 会警告「超过网关联路安全水位（实测 726 MB 会被网关整包读进内存后 502 / OOM）」。此时改走：**公网直链**，或 ssh 手工把解压后的客户端目录放到云机 `<安装根>\resources\game\minecraft\clients\<解包目录>\`。

### 4.2 上传「Java 运行时」制品

「客户端管理」→「上传制品」：

| 字段 | 填什么 |
| --- | --- |
| 制品类型 | **Java 运行时** |
| 运行时来源 | 「上传 zip 包」或「公网/内网直链」（如 Temurin 的下载地址） |
| Java 主版本 | 8 / 17 / 21 / 25 等（上传 zip 时服务端会核验 zip 内 `release` 的 `JAVA_VERSION` 与主版本一致） |
| JDK zip 包 / 直链 | zip 内须含 JDK 目录（顶层 `jdk-<主版本>\` 或一层包装目录），里面有 `release` 与 `bin\javaw.exe` |
| 云机安装位置 | 固定提示：`<安装根>\resources\game\minecraft\java\jdk-<主版本>`（只读展示） |
| 名称 / 版本 / sha256（可选）/ 备注 | 如「Temurin JDK 21」；sha256 建议填官方发行页给出的值 |

推荐按 MC 版本准备：1.12.2 及以前 → 8；1.17 → 17；1.18–1.20.4 → 17；1.20.5+ → 21；26.x → 25。
（ERP 的「Java 主版本 = 0」会按客户端版本自动推荐；云机只认 `resources\game\minecraft\java\jdk-<主版本>`，不认系统 JDK，也禁止退用更高版本。）

### 4.3 新增「云游戏设备」并完成绑定

「网页游戏 → 客户端 → **云游戏设备**」→「新增」：

| 字段 | 填什么 |
| --- | --- |
| 名称 | 如「云机 192.168.59.130」 |
| **设备地址**（必填） | `https://<云机IP>:8080`（完整串；用自签证书就是 https；也支持带端口/路径） |
| **客户端包**（必填） | 下拉选 §4.1 的云游戏客户端制品 |
| 别名 | 可留空；填了就是玩家门牌 `/cloud/<别名>`（与固定子路径冲突的词不可用，如 `auto`、`pool`） |
| 共享设备组名 | 可留空（= 该设备自成一池）；填了同组同名机器构成一个池 `/cloud/pool/<组名>` |
| 标签 | 纯展示 |
| 启用 | 开 |

保存后会发生什么：

1. 设备写入 `plugins/WebGame/data/cloud-clients.yml`，列表出现该行；
2. 前端**自动发起绑定**：WebGame 调云机 `https://<云机>:8080/api/v1/control/binding/request`（http/https 互通）→ 云机生成 32 位共享密钥并回调 MC 服务器 `POST /api/plugins/WebGame/cloud/bind`（**云机只会用 `http://` 明文回调**，回调地址取 `tunnel.public-base`，留空时自动探测本机内网 IPv4；SOYS 的 TLS 强制策略必须已按 §2.1 关掉，否则这一步会被 `426 Upgrade Required` 挡掉）；
3. 台账 `plugins/WebGame/data/cloud-bindings.yml` 记录绑定；`cloud_key` 回写进设备记录；云机侧写入 `resources\state\binding.json` 并把 `mc_report_url` 改写进 `stream-config.toml`（共享密钥 `auth_token` **不写回文件**，运行时按 `resources\state\binding.json` 的口令即刻生效）；
4. 「云机归属」列变成「**已绑定** + 机器名」；「运行状态」列一轮探针（约 90 s）后变「在线」；
5. （建议）重启一次云机 stream-server 完成启动上报（`schtasks /End /TN MCStreamSrv ; schtasks /Run /TN MCStreamSrv`，见 §3.6）：上报成功后设备记录补上 `tls_cert_sha256` / `tls_cert_subject`，探针自动改为按证书指纹 pin。刚重启的一瞬间偶尔会有一轮「不可达：connect timed out」，下一轮自动恢复在线，不用处理。

如果「云机归属」仍是「未绑定」：点该行的「绑定」重发；或点「密钥」查看 / 更新共享密钥；「解约」用于把机器让给别人（会通知云机清空归属；**解约后再绑出新口令，要在云机重启一次 agent 才会认新口令**，见 §7）。绑定报错先看 §7 对应行：页面提示 `Unexpected end of file from server` / `PKIX path building failed`，多半是插件不含 trust-all 默认 true 的改动（需 ≥ e2bae1c）；云机 `resources\state\binding.json` 的 `sync_error` 是 `HTTP 426 Upgrade Required`，则是 SOYS 网关 TLS 强制策略还没关（§2.1）。
「运行状态」列取值：在线 / 离线 / 健康异常（8080 通但 health 503）/ 密钥不符（401）/ 未探测。

### 4.4 下发客户端包到云机

「云游戏设备」行 →「**更多操作 → 下发更新**」→ 选「目标设备」「客户端包」→ 确认信息里核对版本与解包目录 → 提交。

- 云机 agent 在后台下载 / 校验 / 解包 / 换目录，**进度列每 5 秒刷新**（下载有百分比；校验解包段无百分比）；
- 下发期间机器不能起新会话，正在占用时会被拒绝；
- 下发成功后设备记录的「期望客户端包」会改写成这次选的包（它是玩家进入时的**版本闸门**：云机实际版本与期望不一致会提示更新）；
- 下发完成后：云机 `resources\game\minecraft\clients\<解包目录>\` 出现，并自举生成 `resources\game\minecraft\instances\<id>.json`（实例描述）。

### 4.5 下发 Java 运行时到云机

「云游戏设备」行 →「**更多操作 → 运行参数**」→ 顶部卡片「**云机 Java 运行时（只认 `resources\game\minecraft\java\jdk-<主版本>`）**」：

1. 点「**检测云机 Java**」→ 看到资源目录、已安装的 `Java N` 标签、当前生效主版本；
2. 若显示「当前生效 Java x 未安装在 resources\game\minecraft\java 下，启动会被拒绝（java_missing）」→ 下方选择 Java 运行时制品（可勾「强制重装」）→ 点「**下发安装到云机**」；
3. 看进度条到 `done`，目录显示 `...\resources\game\minecraft\java\jdk-<主版本>`。

### 4.6 运行参数 / 显示参数 / 机器参数

都从「云游戏设备」行的「更多操作」进入；**不选设备直接点页面顶部的入口 = 全局默认**（对未单独配置的云机生效）。

**运行参数**（弹窗标题「运行参数 · <设备名>」）：

> 所有参数由服务端下发，云机不再自行决定 Java 版本或启动参数。**保存** = 下次会话生效；**保存并重启当前会话** = 立即重启该云机正在运行的客户端，玩家网页会出现「客户端发生改动，正在重启…」遮罩，重新进服后自动揭开。示例：**回落全局默认**。

| 字段 | 说明 |
| --- | --- |
| Java 主版本 | `0` = 按客户端版本自动推荐（面板会显示当前客户端版本 / 推荐值 / 生效值） |
| 堆内存 (MB) | 写 `-Xmx`（`-Xms` 同值） |
| JVM 参数 | 每行一条；1.16–1.19 会自动附带离线社交绕过参数（`-Dminecraft.api.*`），你写的同名 `-D` 放后面会覆盖它 |
| 游戏参数 | 每行一条，支持 `{target}`（host:port）、`{host}`、`{port}`；**留空 = 按版本自动进服**（面板上有「填入推荐参数」） |
| options 渲染距离 / 开关 / 附加项 | 写进客户端 `options.txt`；附加项每行 `key:value`（`fullscreen` 与 `version` 由显示参数 / 版本流程接管） |
| 守护 / 重启参数 | 停服超时（秒）、重拉次数、重拉间隔（秒） |
| 高级覆盖 | `mainClass` / `tweakClass`，一般留空 |

**显示参数**（「显示参数 · <设备名>」）：全屏形态（`exclusive` 真全屏 / `windowed` 调试）、窗口尺寸（0 跟随串流）、任务栏（`always` 一定藏 / `auto` 跟 kiosk / `never` 不动）、GUI 缩放、帧率上限。**保存后下一次会话生效**（启动前写进 `options.txt` 与实例 display，跑到一半不改）。

**机器参数**（「机器参数 · <设备名>」）：读写云机上的 `stream-config.toml`。可写项保存后需重启云机服务（或下次启动）才生效；布局类（`dist` / 证书 / 游戏根）与派生类（`mc_report_url`）只读，原因写在每行说明里。

---

## 5. 玩家怎么用（端到端验证）

### 5.1 入口

- 选择页：`http://<MC地址>:<端口>/web/plugins/WebGame/cloud/`
- 门牌：`/cloud/<别名>`；池：`/cloud/pool/<组名>`；唯一入口：`/cloud/auto/`

### 5.2 一次完整会话

1. 打开页面 → 看到设备卡片（名称 / 标签 / 在线状态）→ 点「进入云游戏」；
2. 进度遮罩依次：等待 prepare → 启动客户端 → 连服务器 → **进服事件（来源 IP = 该云机 IP）** → 页面报「画面已载入」→ 最终揭幕；
3. 看到云机的 MC 画面即成功（一台云机同一时刻只服务一个玩家，占用期间别的玩家看到「占用」）；
4. 玩家关页 / 超时心跳 → 服务端结束会话、释放机器；管理员也可「强制结束会话」。

### 5.3 管理员日常动作

| 动作 | 在哪 |
| --- | --- |
| 看谁在用、踢 WS 会话 | 「会话监控」 |
| 刷新设备状态 | 云游戏设备 →「刷新」或 `/webgame cloud refresh all` |
| 强制结束会话 / 重启云机游戏 | 云游戏设备 → 更多操作 →「强制结束会话」「重启云机游戏」 |
| 打开玩家页 / 复制入口 | 云游戏设备 → 更多操作 →「打开页面」「复制入口」 |
| 启用/停用、设为默认、排序、管理范围 | 云游戏设备列表的开关 / 更多操作 |
| 允许玩家自选设备 | 云游戏设备页顶部开关 |

---

## 6. 验收清单（逐条打勾即完成安装）

**云机本地**

- [ ] `stream-server.exe --selfcheck` → `0 FAIL`
- [ ] `curl.exe -sk -o NUL -w "%{http_code}" https://127.0.0.1:8080/api/status` → `200`
- [ ] `resources\logs\watchdog.log` 末尾有 `PREFLIGHT listening on 8080 after N probe(s)`
- [ ] `(Get-Process stream-server).SessionId` 为 1（交互桌面）
- [ ] 浏览器 `https://<云机IP>:8080/` 能出桌面
- [ ] `https://<云机IP>:8080/api/v1/health` 返回 `ok: true`（绑定后带 `X-Cloud-Key` / `Authorization: Bearer`）
- [ ] `curl.exe -H "X-Cloud-Key: <resources\state\binding.json 里的 token>" http://<云机IP>:8090/session/status` 有应答

**ERP**

- [ ] 「客户端管理」里有云游戏客户端制品（MC 版本回显正确）和对应 Java 主版本的 Java 运行时制品
- [ ] 「云游戏设备」该行：运行状态=在线、云机归属=已绑定、MC 版本有值
- [ ] 绑定台账 `plugins/WebGame/data/cloud-bindings.yml` 有该机记录，设备记录 `cloud_key` 非空
- [ ] 重启过一次云机 stream-server 后，设备记录 `tls_cert_sha256` / `last_report` 有值（探针已切指纹 pin）
- [ ] 「更多操作 → 运行参数」检测云机 Java：已安装含所需主版本

**端到端**

- [ ] 玩家打开 `/web/plugins/WebGame/cloud/` → 选设备 → 遮罩揭开后看到 MC 画面
- [ ] MC 服务器在线列表出现该玩家（来源 IP = 云机 IP）

> 辅助脚本：`WebGame\tools\cloud-onboard\Test-CloudHost.ps1`（查 TCP / agent / stream，`-StartSession -Browser` 还能起会话并用 Edge/Chrome 检查 `<video>` 是否真出帧；用法见同目录 README）。

---

## 7. 常见故障排查

| 现象 | 原因 | 处理 |
| --- | --- | --- |
| 双击安装包一闪而退 | 缺 `vcruntime140.dll`，或文件被 SmartScreen 拦 | 装 VC++ 运行库；`Unblock-File` 后重试 |
| 安装 `[fail]` / `PREFLIGHT NOT listening` | 8080 被占 / 任务没起来 | 看 `resources\logs\stream-server.log`、`resources\logs\watchdog.log`；`stream-server.exe --diagnose` 看九节原始事实 |
| 别的机器 `curl -k https://<云机IP>:8080` 超时 | 入站规则没建上 | 管理员运行 `<安装根>\stream-setting.exe --inbound` |
| 浏览器进 8080 提示隐私错误 | 自签证书 | 点「高级 → 继续前往」；换机器 IP 后重签证书 |
| ERP 运行状态「离线」 | 网络不通 / 未装 / 未被探测 | 看该行「原因」列；先确认云机 8080 可达；点「刷新」 |
| ERP 运行状态「密钥不符」 | 台账 `cloud_key` 与云机 `resources\state\binding.json` 的 `token` 不一致 | 设备行「绑定」重发；或「密钥」里更新 |
| 新增云机保存时报 `云机未接受绑定：SocketException: Unexpected end of file from server`，刷新又提示 `TLS 证书校验失败：PKIX path building failed` | `trust-all` 还是旧默认 `false`：探针用系统信任库校云机自签证书（SAN 只有主机名 / `127.0.0.1`）必然失败；绑定控制通道又降级到明文 http 打 TLS 端口，错误被掩盖成 EOF | 换 WebGame `≥ e2bae1c`（`trust-all` 默认真、`public-base` 留空自动探测内网 IPv4）；重启 MC 服务器后到「核心配置」确认 `cloud.probe.trust-all: true`、启动日志「实际对外主机」是内网 IP 而不是 `127.0.0.1` |
| 绑定回调失败，云机 `resources\state\binding.json` 里 `sync_error = HTTP 426 Upgrade Required`；ERP 台账无记录、`cloud_key` 为空；云机日志刷 `progress push failed ... (426)` | SOYS 网关默认开着 TLS 强制策略（`gateway/policies/tls.yml`），挡掉云机只带 `X-Cloud-Key` 的明文回调 | 按 §2.1 把 `plugins/SOYSHTTPOverMC/gateway/policies/tls.yml` 的 `enabled` 改 `false` 并完整重启 MC 服务器；若之前半绑定过，先在 ERP 点「解约」再点「绑定」 |
| 绑定成功、设备在线，但设备记录 `tls_cert_sha256` 一直为空 | stream-server 是在绑定之前启动的，启动上报当时 `mc_report_url` 为空被跳过（上报只在进程启动时跑一次） | 绑定后重启一次云机 stream-server（`schtasks /End /TN MCStreamSrv ; schtasks /Run /TN MCStreamSrv`）或等 ERP 机器参数保存后的重启，让 `启动上报成功` 出现 |
| 「解约」后重新绑定，ERP 下发更新 / 启动会话报 `401 unauthorized`（或运行状态「密钥不符」） | `cloud-session-agent` 只在启动时读一次 `resources\state\binding.json` 的口令；重新绑定会换新口令，旧进程还拿着上一把 | 云机上重启 agent：`Stop-Process -Name cloud-session-agent -Force`（计划任务 `MCStreamAgent` 每分钟会自动拉起，等 ≤1 分钟；想立刻起就再 `schtasks /Run /TN MCStreamAgent`）。全新安装首次绑定不受影响：未绑定前 agent 拿不到口令会自己退出，计划任务每分钟重试，绑定后下一次触发（≤1 分钟）自动带着新口令起来 |
| ERP 运行状态「健康异常」 | 8080 通但 `/api/v1/health` 返回 503 | 桌面会话 / 编码器没起来：`quser`、看 `stream-server.log` |
| ERP 点启动「操作失败」/ 404 | `game = false`，或 `game_instance` 为空（还没下发客户端），或 `clients\` 为空 | `stream-config.toml` 设 `game = true`；按 §4.4 下发客户端 |
| 提示 `java_missing` | `resources\game\minecraft\java\jdk-<主版本>\` 不存在 | §4.5 下发 Java 运行时；或核对运行参数里的 Java 主版本 |
| 玩家一直停在遮罩，最后超时结束 | 云机客户端没进服（IP 不符 / 进服失败 / 服务器拒入） | 看 MC 服务器日志与在线列表；确认 `cloud.reveal.startup-timeout-seconds`；检查 `plugins/WebGame/config.yml` 的 `tunnel.public-base` / 服务器地址 |
| 进服后掉线，页面已揭幕 | 1.20.1 冷世界加载超过客户端 30 s 超时（已自动重试一次）；或 **1.16.5 及更老客户端的自动进服竞态**（已知问题，老版 `--server` 自动进服可能抢在资源重载前） | 1.20.1 无需处理（`join-retry-enabled` 自动重拉一次）；1.16.5 属已知缺陷，待修 |
| 保存并重启后玩家页面出现「客户端发生改动，正在重启…」 | 正常现象 | 重新进服后自动揭幕，无需干预 |
| WebRTC 模式「媒体路径失败」 | UDP 40000–40049 没放行 | `--inbound` 补规则；或 `mode = 'websockets'` |
| 画面黑屏 / 只有 1024×768 | 进程在 session 0；或分辨率/显卡不对 | 确认任务跑在登录桌面账户、`(Get-Process stream-server).SessionId = 1`；设分辨率 1920×1080 |
| 大包下发失败（502 / 进度卡 0） | 包 > 200 MB 超网关水位 | 改公网直链，或 ssh 直送 `<安装根>\resources\game\minecraft\clients\<解包目录>\` |

更多诊断：`stream-server.exe --diagnose`、`stream-setting.exe --diagnose`、`--selfcheck`、`--print-config`；配置改坏用 `--ops rollback` 回上一份快照。

---

## 8. 附录 A：安装产物怎么构建（给构建者）

**WebGame 插件**（`D:\...\WebGame`，Maven + Vue 前端）

```powershell
cd web
npm ci
npm run build:prod          # 产出 web/dist（会被打进插件 dist/）
cd ..
mvn -DskipTests clean package   # 产出 target/WebGame-1.0-SNAPSHOT.jar（约 18 MB）
```

- `pom.xml` 的 `soys.version` / `mcerp.version` 指向 `libs/` 下的本地 jar：`SOYSHTTPOverMC-1_12-<版本>.jar`、`MCERP-1.0-SNAPSHOT.jar`。
- **`clean` 不能省**：`target\classes\dist` 会残留上一次的前端构建（再加运行时生成的旧文件），不带 `clean` 的 `package` 打出来的 jar 会重复膨胀（实测 35 MB）。换 `soys.version` 后也一样要 `clean package`。
- 部署：把 `WebGame-1.0-SNAPSHOT.jar` + `SOYSHTTPOverMC-1_12-<版本>.jar`（+ 可选 `MCERP`）放进服务端 `plugins/` 根下，重启（见 §2.1）。

**cloud-stream 安装包**（cloud-stream 仓库，Rust + `selkies-web` 前端）

```powershell
pwsh toolchain/build.ps1 -Task build -CargoArgs --release   # 需要 MSVC（VS Build Tools）—— 直接 cargo build 没有 link.exe
pwsh toolchain/deploy.ps1 -PackageOnly                       # 只构建 + 打包，不连被控机；产物汇总到 target\output\
# 产物（target\output\）：
#   stream-setting.exe          便携单文件安装器 + 云机本地工具箱（自带整包）
#   cloud-stream-setup.exe      Inno 向导版（需要 ISCC；主推）
#   cloud-stream.msi            WiX MSI（需要 WiX；批量 / 静默）
#   cloud-stream\               解开后的运行根（= 云机安装根内容）
#   cloud-stream.zip            上面这个目录的 zip
# 云机会话代理（直接放在 <安装根>\ 根目录）单独构建：
pwsh toolchain\build-cloud-session-agent.ps1
```

- 缺 ISCC / WiX 时 `deploy.ps1 -PackageOnly` 只会提示并跳过对应外壳，不影响 `stream-setting.exe` / `cloud-stream\` / `cloud-stream.zip`。
- 构建机依赖（Rust 1.75、VS Build Tools、vcpkg（`libyuv` + `libvpx[realtime]` 静态库）、LLVM（`LIBCLANG_PATH`）、CMake/Ninja/Python、libopus、Node 22、pwsh7）见 `docs/deploy-new-host.md §2`；更细的部署选项见 `docs/deploy-one-click.md`、`docs/operations-install.md`。
- 各产物分别拷到哪台设备、什么位置，见 §1.5。

## 9. 附录 B：速查

| 东西 | 位置 |
| --- | --- |
| MC 插件与数据 | `plugins/WebGame/`（`config.yml`、`data/cloud-clients.yml`、`data/cloud-bindings.yml`、`data/cloud-runtime.yml`、`data/cloud-display.yml`） |
| ERP 路由前缀 | `/api/plugins/WebGame/erp/*`（云游戏设备 `/erp/cloud-clients/*`；绑定 `/erp/cloud-bindings/*`；客户端制品 `/erp/client-packages/*`；云端运行参数 `/erp/cloud-runtime/*` 等） |
| 玩家页面 | `/web/plugins/WebGame/cloud/`、`/cloud/<别名>`、`/cloud/pool/<池名>`、`/cloud/auto/` |
| 云机 stream-server | `https://<云机>:8080`（页面 / `/api/status` / `/api/v1/health` / `/api/v1/control/*`） |
| 云机 agent | `http://<云机>:8090`（`/session/prepare`、`/session/status`、`/session/end`、客户端与 JDK 下发等，`X-Cloud-Key` 鉴权） |
| 云机安装根 | 向导版默认 `C:\Program Files\cloud-stream`；便携单文件默认 `%LOCALAPPDATA%\cloud-stream` |
| 云机计划任务 | `MCStreamSrv`（`stream-server.exe --run`）、`MCStreamAgent`（`cloud-session-agent.exe --config ...`） |
| 云机目录 | `resources\game\minecraft\clients\<解包目录>\`、`resources\game\minecraft\instances\<id>.json`、`resources\game\minecraft\java\jdk-<主版本>\`、`logs\`、`resources\state\binding.json` |
| 云机安装报告 / 卸载备份 | `%ProgramData%\cloud-stream\last-install.txt` / `%ProgramData%\cloud-stream\uninstall-backup\` |