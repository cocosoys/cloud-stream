# 绑定与画质：契约、部署与归属

- 结论先行：**绑定**是"地址即主键"的两态关系，云机侧与游戏服侧各一半，缺一半就只剩本地自嗨；
  **画质**是三档预设，触发一个脚本改 `options.txt` 再按策略重启。
- 对应提交：`747ee1c`（binding）、`73edcab`（quality）、本轮补齐服务端与前端归属。

---

## 1. 绑定（binding）

### 1.1 状态机

```
unbound ──bind()──▶ bound ──unbind()──▶ unbound
                       │
                       └─ 绑定键 = 服务器地址（http://host:port）
                          机器名只是"同一台机器换地址"时收敛用的线索
```

没有 pending、没有 TTL。**绑上就一直绑着**，直到云机自己解约或管理员在 ERP 强拆。
E2B 这类沙箱地址会漂移，这件事由管理员手填地址解决，不做定时探测判死 ——
"地址失效"和"机器死了"在协议层无法区分，自动判定只会误伤正在服务的机器。

### 1.2 云机侧端点（stream-server）

| 端点 | 作用 | 说明 |
|---|---|---|
| `POST /api/v1/control/binding/status` | 查本地状态 | 页面/健康报告用，不含口令 |
| `POST /api/v1/control/binding/request` | 绑定前置检查 | 地址归一化与可用性 |
| `POST /api/v1/control/binding/bind` | 建立/重绑 | 已绑在**同一地址**是幂等；已绑在别人身上 409 |
| `POST /api/v1/control/binding/unbind` | 解约 | **先落盘再通知**，通知失败只记 sync_error |

状态文件：`<运行根>/state/binding.json`（0600）。口令 32 字符，只往"云机→服"方向送，
页面与 `/api/v1/health` 的 `binding` 段永远只有掩码级信息。

未绑定时 `Upload/Files/Switch` 一律 409 `binding_required` —— 一台没主的机器不接受任何改配置请求。

### 1.3 游戏服侧端点（WebGame）

| 端点 | 鉴权 | 语义 |
|---|---|---|
| `POST /api/plugins/WebGame/cloud/bind` | 地址 TOFU + 机器名冲突检查 | 登记或幂等更新；同地址换机器 **409** |
| `POST /api/plugins/WebGame/cloud/unbind` | 机器名对齐 | 幂等（没有记录也算成功） |
| `GET /api/plugins/WebGame/cloud/profile?address=` | 头 `X-Cloud-Key` 必须与记录一致 | 下发整份配置；不匹配 **401** |
| `GET /erp/cloud-bindings/list` | `webgame.erp.cloudclients.list` | 台账，口令掩码 |
| `POST /erp/cloud-bindings/save` | `webgame.erp.cloudclients.edit` | 保存白名单配置，版本号 +1 |
| `POST /erp/cloud-bindings/remove?id=` | `webgame.erp.cloudclients.delete` | 管理员强拆 |

请求体（绑定）：

```json
{"state":"bound","address":"http://192.168.59.128:8080","token":"<32 字符>",
 "name":"测试服","machine":"DESKTOP-0L2MMH3","since":1765000000,
 "client":"cloud-stream","version":"0.4.1"}
```

回包是 SOYS 的 `AjaxResult` 信封 `{code,msg,data}`，`data` 里给 `revision`。
**云机侧必须同时看 HTTP 状态与 `code`**：网关会把业务失败也包在 200 里，
只看状态码就会把 409 记成"口令已同步"，然后下发一路 401。

台账落点：`plugins/WebGame/data/cloud-bindings.yml`（MySQL 模式下对应 `cloud-bindings` 表，
`address` 唯一键）。字段：`address / machine / token / serverName / since / revision / profile / updatedAt`。

### 1.4 下发白名单

只下发这 14 项（顺序即表单顺序）：

```
width height fps bitrate keyframe_secs repeat_every
video_codec encoder mode input_policy display taskbar no_hdr mic_default_device
```

**永不下发**：`port`、`auth_token`、`tls_*`、`dist`、`upload_dir`、`log`、`mc_report_url/ip`。
理由不是"暂时没做"，而是这些是自举项：改了端口云机当场失联，改了上报地址心跳就指向别处，
改了 `dist` 页面指向不存在的目录。

配置以 `key=value` 行存储（不用 JSON 存库：本项目没有可靠 JSON 解析器，且 YAML/MySQL
都只需要一个长文本列）。应用时逐键写 `config.toml`，**失败不回滚** ——
上一版是能跑的，为了一份拉到一半的配置把它换掉，等于拿正在服务的机器赌网络。

写盘后进程未重启时 `restart_required=true`（比较 `applied_at` 与本进程启动时刻）。

---

## 2. 画质（quality）

```
POST /api/v1/control/quality/{high|balanced|turbo}
```

| 档位 | 含义 | 实测（E2B 8C8G / 1280×720 / llvmpipe） |
|---|---|---|
| `high` | RD4 + 平滑光照 + fancy + mipmap4 | ~35 fps |
| `balanced` | RD4 + 快速画质（fancy/ao/mipmap 全关） | ~55 fps |
| `turbo` | RD3 + 快速画质 | 85–95 fps |

脚本：`CLOUD_STREAM_QUALITY_SCRIPT`，默认 `/home/user/mc-presets/mc-quality.py`。
**源码已入仓**：[`res/presets/mc-quality.py`](../res/presets/mc-quality.py)，部署时放到上面那个路径：

```bash
install -D -m 755 res/presets/mc-quality.py /home/user/mc-presets/mc-quality.py
```

缺脚本时端点返回 404 并说明"这台机器没配档位"，而不是假装切了。

重启策略（切档后如何生效）：

1. 托管了游戏（`game=true`）→ `restart=game`，只重启游戏进程，桌面与会话不动；
2. 配了 `CLOUD_STREAM_QUALITY_RESTART` → `restart=command`；
3. 都没有 → `restart=required`，回给页面由玩家/运维决定何时重启。

---

## 3. 前端归属：overlays 在前端仓库

`web-quality.js` / `web-binding.js` 是**前端 UI**，源码现在在
`cloud-stream-web:addons/selkies-dashboard/src/overlays/`，由 `copy-overlays.js`
在 `postbuild` 阶段复制到 `dist/overlays/`（固定文件名，因为注入的 `<script src>` 要指向它）。

出包链路：

```
selkies-dashboard  npm run build
        └─ dist/overlays/web-quality.js
           dist/overlays/web-binding.js
                │
                ▼  （deploy 打包为 selkies-web.zip）
res/runtime-pkg/apply-web-patch.py
        ├─ overlays/*.js 从 bundle 自身取（不再有第二份源码）
        ├─ web-keepalive.js 仍由本仓库提供（重连协议，不属于 UI）
        └─ 在 index.html 的 </body> 前插入三条 <script>
                ▼
res/runtime-pkg/selkies-web-patched.zip
```

`web-keepalive.js` 留在本仓库是有意的：它接管重连与会话生命周期，和 `stream-server`
一起演进；把它放进前端仓库会让"前端版本"与"服务端版本"必须同步升级。

如果 bundle 里没有 `overlays/*.js`，补丁脚本会退回本仓库同名文件并打印 `legacy:` 警告；
两边都没有则**直接失败**，不会静默产出一个少一个面板的包。

---

## 4. 自检清单

- [ ] 云机 `GET /api/v1/health` 的 `binding.state` 为 `unbound` 时，`Upload/Files/Switch` 返回 409。
- [ ] 绑定时口令只在云机 → 服方向出现；页面 HTML、`/health`、ERP 列表都看不到明文。
- [ ] 同地址第二台机器绑 → 409，且云机日志里 `sync_error` 写明"业务码 409"。
- [ ] 解绑后云机本地 `state/binding.json` 立刻变 `unbound`（通知失败也要变）。
- [ ] `profile` 下发后 `revision` 递增；改一个白名单键，云机重启后生效且 `restart_required` 归零。
- [ ] 三档画质切换后 `restart` 字段分别为 `game` / `command` / `required`。
- [ ] 前端包 `overlays/` 下有两个脚本、`index.html` 尾部有三条 `<script>`。
