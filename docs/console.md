# 云机网页维护中心（cloud-session-agent `/admin`）

从 #16 起，`stream-setting.exe` 图形工具箱不再是日常维护入口，也不在开始菜单/桌面创建快捷方式。维护入口统一由 `cloud-session-agent`（默认端口 8090）承载的网页控制台提供，替代原工具箱：

- 打开 `http://<云机IP>:8090/admin`（配置 TLS 后 `https://<云机IP>:8090/admin`），或在 ERP「网页游戏 → 云机 → 更多操作 → 网页维护」中打开；
- 同一端口支持 HTTP/HTTPS 自动识别，证书复用云机已有的 `cert.pem` / `key.pem`；
- 门禁与 `binding::gate` 对齐：**未绑定且未显式配置 `auth_token` → 开放；已绑定或配置 `auth_token` → 除公开页外必须令牌**，解绑后重新开放；
- 首次可用 `?token=<令牌>` 进入（支持 `X-Cloud-Key`、`Authorization: Bearer`），随后自动换 Cookie 继续访问；令牌不写入日志与审计；
- 公开端点：`/health`、`/admin`、`/admin/api/meta`、`/admin/api/login`；`binding/status` 保持公开，`binding/unbind` 必须携带绑定令牌或 `X-Cloud-Key`，已绑定机器不允许匿名改绑。

## 页面与 API 能力

| 能力 | 页面 | 管理 API | 说明 |
| --- | --- | --- | --- |
| 概览 | 概览 | `GET /admin/api/overview` | 进程/会话/绑定/任务/GPU/磁盘摘要 |
| 服务控制 | 概览与服务 | `POST /admin/api/service` | `{action: start\|stop\|restart}`，调用 `stream-setting.exe --service` |
| 配置读写 | 配置 | `GET/POST /admin/api/config` | 调用 `stream-server --ops config-get/config-set`，密钥只读占位符 |
| 日志 | 日志 | `GET /admin/api/logs?name=&lines=`、`/logs/download` | 按文件看尾部并下载；不返回令牌 |
| 诊断 | 诊断与更新 | `POST /admin/api/diagnose`、`/diagnose/download` | 调用 `stream-server --diagnose`，产出 `cloud-stream-facts.txt` |
| 更新 | 诊断与更新 | `GET /admin/api/update/check`、`POST /admin/api/update/apply` | 复用 `--update check/apply` |
| 解绑 | 概览 | `POST /admin/api/binding/unbind` | 删除绑定并重新开放未绑定门禁 |
| 清理运行环境 | 概览 | `POST /admin/api/env/clear` | 需确认；仅清理 saves 非 default、非当前实例 json、session 文件，保留 clients 与 Java |
| 审计 | 审计 | `GET /admin/api/audit` | 记录写 `logs/agent-audit.log` |

## ERP 代理入口（WebGame #10）

ERP 不把 `cloud_key` 下发到浏览器，而是经后端代理转发维护操作：

- `GET /erp/cloud-clients/maintenance/link?id=`：返回带令牌的维护页直连地址（服务端拼好，页面只打开不落日志）；
- `POST /erp/cloud-clients/maintenance/proxy?id=&api=&name=&value=&lines=`：`api` 走白名单（`overview/config/config/set/service/logs/diagnose/update/check/update/apply/binding/binding/unbind/env/clear/audit`），由 WebGame 通过既有 8090 控制通道转发并附带 `X-Cloud-Key`。

配置项（WebGame `config.yml`）：

- `cloud.session-agent-scheme` / `cloud.session-agent-scheme.<clientId>`：`http`（默认，兼容旧设备）或 `https`；
- `cloud.session-agent-port` / 按设备覆盖：agent 端口，默认 `8090`；
- `cloud.session-agent-public-base` / 按设备覆盖：管理员外网访问时的公开 base，留空时按 scheme + 云机 IP + 端口生成。

## 保留的旧入口

- `<安装根>\stream-setting.exe` 仍在运行根中，供卸载流程与内部 `--service` 调用；
- 旧版工具箱图形界面的说明归档在 `docs/console-legacy.md`；
- 旧安装器创建的「cloud-stream 工具箱」开始菜单快捷方式与桌面快捷方式会在升级时由 `[InstallDelete]` 清理。
