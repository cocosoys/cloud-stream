# cloud-stream 被控端运行件（哪些进仓库、哪些跟着机器走）

这份文档回答一个问题：**换一台云主机，要往安装目录（默认 `C:\Program Files\cloud-stream`）放什么，才能真的串出画面？**
以前这个问题没有答案——组件散在云机工作区、selkies 前端只在某台机器的目录里、远端
`config.toml` 与本仓库模板已经漂移（模板 `fps = 60`，线上 30）。现在拆成三类：

| 类别 | 进仓库？ | 位置 | 谁负责 |
| --- | --- | --- | --- |
| 我们自己写的可执行件 | 是（源码 + 构建脚本） | `tools/`、`toolchain/` | 本仓库 |
| 第三方发行产物（selkies 前端） | 是（一个 zip + 哈希） | `res/runtime-pkg/selkies-web.zip` | 本仓库 |
| 站点/机器相关配置与证书 | 否（只有模板） | `toolchain/stream-config.toml` → 部署时复制成 `config.toml` | 部署者 |

---

## 1. 目录清单（部署根，默认 `C:\Program Files\cloud-stream`）

| 路径 | 来源 | 说明 |
| --- | --- | --- |
| `stream-server.exe` | `toolchain/build.ps1 -Task build -CargoArgs --release` → `target\release\stream-server.exe` | 本仓库构建产物。**不钉哈希**（每次构建都会变），只要求存在且 > 15 MB |
| `config.toml` | 从 `toolchain/stream-config.toml` 复制后按站点改 | 键集合必须齐全（清单里的 `configKeys`）；值（fps/令牌/证书路径）按机器不同 |
| `cert.pem` / `key.pem` | 站点自签证书或正式证书 | 受控端 HTTPS；与 `tls_cert` / `tls_key` 对应 |
| `selkies-web/` | `res/runtime-pkg/selkies-web.zip` 解包 | 前端 bundle：`index.html` + `assets/*.js|css` + `codecs/` + `jsdb/`（1996 个键鼠映射 JSON） |
| `tools/agent/cloud-session-agent.exe` | `toolchain/build-cloud-session-agent.ps1` | 插件在云机上的"手"：起 JVM、传 `--username`、读进服日志、锁/解锁桌面 |
| `tools/cloud-session-agent.cs` | 仓库 `tools/cloud-session-agent.cs` 原样复制 | 部署目录里这份源码必须与仓库哈希一致（清单钉了 sha256） |
| `tools/jdk8/` | 站点自带 JRE 8 | MC 客户端运行所需；agent 的 `--java` 可指向别处 |
| `games/` | agent 自己维护 | `games/clients/<实例名>` 客户端包、`games/runtime/` 会话号与工作区 |
| `logs/` | stream-server 自己写 | `log = 'logs\stream-server.log'` |

## 2. 三种操作

```powershell
# 铺/恢复 selkies 前端（会校验 zip 哈希；已有目录先改名备份）
pwsh -File toolchain\install-runtime-assets.ps1 -Root 'C:\Program Files\cloud-stream' -Force

# 编译会话代理（.NET Framework 4.x 的 csc，无第三方依赖）
pwsh -File toolchain\build-cloud-session-agent.ps1

# 核对一台机器"能不能跑"：存在性/大小/哈希/键集合/index.html 引用
pwsh -File toolchain\verify-runtime-assets.ps1 -Root 'C:\Program Files\cloud-stream'
```

`verify-runtime-assets.ps1` 的退出码：0 = 全部通过，1 = 有 FAIL。它只打印
`auth_token` 是"已设置/为空"，不回显令牌。

## 3. 为什么 selkies 前端以 zip 入库，而不是散文件

- 它是第三方发行构建产物，我们不改；散着放 1996 个 `jsdb/*.json` 只会让 diff 无法阅读；
- 需要的是"**一模一样的这份**"：`index.html` 引用 `assets/index-C9nIuznb.js`
  （文件名带内容哈希），换一份 bundle 就等于换一个前端版本，必须能被哈希钉住；
- 清单里钉了三个稳定文件的 sha256（`index.html`、`assets/selkies-core-*.js`、
  `codecs/libopus-wasm/libopus.generated.js`）以及整个 zip 的 sha256。

## 4. 配置模板与线上差异（必须知道的两处）

`toolchain/stream-config.toml` 是**全键模板**（线上用到的每个键都在，含注释）。线上
`<安装目录>\stream-config.toml` 与本模板的已知差异：

| 键 | 模板 | 线上（192.168.59.128，VMware 虚拟显卡） | 原因 |
| --- | --- | --- | --- |
| `fps` | `60` | `30` | 虚拟机 CPU 软编，60 帧只会掉帧并吃满核；实体机/独显用 60 |
| `auth_token` | 注释掉（不写 = 不鉴权） | 已写入共享令牌 | 受控端必须与 WebGame 的 `cloud-key` 同值；模板不写死密钥 |
| `tls_cert` / `tls_key` | 相对路径 `cert.pem` / `key.pem` | 随安装目录解析 | 站点证书路径跟着 exe 目录走 |
| `mc_report_url` | 注释示例 | `http://192.168.59.129:25574/api/plugins/WebGame/cloud/report` | 指向本服网关；换服要改 |
| `log` | `logs\stream-server.log` | 同左 | — |

改完 `config.toml` 需要重启计划任务（`\cloud-stream`）才生效；`--print-config` 可以看
"当前真正生效的值"。

## 5. 变更纪律

1. 换 `stream-server.exe`：重新构建 → 覆盖 → 重启计划任务 → 跑一遍
   `verify-runtime-assets.ps1` + 一次真实会话（jvm → join → screen）。
2. 换 selkies 前端：重新打 zip → 改 `runtime-assets.json` 里的 `bundles.sha256`
   与三个文件哈希 → 两台机器都跑 `install-runtime-assets.ps1 -Force` → 实测画面。
3. 改 agent：只改 `tools/cloud-session-agent.cs`（仓库内），改完重编、把 exe 与 cs
   一起拷到云机 `tools/`（`agent/` 下放 exe），再更新清单里的 `cs` 哈希。
4. 改配置键：先改 `toolchain/stream-config.toml` 与清单 `configKeys`，再改线上，
   否则下一次"核对"会把线上判成缺键。
