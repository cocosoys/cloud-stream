using System;
using System.Collections.Generic;
using System.Diagnostics;
using System.IO;
using System.IO.Compression;
using System.Net;
using System.Net.Security;
using System.Net.Sockets;
using System.Security.Authentication;
using System.Security.Cryptography;
using System.Security.Cryptography.X509Certificates;
using System.Text;
using System.Text.RegularExpressions;
using System.Threading;

// 云游戏会话代理：在云主机上按会话准备/清理客户端工作区，并驱动 stream-server 启停游戏。
// 职责：拷贝可写区、写实例文件、调 stream-server 的 control/game/*、按 WebGame 下发的
// 版本号比对客户端包（不一致才下载解包，从不主动更新）。
// 听众在 session 0 也能跑：不碰 UI，只碰文件与 HTTP。
public static class CloudSessionAgent
{
    static string Port = "8090";
    // 显式配置的 auth_token（stream-config.toml 或 --key）。绑定口令不缓存在这里：
    // 每次请求都从 state\binding.json 重新读，绑定/解绑立即生效，无需重启 agent。
    static string CloudKey = "";
    static int AgentInternalPort = 18090;
    static bool AgentTlsFront = true;
    // 猜错也只是多一次重试（StreamCall 里会纠正并记住），所以这里给一个保守起点。
    static string StreamBase = "https://127.0.0.1:8080";
    static int StreamPort = 8080;
    // 默认根按“exe 所在目录（根目录）含 stream-server.exe”推导；显式 --root= 只改游戏根目录。
    static string Root = FindInstallRoot();
    static string ConfigDir { get { return Path.Combine(Root, "resources", "config"); } }
    static string StateDir { get { return Path.Combine(Root, "resources", "state"); } }
    static string LogsDir { get { return Path.Combine(Root, "resources", "logs"); } }
    static string DiagnosticsDir { get { return Path.Combine(Root, "resources", "diagnostics"); } }
    static string GamesRoot = Path.Combine(Root, "resources", "game", "minecraft");
    // 下面这几项**没有默认值**：它们回答的是"这台机器起哪个客户端、连哪台服"，
    // 只有 config + ERP 下发知道答案。写死一个实验室取值的结果不是"能跑"，而是
    // "能跑但跑错"——连到别人的服、起错版本，日志里一切都正常，最难查。
    static string ClientDirName = "";
    static string JavaPath = "";
    static string InstanceId = "";
    static string Version = "";
    /**
     * 真正要写进实例 JSON / options.txt 的 **Minecraft 版本号**（= 客户端目录
     * {@code versions\<x>\<x>.json} 里的那个 x），与 ERP 的"包版本号"是两件事：
     * 包版本号是构建戳（如 20261214-1708-133439828），只用来判"要不要更新"；
     * 版本目录名是版本（如 1.7.10），stream-server 拿它去读版本 json 算 classpath。
     * 早先两者混用，下发过一次带构建戳的包之后实例里就写成
     * {@code versions\20261214-...\20261214-....json}，启动直接 409 "读不到版本 json"。
     */
    static string McVersion { get { return ClientDirName.Length > 0 ? ClientDirName : Version; } }
    static string ServerHost = "";
    static int ServerPort = 0;
    /**
     * 客户端真正要连的 MC 端口。绝大多数部署里它等于 ServerPort（平台与游戏同端口），
     * 但 1.6.4 这类只能靠 HTTP-Over-MC 同端口转发的平台，Web 端口被插件占着，
     * 游戏端口往往是另一个（如 25574），所以允许用 --game-port 单独指定；0 表示沿用 ServerPort。
     */
    static int GamePort = 0;
    /** WebGame 的完整 origin（含 scheme/port），进度推送与配置读取都用它。 */
    static string McBase = "";
    static object Gate = new object();
    static string CurrentSession = "";
    static string Player = "";
    static string ConfigPath = "";
    static string LogFile = "";

    // ===== 更新包上传 / 应用任务状态（落盘到 ProgramData，跨 agent 重启保留） =====
    static object UpdJobLock = new object();
    static volatile bool UpdJobRunning = false;
    static string UpdJobState = "idle";
    static string UpdJobMessage = "";
    static string UpdJobVersion = "";
    static string UpdJobError = "";
    static long UpdJobBytes = 0;
    static long UpdJobTotal = 0;
    static int UpdJobPercent = 0;
    static long UpdJobUpdatedAt = 0;
    // 上传包放 ProgramData，不放运行根：清空/卸载云机也不影响、不会混进受管快照。
    static string UpdateDataDir()
    {
        string pd = Environment.GetEnvironmentVariable("ProgramData");
        if (!string.IsNullOrEmpty(pd)) return Path.Combine(pd, "cloud-stream");
        return Path.Combine(Path.GetDirectoryName(Root.TrimEnd('\\')), "cloud-stream");
    }
    static string UpdateStatusPath { get { return Path.Combine(UpdateDataDir(), "update-status.json"); } }
    static string UpdateUploadDir { get { return Path.Combine(UpdateDataDir(), "uploads"); } }

    // ===== 客户端包更新进度（内存态，随进程重启清零） =====
    // 更新分三段：下载（可能几十秒到几十分钟）→ 校验/解包 → 换目录。只有第一段有百分比。
    static object UpdateLock = new object();
    static volatile bool UpRunning = false;
    static string UpState = "idle";     // idle/queued/downloading/verifying/extracting/swapping/done/failed
    static long UpBytes = 0;
    static long UpTotal = 0;
    static int UpPercent = 0;
    static long UpSpeed = 0;            // 字节/秒
    static int UpEta = 0;               // 剩余秒数
    static string UpError = "";
    static string UpVersion = "";
    static long UpStartedAt = 0;        // Unix 秒
    static long UpFinishedAt = 0;
    static long UpUpdatedTick = 0;      // Environment.TickCount，用于算"多久没更新"
    // 这次下发是哪台设备（WebGame 侧下发时带过来；agent 自己不知道数字 id）
    static string ProgressClientId = "";
    // 推送间隔由 WebGame 返回的配置决定，默认 5 秒 / 空闲 60 秒
    static int ProgressIntervalSec = 5;
    static int IdleIntervalSec = 60;
    static long LastPushTick = 0;
    // 会话号落盘：代理重启/升级后内存里的 CurrentSession 会丢，而 WebGame 那边
    // 还认为会话在跑——落盘一行就能让双方重新对上（id|player）。
    static string SessionFile { get { return Path.Combine(GamesRoot, "runtime", "session.txt"); } }
    static string ClientDir { get { return Path.Combine(GamesRoot, "clients", ClientDirName); } }
    static string ClientVersionFile { get { return Path.Combine(ClientDir, "cloud-client.version"); } }
    static string RuntimeDir { get { return Path.Combine(GamesRoot, "runtime"); } }
    // Java 运行时只认 resources\game\minecraft\java\jdk-<主版本>\，与客户端包运行目录互不混用。
    static string JavaResourceDir { get { return Path.Combine(GamesRoot, "java"); } }

    // ===== Java 运行时下发进度（独立于客户端包 Up*，两把锁分开，互不覆盖） =====
    static object RjLock = new object();
    static volatile bool RjRunning = false;
    static string RjState = "idle";     // idle/queued/downloading/verifying/extracting/installing/done/failed
    static long RjBytes = 0;
    static long RjTotal = 0;
    static int RjPercent = 0;
    static long RjSpeed = 0;
    static string RjError = "";
    static int RjMajor = 0;
    static string RjTargetDir = "";
    static long RjStartedAt = 0;
    static long RjFinishedAt = 0;
    static long RjUpdatedTick = 0;
    // Java 运行时下发由哪台设备/哪条服务端任务触发；agent 主动回传进度时带回
    static string RjClientId = "";
    static string RjTaskId = "";
    static long LastRjPushTick = 0;

    sealed class JavaMissingException : Exception
    {
        public int Major;
        public List<int> Available;
        public JavaMissingException(int major, List<int> available)
            : base("云机缺少 Java " + major + " 运行时（目录 " + JavaResourceDir + "，已安装主版本：["
                + string.Join(", ", ToStringArray(available)) + "]），请先在 ERP 下发对应 Java 运行时")
        {
            Major = major;
            Available = available ?? new List<int>();
        }
    }

    static string[] ToStringArray(List<int> nums)
    {
        var list = new List<string>();
        if (nums != null) foreach (int n in nums) list.Add(n.ToString());
        return list.ToArray();
    }

    static void Say(string line)
    {
        try
        {
            Console.WriteLine(line);
            if (LogFile.Length > 0)
            {
                Directory.CreateDirectory(Path.GetDirectoryName(LogFile));
                File.AppendAllText(LogFile, DateTime.Now.ToString("yyyy-MM-dd HH:mm:ss") + " " + line + "\r\n", new UTF8Encoding(false));
            }
        }
        catch (Exception) { }
    }

    /// <summary>
    /// 读 stream-config.toml 的顶层键。只认本文件需要的几个，值支持单双引号。
    /// 任何读失败都返回空字典 —— 缺什么由后面的显式检查说清楚，不在解析层猜默认值。
    /// </summary>
    static Dictionary<string, string> ReadToml(string path)
    {
        var values = new Dictionary<string, string>(StringComparer.OrdinalIgnoreCase);
        if (string.IsNullOrEmpty(path) || !File.Exists(path)) return values;
        foreach (var raw in File.ReadAllLines(path))
        {
            string line = raw.Trim();
            if (line.Length == 0 || line.StartsWith("#")) continue;
            int eq = line.IndexOf('=');
            if (eq <= 0) continue;
            string key = line.Substring(0, eq).Trim();
            string val = line.Substring(eq + 1).Trim();
            int hash = val.IndexOf('#');
            if (hash >= 0) val = val.Substring(0, hash).Trim();
            if (val.Length >= 2 && ((val[0] == '\'' && val[val.Length - 1] == '\'') ||
                                    (val[0] == '"' && val[val.Length - 1] == '"')))
                val = val.Substring(1, val.Length - 2);
            values[key] = val;
        }
        return values;
    }

    static void LoadConfig(string path)
    {
        ConfigPath = path ?? "";
        var cfg = ReadToml(ConfigPath);
        string v;
        if (cfg.TryGetValue("auth_token", out v) && !string.IsNullOrEmpty(v.Trim())) CloudKey = v.Trim();
        if (cfg.TryGetValue("agent_internal_port", out v)) { int ap; if (int.TryParse(v.Trim(), out ap) && ap > 0) AgentInternalPort = ap; }
        if (cfg.TryGetValue("agent_tls", out v)) AgentTlsFront = !(v.Trim().Equals("false", StringComparison.OrdinalIgnoreCase) || v.Trim() == "0" || v.Trim().Equals("off", StringComparison.OrdinalIgnoreCase));
        if (cfg.TryGetValue("game_instance", out v) && !string.IsNullOrEmpty(v.Trim())) InstanceId = v.Trim();
        if (cfg.TryGetValue("game_root", out v))
        {
            string g = v.Trim();
            if (g.Length > 0) GamesRoot = Path.IsPathRooted(g) ? g : Path.Combine(Root, g);
        }
        if (cfg.TryGetValue("port", out v)) int.TryParse(v.Trim(), out StreamPort);
        // 客户端连 MC 的端口可以和平台 Web 端口不同（HTTP-Over-MC 平台：Web 占 25580，MC 在 25574）。
        // 写在 toml 里而不是命令行，因为安装器用 VBS 包装启动，命令行参数根本传不进去。
        if (cfg.TryGetValue("game_port", out v)) { int gp; if (int.TryParse(v.Trim(), out gp) && gp > 0) GamePort = gp; }
        // 是否 TLS 要跟 stream-server 用**同一份证据**：它在启动时只看
        // resources\config\cert.pem 与 key.pem 是否存在就开 TLS（见 run.rs），
        // toml 里的 tls_cert/tls_key 只是换个位置放证书或关掉 TLS。
        bool tls = cfg.ContainsKey("tls_cert") && cfg["tls_cert"].Trim().Length > 0
                && cfg.ContainsKey("tls_key") && cfg["tls_key"].Trim().Length > 0;
        if (!tls && File.Exists(Path.Combine(ConfigDir, "cert.pem")) && File.Exists(Path.Combine(ConfigDir, "key.pem")))
            tls = true;
        if (cfg.TryGetValue("tls_cert", out v) && v.Trim().Length > 0) TlsCertPath = v.Trim();
        if (cfg.TryGetValue("tls_key", out v) && v.Trim().Length > 0) TlsKeyPath = v.Trim();
        StreamBase = (tls ? "https://127.0.0.1:" : "http://127.0.0.1:") + StreamPort;
        // mc_report_url 是 WebGame 的完整 endpoint；取它的 scheme/host/port 当游戏进服地址。
        if (cfg.TryGetValue("mc_report_url", out v) && !string.IsNullOrEmpty(v.Trim()))
        {
            try
            {
                Uri u = new Uri(v.Trim());
                ServerHost = u.Host;
                ServerPort = u.IsDefaultPort ? (u.Scheme == "https" ? 443 : 80) : u.Port;
                // 进度推送要沿用同一个 scheme（E2B 之类走 https 的场景不能硬编码 http）
                McBase = u.Scheme + "://" + u.Host + ":" + ServerPort;
            }
            catch (Exception) { }
        }
    }

    /** 从 <game_root>\instances\<game_instance>.json 读 client_dir / game.version / java.path，
        补上命令行没给的 --target-dir / --version / --java。读取失败只记日志 ——
        缺什么由 Main 里的显式检查拒绝启动，不在这里猜一个默认值顶上去。 */
    static void DeriveFromInstance(bool keepDir, bool keepVersion, bool keepJava)
    {
        string id = InstanceId == null ? "" : InstanceId.Trim();
        if (id.Length == 0) return;
        string file = Path.Combine(GamesRoot, "instances", id + ".json");
        if (!File.Exists(file))
        {
            Say("instance=" + id + ": 没找到 " + file + "，客户端目录/版本只能靠 ERP 下发或命令行给（targetDir='"
                + ClientDirName + "' version='" + Version + "'）");
            return;
        }
        try
        {
            string text = File.ReadAllText(file);
            var mDir = System.Text.RegularExpressions.Regex.Match(text, "\"client_dir\"\\s*:\\s*\"([^\"]+)\"");
            var mVer = System.Text.RegularExpressions.Regex.Match(text, "\"version\"\\s*:\\s*\"([^\"]+)\"");
            var mJava = System.Text.RegularExpressions.Regex.Match(text, "\"java\"\\s*:\\s*\\{[^}]*\"path\"\\s*:\\s*\"([^\"]+)\"");
            string dir = mDir.Success ? mDir.Groups[1].Value.Trim() : "";
            string ver = mVer.Success ? mVer.Groups[1].Value.Trim() : "";
            // json 里的路径是转义过的（\\ 表示一个 \），还原后再判存在性
            string java = mJava.Success ? mJava.Groups[1].Value.Trim().Replace("\\\\", "\\") : "";
            if (dir.StartsWith("clients/")) dir = dir.Substring(8);
            else if (dir.StartsWith("clients\\")) dir = dir.Substring(8);
            if (!keepDir && dir.Length > 0) ClientDirName = dir;
            if (!keepVersion && ver.Length > 0) Version = ver;
            if (!keepJava && java.Length > 0 && File.Exists(java)) JavaPath = java;
            Say("instance=" + id + " -> targetDir=" + ClientDirName + " version=" + Version
                + " java=" + JavaPath + "（派生自 instances/" + id + ".json）");
        }
        catch (Exception e)
        {
            Say("instance=" + id + ": 读 " + file + " 失败：" + e.Message + "（沿用默认值）");
        }
    }

    /** 从 <game_root>\clients 的**目录事实**补全 targetDir / version。

        为什么 agent 要自己推：客户端是"丢进目录就完事"的资产，而 instances json
        要人写。agent 若因为缺这两项就退出，就永远等不到那次投递 —— 投递走的是
        agent 自己的 HTTP 口。规则与 stream-server 的 game::provision 完全一致：
        clients 下只有一个目录就用它，versions 下只有一个目录就用它，都不确定时
        按目录名当版本（历史约定，见下面 Main 里的注释）。 */
    static void DeriveFromClientDirs()
    {
        try
        {
            if (ClientDirName.Length == 0)
            {
                string clients = Path.Combine(GamesRoot, "clients");
                if (Directory.Exists(clients))
                {
                    string[] dirs = Directory.GetDirectories(clients);
                    if (dirs.Length == 1)
                    {
                        ClientDirName = Path.GetFileName(dirs[0]);
                        Say("targetDir 未配置，clients/ 下只有一个客户端，直接用它：" + ClientDirName);
                    }
                    else
                        Say("targetDir 仍未确定：clients/ 下有 " + dirs.Length
                            + " 个目录，需要 ERP 下发 clientTargetDir 或命令行给 --target-dir");
                }
                else Say("targetDir 仍未确定：clients/ 还不存在（客户端尚未投放）");
            }
            if (ClientDirName.Length > 0 && Version.Length == 0)
            {
                string vs = Path.Combine(GamesRoot, "clients", ClientDirName, "versions");
                if (Directory.Exists(vs))
                {
                    string[] dirs = Directory.GetDirectories(vs);
                    if (dirs.Length == 1)
                    {
                        Version = Path.GetFileName(dirs[0]);
                        Say("version 未配置，versions/ 下只有一个版本目录，直接用它：" + Version);
                        return;
                    }
                }
                Version = ClientDirName;
                Say("version 未配置，按目录名当版本：" + Version);
            }
        }
        catch (Exception e) { Say("推导客户端目录失败：" + e.Message); }
    }

    /** 投递完成后立刻落一份实例基线：让"客户端装好了、但还没人开过会话"这段时间
        里，ERP 与自检也能看到一个真实存在的 instances\<id>.json。后续每次 Prepare
        都会整份重写它，所以这里只需要最小的合法形状。 */
    static void WriteInstanceBaseline()
    {
        if (ClientDirName.Length == 0 || Version.Length == 0) return;
        try
        {
            string dir = Path.Combine(GamesRoot, "instances");
            Directory.CreateDirectory(dir);
            string json = "{\r\n"
                + "  \"schema\": 1,\r\n"
                + "  \"name\": \"bootstrap " + InstanceId + "\",\r\n"
                + "  \"client_dir\": \"clients/" + ClientDirName + "\",\r\n"
                + "  \"saves_dir\": \"saves/" + InstanceId + "\",\r\n"
                + "  \"java\": {\"path\": \"" + JavaPath.Replace("\\", "\\\\") + "\", \"major\": "
                + (JavaPath.Length == 0 ? 0 : GuessJavaMajor(JavaPath)) + ", \"heap_mb\": 2048},\r\n"
                + "  \"game\": {\"version\": \"" + McVersion + "\"},\r\n"
                + "  \"lifecycle\": {\"stop_timeout_sec\": 15, \"restart_max\": 0}\r\n"
                + "}\r\n";
            File.WriteAllText(Path.Combine(dir, InstanceId + ".json"), json, new UTF8Encoding(false));
            Say("instance baseline written: instances\\" + InstanceId + ".json (client="
                + ClientDirName + " version=" + Version + ")");
        }
        catch (Exception e) { Say("写实例基线失败：" + e.Message); }
    }

    /** 从 `<root>\state\binding.json` 读绑定时生成的口令。读不到就返回空串
        （由调用方决定泼出去还是继续），任何异常都只记日志 —— 这个文件不存在
        是完全正常的"还没绑过"状态。 */
    static string BindingToken()
    {
        string token = ReadBindingToken();
        if (token.Length > 0) Say("口令取自 state\\binding.json（stream-config.toml 没有 auth_token）");
        return token;
    }

    /** 纯读取绑定口令，不写日志；门禁每次请求都走这里，日志会刷屏也会泄露。 */
    static string ReadBindingToken()
    {
        try
        {
            string file = Path.Combine(StateDir, "binding.json");
            if (!File.Exists(file)) return "";
            string text = File.ReadAllText(file);
            var m = Regex.Match(text, "\"token\"\\s*:\\s*\"([^\"]+)\"");
            if (m.Success) return m.Groups[1].Value.Trim();
        }
        catch (Exception) { }
        return "";
    }

    /** 当前生效的令牌：显式 auth_token 优先，其次 state\binding.json；都空 = 未设防。 */
    static List<string> ActiveKeys()
    {
        var list = new List<string>();
        if (!string.IsNullOrEmpty(CloudKey) && CloudKey.Trim().Length > 0) list.Add(CloudKey.Trim());
        string bt = ReadBindingToken();
        if (bt.Length > 0 && !list.Contains(bt)) list.Add(bt);
        return list;
    }

    static string ActiveKey()
    {
        var keys = ActiveKeys();
        return keys.Count > 0 ? keys[0] : "";
    }

    /** 常量时间比较：长度不等也走一遍哈希比较，不因首个字节不同提前返回。 */
    static bool TokenEquals(string a, string b)
    {
        if (a == null || b == null) return false;
        byte[] ha = SHA256.Create().ComputeHash(Encoding.UTF8.GetBytes(a));
        byte[] hb = SHA256.Create().ComputeHash(Encoding.UTF8.GetBytes(b));
        int diff = 0;
        for (int i = 0; i < ha.Length; i++) diff |= ha[i] ^ hb[i];
        return diff == 0;
    }

    static bool ValidateToken(string presented)
    {
        if (string.IsNullOrEmpty(presented)) return false;
        foreach (string k in ActiveKeys())
            if (TokenEquals(k, presented)) return true;
        return false;
    }

    /** 取请求里出示的令牌：X-Cloud-Key / Bearer / ?token= / Cookie selkies_token。 */
    static List<string> PresentedTokens(HttpListenerContext ctx)
    {
        var list = new List<string>();
        try
        {
            string xk = ctx.Request.Headers["X-Cloud-Key"];
            if (!string.IsNullOrEmpty(xk)) list.Add(xk.Trim());
            string auth = ctx.Request.Headers["Authorization"];
            if (!string.IsNullOrEmpty(auth) && auth.StartsWith("Bearer ", StringComparison.OrdinalIgnoreCase))
                list.Add(auth.Substring(7).Trim());
            string q = ctx.Request.QueryString["token"];
            if (!string.IsNullOrEmpty(q)) list.Add(q.Trim());
            var cookie = ctx.Request.Cookies["selkies_token"];
            if (cookie != null && !string.IsNullOrEmpty(cookie.Value)) list.Add(cookie.Value.Trim());
        }
        catch (Exception) { }
        return list;
    }

    static bool RequestAuthorized(HttpListenerContext ctx)
    {
        var keys = ActiveKeys();
        if (keys.Count == 0) return true; // 未绑定且无显式 auth_token：全部开放
        foreach (string presented in PresentedTokens(ctx))
            if (ValidateToken(presented)) return true;
        return false;
    }

    static bool RequestAuthenticated(HttpListenerContext ctx)
    {
        var keys = ActiveKeys();
        if (keys.Count == 0) return true;
        foreach (string presented in PresentedTokens(ctx))
            if (ValidateToken(presented)) return true;
        return false;
    }

    static void WriteCookie(HttpListenerContext ctx, string token)
    {
        string cookie = "selkies_token=" + token + "; Path=/; HttpOnly; SameSite=Strict; Max-Age=2592000";
        ctx.Response.AddHeader("Set-Cookie", cookie);
    }

    static string FindInstallRoot()
    {
        string baseDir = AppDomain.CurrentDomain.BaseDirectory.TrimEnd('\\');
        // agent 位于安装根目录，与 stream-server.exe 同级；新布局不做旧目录回退。
        return baseDir;
    }

    static void SaveSession(string id, string player)
    {
        try
        {
            Directory.CreateDirectory(RuntimeDir);
            if (id.Length == 0) { if (File.Exists(SessionFile)) File.Delete(SessionFile); }
            else File.WriteAllText(SessionFile, id + "|" + (player ?? ""), new UTF8Encoding(false));
        }
        catch (Exception) { }
    }

    public static int Main(string[] args)
    {
        ServicePointManager.ServerCertificateValidationCallback = delegate { return true; };
        ServicePointManager.SecurityProtocol = SecurityProtocolType.Tls12 | SecurityProtocolType.Tls11 | (SecurityProtocolType)3072;
        string cliKey = "", cliRoot = "", cliJava = "", cliInstance = "", cliServerHost = "", cliTarget = "", cliVersion = "";
        int cliServerPort = 0;
        int cliGamePort = 0;
        foreach (var a in args)
        {
            // --game-port 与 --server-port 分开：前者只决定"客户端连 MC 的端口"，后者是 WebGame 平台
            // 自己的 HTTP 端口（25580）。两者混用会让"平台端口=游戏端口"的部署（如 25580/25574）连错端口，
            // 客户端表现是一直卡在 Connecting to <host>, 25580。
            if (a.StartsWith("--game-port=")) { int gp; if (int.TryParse(a.Substring(12), out gp)) cliGamePort = gp; }
            if (a.StartsWith("--port=")) Port = a.Substring(7);
            else if (a.StartsWith("--key=")) cliKey = a.Substring(6);
            else if (a.StartsWith("--config=")) ConfigPath = a.Substring(9);
            else if (a.StartsWith("--root=")) cliRoot = a.Substring(7);
            else if (a.StartsWith("--java=")) cliJava = a.Substring(7);
            else if (a.StartsWith("--instance=")) cliInstance = a.Substring(11);
            else if (a.StartsWith("--target-dir=")) cliTarget = a.Substring(13);
            else if (a.StartsWith("--version=")) cliVersion = a.Substring(10);
            else if (a.StartsWith("--server-host=")) cliServerHost = a.Substring(14);
            else if (a.StartsWith("--server-port=")) { int p; if (int.TryParse(a.Substring(14), out p)) cliServerPort = p; }
        }
        if (string.IsNullOrEmpty(ConfigPath)) ConfigPath = Path.Combine(ConfigDir, "stream-config.toml");
        LoadConfig(ConfigPath);
        // 命令行显式值优先于配置文件；安装器只传 --config，不再传密钥。
        if (cliKey.Length > 0) CloudKey = cliKey;
        if (cliRoot.Length > 0) GamesRoot = cliRoot;
        if (cliJava.Length > 0) JavaPath = cliJava;
        if (cliInstance.Length > 0) InstanceId = cliInstance;
        if (cliTarget.Length > 0) ClientDirName = cliTarget;
        if (cliVersion.Length > 0) Version = cliVersion;
        if (cliServerHost.Length > 0) ServerHost = cliServerHost;
        if (cliServerPort > 0) ServerPort = cliServerPort;
        if (cliGamePort > 0) GamePort = cliGamePort;
        LogFile = Path.Combine(LogsDir, "agent.log");
        // 客户端目录/版本没在命令行里给全时，从 <game_root>\instances\<game_instance>.json 派生。
        // 这样切版本只改 stream-config.toml 的 game_instance 一处，不必再改 run-120.cmd——
        // 两份真相（cmd 参数 + 配置）一旦漂移，就会出现"配置说 1.20.1、实际起 1.12.2"的怪状。
        if (cliTarget.Length == 0 || cliVersion.Length == 0 || cliJava.Length == 0)
            DeriveFromInstance(cliTarget.Length > 0, cliVersion.Length > 0, cliJava.Length > 0);
        // 实例文件也读不出东西时，再看目录事实：clients/ 里有什么就是什么。
        DeriveFromClientDirs();

        // 这里以前是 fail-fast：没有 game_instance 就 return 2。它保护了"别起错客户端"，
        // 代价是**全新机器永远起不来**：agent 由计划任务拉起，退出后就没人投客户端；
        // 没有客户端就没有实例文件；于是永远没有 game_instance —— 一个死循环。
        // 现在缺省落到 "default"（与 stream-server 的 Config::default().game_instance
        // 同一个值），并把"这是缺省值"写进日志：ERP 一投客户端，Prepare 就会写出
        // instances\default.json，从那一刻起配置是真实的。
        if (InstanceId.Length == 0)
        {
            InstanceId = "default";
            Say("game_instance 未配置，暂用缺省实例 id \"default\"（ERP 下发客户端后会自动写出"
                + " instances\\default.json；要固定名字请在 stream-config.toml 写 game_instance）");
        }
        // 版本目录名与客户端目录同名的约定：clients\<ver>\versions\<ver>\，
        // 实例 json 没写 game.version 时就用目录名，不另编一个版本号。
        if (Version.Length == 0 && ClientDirName.Length > 0) Version = ClientDirName;
        // 客户端还没投放：**不退出**。服务照常起来，/session/prepare 回 503 说明
        // "客户端未就绪" —— 这正是投递的入口（/client/redeploy 走 agent 自己的端口），
        // 退出了就没有这个入口，只能 ssh 上去拷文件。
        bool clientReady = ClientDirName.Length > 0 && Version.Length > 0;
        if (!clientReady)
            Say("客户端尚未就绪（targetDir='" + ClientDirName + "' version='" + Version
                + "'）：agent 继续运行，/session/prepare 会返回 503，直到通过 /client/redeploy 投放客户端");
        if (ServerHost.Length == 0 || ServerPort <= 0)
            Say("警告：还不知道要连哪台游戏服（stream-config.toml 无 mc_report_url，也未给"
                + " --server-host/--server-port）。/session/prepare 会一直拒绝，直到 ERP 在请求里带 gameServer。");
        // 口令：配置里没写、命令行也没给时，读 stream-server 的那份绑定口令。
        //
        // 为什么不是"没口令就退出"：本机口令的唯一真相是 `state\binding.json`
        // （stream-server 首次绑定时生成，明确**不写回配置文件** —— 见它与
        // binding.rs 的注释）。agent 若只看 stream-config.toml，就会在一台已经
        // 绑好、一切正常的机器上认定"没有口令"然后退出。读同一个文件才是同一个
        // 真相；`auth_token` 显式写了就还是它优先（多租户/手写口令的场合）。
        // #16：未绑定时允许无密钥启动。门禁改为按请求动态计算（ActiveKeys：
        // 显式 auth_token ∪ state\binding.json），不再在启动时缓存或直接 return 2。
        if (CloudKey.Trim().Length == 0 && ReadBindingToken().Length == 0)
            Say("未绑定且未配置 auth_token：维护面与既有接口当前开放；绑定成功后自动要求令牌，无需重启");

        // 重启后恢复会话号（若游戏其实已经停了，后续 /session/end 会把它收尾）
        try
        {
            if (File.Exists(SessionFile))
            {
                string raw = File.ReadAllText(SessionFile).Trim();
                int bar = raw.IndexOf('|');
                if (bar >= 0) { CurrentSession = raw.Substring(0, bar); Player = raw.Substring(bar + 1); }
                else CurrentSession = raw;
            }
        }
        catch (Exception) { }
        Say("cloud session restored: '" + CurrentSession + "' player='" + Player + "'");
        // 启动扫一遍残留工作区：代理停机期间的会话目录没人收，留着白占空间
        try
        {
            var saves = Path.Combine(GamesRoot, "saves");
            if (Directory.Exists(saves))
            {
                foreach (var d in Directory.GetDirectories(saves))
                {
                    string leaf = Path.GetFileName(d);
                    if (leaf == "default" || leaf == CurrentSession) continue;
                    try { DeleteTree(d); } catch (Exception) { }
                }
            }
        }
        catch (Exception) { }

        // 全新安装时 games\saves、games\instances 都还不存在，而 prepare 里会
        // Directory.GetDirectories(saves)（工作区残留清扫），天然抛
        // DirectoryNotFoundException，浏览器看到的只是一句
        // 「会话准备失败：未能找到路径 …games\saves 的一部分」。
        // 安装器不预建空目录（空目录会被打包丢失），这里由代理自举。
        try
        {
            Directory.CreateDirectory(Path.Combine(GamesRoot, "saves"));
            Directory.CreateDirectory(Path.Combine(GamesRoot, "instances"));
        }
        catch (Exception ex) { Say("bootstrap games dirs failed: " + ex.Message); }

        // #16：默认把真实端口（8090）交给 TLS 识别前置层，HttpListener 只监听回环：
        // 同一端口同时接受 HTTPS（TLS 终止后转发）与旧版 HTTP，WebGame 与浏览器
        // 都能用；证书复用 stream-server 根目录的 cert.pem/key.pem，不额外需要
        // 管理员绑定证书。若前置层不可用，退回旧的 http://+:端口 直连。
        var listener = new HttpListener();
        bool frontMode = false;
        if (AgentTlsFront)
        {
            try
            {
                listener.Prefixes.Add("http://127.0.0.1:" + AgentInternalPort + "/");
                listener.Start();
                StartTcpFront(int.Parse(Port), AgentInternalPort);
                frontMode = true;
            }
            catch (Exception ex)
            {
                Say("TLS 前置端口启动失败，退回 HTTP 直连：" + ex.Message);
                try { listener.Close(); } catch (Exception) { }
                listener = new HttpListener();
            }
        }
        if (!frontMode)
        {
            listener.Prefixes.Add("http://+:" + Port + "/");
            try { listener.Start(); }
            catch (Exception ex) { Say("listen failed: " + ex.Message); return 1; }
        }
        Say("cloud-session-agent listening on " + Port + " (config=" + (ConfigPath.Length == 0 ? "-" : ConfigPath)
            + ", report=" + McUrl() + ", mode=" + (frontMode ? "HTTP/HTTPS on same port -> 127.0.0.1:" + AgentInternalPort : "http-only") + ")");
        // 上一次更新把 agent 自己重启后，由新进程补完最后的健康确认与状态落盘。
        try { CompletePendingUpdate(); } catch (Exception ex) { Say("complete pending update failed: " + ex.Message); }

        // 进度推送线程：更新期间 5s 一推，空闲时低频推（同时从响应里刷新间隔配置）
        Thread progressThread = new Thread(delegate() { ProgressLoop(); });
        progressThread.IsBackground = true;
        progressThread.Start();

        while (true)
        {
            HttpListenerContext ctx;
            try { ctx = listener.GetContext(); }
            catch (Exception) { continue; }
            ThreadPool.QueueUserWorkItem(delegate { Handle(ctx); });
        }
    }

    static string Body(HttpListenerRequest req)
    {
        using (var r = new StreamReader(req.InputStream, Encoding.UTF8)) return r.ReadToEnd();
    }

    static bool IsSha256Hex(string sha)
    {
        return !string.IsNullOrEmpty(sha) && Regex.IsMatch(sha, "^[0-9a-f]{64}$");
    }

    /// <summary>
    /// 把 HTTP 请求体按固定 Content-Length 流式写入磁盘，边写边回报进度。
    /// 不在内存里拼整个 zip；写完后核对实际字节数必须等于声明长度。
    /// </summary>
    static long ReceiveUploadToFile(HttpListenerRequest req, string path, long total, Action<long, long, long> onProgress)
    {
        if (total <= 0) throw new Exception("缺少 Content-Length 或文件为空");
        Directory.CreateDirectory(Path.GetDirectoryName(path));
        long done = 0;
        long speed = 0;
        long tick = Environment.TickCount;
        long lastBytes = 0;
        using (var input = req.InputStream)
        using (var output = new FileStream(path, FileMode.Create, FileAccess.Write, FileShare.None))
        {
            byte[] buf = new byte[64 * 1024];
            int n;
            while ((n = input.Read(buf, 0, buf.Length)) > 0)
            {
                output.Write(buf, 0, n);
                done += n;
                if (done > total) throw new Exception("上传字节数超过声明长度 " + total);
                long now = Environment.TickCount;
                if (now - tick >= 500)
                {
                    speed = (done - lastBytes) * 1000L / Math.Max(1, now - tick);
                    if (onProgress != null) onProgress(done, total, speed);
                    tick = now;
                    lastBytes = done;
                }
            }
        }
        if (onProgress != null) onProgress(done, total, speed);
        if (done != total) throw new Exception("上传字节数不符：声明 " + total + "，实际收到 " + done);
        return done;
    }

    static string Field(string json, string name)
    {
        // 同时接受 "..." 字符串与裸数字/布尔：显示参数在 JSON 里是数字，
        // 若只认带引号的写法，服务端就得把 width/height 也塞成字符串，徒增别扭。
        var m = Regex.Match(json ?? "", "\"" + Regex.Escape(name) + "\"\\s*:\\s*(\"([^\"]*)\"|[0-9]+|true|false)");
        if (!m.Success) return "";
        return m.Groups[2].Success ? m.Groups[2].Value : m.Groups[1].Value;
    }

    /// 取整：缺失/非数字一律给 fallback（显示参数拼 JSON 时不能被空值拼成半截数字）。
    static int IntOr(string raw, int fallback)
    {
        int v;
        if (raw != null && raw.Length > 0 && int.TryParse(raw, out v)) return v;
        return fallback;
    }

    static bool HasField(string json, string name)
    {
        return Regex.IsMatch(json ?? "", "\"" + Regex.Escape(name) + "\"\\s*:");
    }

    static string JsonUnescape(string raw)
    {
        if (string.IsNullOrEmpty(raw) || raw.IndexOf('\\') < 0) return raw ?? "";
        var sb = new StringBuilder(raw.Length);
        for (int i = 0; i < raw.Length; i++)
        {
            char c = raw[i];
            if (c != '\\' || i + 1 >= raw.Length) { sb.Append(c); continue; }
            char n = raw[++i];
            switch (n)
            {
                case 'n': sb.Append('\n'); break;
                case 'r': sb.Append('\r'); break;
                case 't': sb.Append('\t'); break;
                case 'u':
                    if (i + 4 < raw.Length)
                    {
                        int code;
                        if (int.TryParse(raw.Substring(i + 1, 4), System.Globalization.NumberStyles.HexNumber, null, out code))
                        { sb.Append((char)code); i += 4; }
                    }
                    break;
                default: sb.Append(n); break;
            }
        }
        return sb.ToString();
    }

    /// 取带转义的字符串字段（optionsExtra 换行、Windows 路径反斜杠等）。
    static string FieldText(string json, string name)
    {
        var m = Regex.Match(json ?? "", "\"" + Regex.Escape(name) + "\"\\s*:\\s*\"((?:\\\\.|[^\"\\\\])*)\"");
        return m.Success ? JsonUnescape(m.Groups[1].Value) : "";
    }

    static bool BoolOr(string json, string name, bool fallback)
    {
        if (!HasField(json, name)) return fallback;
        string v = Field(json, name).ToLowerInvariant();
        if (v == "true" || v == "1") return true;
        if (v == "false" || v == "0") return false;
        return fallback;
    }

    static string JsonStr(string s)
    {
        return "\"" + Escape(s ?? "").Replace("\r", "\\r").Replace("\n", "\\n").Replace("\t", "\\t") + "\"";
    }

    /// 解析 JSON 字符串数组（支持引号/反斜杠/换行转义），用于服务端下发的 jvmArgs / gameArgs。
    static List<string> ParseStringArray(string json, string name)
    {
        var list = new List<string>();
        if (string.IsNullOrEmpty(json)) return list;
        var m = Regex.Match(json, "\"" + Regex.Escape(name) + "\"\\s*:\\s*\\[");
        if (!m.Success) return list;
        int i = m.Index + m.Length;
        while (i < json.Length)
        {
            while (i < json.Length && (char.IsWhiteSpace(json[i]) || json[i] == ',')) i++;
            if (i >= json.Length || json[i] == ']') break;
            if (json[i] != '"') break;
            i++;
            var sb = new StringBuilder();
            while (i < json.Length)
            {
                char c = json[i++];
                if (c == '"') break;
                if (c == '\\' && i < json.Length)
                {
                    char n = json[i++];
                    switch (n)
                    {
                        case 'n': sb.Append('\n'); break;
                        case 'r': sb.Append('\r'); break;
                        case 't': sb.Append('\t'); break;
                        case 'u':
                            if (i + 4 <= json.Length)
                            {
                                int code;
                                if (int.TryParse(json.Substring(i, 4), System.Globalization.NumberStyles.HexNumber, null, out code))
                                { sb.Append((char)code); i += 4; }
                            }
                            break;
                        default: sb.Append(n); break;
                    }
                }
                else sb.Append(c);
            }
            list.Add(sb.ToString());
        }
        return list;
    }

    static string ToJsonArray(List<string> items)
    {
        var parts = new List<string>();
        if (items != null)
        {
            foreach (string s in items)
            {
                if (string.IsNullOrWhiteSpace(s)) continue;
                parts.Add(JsonStr(s.Trim()));
            }
        }
        return "[" + string.Join(", ", parts.ToArray()) + "]";
    }

    static void Respond(HttpListenerContext ctx, int code, string json)
    {
        try
        {
            var bytes = Encoding.UTF8.GetBytes(json);
            ctx.Response.StatusCode = code;
            ctx.Response.ContentType = "application/json; charset=utf-8";
            ctx.Response.ContentLength64 = bytes.Length;
            ctx.Response.OutputStream.Write(bytes, 0, bytes.Length);
            ctx.Response.OutputStream.Close();
        }
        catch (Exception) { }
    }

    static void Handle(HttpListenerContext ctx)
    {
        string path = ctx.Request.Url.AbsolutePath.TrimEnd('/').ToLowerInvariant();
        if (path == "") path = "/";
        try
        {
            // 公开面：最小探活、维护页静态壳、登录与鉴权元信息。维护页壳公开
            // 才能让绑定后的浏览器显示"需要令牌"输入框；真正的 API 全部过门禁。
            if (path == "/health") { Respond(ctx, 200, HealthJson()); return; }
            if (path == "/admin" || path == "/") { AdminPage(ctx); return; }
            if (path == "/admin/api/meta") { Respond(ctx, 200, MetaJson(ctx)); return; }
            if (path == "/admin/api/login") { AdminLogin(ctx); return; }
            if (path.StartsWith("/admin/api/"))
            {
                if (!RequestAuthorized(ctx)) { Unauthorized(ctx); return; }
                AdminApi(ctx, path);
                return;
            }
            if (!RequestAuthorized(ctx)) { Unauthorized(ctx); return; }
            if (path == "/session/prepare") { Prepare(ctx); return; }
            if (path == "/session/end") { End(ctx); return; }
            if (path == "/session/status") { Respond(ctx, 200, HealthJson()); return; }
            if (path == "/client/verify") { ClientVerify(ctx); return; }
            if (path == "/client/redeploy") { ClientRedeploy(ctx); return; }
            if (path == "/client/upload") { ClientUpload(ctx); return; }
            if (path == "/client/redeploy-status") { ClientRedeployStatus(ctx); return; }
            if (path == "/runtime/java") { RuntimeJavaInfo(ctx); return; }
            if (path == "/runtime/redeploy") { RuntimeJavaRedeploy(ctx); return; }
            if (path == "/runtime/upload") { RuntimeJavaUpload(ctx); return; }
            if (path == "/runtime/redeploy-status") { RuntimeJavaRedeployStatus(ctx); return; }
            if (path == "/session/reconfigure") { SessionReconfigure(ctx); return; }
            Respond(ctx, 404, "{\"ok\":false,\"error\":\"not found\"}");
        }
        catch (Exception ex)
        {
            Respond(ctx, 500, "{\"ok\":false,\"error\":\"" + Escape(ex.Message) + "\"}");
        }
    }

    static string HealthJson()
    {
        return "{\"ok\":true,\"session\":\"" + CurrentSession + "\",\"player\":\"" + Escape(Player) + "\""
            + ",\"version\":\"" + Escape(LocalVersion()) + "\",\"clientDir\":\"" + Escape(ClientDirName) + "\""
            + ",\"game\":" + GameState() + "}";
    }

    static bool Authorized(HttpListenerContext ctx)
    {
        return RequestAuthorized(ctx);
    }

    static void Unauthorized(HttpListenerContext ctx)
    {
        try
        {
            ctx.Response.StatusCode = 401;
            try { ctx.Response.AddHeader("WWW-Authenticate", "Bearer realm=\"Selkies\""); } catch (Exception) { }
            byte[] bytes = Encoding.UTF8.GetBytes("{\"ok\":false,\"error\":\"unauthorized\",\"auth_required\":true}");
            ctx.Response.ContentType = "application/json; charset=utf-8";
            ctx.Response.ContentLength64 = bytes.Length;
            ctx.Response.OutputStream.Write(bytes, 0, bytes.Length);
            ctx.Response.OutputStream.Close();
        }
        catch (Exception) { }
    }

    static string Escape(string s)
    {
        return (s ?? "").Replace("\\", "\\\\").Replace("\"", "\\\"");
    }

    // 只读 stream-server 的状态，用于健康检查与"游戏是否已停"的判定。
    static string GameState()
    {
        try
        {
            string raw = StreamCall("health", null);
            // game 里有嵌套对象（last_exit），不能用 [^}]* 截断
            var m = Regex.Match(raw, "\"game\"\\s*:\\s*\\{.*?\"state\"\\s*:\\s*\"([^\"]*)\"", RegexOptions.Singleline);
            string state = m.Success ? m.Groups[1].Value : "unknown";
            var pm = Regex.Match(raw, "\"game\"\\s*:\\s*\\{.*?\"pid\"\\s*:\\s*(\\d+|null)", RegexOptions.Singleline);
            string pid = pm.Success ? pm.Groups[1].Value : "null";
            // 「正在重启」是云机对 stream-server 的自述（restart 落标记、start 撤标记）。
            // 原样透传给 WebGame：会话监控据此在重启窗口内不判死，而不是靠"多久
            // 没看到在跑"去猜一个时间。
            var rm = Regex.Match(raw, "\"restarting\"\\s*:\\s*(true|false)");
            string restarting = (rm.Success && rm.Groups[1].Value == "true") ? "true" : "false";
            var rs = Regex.Match(raw, "\"restarting_since\"\\s*:\\s*(\\d+|null)");
            string since = rs.Success ? rs.Groups[1].Value : "null";
            return "{\"state\":\"" + state + "\",\"pid\":" + pid
                + ",\"restarting\":" + restarting + ",\"restartingSince\":" + since + "}";
        }
        catch (Exception ex) { return "{\"state\":\"unknown\",\"error\":\"" + Escape(ex.Message) + "\"}"; }
    }

    /// 调 stream-server 的一个端点。`body == null` 走 GET，否则 POST。
    ///
    /// 唯一特殊处理是 scheme 猜错时的**一次**纠正：明文 HTTP 打到 TLS 端口上，
    /// .NET 会把握手字节当成状态行，报 `服务器提交了协议冲突. Section=ResponseStatusLine`。
    /// curl 能容忍这类字节，所以现场的表现一直是"curl 通、agent 不通"。
    static string StreamCall(string action, string body)
    {
        try
        {
            return StreamCallOnce(action, body);
        }
        catch (Exception ex)
        {
            if (!LooksLikeSchemeMismatch(ex)) throw;
            string other = StreamBase.StartsWith("https://", StringComparison.OrdinalIgnoreCase)
                ? "http://127.0.0.1:" + StreamPort
                : "https://127.0.0.1:" + StreamPort;
            Say("stream-server 的 scheme 猜错了（" + ex.Message + "），改用 " + other + " 重试一次");
            StreamBase = other;
            return StreamCallOnce(action, body);
        }
    }

    static string StreamCallOnce(string action, string body)
    {
        var wc = new WebClient();
        string key = ActiveKey();
        if (key.Length > 0)
        {
            wc.Headers["Authorization"] = "Bearer " + key;
            wc.Headers["X-Cloud-Key"] = key;
        }
        wc.Headers["Content-Type"] = "application/json";
        string url = StreamBase + "/api/v1/" + action;
        if (key.Length > 0) url += "?token=" + Uri.EscapeDataString(key);
        if (body == null) return wc.DownloadString(url);
        return wc.UploadString(url, "POST", body);
    }

    /// 这个异常是不是"拿错了 scheme"。认清这一点比认出具体文案更重要：
    /// 中文系统是"服务器提交了协议冲突"，英文系统是 "protocol violation"。
    static bool LooksLikeSchemeMismatch(Exception ex)
    {
        for (var e = ex; e != null; e = e.InnerException)
        {
            string m = e.Message ?? "";
            if (m.IndexOf("ResponseStatusLine", StringComparison.OrdinalIgnoreCase) >= 0) return true;
            if (m.IndexOf("protocol violation", StringComparison.OrdinalIgnoreCase) >= 0) return true;
            if (m.IndexOf("协议冲突", StringComparison.OrdinalIgnoreCase) >= 0) return true;
        }
        return false;
    }

    static void StreamControl(string action)
    {
        StreamCall("control/" + action, "{}");
    }

    // ===== 客户端包版本 =====

    static string LocalVersion()
    {
        try
        {
            if (File.Exists(ClientVersionFile)) return File.ReadAllText(ClientVersionFile).Trim();
        }
        catch (Exception) { }
        return "";
    }

    static string ClientShaFile { get { return Path.Combine(ClientDir, "cloud-client.sha256"); } }

    static string LocalSha()
    {
        try { if (File.Exists(ClientShaFile)) return File.ReadAllText(ClientShaFile).Trim(); }
        catch (Exception) { }
        return "";
    }

    // GET /client/verify[?version=期望版本&sha256=期望摘要]：只读比对，不下载、不改文件
    static void ClientVerify(HttpListenerContext ctx)
    {
        string want = ctx.Request.QueryString["version"];
        string wantSha = ctx.Request.QueryString["sha256"];
        if (string.IsNullOrEmpty(want)) want = Field(Body(ctx.Request), "version");
        if (string.IsNullOrEmpty(wantSha)) wantSha = Field(Body(ctx.Request), "sha256");
        string local = LocalVersion();
        string localSha = LocalSha();
        bool match = string.IsNullOrEmpty(want) || (want == local);
        if (match && !string.IsNullOrEmpty(wantSha) && wantSha != localSha) match = false;
        int files = 0;
        try { if (Directory.Exists(ClientDir)) files = Directory.GetFiles(ClientDir, "*", SearchOption.AllDirectories).Length; }
        catch (Exception) { }
        Respond(ctx, 200, "{\"ok\":true,\"version\":\"" + Escape(local) + "\",\"expected\":\"" + Escape(want ?? "")
            + "\",\"sha256\":\"" + Escape(localSha) + "\",\"targetDir\":\"" + Escape(ClientDirName) + "\""
            + ",\"match\":" + (match ? "true" : "false") + ",\"files\":" + files
            + ",\"busy\":" + (CurrentSession.Length > 0 ? "true" : "false") + "}");
    }

    // POST /client/redeploy {url, sha256, version, targetDir, clientId}
    // 立刻返回 202，下载/解包在后台线程跑；进度走 /client/redeploy-status 与主动推送。
    static void ClientRedeploy(HttpListenerContext ctx)
    {
        string body = Body(ctx.Request);
        string url = Field(body, "url");
        string sha = Field(body, "sha256");
        string version = Field(body, "version");
        string targetDir = Field(body, "targetDir");
        string clientId = Field(body, "clientId");
        if (url.Length == 0) { Respond(ctx, 400, "{\"ok\":false,\"error\":\"url required\"}"); return; }
        if (version.Length == 0) { Respond(ctx, 400, "{\"ok\":false,\"error\":\"version required\"}"); return; }
        if (targetDir.Length > 0 && !Regex.IsMatch(targetDir, "^[A-Za-z0-9._-]{1,64}$"))
        { Respond(ctx, 400, "{\"ok\":false,\"error\":\"invalid targetDir\"}"); return; }
        if (!IsHttpUrl(url))
        { Respond(ctx, 400, "{\"ok\":false,\"error\":\"url must be http(s)\"}"); return; }

        lock (Gate)
        {
            if (CurrentSession.Length > 0)
            { Respond(ctx, 409, "{\"ok\":false,\"error\":\"busy\",\"session\":\"" + CurrentSession + "\"}"); return; }
            if (UpRunning)
            { Respond(ctx, 409, "{\"ok\":false,\"error\":\"already updating\",\"state\":\"" + UpState + "\"}"); return; }
            UpRunning = true;
        }
        if (clientId.Length > 0) ProgressClientId = clientId;
        if (targetDir.Length > 0) ClientDirName = targetDir;
        if (version.Length > 0) Version = version;
        lock (UpdateLock)
        {
            UpVersion = version;
            UpStartedAt = NowSec();
            UpFinishedAt = 0;
            UpBytes = 0;
            UpTotal = 0;
            UpPercent = 0;
            UpSpeed = 0;
            UpEta = 0;
            UpError = "";
        }
        SetProgress("queued", 0, 0, "");
        Say("redeploy queued: " + UrlForLog(url) + " -> " + version);
        Thread worker = new Thread(delegate() { RunRedeploy(url, sha, version); });
        worker.IsBackground = true;
        worker.Start();
        Respond(ctx, 202, "{\"ok\":true,\"accepted\":true,\"state\":\"queued\"}");
    }

    // GET /client/redeploy-status：给 WebGame 的"刷新进度"按钮与兜底轮询用
    static void ClientRedeployStatus(HttpListenerContext ctx)
    {
        Respond(ctx, 200, StatusJson());
    }

    static string StatusJson()
    {
        return "{\"ok\":true,\"state\":\"" + UpState + "\""
            + ",\"bytes\":" + UpBytes + ",\"total\":" + UpTotal
            + ",\"percent\":" + UpPercent + ",\"speedBps\":" + UpSpeed
            + ",\"etaSec\":" + UpEta
            + ",\"version\":\"" + Escape(UpVersion) + "\""
            + ",\"error\":\"" + Escape(UpError) + "\""
            + ",\"startedAt\":" + UpStartedAt + ",\"finishedAt\":" + UpFinishedAt
            + ",\"sha256\":\"" + Escape(LocalSha()) + "\""
            + ",\"busy\":" + (CurrentSession.Length > 0 ? "true" : "false") + "}";
    }

    static void SetProgress(string state, long bytes, long total, string error)
    {
        lock (UpdateLock)
        {
            UpState = state;
            UpError = error == null ? "" : error;
            UpUpdatedTick = Environment.TickCount;
            if (total > 0)
            {
                UpBytes = bytes;
                UpTotal = total;
                UpPercent = (int)Math.Min(100, bytes * 100 / total);
            }
            if (state == "done") UpPercent = 100;
        }
    }

    static void RunRedeploy(string url, string sha, string version)
    {
        try
        {
            SetProgress("downloading", 0, 0, "");
            int files = Redeploy(url, sha, version);
            lock (UpdateLock) { UpFinishedAt = NowSec(); }
            // 投递成功后立刻把"目录事实"收成配置并落一份实例基线：状态从
            // downloading 直接跳到可以开会话，中间不留一段"客户端在、实例不在"
            // 的窗口（自检和 ERP 都会去读那个文件）。
            DeriveFromClientDirs();
            WriteInstanceBaseline();
            SetProgress("done", UpBytes, UpTotal, "");
            Say("redeploy done: version=" + version + " files=" + files);
        }
        catch (Exception ex)
        {
            lock (UpdateLock) { UpFinishedAt = NowSec(); }
            SetProgress("failed", UpBytes, UpTotal, ex.Message);
            Say("redeploy failed: " + ex.Message);
        }
        finally
        {
            UpRunning = false;
        }
    }

    // 服务端主动推送：POST /client/upload?version=...&targetDir=...&sha256=...&clientId=... + 二进制 zip 请求体
    // 请求体边收边写 .part；收齐并校验 SHA-256 后返回 202，解包/换目录在后台线程跑。
    static void ClientUpload(HttpListenerContext ctx)
    {
        string version = (ctx.Request.QueryString["version"] ?? "").Trim();
        string targetDir = (ctx.Request.QueryString["targetDir"] ?? "").Trim();
        string sha = (ctx.Request.QueryString["sha256"] ?? "").Trim().ToLowerInvariant();
        string clientId = (ctx.Request.QueryString["clientId"] ?? "").Trim();
        if (version.Length == 0) { Respond(ctx, 400, "{\"ok\":false,\"error\":\"version required\"}"); return; }
        if (!IsSha256Hex(sha)) { Respond(ctx, 400, "{\"ok\":false,\"error\":\"sha256 must be 64 hex chars\"}"); return; }
        if (targetDir.Length > 0 && !Regex.IsMatch(targetDir, "^[A-Za-z0-9._-]{1,64}$"))
        { Respond(ctx, 400, "{\"ok\":false,\"error\":\"invalid targetDir\"}"); return; }
        long total = ctx.Request.ContentLength64;
        if (total <= 0) { Respond(ctx, 411, "{\"ok\":false,\"error\":\"Content-Length required\"}"); return; }

        lock (Gate)
        {
            if (CurrentSession.Length > 0)
            { Respond(ctx, 409, "{\"ok\":false,\"error\":\"busy\",\"session\":\"" + CurrentSession + "\"}"); return; }
            if (UpRunning)
            { Respond(ctx, 409, "{\"ok\":false,\"error\":\"already updating\",\"state\":\"" + UpState + "\"}"); return; }
            UpRunning = true;
        }
        if (clientId.Length > 0) ProgressClientId = clientId;
        if (targetDir.Length > 0) ClientDirName = targetDir;
        if (version.Length > 0) Version = version;
        lock (UpdateLock)
        {
            UpVersion = version;
            UpStartedAt = NowSec();
            UpFinishedAt = 0;
            UpBytes = 0;
            UpTotal = total;
            UpPercent = 0;
            UpSpeed = 0;
            UpEta = 0;
            UpError = "";
        }
        SetProgress("uploading", 0, total, "");

        string part = Path.Combine(RuntimeDir, "client-upload.zip.part");
        string zipPath = Path.Combine(RuntimeDir, "client-upload.zip");
        try
        {
            Directory.CreateDirectory(RuntimeDir);
            Say("client upload started: version=" + version + " bytes=" + total);
            ReceiveUploadToFile(ctx.Request, part, total, delegate(long done, long len, long speed)
            {
                lock (UpdateLock)
                {
                    UpBytes = done;
                    UpTotal = len;
                    UpPercent = len > 0 ? (int)Math.Min(100, done * 100 / len) : 0;
                    UpSpeed = speed;
                    UpUpdatedTick = Environment.TickCount;
                }
            });

            SetProgress("verifying", total, total, "");
            string got = Sha256File(part);
            if (got != sha) throw new Exception("sha256 mismatch: expected " + sha + ", got " + got);
            if (File.Exists(zipPath)) File.Delete(zipPath);
            File.Move(part, zipPath);
            SetProgress("queued", total, total, "");
            Say("client upload received: version=" + version + " bytes=" + total + " sha256=" + got);
            Thread worker = new Thread(delegate() { RunClientInstallFromZip(zipPath, sha, version); });
            worker.IsBackground = true;
            worker.Start();
            Respond(ctx, 202, "{\"ok\":true,\"accepted\":true,\"state\":\"queued\",\"bytes\":" + total
                + ",\"sha256\":\"" + Escape(got) + "\",\"version\":\"" + Escape(version) + "\"}");
        }
        catch (Exception ex)
        {
            try { if (File.Exists(part)) File.Delete(part); } catch (Exception) { }
            lock (UpdateLock) { UpFinishedAt = NowSec(); }
            SetProgress("failed", UpBytes, UpTotal, ex.Message);
            UpRunning = false;
            Say("client upload failed: " + ex.Message);
            Respond(ctx, 400, "{\"ok\":false,\"state\":\"failed\",\"error\":\"" + Escape(ex.Message) + "\"}");
        }
    }

    static void RunClientInstallFromZip(string zipPath, string sha, string version)
    {
        try
        {
            int files = InstallClientZip(zipPath, sha, version);
            lock (UpdateLock) { UpFinishedAt = NowSec(); }
            DeriveFromClientDirs();
            WriteInstanceBaseline();
            SetProgress("done", UpBytes, UpTotal, "");
            Say("upload install done: version=" + version + " files=" + files);
        }
        catch (Exception ex)
        {
            lock (UpdateLock) { UpFinishedAt = NowSec(); }
            SetProgress("failed", UpBytes, UpTotal, ex.Message);
            Say("upload install failed: " + ex.Message);
        }
        finally
        {
            UpRunning = false;
        }
    }

    // 真正的更新动作：调用方必须已确认无会话在跑（UpRunning 由 RunRedeploy 持有）
    static int Redeploy(string url, string sha, string version)
    {
        Directory.CreateDirectory(RuntimeDir);
        string zipPath = Path.Combine(RuntimeDir, "client-download.zip");
        // 先下到 .part：中断/重启后可从已下载的长度续传，不从头再来
        string part = zipPath + ".part";

        Say("redeploy: downloading " + UrlForLog(url));
        DownloadWithRetry(url, part, 3);
        if (File.Exists(zipPath)) File.Delete(zipPath);
        File.Move(part, zipPath);

        SetProgress("verifying", UpTotal, UpTotal, "");
        string got = Sha256File(zipPath);
        if (!string.IsNullOrEmpty(sha) && got != sha.ToLowerInvariant())
            throw new Exception("sha256 mismatch: expected " + sha + ", got " + got);
        return InstallClientZip(zipPath, got, version);
    }

    static int InstallClientZip(string zipPath, string sha, string version)
    {
        string stage = Path.Combine(RuntimeDir, "client-stage");
        string backup = ClientDir + ".bak";
        string got = sha ?? "";

        SetProgress("extracting", 0, 0, "");
        if (Directory.Exists(stage)) DeleteTree(stage);
        Directory.CreateDirectory(stage);
        ZipFile.ExtractToDirectory(zipPath, stage);

        // 包的两种布局都接受：zip 根目录就是客户端，或只包一层文件夹
        string src = stage;
        string[] subs = Directory.GetDirectories(stage);
        if (subs.Length == 1 && Directory.GetFiles(stage).Length == 0) src = subs[0];
        // 形状校验：认不出客户端就立刻放弃，别把旧包换掉
        if (!Directory.Exists(Path.Combine(src, "mods")) && !Directory.Exists(Path.Combine(src, "versions"))
            && !File.Exists(Path.Combine(src, "minecraft.jar")))
            throw new Exception("package layout not recognized (no mods/versions found)");

        int files = Directory.GetFiles(src, "*", SearchOption.AllDirectories).Length;

        SetProgress("swapping", 0, 0, "");
        Directory.CreateDirectory(Path.GetDirectoryName(ClientDir));
        if (Directory.Exists(ClientDir))
        {
            if (Directory.Exists(backup)) DeleteTree(backup);
            Directory.Move(ClientDir, backup);
        }
        Directory.Move(src, ClientDir);
        File.WriteAllText(ClientVersionFile, version, new UTF8Encoding(false));
        try { File.WriteAllText(ClientShaFile, got, new UTF8Encoding(false)); } catch (Exception) { }

        try { if (File.Exists(zipPath)) File.Delete(zipPath); } catch (Exception) { }
        try { if (Directory.Exists(stage)) DeleteTree(stage); } catch (Exception) { }
        try { if (Directory.Exists(backup)) DeleteTree(backup); } catch (Exception) { }
        Say("redeploy done: version=" + version + " files=" + files);
        return files;
    }

    static string Sha256File(string path)
    {
        using (var sha = SHA256.Create())
        using (var fs = File.OpenRead(path))
        {
            byte[] d = sha.ComputeHash(fs);
            var sb = new StringBuilder(d.Length * 2);
            foreach (byte b in d) sb.Append(b.ToString("x2"));
            return sb.ToString();
        }
    }

    static bool IsHttpUrl(string url)
    {
        if (url == null) return false;
        string u = url.Trim().ToLowerInvariant();
        return u.StartsWith("http://") || u.StartsWith("https://");
    }

    /** 日志里脱敏 URL 查询串：临时下载 token / 外链签名参数不落日志。 */
    static string UrlForLog(string url)
    {
        if (String.IsNullOrEmpty(url)) return "";
        try
        {
            Uri u = new Uri(url);
            string left = u.GetLeftPart(UriPartial.Path);
            return String.IsNullOrEmpty(u.Query) ? left : left + "?<redacted>";
        }
        catch
        {
            return "<invalid-url>";
        }
    }

    static long NowSec()
    {
        return (long)(DateTime.UtcNow - new DateTime(1970, 1, 1, 0, 0, 0, DateTimeKind.Utc)).TotalSeconds;
    }

    /** 下载失败重试；已下载的部分留在 .part，下一次尝试从断点续传。 */
    static void DownloadWithRetry(string url, string part, int attempts)
    {
        Exception last = null;
        for (int i = 1; i <= attempts; i++)
        {
            try { DownloadFile(url, part); return; }
            catch (Exception ex)
            {
                last = ex;
                Say("download attempt " + i + "/" + attempts + " failed: " + ex.Message);
                if (i < attempts) Thread.Sleep(2000 * i);
            }
        }
        throw new Exception("下载失败（已重试 " + attempts + " 次）：" + (last == null ? "" : last.Message));
    }

    /**
     * 流式下载 + Range 断点续传。
     *
     * <p>为什么不继续用 WebClient.DownloadFile：它没有进度回调、没有超时、
     * 也不能续传；209MB 的包在慢链路上断一次就要从头再来。</p>
     */
    static void DownloadFile(string url, string part)
    {
        long existing = 0;
        try { if (File.Exists(part)) existing = new FileInfo(part).Length; } catch (Exception) { }

        HttpWebRequest req = (HttpWebRequest)WebRequest.Create(url);
        req.Method = "GET";
        req.Timeout = 30000;
        req.ReadWriteTimeout = 60000;
        req.AllowAutoRedirect = true;
        req.UserAgent = "cloud-session-agent/1.0";
        req.Headers["X-Cloud-Key"] = CloudKey;
        if (existing > 0) req.AddRange(existing);

        long total = 0;
        long done = existing;
        using (HttpWebResponse resp = (HttpWebResponse)req.GetResponse())
        {
            bool resumed = resp.StatusCode == HttpStatusCode.PartialContent;
            long remaining = resp.ContentLength;
            if (remaining < 0) remaining = 0;
            total = resumed ? existing + remaining : remaining;
            if (!resumed) { existing = 0; done = 0; }
            SetProgress("downloading", done, total, "");

            using (FileStream fs = new FileStream(part, resumed ? FileMode.Append : FileMode.Create, FileAccess.Write))
            {
                using (Stream st = resp.GetResponseStream())
                {
                    byte[] buf = new byte[81920];
                    long lastTick = Environment.TickCount;
                    long lastBytes = done;
                    int n;
                    while ((n = st.Read(buf, 0, buf.Length)) > 0)
                    {
                        fs.Write(buf, 0, n);
                        done += n;
                        long now = Environment.TickCount;
                        if (now - lastTick >= 500)
                        {
                            long speed = (long)((done - lastBytes) * 1000.0 / Math.Max(1L, now - lastTick));
                            int eta = 0;
                            if (speed > 0 && total > done) eta = (int)((total - done) / speed);
                            lock (UpdateLock)
                            {
                                UpState = "downloading";
                                UpBytes = done;
                                UpTotal = total;
                                UpPercent = total > 0 ? (int)Math.Min(100, done * 100 / total) : 0;
                                UpSpeed = speed;
                                UpEta = eta;
                                UpUpdatedTick = now;
                            }
                            lastTick = now;
                            lastBytes = done;
                        }
                    }
                    lock (UpdateLock) { UpBytes = done; }
                }
            }
        }
    }

    static string McUrl()
    {
        if (McBase.Length > 0) return McBase;
        return "http://" + ServerHost + ":" + ServerPort;
    }

    /** 从 java 路径推断主版本，写进实例 JSON 的 java.major。
        以前这里硬编码 8，导致 1.20.1（需要 Java 17）按 Java 8 的启动参数跑，客户端直接起不来。
        覆盖 jdk8 / jdk-8 / jdk17 / jdk-21 / jdk1.8 等常见命名。 */
    static int GuessJavaMajor(string p)
    {
        if (string.IsNullOrEmpty(p)) return 8;
        var m = System.Text.RegularExpressions.Regex.Match(p, @"jdk[-_ ]?(\d+)(?:\.(\d+))?",
            System.Text.RegularExpressions.RegexOptions.IgnoreCase);
        if (!m.Success) return 8;
        int a = int.Parse(m.Groups[1].Value);
        if (a == 1 && m.Groups[2].Success) a = int.Parse(m.Groups[2].Value);
        return a >= 8 ? a : 8;
    }

    /** 从 JDK/JRE 的 release 文件读取主版本；读不到时退回路径名推断。 */
    static int ProbeJavaMajor(string javaExe)
    {
        if (string.IsNullOrEmpty(javaExe)) return 0;
        try
        {
            string bin = Path.GetDirectoryName(javaExe);
            string home = bin == null ? "" : Path.GetDirectoryName(bin);
            if (!string.IsNullOrEmpty(home))
            {
                string rel = Path.Combine(home, "release");
                if (File.Exists(rel))
                {
                    foreach (var raw in File.ReadAllLines(rel))
                    {
                        string t = raw.Trim();
                        if (!t.StartsWith("JAVA_VERSION=", StringComparison.Ordinal)) continue;
                        string v = t.Substring("JAVA_VERSION=".Length).Trim().Trim('"');
                        string[] parts = v.Split('.');
                        int n;
                        if (parts.Length > 0 && int.TryParse(parts[0], out n))
                        {
                            if (n == 1 && parts.Length > 1) int.TryParse(parts[1], out n);
                            if (n >= 5) return n;
                        }
                    }
                }
            }
        }
        catch (Exception) { }
        return GuessJavaMajor(javaExe);
    }

    static string JavaExeInHome(string home)
    {
        if (string.IsNullOrEmpty(home) || !Directory.Exists(home)) return "";
        string w = Path.Combine(home, "bin", "javaw.exe");
        if (File.Exists(w)) return w;
        string j = Path.Combine(home, "bin", "java.exe");
        return File.Exists(j) ? j : "";
    }

    /** 向下扫 depth 层找第一个 JRE 根（含 bin\javaw.exe 或 bin\java.exe）。 */
    static void CollectJavaHomes(string root, int depth, List<string> bins, HashSet<string> seen)
    {
        if (depth < 0 || string.IsNullOrEmpty(root) || !Directory.Exists(root)) return;
        string exe = JavaExeInHome(root);
        if (exe.Length > 0)
        {
            string key = root.TrimEnd('\\').ToLowerInvariant();
            if (seen.Add(key)) bins.Add(exe);
            return;
        }
        try
        {
            string[] kids = Directory.GetDirectories(root);
            Array.Sort(kids, StringComparer.OrdinalIgnoreCase);
            foreach (var k in kids) CollectJavaHomes(k, depth - 1, bins, seen);
        }
        catch (Exception) { }
    }

    static List<string> DiscoverJavaExes()
    {
        var bins = new List<string>();
        var seen = new HashSet<string>(StringComparer.OrdinalIgnoreCase);
        CollectJavaHomes(Path.Combine(GamesRoot, "runtime", "jre"), 3, bins, seen);
        CollectJavaHomes(Environment.GetEnvironmentVariable("JAVA_HOME"), 0, bins, seen);
        string[] vendors = new string[] { "Java", "Eclipse Adoptium", "Microsoft", "Zulu", "BellSoft", "Amazon Corretto", "AdoptOpenJDK", "Semeru" };
        foreach (var varName in new string[] { "ProgramFiles", "ProgramFiles(x86)" })
        {
            string baseDir = Environment.GetEnvironmentVariable(varName);
            if (string.IsNullOrEmpty(baseDir)) continue;
            foreach (var v in vendors) CollectJavaHomes(Path.Combine(baseDir, v), 2, bins, seen);
        }
        CollectJavaHomes(Path.Combine(ClientDir, "runtime"), 4, bins, seen);
        // 历史放置：云机 JDK8/17 在 C:\dev\jdk*，JDK25 在 tools\jdk25。
        CollectJavaHomes(@"C:\mc\jre8", 0, bins, seen);
        CollectJavaHomes(@"C:\dev\jdk8\jdk8u504-b01", 0, bins, seen);
        CollectJavaHomes(@"C:\dev", 1, bins, seen);
        return bins;
    }

    /** 目标客户端版本要求的 Java 主版本：优先 versions/<v>/<v>.json 的 javaVersion.majorVersion，
        缺失时按 MC 版本区间兜底（1.12 无该字段；1.21+ 为 21；26.x 为 25）。 */
    static int RequiredJavaMajor(string version)
    {
        try
        {
            string vf = Path.Combine(ClientDir, "versions", version, version + ".json");
            if (File.Exists(vf))
            {
                string text = File.ReadAllText(vf);
                var m = Regex.Match(text, "\"javaVersion\"\\s*:\\s*\\{[^}]*\"majorVersion\"\\s*:\\s*(\\d+)");
                int n;
                if (m.Success && int.TryParse(m.Groups[1].Value, out n) && n >= 5) return n;
            }
        }
        catch (Exception) { }
        int major, minor;
        if (!TryMcMajorMinor(version, out major, out minor)) return 8;
        if (major > 1) return 25;
        if (major == 1 && minor >= 21) return 21;
        if (major == 1 && minor >= 18) return 17;
        if (major == 1 && minor >= 17) return 16;
        return 8;
    }

    // ===== Java 运行时资源（只认 <安装根>\resources\java） =====

    static string ReadReleaseRawVersion(string home)
    {
        try
        {
            string rel = Path.Combine(home, "release");
            if (!File.Exists(rel)) return "";
            foreach (string raw in File.ReadAllLines(rel))
            {
                string t = raw.Trim();
                if (!t.StartsWith("JAVA_VERSION=", StringComparison.Ordinal)) continue;
                return t.Substring("JAVA_VERSION=".Length).Trim().Trim('"');
            }
        }
        catch (Exception) { }
        return "";
    }

    /// 只从 release 文件解析真实主版本（1.8.0_xxx -> 8；17.0.2 -> 17），读不到返回 0，绝不猜。
    static int ReadReleaseMajor(string home)
    {
        string v = ReadReleaseRawVersion(home);
        if (v.Length == 0) return 0;
        string[] parts = v.Split('.');
        int n;
        if (parts.Length > 0 && int.TryParse(parts[0], out n))
        {
            if (n == 1 && parts.Length > 1) int.TryParse(parts[1], out n);
            if (n >= 5) return n;
        }
        return 0;
    }

    /// 返回 [home, javaExe, majorStr, versionStr]，按主版本升序、目录去重。
    static List<string[]> ScanResourceJavas()
    {
        var byHome = new Dictionary<string, string[]>(StringComparer.OrdinalIgnoreCase);
        if (!Directory.Exists(JavaResourceDir)) return new List<string[]>();
        var candidates = new List<string>();
        candidates.Add(JavaResourceDir);
        try
        {
            foreach (string d1 in Directory.GetDirectories(JavaResourceDir))
            {
                if (Path.GetFileName(d1).StartsWith(".") || Path.GetFileName(d1).Contains(".bak-")) continue;
                candidates.Add(d1);
                try { foreach (string d2 in Directory.GetDirectories(d1)) candidates.Add(d2); }
                catch (Exception) { }
            }
        }
        catch (Exception) { }
        foreach (string home in candidates)
        {
            string key = home.TrimEnd('\\').ToLowerInvariant();
            if (byHome.ContainsKey(key)) continue;
            string exe = JavaExeInHome(home);
            if (exe.Length == 0) continue;
            int m = ReadReleaseMajor(home);
            if (m <= 0) continue;
            byHome[key] = new string[] { home, exe, m.ToString(), ReadReleaseRawVersion(home) };
        }
        var list = new List<string[]>(byHome.Values);
        list.Sort(delegate(string[] a, string[] b) { return int.Parse(a[2]).CompareTo(int.Parse(b[2])); });
        return list;
    }

    static List<int> ResourceJavaMajors()
    {
        var nums = new List<int>();
        foreach (string[] item in ScanResourceJavas())
        {
            int m = int.Parse(item[2]);
            if (!nums.Contains(m)) nums.Add(m);
        }
        nums.Sort();
        return nums;
    }

    static string IntListJson(List<int> nums)
    {
        var parts = new List<string>();
        if (nums != null) foreach (int n in nums) parts.Add(n.ToString());
        return "[" + string.Join(", ", parts.ToArray()) + "]";
    }

    /// 服务端权威模式下唯一的 Java 查找口径：只认 resources\java 下 release 主版本严格相等的 JDK。
    static string FindResourceJava(int major)
    {
        string exactFolder = Path.Combine(JavaResourceDir, "jdk-" + major);
        if (Directory.Exists(exactFolder) && ReadReleaseMajor(exactFolder) == major)
        {
            string exe = JavaExeInHome(exactFolder);
            if (exe.Length > 0) return exe;
        }
        foreach (string[] item in ScanResourceJavas())
        {
            if (int.Parse(item[2]) == major && File.Exists(item[1])) return item[1];
        }
        return "";
    }

    static string JavaMissingErrorJson(int major)
    {
        List<int> avail = ResourceJavaMajors();
        string msg = "云机缺少 Java " + major + " 运行时：只认 " + Path.Combine(JavaResourceDir, "jdk-" + major)
            + "（当前 resources\\java 下已安装主版本：[" + string.Join(", ", ToStringArray(avail)) + "]）。请在 ERP「Java 运行时」制品中下发对应版本后再启动。";
        return "{\"ok\":false,\"code\":\"java_missing\",\"error\":\"" + Escape(msg) + "\""
            + ",\"requiredMajor\":" + major + ",\"availableMajors\":" + IntListJson(avail)
            + ",\"resourceDir\":\"" + Escape(JavaResourceDir) + "\"}";
    }

    static void RuntimeJavaInfo(HttpListenerContext ctx)
    {
        var items = new List<string>();
        foreach (string[] item in ScanResourceJavas())
        {
            items.Add("{\"major\":" + item[2] + ",\"version\":\"" + Escape(item[3]) + "\""
                + ",\"path\":\"" + Escape(item[1]) + "\",\"home\":\"" + Escape(item[0]) + "\""
                + ",\"folder\":\"" + Escape(Path.GetFileName(item[0].TrimEnd('\\'))) + "\"}");
        }
        string json = "{\"ok\":true,\"resourceDir\":\"" + Escape(JavaResourceDir) + "\""
            + ",\"exists\":" + (Directory.Exists(JavaResourceDir) ? "true" : "false")
            + ",\"availableMajors\":" + IntListJson(ResourceJavaMajors())
            + ",\"javas\":[" + string.Join(",", items.ToArray()) + "]"
            + ",\"redeploy\":" + RuntimeProgressJson() + "}";
        Respond(ctx, 200, json);
    }

    static string RuntimeProgressJson()
    {
        lock (RjLock)
        {
            return "{\"state\":\"" + RjState + "\",\"javaMajor\":" + RjMajor
                + ",\"bytes\":" + RjBytes + ",\"total\":" + RjTotal
                + ",\"percent\":" + RjPercent + ",\"speedBps\":" + RjSpeed
                + ",\"error\":\"" + Escape(RjError) + "\""
                + ",\"targetDir\":\"" + Escape(RjTargetDir) + "\""
                + ",\"startedAt\":" + RjStartedAt + ",\"finishedAt\":" + RjFinishedAt + "}";
        }
    }

    static void RuntimeJavaRedeployStatus(HttpListenerContext ctx)
    {
        Respond(ctx, 200, "{\"ok\":true,\"running\":" + (RjRunning ? "true" : "false")
            + ",\"progress\":" + RuntimeProgressJson() + "}");
    }

    static void RuntimeJavaRedeploy(HttpListenerContext ctx)
    {
        string body = Body(ctx.Request);
        int major = IntOr(Field(body, "javaMajor"), 0);
        string url = FieldText(body, "url").Trim();
        string sha = FieldText(body, "sha256").Trim().ToLowerInvariant();
        bool force = BoolOr(body, "force", false);
        string clientId = Field(body, "clientId").Trim();
        string taskId = Field(body, "taskId").Trim();
        if (major < 5 || major > 100)
        { Respond(ctx, 400, "{\"ok\":false,\"error\":\"javaMajor 不合法：\"" + major + "}"); return; }
        if (!IsHttpUrl(url))
        { Respond(ctx, 400, "{\"ok\":false,\"error\":\"url 必须以 http:// 或 https:// 开头\"}"); return; }
        if (sha.Length > 0 && !Regex.IsMatch(sha, "^[0-9a-f]{64}$"))
        { Respond(ctx, 400, "{\"ok\":false,\"error\":\"sha256 必须是 64 位十六进制\"}"); return; }

        string targetDir = Path.Combine(JavaResourceDir, "jdk-" + major);
        if (!force && Directory.Exists(targetDir) && ReadReleaseMajor(targetDir) == major
            && JavaExeInHome(targetDir).Length > 0)
        {
            Respond(ctx, 200, "{\"ok\":true,\"alreadyInstalled\":true,\"state\":\"done\",\"javaMajor\":" + major
                + ",\"path\":\"" + Escape(JavaExeInHome(targetDir)) + "\"}");
            return;
        }

        lock (RjLock)
        {
            if (RjRunning)
            {
                Respond(ctx, 409, "{\"ok\":false,\"error\":\"已有 Java 运行时正在下发中（Java " + RjMajor + "），请等待完成后重试\",\"state\":\"" + RjState + "\"}");
                return;
            }
            RjRunning = true;
            RjMajor = major;
            RjTargetDir = targetDir;
            RjState = "queued";
            RjError = "";
            RjBytes = 0;
            RjTotal = 0;
            RjPercent = 0;
            RjSpeed = 0;
            RjStartedAt = NowSec();
            RjFinishedAt = 0;
            RjClientId = clientId;
            RjTaskId = taskId;
            RjUpdatedTick = Environment.TickCount;
            LastRjPushTick = 0;
        }
        Say("java runtime redeploy queued: java " + major + " <- " + UrlForLog(url) + " -> " + targetDir);
        Thread worker = new Thread(delegate() { RunRuntimeRedeploy(major, url, sha); });
        worker.IsBackground = true;
        worker.Start();
        Respond(ctx, 202, "{\"ok\":true,\"accepted\":true,\"state\":\"queued\",\"javaMajor\":" + major + "}");
    }

    // 服务端主动推送：POST /runtime/upload?javaMajor=8&sha256=...&force=1 + 二进制 zip 请求体
    // 先流式写入 .part 并校验 SHA-256；通过后返回 202，解压/安装由后台线程完成。
    static void RuntimeJavaUpload(HttpListenerContext ctx)
    {
        int major = IntOr(ctx.Request.QueryString["javaMajor"], 0);
        string sha = (ctx.Request.QueryString["sha256"] ?? "").Trim().ToLowerInvariant();
        bool force = ctx.Request.QueryString["force"] == "1"
            || string.Equals(ctx.Request.QueryString["force"], "true", StringComparison.OrdinalIgnoreCase);
        string clientId = (ctx.Request.QueryString["clientId"] ?? "").Trim();
        string taskId = (ctx.Request.QueryString["taskId"] ?? "").Trim();
        if (major < 5 || major > 100)
        { Respond(ctx, 400, "{\"ok\":false,\"error\":\"javaMajor 不合法：" + major + "\"}"); return; }
        if (!IsSha256Hex(sha))
        { Respond(ctx, 400, "{\"ok\":false,\"error\":\"sha256 必须是 64 位十六进制\"}"); return; }
        long total = ctx.Request.ContentLength64;
        if (total <= 0)
        { Respond(ctx, 411, "{\"ok\":false,\"error\":\"Content-Length required\"}"); return; }

        string targetDir = Path.Combine(JavaResourceDir, "jdk-" + major);
        if (!force && Directory.Exists(targetDir) && ReadReleaseMajor(targetDir) == major
            && JavaExeInHome(targetDir).Length > 0)
        {
            Respond(ctx, 200, "{\"ok\":true,\"alreadyInstalled\":true,\"state\":\"done\",\"javaMajor\":" + major
                + ",\"path\":\"" + Escape(JavaExeInHome(targetDir)) + "\"}");
            return;
        }

        lock (RjLock)
        {
            if (RjRunning)
            {
                Respond(ctx, 409, "{\"ok\":false,\"error\":\"已有 Java 运行时正在下发中（Java " + RjMajor + "），请等待完成后重试\",\"state\":\"" + RjState + "\"}");
                return;
            }
            RjRunning = true;
            RjMajor = major;
            RjTargetDir = targetDir;
            RjState = "uploading";
            RjError = "";
            RjBytes = 0;
            RjTotal = total;
            RjPercent = 0;
            RjSpeed = 0;
            RjStartedAt = NowSec();
            RjFinishedAt = 0;
            RjClientId = clientId;
            RjTaskId = taskId;
            RjUpdatedTick = Environment.TickCount;
            LastRjPushTick = 0;
        }

        string part = Path.Combine(RuntimeDir, "java-" + major + ".zip.part");
        string zipPath = Path.Combine(RuntimeDir, "java-" + major + ".zip");
        try
        {
            Directory.CreateDirectory(RuntimeDir);
            Say("java runtime upload started: java " + major + " bytes=" + total + " -> " + targetDir);
            ReceiveUploadToFile(ctx.Request, part, total, delegate(long done, long len, long speed)
            {
                lock (RjLock)
                {
                    RjBytes = done;
                    RjTotal = len;
                    RjPercent = len > 0 ? (int)Math.Min(100, done * 100 / len) : 0;
                    RjSpeed = speed;
                    RjUpdatedTick = Environment.TickCount;
                }
            });
            SetRjProgress("verifying", total, total, "");
            string got = Sha256File(part);
            if (got != sha) throw new Exception("sha256 校验失败：期望 " + sha + "，实际 " + got);
            if (File.Exists(zipPath)) File.Delete(zipPath);
            File.Move(part, zipPath);
            SetRjProgress("queued", total, total, "");
            Say("java runtime upload received: java " + major + " bytes=" + total + " sha256=" + got);
        }
        catch (Exception ex)
        {
            try { if (File.Exists(part)) File.Delete(part); } catch (Exception) { }
            SetRjProgress("failed", RjBytes, total, ex.Message);
            lock (RjLock) { RjFinishedAt = NowSec(); RjRunning = false; }
            Say("java runtime upload failed: java " + major + " " + ex.Message);
            Respond(ctx, 400, "{\"ok\":false,\"state\":\"failed\",\"error\":\"" + Escape(ex.Message) + "\"}");
            return;
        }

        Thread worker = new Thread(delegate() { RunRuntimeInstallUploaded(major, zipPath); });
        worker.IsBackground = true;
        worker.Start();
        Respond(ctx, 202, "{\"ok\":true,\"accepted\":true,\"state\":\"queued\",\"javaMajor\":" + major
            + ",\"bytes\":" + total + ",\"sha256\":\"" + Escape(sha) + "\"}");
    }

    static void SetRjProgress(string state, long bytes, long total, string error)
    {
        lock (RjLock)
        {
            RjState = state;
            RjError = error == null ? "" : error;
            RjUpdatedTick = Environment.TickCount;
            if (total > 0)
            {
                RjBytes = bytes;
                RjTotal = total;
                RjPercent = (int)Math.Min(100, bytes * 100 / total);
            }
            if (state == "done") RjPercent = 100;
        }
    }

    static void RunRuntimeRedeploy(int major, string url, string sha)
    {
        string zipPart = Path.Combine(RuntimeDir, "java-" + major + ".zip.part");
        string zipPath = Path.Combine(RuntimeDir, "java-" + major + ".zip");
        try
        {
            Directory.CreateDirectory(RuntimeDir);
            SetRjProgress("downloading", 0, 0, "");
            DownloadRuntimeFile(url, zipPart);

            SetRjProgress("verifying", RjBytes, RjTotal, "");
            if (sha.Length > 0)
            {
                string got = Sha256File(zipPart);
                if (got != sha) throw new Exception("sha256 校验失败：期望 " + sha + "，实际 " + got);
            }
            if (File.Exists(zipPath)) File.Delete(zipPath);
            File.Move(zipPart, zipPath);
            InstallRuntimeZipCore(major, zipPath);
            lock (RjLock) { RjFinishedAt = NowSec(); }
        }
        catch (Exception ex)
        {
            SetRjProgress("failed", RjBytes, RjTotal, ex.Message);
            lock (RjLock) { RjFinishedAt = NowSec(); }
            try { string stageRoot = Path.Combine(RuntimeDir, "java-stage-" + major); if (Directory.Exists(stageRoot)) DeleteTree(stageRoot); } catch (Exception) { }
            Say("java runtime install failed: java " + major + " " + ex.Message);
        }
        finally
        {
            RjRunning = false;
        }
    }

    static void RunRuntimeInstallUploaded(int major, string zipPath)
    {
        try
        {
            InstallRuntimeZipCore(major, zipPath);
            lock (RjLock) { RjFinishedAt = NowSec(); }
        }
        catch (Exception ex)
        {
            SetRjProgress("failed", RjBytes, RjTotal, ex.Message);
            lock (RjLock) { RjFinishedAt = NowSec(); }
            try { string stageRoot = Path.Combine(RuntimeDir, "java-stage-" + major); if (Directory.Exists(stageRoot)) DeleteTree(stageRoot); } catch (Exception) { }
            Say("java runtime install failed: java " + major + " " + ex.Message);
        }
        finally
        {
            RjRunning = false;
        }
    }

    static void InstallRuntimeZipCore(int major, string zipPath)
    {
        string stageRoot = Path.Combine(RuntimeDir, "java-stage-" + major);
        string targetDir = Path.Combine(JavaResourceDir, "jdk-" + major);
        string backupDir = "";
        SetRjProgress("extracting", 0, 0, "");
        if (Directory.Exists(stageRoot)) DeleteTree(stageRoot);
        Directory.CreateDirectory(stageRoot);
        ExtractZipSafe(zipPath, stageRoot);

        string bestHome = "";
        int bestDepth = int.MaxValue;
        var foundMajors = new List<int>();
        foreach (string dir in Directory.GetDirectories(stageRoot, "*", SearchOption.AllDirectories))
        {
            string exe = JavaExeInHome(dir);
            if (exe.Length == 0) continue;
            int m = ReadReleaseMajor(dir);
            if (m <= 0) m = ProbeJavaMajor(exe);
            if (!foundMajors.Contains(m)) foundMajors.Add(m);
            if (m != major) continue;
            int depth = dir.Length - stageRoot.Length;
            string name = Path.GetFileName(dir.TrimEnd('\\'));
            if (string.Equals(name, "jdk-" + major, StringComparison.OrdinalIgnoreCase)) depth -= 100000;
            if (bestHome.Length == 0 || depth < bestDepth) { bestHome = dir; bestDepth = depth; }
        }
        // 压缩包直接平铺（stageRoot 本身就是 JDK 根）
        if (JavaExeInHome(stageRoot).Length > 0)
        {
            int m = ReadReleaseMajor(stageRoot);
            if (m <= 0) m = ProbeJavaMajor(JavaExeInHome(stageRoot));
            if (!foundMajors.Contains(m)) foundMajors.Add(m);
            if (m == major) bestHome = stageRoot;
        }
        if (bestHome.Length == 0)
        {
            throw new Exception("JDK 包内未找到与预期主版本一致的 JDK：期望 Java " + major
                + "，包内探测到 [" + string.Join(", ", ToStringArray(foundMajors)) + "]，请核对 Java 主版本号或更换正确的 zip 包");
        }

        SetRjProgress("installing", 0, 0, "");
        Directory.CreateDirectory(JavaResourceDir);
        // 先把旧目标移开，成功后再清理，避免解压一半把可用 JDK 顶掉。
        if (Directory.Exists(targetDir))
        {
            backupDir = targetDir + ".bak-" + DateTime.Now.ToString("yyyyMMddHHmmss");
            Directory.Move(targetDir, backupDir);
        }
        try
        {
            MoveOrCopyDirectory(bestHome, targetDir);
            if (ReadReleaseMajor(targetDir) != major || JavaExeInHome(targetDir).Length == 0)
                throw new Exception("安装落盘后校验失败：" + targetDir);
        }
        catch (Exception ex)
        {
            if (Directory.Exists(targetDir)) { try { DeleteTree(targetDir); } catch (Exception) { } }
            if (backupDir.Length > 0 && Directory.Exists(backupDir))
            {
                try { Directory.Move(backupDir, targetDir); backupDir = ""; } catch (Exception) { }
            }
            throw ex;
        }

        try { if (File.Exists(zipPath)) File.Delete(zipPath); } catch (Exception) { }
        try { if (Directory.Exists(stageRoot)) DeleteTree(stageRoot); } catch (Exception) { }
        if (backupDir.Length > 0 && Directory.Exists(backupDir))
        {
            try { DeleteTree(backupDir); } catch (Exception) { }
        }
        SetRjProgress("done", RjBytes, RjTotal > 0 ? RjTotal : RjBytes, "");
        lock (RjLock) { RjPercent = 100; }
        Say("java runtime installed: Java " + major + " (" + ReadReleaseRawVersion(targetDir) + ") -> " + targetDir);
    }

    static void DownloadRuntimeFile(string url, string part)
    {
        const int maxAttempts = 3;
        Exception last = null;
        for (int attempt = 1; attempt <= maxAttempts; attempt++)
        {
            try
            {
                DownloadRuntimeOnce(url, part);
                return;
            }
            catch (Exception ex)
            {
                last = ex;
                SetRjProgress("downloading", RjBytes, RjTotal, "第 " + attempt + " 次下载中断：" + ex.Message);
                if (attempt < maxAttempts) Thread.Sleep(3000 * attempt);
            }
        }
        throw last;
    }

    static void DownloadRuntimeOnce(string url, string part)
    {
        long existing = File.Exists(part) ? new FileInfo(part).Length : 0;
        HttpWebRequest req = (HttpWebRequest)WebRequest.Create(url);
        req.Timeout = 120000;
        req.ReadWriteTimeout = 60000;
        req.Headers["X-Cloud-Key"] = CloudKey;
        if (existing > 0) req.AddRange(existing);
        HttpWebResponse resp;
        try { resp = (HttpWebResponse)req.GetResponse(); }
        catch (WebException wex)
        {
            var r = wex.Response as HttpWebResponse;
            if (r != null && (int)r.StatusCode == 416)
            {
                try { File.Delete(part); } catch (Exception) { }
                throw new Exception("断点续传位置超出文件长度（416），已清除残卷将重试");
            }
            throw;
        }
        using (resp)
        {
            bool resumed = resp.StatusCode == HttpStatusCode.PartialContent;
            if (!resumed) existing = 0;
            long total = resp.ContentLength > 0 ? existing + resp.ContentLength : 0;
            if (existing > 0 && total > 0 && existing >= total)
            {
                SetRjProgress("downloading", existing, total, "");
                return; // part 已完整，直接复用
            }
            using (Stream input = resp.GetResponseStream())
            using (var output = new FileStream(part, existing > 0 ? FileMode.Append : FileMode.Create, FileAccess.Write))
            {
                byte[] buf = new byte[64 * 1024];
                long done = existing;
                long tick = Environment.TickCount;
                long lastBytes = existing;
                int n;
                while ((n = input.Read(buf, 0, buf.Length)) > 0)
                {
                    output.Write(buf, 0, n);
                    done += n;
                    long now = Environment.TickCount;
                    if (now - tick >= 500)
                    {
                        long speed = (done - lastBytes) * 1000L / Math.Max(1, now - tick);
                        lock (RjLock) { RjSpeed = speed; RjBytes = done; RjTotal = total; RjUpdatedTick = Environment.TickCount; RjPercent = total > 0 ? (int)Math.Min(100, done * 100 / total) : 0; }
                        tick = now;
                        lastBytes = done;
                    }
                }
                lock (RjLock) { RjBytes = done; RjTotal = total; RjUpdatedTick = Environment.TickCount; RjPercent = total > 0 ? (int)Math.Min(100, done * 100 / total) : 100; }
            }
        }
    }

    static void ExtractZipSafe(string zipPath, string destDir)
    {
        string baseFull = Path.GetFullPath(destDir).TrimEnd(Path.DirectorySeparatorChar) + Path.DirectorySeparatorChar;
        using (var archive = System.IO.Compression.ZipFile.OpenRead(zipPath))
        {
            foreach (var entry in archive.Entries)
            {
                string rel = entry.FullName.Replace('/', Path.DirectorySeparatorChar);
                string destFull = Path.GetFullPath(Path.Combine(destDir, rel));
                if (!destFull.StartsWith(baseFull, StringComparison.OrdinalIgnoreCase))
                    throw new Exception("压缩包含越界路径：" + entry.FullName);
                if (rel.EndsWith(Path.DirectorySeparatorChar.ToString()) || entry.Name.Length == 0)
                {
                    Directory.CreateDirectory(destFull);
                    continue;
                }
                string parent = Path.GetDirectoryName(destFull);
                if (parent != null) Directory.CreateDirectory(parent);
                using (Stream input = entry.Open())
                using (var output = new FileStream(destFull, FileMode.Create, FileAccess.Write))
                {
                    input.CopyTo(output);
                }
            }
        }
    }

    static void MoveOrCopyDirectory(string src, string dst)
    {
        try { Directory.Move(src, dst); return; }
        catch (Exception) { }
        CopyTree(src, dst);
        DeleteTree(src);
    }

    /** Prepare 阶段按目标版本校验/重选 Java，避免沿用旧实例的 JavaPath。 */
    static string ResolveJavaForTarget(string version)
    {
        int required = RequiredJavaMajor(version);
        int current = ProbeJavaMajor(JavaPath);
        if (JavaPath.Length > 0 && File.Exists(JavaPath) && (required <= 0 || current == required))
        {
            Say("Prepare Java: version=" + version + " 需要=Java " + required + " 当前=" + JavaPath
                + " (Java " + current + ") 校验通过");
            return JavaPath;
        }
        if (required <= 0) return JavaPath;
        var cands = DiscoverJavaExes();
        string exact = "";
        string above = "";
        int aboveMajor = int.MaxValue;
        foreach (var exe in cands)
        {
            int m = ProbeJavaMajor(exe);
            if (m == required && exact.Length == 0) exact = exe;
            if (m > required && m < aboveMajor) { above = exe; aboveMajor = m; }
        }
        string picked = exact.Length > 0 ? exact : above;
        if (picked.Length > 0)
        {
            Say("Prepare Java: version=" + version + " 需要=Java " + required
                + " 旧=" + (JavaPath.Length > 0 ? JavaPath + "(Java " + current + ")" : "空")
                + " 重选=" + picked + "(Java " + ProbeJavaMajor(picked) + ")");
            return picked;
        }
        Say("Prepare Java: version=" + version + " 需要=Java " + required
            + " 未找到合适运行时（扫描 " + cands.Count + " 个），清空 java.path 交给 stream-server 按版本 json 选择");
        return "";
    }

    /** 解析 Minecraft 版本号的前两段（如 1.16.5 -> 1.16、26.4 -> 26.4）。
        解析失败返回 false，调用方按旧行为处理，避免快照/自定义版本被误判成 1.20+。 */
    static bool TryMcMajorMinor(string v, out int major, out int minor)
    {
        major = 0;
        minor = 0;
        if (string.IsNullOrEmpty(v)) return false;
        var m = Regex.Match(v, @"^\s*(\d+)(?:\.(\d+))?");
        if (!m.Success) return false;
        if (!int.TryParse(m.Groups[1].Value, out major)) return false;
        if (m.Groups[2].Success) int.TryParse(m.Groups[2].Value, out minor);
        return true;
    }

    static bool McAtLeast(string v, int reqMajor, int reqMinor)
    {
        int major, minor;
        if (!TryMcMajorMinor(v, out major, out minor)) return false;
        return major > reqMajor || (major == reqMajor && minor >= reqMinor);
    }

    /** 1.20+ 不再读取 --server/--port，改用 Quick Play 直连参数。 */
    static bool UsesQuickPlayArgs()
    {
        return McAtLeast(McVersion, 1, 20);
    }

    /** 1.16–1.19 的离线社会交互服务会因 multiplayer_server 权限被禁而跳过自动进服。
        通过全部四个 minecraft.api.* host 属性把 services 指到本机关闭端口，使
        checkPrivileges() 抛 AuthenticationUnavailableException，让客户端回退
        OfflineSocialInteractions；不修改 hosts，也不影响旧版（<1.16）客户端。 */
    static bool NeedsOfflineSocialBypass()
    {
        return McAtLeast(McVersion, 1, 16) && !McAtLeast(McVersion, 1, 20);
    }

    /** 把当前状态推给 WebGame，并从响应里取最新的推送间隔（配置永远以服务器为准）。 */
    static void PushProgress()
    {
        string json = "{\"clientId\":\"" + Escape(ProgressClientId) + "\""
            + ",\"state\":\"" + UpState + "\""
            + ",\"bytes\":" + UpBytes + ",\"total\":" + UpTotal
            + ",\"percent\":" + UpPercent + ",\"speedBps\":" + UpSpeed
            + ",\"etaSec\":" + UpEta
            + ",\"version\":\"" + Escape(UpVersion) + "\""
            + ",\"error\":\"" + Escape(UpError) + "\""
            + ",\"sha256\":\"" + Escape(LocalSha()) + "\"}";
        try
        {
            WebClient wc = new WebClient();
            wc.Headers["Content-Type"] = "application/json";
            wc.Headers["X-Cloud-Key"] = CloudKey;
            wc.Encoding = Encoding.UTF8;
            string resp = wc.UploadString(McUrl() + "/api/plugins/WebGame/cloud/client-progress", "POST", json);
            string iv = Field(resp, "progressIntervalSec");
            if (iv.Length > 0)
            {
                int v;
                if (int.TryParse(iv, out v) && v >= 1 && v <= 300) ProgressIntervalSec = v;
            }
            string idle = Field(resp, "idleReportIntervalSec");
            if (idle.Length > 0)
            {
                int v2;
                if (int.TryParse(idle, out v2) && v2 >= 5 && v2 <= 3600) IdleIntervalSec = v2;
            }
        }
        catch (Exception ex)
        {
            Say("progress push failed: " + ex.Message);
        }
    }

    /** 把 Java 运行时下发/安装进度主动推给 WebGame（方案 B 拉取与安装阶段都靠它更新服务端任务）。 */
    static void PushRuntimeProgress()
    {
        string clientId = RjClientId;
        if (string.IsNullOrEmpty(clientId)) return;
        string json;
        lock (RjLock)
        {
            json = "{\"clientId\":\"" + Escape(clientId) + "\""
                + ",\"taskId\":\"" + Escape(RjTaskId) + "\""
                + ",\"state\":\"" + Escape(RjState) + "\""
                + ",\"javaMajor\":" + RjMajor
                + ",\"bytes\":" + RjBytes + ",\"total\":" + RjTotal
                + ",\"percent\":" + RjPercent + ",\"speedBps\":" + RjSpeed
                + ",\"error\":\"" + Escape(RjError) + "\"}";
        }
        try
        {
            WebClient wc = new WebClient();
            wc.Headers["Content-Type"] = "application/json";
            wc.Headers["X-Cloud-Key"] = CloudKey;
            wc.Encoding = Encoding.UTF8;
            string resp = wc.UploadString(McUrl() + "/api/plugins/WebGame/cloud/runtime-progress", "POST", json);
            string iv = Field(resp, "progressIntervalSec");
            if (iv.Length > 0)
            {
                int v;
                if (int.TryParse(iv, out v) && v >= 1 && v <= 300) ProgressIntervalSec = v;
            }
            string idle = Field(resp, "idleReportIntervalSec");
            if (idle.Length > 0)
            {
                int v2;
                if (int.TryParse(idle, out v2) && v2 >= 5 && v2 <= 3600) IdleIntervalSec = v2;
            }
        }
        catch (Exception ex)
        {
            Say("runtime progress push failed: " + ex.Message);
        }
    }

    /** 独立线程：更新期间按服务器下发的间隔推，空闲时低频推（顺便刷新配置）。 */
    static void ProgressLoop()
    {
        while (true)
        {
            try
            {
                Thread.Sleep(1000);
                long now = Environment.TickCount;
                string st = UpState;
                bool active = UpRunning
                    || (st != "idle" && st != "done" && st != "failed")
                    || ((st == "done" || st == "failed") && (now - UpUpdatedTick) < 30000);
                int interval = active ? Math.Max(1, ProgressIntervalSec) : Math.Max(5, IdleIntervalSec);
                if (LastPushTick == 0 || (now - LastPushTick) >= interval * 1000)
                {
                    LastPushTick = now;
                    PushProgress();
                }

                // Java 运行时下发进度独立调度，不被客户端包的 idle 间隔拖慢
                string rjSt = RjState;
                bool rjActive = RjRunning
                    || (rjSt != "idle" && rjSt != "done" && rjSt != "failed")
                    || ((rjSt == "done" || rjSt == "failed") && (now - RjUpdatedTick) < 30000);
                if (rjActive && RjClientId.Length > 0)
                {
                    int rjInterval = RjRunning ? Math.Max(1, ProgressIntervalSec) : Math.Max(5, IdleIntervalSec);
                    if (LastRjPushTick == 0 || (now - LastRjPushTick) >= rjInterval * 1000)
                    {
                        LastRjPushTick = now;
                        PushRuntimeProgress();
                    }
                }
            }
            catch (Exception) { }
        }
    }

    // ===== 服务端权威运行参数计划（Prepare 与 /session/reconfigure 共用同一份生成逻辑） =====

    sealed class RuntimePlan
    {
        public string OptionsText = "";
        public string InstanceJson = "";
        public string JavaExe = "";
        public int JavaMajor = 0;
        public int RequestedMajor = 0;
        public int HeapMb = 2048;
        public string GameArgsDesc = "";
        public string JvmArgsJson = "[]";
        public string GameArgsJson = "[]";
    }

    static void PutOption(List<string> keys, List<string> vals, string key, string val)
    {
        for (int i = 0; i < keys.Count; i++)
        {
            if (string.Equals(keys[i], key, StringComparison.Ordinal)) { vals[i] = val; return; }
        }
        keys.Add(key);
        vals.Add(val);
    }

    static int ClampInt(int v, int min, int max) { return v < min ? min : (v > max ? max : v); }

    /// <summary>
    /// 按服务端下发参数生成 options.txt 与实例 JSON。
    /// javaMajor &gt; 0 时为服务端权威模式：只认 resources\java 下主版本相等的 JDK，缺失抛 JavaMissingException。
    /// body 带 jvmArgs / gameArgs 键时原样使用（含空数组），不带才回落旧版按版本推断（兼容老调用方）。
    /// </summary>
    static RuntimePlan BuildRuntimePlan(string body, string sessionId, string player,
        string savesRel, string clientRel, bool allowLegacyJava)
    {
        var plan = new RuntimePlan();

        string displayModel = Field(body, "displayModel");
        bool fullscreen = !(displayModel.Length > 0
            && displayModel.Equals("windowed", StringComparison.OrdinalIgnoreCase));
        int guiScale = IntOr(Field(body, "displayGuiScale"), 0);
        if (guiScale <= 0 || guiScale > 4) guiScale = 2;
        int maxFps = IntOr(Field(body, "displayMaxFps"), 0);
        if (maxFps <= 0 || maxFps > 260) maxFps = 120;
        int winW = IntOr(Field(body, "displayWidth"), 0);
        int winH = IntOr(Field(body, "displayHeight"), 0);
        if (winW < 0) winW = 0;
        if (winH < 0) winH = 0;

        var optKeys = new List<string>();
        var optVals = new List<string>();
        PutOption(optKeys, optVals, "version", McVersion);
        PutOption(optKeys, optVals, "fullscreen", fullscreen ? "true" : "false");
        PutOption(optKeys, optVals, "renderDistance",
            ClampInt(IntOr(Field(body, "optRenderDistance"), 8), 2, 64).ToString());
        PutOption(optKeys, optVals, "guiScale", guiScale.ToString());
        PutOption(optKeys, optVals, "fancyGraphics", BoolOr(body, "optFancyGraphics", true) ? "true" : "false");
        PutOption(optKeys, optVals, "enableVsync", BoolOr(body, "optEnableVsync", false) ? "true" : "false");
        PutOption(optKeys, optVals, "maxFps", maxFps.ToString());
        // pauseOnLostFocus:false 是串流云机不失焦弹菜单的底线，管理员可在 ERP 显式改回 true。
        PutOption(optKeys, optVals, "pauseOnLostFocus", BoolOr(body, "optPauseOnLostFocus", false) ? "true" : "false");
        PutOption(optKeys, optVals, "onboardAccessibility", BoolOr(body, "optOnboardAccessibility", false) ? "true" : "false");
        if (!fullscreen && winW > 0 && winH > 0)
        {
            PutOption(optKeys, optVals, "overrideWidth", winW.ToString());
            PutOption(optKeys, optVals, "overrideHeight", winH.ToString());
        }
        string extra = FieldText(body, "optionsExtra");
        if (extra.Length > 0)
        {
            foreach (string rawLine in Regex.Split(extra, "\\r?\\n"))
            {
                string line = rawLine.Trim();
                if (line.Length == 0 || line.StartsWith("#")) continue;
                int sep = line.IndexOf(':');
                int eq = line.IndexOf('=');
                if (sep < 0 || (eq >= 0 && eq < sep)) sep = eq;
                if (sep <= 0) continue;
                string key = line.Substring(0, sep).Trim();
                string val = line.Substring(sep + 1).Trim().Replace("\r", "").Replace("\n", "");
                if (!Regex.IsMatch(key, "^[A-Za-z0-9_]{1,64}$")) continue;
                // version 与 fullscreen 归实例/显示模型管，避免两处打架导致 LWJGL 起不来。
                if (key.Equals("version", StringComparison.OrdinalIgnoreCase)
                    || key.Equals("fullscreen", StringComparison.OrdinalIgnoreCase)) continue;
                PutOption(optKeys, optVals, key, val);
            }
        }
        var optLines = new List<string>();
        for (int i = 0; i < optKeys.Count; i++) optLines.Add(optKeys[i] + ":" + optVals[i]);
        plan.OptionsText = string.Join("\r\n", optLines.ToArray()) + "\r\n";

        int javaMajor = IntOr(Field(body, "javaMajor"), 0);
        plan.RequestedMajor = javaMajor;
        int requiredJava = RequiredJavaMajor(McVersion);
        string chosenJava = "";
        if (javaMajor > 0)
        {
            chosenJava = FindResourceJava(javaMajor);
            if (chosenJava.Length == 0)
                throw new JavaMissingException(javaMajor, ResourceJavaMajors());
            plan.JavaMajor = javaMajor;
        }
        else
        {
            // 未指定主版本时也必须由云机自主检查：优先沿用当前可用 Java，
            // 其次 resources\java 中已下发的同主版本 JDK，再扫描本机已有 Java。
            // 仍找不到时按明确 java_missing 返回，不能把空路径交给 stream-server 变成技术性启动异常。
            if (!allowLegacyJava)
            {
                string curJava = JavaPath.Length > 0 && File.Exists(JavaPath) ? JavaPath : "";
                if (curJava.Length > 0 && (requiredJava <= 0 || ProbeJavaMajor(curJava) == requiredJava))
                    chosenJava = curJava;
            }
            if (chosenJava.Length == 0 && requiredJava > 0)
                chosenJava = FindResourceJava(requiredJava);
            if (chosenJava.Length == 0)
                chosenJava = ResolveJavaForTarget(McVersion);
            if (chosenJava.Length == 0 && requiredJava > 0)
                throw new JavaMissingException(requiredJava, ResourceJavaMajors());
            plan.JavaMajor = chosenJava.Length == 0 ? 0 : ProbeJavaMajor(chosenJava);
        }
        plan.JavaExe = chosenJava;

        plan.HeapMb = ClampInt(IntOr(Field(body, "heapMb"), 2048), 256, 131072);
        List<string> jvmList;
        if (HasField(body, "jvmArgs"))
        {
            jvmList = ParseStringArray(body, "jvmArgs");
        }
        else
        {
            jvmList = new List<string>();
            if (NeedsOfflineSocialBypass())
            {
                jvmList.Add("-Dminecraft.api.auth.host=https://authserver.mojang.com");
                jvmList.Add("-Dminecraft.api.account.host=https://api.mojang.com");
                jvmList.Add("-Dminecraft.api.session.host=https://sessionserver.mojang.com");
                jvmList.Add("-Dminecraft.api.services.host=http://127.0.0.1:1");
            }
        }
        plan.JvmArgsJson = ToJsonArray(jvmList);

        List<string> gameList;
        if (HasField(body, "gameArgs"))
        {
            gameList = ParseStringArray(body, "gameArgs");
        }
        else
        {
            int connectPort = GamePort > 0 ? GamePort : ServerPort;
            gameList = new List<string>();
            if (UsesQuickPlayArgs())
            {
                gameList.Add("--quickPlayMultiplayer");
                gameList.Add(ServerHost + ":" + connectPort);
            }
            else
            {
                gameList.Add("--server");
                gameList.Add(ServerHost);
                gameList.Add("--port");
                gameList.Add(connectPort.ToString());
            }
        }
        plan.GameArgsJson = ToJsonArray(gameList);
        plan.GameArgsDesc = string.Join(" ", gameList.ToArray());

        int stopTimeout = ClampInt(IntOr(Field(body, "stopTimeoutSec"), 15), 1, 120);
        int restartMax = ClampInt(IntOr(Field(body, "restartMax"), 0), 0, 10);
        int restartBackoff = ClampInt(IntOr(Field(body, "restartBackoffSec"), 5), 1, 120);
        bool verifyClasses = BoolOr(body, "verifyClasses", true);
        bool extractNatives = BoolOr(body, "extractNatives", true);

        string mainClass = FieldText(body, "mainClass").Trim();
        string tweakClass = FieldText(body, "tweakClass").Trim();
        string gameExtra = mainClass.Length > 0 ? ", \"main_class\": " + JsonStr(mainClass) : "";
        gameExtra += tweakClass.Length > 0 ? ", \"tweak_class\": " + JsonStr(tweakClass) : "";

        string javaPathJson = chosenJava.Replace("\\", "\\\\");
        plan.InstanceJson = "{\r\n"
            + "  \"schema\": 1,\r\n"
            + "  \"name\": \"cloud session " + sessionId + "\",\r\n"
            + "  \"client_dir\": \"" + clientRel.Replace("\\", "\\\\") + "\",\r\n"
            + "  \"saves_dir\": \"" + savesRel.Replace("\\", "\\\\") + "\",\r\n"
            + "  \"java\": {\"path\": \"" + javaPathJson + "\", \"major\": " + plan.JavaMajor
            + ", \"heap_mb\": " + plan.HeapMb + ", \"jvm_args\": " + plan.JvmArgsJson
            + ", \"verify_classes\": " + (verifyClasses ? "true" : "false")
            + ", \"extract_natives\": " + (extractNatives ? "true" : "false") + "},\r\n"
            + "  \"game\": {\"version\": " + JsonStr(McVersion) + ", \"player\": " + JsonStr(player)
            + ", \"game_args\": " + plan.GameArgsJson + gameExtra + "},\r\n"
            + "  \"display\": {\"model\": \"" + (fullscreen ? "exclusive" : "windowed") + "\""
            + (winW > 0 && winH > 0 ? ", \"width\": " + winW + ", \"height\": " + winH : "")
            + "},\r\n"
            + "  \"lifecycle\": {\"stop_timeout_sec\": " + stopTimeout + ", \"restart_max\": " + restartMax
            + ", \"restart_backoff_sec\": " + restartBackoff + "}\r\n"
            + "}\r\n";
        return plan;
    }

    /// Prepare 前发现残留游戏进程时先停掉并等 stopped，避免旧实例吞掉本次新参数。dry 模式不动进程。
    static bool StopLeftoverGameForPrepare(bool dry)
    {
        if (dry) return true;
        if (GameState().Contains("\"state\":\"stopped\"")) return true;
        Say("Prepare 前检测到游戏进程仍在运行，先执行 game/stop 并等待 stopped");
        try { StreamControl("game/stop"); }
        catch (Exception ex) { Say("Prepare 前 game/stop 异常（继续轮询等待）：" + ex.Message); }
        for (int i = 0; i < 45; i++)
        {
            Thread.Sleep(1000);
            if (GameState().Contains("\"state\":\"stopped\"")) return true;
        }
        return GameState().Contains("\"state\":\"stopped\"");
    }

    /// POST /session/reconfigure：保持会话号/玩家/工作区不变，重写实例 JSON 与 options.txt 后重启游戏。
    static void SessionReconfigure(HttpListenerContext ctx)
    {
        string body = Body(ctx.Request);
        string wantSession = Field(body, "sessionId");
        lock (Gate)
        {
            if (CurrentSession.Length == 0 && File.Exists(SessionFile))
            {
                try
                {
                    string raw = File.ReadAllText(SessionFile).Trim();
                    int bar = raw.IndexOf('|');
                    if (bar > 0) { CurrentSession = raw.Substring(0, bar); Player = raw.Substring(bar + 1); }
                    else if (raw.Length > 0) CurrentSession = raw;
                }
                catch (Exception) { }
            }
            if (CurrentSession.Length == 0)
            { Respond(ctx, 409, "{\"ok\":false,\"code\":\"no_session\",\"error\":\"当前没有运行中的会话可重配\"}"); return; }
            if (wantSession.Length > 0 && wantSession != CurrentSession)
            { Respond(ctx, 409, "{\"ok\":false,\"code\":\"session_mismatch\",\"error\":\"会话号不匹配：当前会话为 " + CurrentSession + "\"}"); return; }

            string taskbarMode = Field(body, "displayTaskbar").ToLowerInvariant();
            if (taskbarMode != "auto" && taskbarMode != "always" && taskbarMode != "never") taskbarMode = "";

            string savesRel = "saves/" + CurrentSession;
            string clientRel = "clients/" + ClientDirName;
            string instFile = Path.Combine(GamesRoot, "instances", InstanceId + ".json");
            try
            {
                if (File.Exists(instFile))
                {
                    string oldJson = File.ReadAllText(instFile, Encoding.UTF8);
                    var ms = Regex.Match(oldJson, "\"saves_dir\"\\s*:\\s*\"([^\"]+)\"");
                    if (ms.Success && ms.Groups[1].Value.Length > 0) savesRel = ms.Groups[1].Value.Replace('/', '\\');
                    var mc = Regex.Match(oldJson, "\"client_dir\"\\s*:\\s*\"([^\"]+)\"");
                    if (mc.Success && mc.Groups[1].Value.Length > 0) clientRel = mc.Groups[1].Value.Replace('/', '\\');
                }
            }
            catch (Exception) { }

            string player = Player.Length > 0 ? Player : Field(body, "player");
            RuntimePlan plan;
            try { plan = BuildRuntimePlan(body, CurrentSession, player, savesRel, clientRel, true); }
            catch (JavaMissingException jmx) { Respond(ctx, 409, JavaMissingErrorJson(jmx.Major)); return; }

            try
            {
                string sessionDir = Path.Combine(GamesRoot, savesRel);
                Directory.CreateDirectory(sessionDir);
                File.WriteAllText(Path.Combine(sessionDir, "options.txt"), plan.OptionsText, new UTF8Encoding(false));
                Directory.CreateDirectory(Path.Combine(GamesRoot, "instances"));
                File.WriteAllText(instFile, plan.InstanceJson, new UTF8Encoding(false));
                if (plan.JavaExe.Length > 0) JavaPath = plan.JavaExe;
                Say("reconfigure 参数: session=" + CurrentSession + " java=" + plan.JavaExe
                    + " heapMb=" + plan.HeapMb + " game_args=" + plan.GameArgsDesc);

                if (taskbarMode.Length > 0)
                {
                    try { StreamControl("taskbar/" + taskbarMode); }
                    catch (Exception ex) { Say("reconfigure taskbar 失败（不影响重启）：" + ex.Message); }
                }
                // stream-server restart 会先落 restarting.txt 标记，再停再读最新实例 JSON 启动。
                StreamControl("game/restart");
                SaveSession(CurrentSession, player);
                Respond(ctx, 200, "{\"ok\":true,\"reconfigured\":true,\"session\":\"" + CurrentSession
                    + "\",\"runtimeApplied\":true,\"java\":{\"major\":" + plan.JavaMajor
                    + ",\"path\":" + JsonStr(plan.JavaExe) + "},\"heapMb\":" + plan.HeapMb + "}");
            }
            catch (Exception ex)
            {
                Respond(ctx, 500, "{\"ok\":false,\"error\":\"重配重启失败（实例文件已写入）：" + Escape(ex.Message) + "\"}");
            }
        }
    }

    static void Prepare(HttpListenerContext ctx)
    {
        string body = Body(ctx.Request);
        string sessionId = Field(body, "sessionId");
        string player = Field(body, "player");
        string wantVersion = Field(body, "clientVersion");
        string pkgUrl = Field(body, "clientUrl");
        string pkgSha = Field(body, "clientSha256");
        string pkgTarget = Field(body, "clientTargetDir");
        // 进服目标由"发起这次会话的游戏服"下发：云机可能被多个服共用，也可能绑定在
        // A 服却由 B 服发起会话，靠本机配置推是错的（曾把 1.20.1 的客户端指去连 1.12.2
        // 的 25574）。格式 "host:port"，空 = 沿用配置里的 mc_report_url 主机。
        string gameServer = Field(body, "gameServer");
        if (gameServer.Length > 0)
        {
            int colon = gameServer.LastIndexOf(':');
            if (colon > 0 && colon < gameServer.Length - 1)
            {
                string h = gameServer.Substring(0, colon);
                int p;
                if (h.Length > 0 && int.TryParse(gameServer.Substring(colon + 1), out p) && p > 0 && p < 65536)
                {
                    ServerHost = h;
                    ServerPort = p;
                }
            }
        }
        if (ServerHost.Length == 0 || ServerPort <= 0)
        {
            Respond(ctx, 500, "{\"ok\":false,\"error\":\"no game server: stream-config.toml 缺 mc_report_url，"
                + "且本次请求未带 gameServer（host:port）\"}");
            return;
        }
        if (ClientDirName.Length == 0 && pkgTarget.Length == 0)
        {
            // 503 而不是 500：这不是"请求错了"，是"这台云机还没装客户端"。
            // 两者的处理方式完全不同 —— 后者要做的是投递（/client/redeploy，
            // 走同一个端口），而不是去改调用方。
            Respond(ctx, 503, "{\"ok\":false,\"error\":\"client not ready: 这台云机还没有客户端\","
                + "\"hint\":\"/client/redeploy 投放客户端（或 ERP 下发），或在请求里带 clientTargetDir\"}");
            return;
        }
        if (pkgTarget.Length > 0 && !Regex.IsMatch(pkgTarget, "^[A-Za-z0-9._-]{1,64}$"))
        { Respond(ctx, 400, "{\"ok\":false,\"error\":\"invalid clientTargetDir\"}"); return; }

        string taskbarMode = Field(body, "displayTaskbar").ToLowerInvariant();
        if (taskbarMode != "auto" && taskbarMode != "always" && taskbarMode != "never") taskbarMode = "";

        bool dry = ctx.Request.QueryString["dry"] == "1";
        if (sessionId.Length == 0 || !Regex.IsMatch(sessionId, "^[A-Za-z0-9_-]{1,64}$"))
        { Respond(ctx, 400, "{\"ok\":false,\"error\":\"invalid sessionId\"}"); return; }
        if (!Regex.IsMatch(player, "^[A-Za-z0-9_]{3,16}$"))
        { Respond(ctx, 400, "{\"ok\":false,\"error\":\"invalid player name\"}"); return; }

        lock (Gate)
        {
            if (CurrentSession.Length > 0)
            { Respond(ctx, 409, "{\"ok\":false,\"error\":\"busy\",\"session\":\"" + CurrentSession + "\"}"); return; }
            // 包正在下载/解包：此时换目录会把正在启动的客户端拽掉，必须先等更新结束
            if (UpRunning)
            { Respond(ctx, 409, "{\"ok\":false,\"error\":\"updating\",\"state\":\"" + UpState + "\"}"); return; }
            if (!dry && pkgTarget.Length > 0 && pkgTarget != ClientDirName)
            {
                bool changed = ClientDirName.Length > 0;
                ClientDirName = pkgTarget;
                // 目录名即版本：换目标客户端时必须同步 Version，不能沿用旧实例的版本号。
                Version = pkgTarget;
                if (changed) Say("Prepare 切换目标客户端: targetDir=" + pkgTarget + " version=" + Version);
            }
            // 版本仍空则按"目录名即版本"补齐：ERP 只下发目录时也能起来。
            if (!dry && Version.Length == 0 && ClientDirName.Length > 0) Version = ClientDirName;
            string localVersion = LocalVersion();
            string localSha = LocalSha();
            bool versionMismatch = wantVersion.Length > 0 && wantVersion != localVersion;
            bool shaMismatch = pkgSha.Length > 0 && pkgSha.ToLowerInvariant() != localSha;
            if (!dry && (versionMismatch || shaMismatch))
            {
                // 不在 prepare 里同步下 200MB：prepare 只有两分钟窗口，慢链路必然超时。
                // 交给 /client/redeploy（外部直链拉取）或 /client/upload（WebGame 主动推送）的后台线程，
                // 这里只回"需要更新"；不再要求 pkgUrl 非空。
                Respond(ctx, 409, "{\"ok\":false,\"error\":\"client outdated\",\"needRedeploy\":true"
                    + ",\"expected\":\"" + Escape(wantVersion) + "\",\"have\":\"" + Escape(localVersion) + "\"}");
                return;
            }

            // 先按服务端参数生成运行计划：Java 缺失直接 409 提示，不清理旧工作区、不动游戏进程。
            RuntimePlan plan;
            try { plan = BuildRuntimePlan(body, sessionId, player, "saves/" + sessionId, "clients/" + ClientDirName, true); }
            catch (JavaMissingException jmx) { Respond(ctx, 409, JavaMissingErrorJson(jmx.Major)); return; }

            // 非 dry 且旧游戏进程还在跑（例如代理重启后残留）：先停干净再写新配置启动。
            if (!StopLeftoverGameForPrepare(dry))
            {
                Respond(ctx, 409, "{\"ok\":false,\"code\":\"game_still_running\",\"error\":\"上一轮游戏进程停止超时（45 秒），请先强制结束游戏后重试\"}");
                return;
            }

            string clientDir = ClientDir;
            string savesRoot = Path.Combine(GamesRoot, "saves");
            string sessionDir = Path.Combine(savesRoot, sessionId);
            try
            {
                Directory.CreateDirectory(savesRoot);
                foreach (var dir in Directory.GetDirectories(savesRoot))
                {
                    string leaf = Path.GetFileName(dir);
                    if (leaf == "default" || leaf == sessionId) continue;
                    try { DeleteTree(dir); } catch (Exception) { }
                }
                if (Directory.Exists(sessionDir)) DeleteTree(sessionDir);
                Directory.CreateDirectory(sessionDir);
                CopyTree(Path.Combine(clientDir, "mods"), Path.Combine(sessionDir, "mods"));
                File.WriteAllText(Path.Combine(sessionDir, "options.txt"), plan.OptionsText, new UTF8Encoding(false));
                // log4j 永远写 cwd（=客户端目录），每会话清一次，避免跨会话串日志
                var logDir = Path.Combine(clientDir, "logs");
                if (Directory.Exists(logDir)) DeleteTree(logDir);

                if (!dry && plan.JavaExe.Length > 0) JavaPath = plan.JavaExe;
                Directory.CreateDirectory(Path.Combine(GamesRoot, "instances"));
                File.WriteAllText(Path.Combine(GamesRoot, "instances", InstanceId + ".json"), plan.InstanceJson, new UTF8Encoding(false));
                Say("会话参数(服务端下发): version=" + McVersion + " game_args=" + plan.GameArgsDesc
                    + " heapMb=" + plan.HeapMb
                    + " java=" + (plan.JavaExe.Length > 0 ? plan.JavaExe : "stream-server auto"));

                // 任务栏必须在游戏启动前就处理掉：启动后再藏，第一帧已经带着任务栏进了画面。
                if (!dry && taskbarMode.Length > 0)
                {
                    try { StreamControl("taskbar/" + taskbarMode); }
                    catch (Exception ex) { Say("taskbar " + taskbarMode + " 失败（不影响会话）：" + ex.Message); }
                }
                if (!dry) StreamControl("game/start");
                CurrentSession = dry ? "" : sessionId;
                Player = dry ? "" : player;
                if (!dry) SaveSession(sessionId, player);
                Respond(ctx, 200, "{\"ok\":true,\"session\":\"" + sessionId + "\",\"dry\":" + (dry ? "true" : "false")
                    + ",\"version\":\"" + Escape(localVersion) + "\""
                    + ",\"runtimeApplied\":true,\"java\":{\"major\":" + plan.JavaMajor
                    + ",\"path\":" + JsonStr(plan.JavaExe) + "},\"heapMb\":" + plan.HeapMb
                    + ",\"updated\":" + (localVersion != wantVersion && wantVersion.Length > 0 ? "true" : "false") + "}");
            }
            catch (Exception ex)
            {
                try { if (Directory.Exists(sessionDir) && !dry) DeleteTree(sessionDir); } catch (Exception) { }
                Respond(ctx, 500, "{\"ok\":false,\"error\":\"" + Escape(ex.Message) + "\"}");
            }
        }
    }

    static void End(HttpListenerContext ctx)
    {
        lock (Gate)
        {
            try
            {
                // 收尾路径上 game/stop 可能返回 4xx（游戏已经自己退了/进程已被杀），
                // 这种"本来就不用再停"的情况不能把后面的清理一并跳过——否则会话目录会一直留着。
                try { StreamControl("game/stop"); } catch (Exception) { }
                // 等它真的退出（host 是宽限期后 kill，不能提前删工作区）
                for (int i = 0; i < 30; i++)
                {
                    Thread.Sleep(1000);
                    string st = GameState();
                    if (st.Contains("\"state\":\"stopped\"")) break;
                }
                string sessionDir = Path.Combine(GamesRoot, "saves", CurrentSession);
                if (CurrentSession.Length > 0 && Directory.Exists(sessionDir)) DeleteTree(sessionDir);
                var inst = Path.Combine(GamesRoot, "instances", InstanceId + ".json");
                var logDir = Path.Combine(GamesRoot, "clients", ClientDirName, "logs");
                if (Directory.Exists(logDir)) DeleteTree(logDir);
                string ended = CurrentSession;
                CurrentSession = "";
                Player = "";
                SaveSession("", "");
                Respond(ctx, 200, "{\"ok\":true,\"ended\":\"" + ended + "\",\"reason\":\"requested\"}");
            }
            catch (Exception ex)
            {
                Respond(ctx, 500, "{\"ok\":false,\"error\":\"" + Escape(ex.Message) + "\"}");
            }
        }
    }

    static void CopyTree(string src, string dst)
    {
        // 原版（非 Forge）客户端根本没有 mods\：以前这里直接 Directory.GetFiles 抛
        // 「未能找到路径 …\mods 的一部分」，浏览器上只是"会话准备失败"，看着像云机坏了。
        // 源目录不存在 = 没有要复制的东西，跳过而不是中断整个 prepare。
        if (!Directory.Exists(src)) return;
        Directory.CreateDirectory(dst);
        foreach (var f in Directory.GetFiles(src))
            File.Copy(f, Path.Combine(dst, Path.GetFileName(f)), true);
        foreach (var d in Directory.GetDirectories(src))
            CopyTree(d, Path.Combine(dst, Path.GetFileName(d)));
    }

    static void DeleteTree(string dir)
    {
        // 句柄未释放时 shutil 式的删除会失败，重试几次是这类"游戏刚退出"场景的常态
        for (int i = 0; i < 5; i++)
        {
            try { Directory.Delete(dir, true); return; }
            catch (Exception) { Thread.Sleep(800); }
        }
        Directory.Delete(dir, true);
    }

    // ====================================================================
    // #16 网页维护控制台 + 同端口 HTTP/HTTPS + 动态门禁
    // ====================================================================
    static string TlsCertPath = "";
    static string TlsKeyPath = "";
    static bool FrontMode = false;
    static X509Certificate2 _agentCert;
    static readonly object CertLock = new object();

    static string B(bool v) { return v ? "true" : "false"; }

    static void RespondText(HttpListenerContext ctx, int code, string contentType, string text)
    {
        try
        {
            byte[] bytes = Encoding.UTF8.GetBytes(text ?? "");
            ctx.Response.StatusCode = code;
            ctx.Response.ContentType = contentType;
            ctx.Response.ContentLength64 = bytes.Length;
            ctx.Response.OutputStream.Write(bytes, 0, bytes.Length);
            ctx.Response.OutputStream.Close();
        }
        catch (Exception) { }
    }

    static string MetaJson(HttpListenerContext ctx)
    {
        bool required = ActiveKeys().Count > 0;
        bool authed = !required || RequestAuthorized(ctx);
        return "{\"ok\":true,\"auth_required\":" + B(required)
            + ",\"authenticated\":" + B(authed) + ",\"bound\":" + B(IsBoundFile()) + "}";
    }

    static bool IsBoundFile()
    {
        try
        {
            string f = Path.Combine(StateDir, "binding.json");
            if (!File.Exists(f)) return false;
            return Regex.IsMatch(File.ReadAllText(f), "\"state\"\\s*:\\s*\"bound\"");
        }
        catch (Exception) { return false; }
    }

    static string RedactBinding(string text)
    {
        if (string.IsNullOrEmpty(text)) return "{}";
        return Regex.Replace(text, "(\"token\"\\s*:\\s*\")[^\"]*(\")", "$1***$2");
    }

    static void AdminPage(HttpListenerContext ctx)
    {
        try
        {
            string t = ctx.Request.QueryString["token"];
            if (!string.IsNullOrEmpty(t) && ValidateToken(t))
            {
                WriteCookie(ctx, t);
                ctx.Response.StatusCode = 302;
                ctx.Response.AddHeader("Location", "/admin");
                ctx.Response.OutputStream.Close();
                return;
            }
        }
        catch (Exception) { }
        RespondText(ctx, 200, "text/html; charset=utf-8", AdminHtml);
    }

    static void AdminLogin(HttpListenerContext ctx)
    {
        string token = "";
        try
        {
            if (ctx.Request.HttpMethod.Equals("POST", StringComparison.OrdinalIgnoreCase))
            {
                string body = Body(ctx.Request);
                token = Field(body, "token");
                if (string.IsNullOrEmpty(token)) token = body.Trim();
            }
            if (string.IsNullOrEmpty(token)) token = ctx.Request.QueryString["token"];
            if (string.IsNullOrEmpty(token))
            {
                var ps = PresentedTokens(ctx);
                if (ps.Count > 0) token = ps[0];
            }
            if (ValidateToken(token))
            {
                WriteCookie(ctx, token);
                Respond(ctx, 200, "{\"ok\":true}");
                return;
            }
        }
        catch (Exception) { }
        Unauthorized(ctx);
    }

    static void Audit(string action, HttpListenerContext ctx, string result, string detail)
    {
        try
        {
            string dir = LogsDir;
            Directory.CreateDirectory(dir);
            string line = DateTime.Now.ToString("yyyy-MM-dd HH:mm:ss") + " | "
                + (ctx == null ? "-" : ctx.Request.RemoteEndPoint.Address.ToString()) + " | "
                + action + " | " + result + " | " + (detail ?? "").Replace("\r", " ").Replace("\n", " ");
            File.AppendAllText(Path.Combine(dir, "agent-audit.log"), line + "\r\n", new UTF8Encoding(false));
        }
        catch (Exception) { }
    }

    static void AdminApi(HttpListenerContext ctx, string path)
    {
        string method = ctx.Request.HttpMethod.ToUpperInvariant();
        try
        {
            if (path == "/admin/api/overview" && method == "GET") { Respond(ctx, 200, OverviewJson()); return; }
            if (path == "/admin/api/service" && method == "POST") { AdminService(ctx); return; }
            if (path == "/admin/api/config" && method == "GET") { AdminConfigGet(ctx); return; }
            if (path == "/admin/api/config" && method == "POST") { AdminConfigSet(ctx); return; }
            if (path == "/admin/api/logs" && method == "GET") { AdminLogs(ctx); return; }
            if (path == "/admin/api/logs/download" && method == "GET") { AdminLogDownload(ctx); return; }
            if (path == "/admin/api/diagnose" && (method == "GET" || method == "POST")) { AdminDiagnose(ctx); return; }
            if (path == "/admin/api/diagnose/download" && method == "GET") { AdminDiagnoseDownload(ctx); return; }
            if (path == "/admin/api/update/check" && method == "GET") { AdminUpdate(ctx, "check"); return; }
            if (path == "/admin/api/update/apply" && method == "POST") { AdminUpdate(ctx, "apply"); return; }
            if (path == "/admin/api/update/upload" && method == "POST") { AdminUpdateUpload(ctx); return; }
            if (path == "/admin/api/update/status" && method == "GET") { AdminUpdateStatus(ctx); return; }
            if (path == "/admin/api/binding" && method == "GET") { AdminBindingStatus(ctx); return; }
            if (path == "/admin/api/binding/unbind" && method == "POST") { AdminUnbind(ctx); return; }
            if (path == "/admin/api/audit" && method == "GET") { AdminAudit(ctx); return; }
            if (path == "/admin/api/env/clear" && method == "POST") { AdminEnvClear(ctx); return; }
            Respond(ctx, 404, "{\"ok\":false,\"error\":\"unknown admin api\"}");
        }
        catch (Exception ex)
        {
            Respond(ctx, 500, "{\"ok\":false,\"error\":" + JsonStr(ex.Message) + "}");
        }
    }

    static string AgentVersion()
    {
        try { return System.Reflection.Assembly.GetExecutingAssembly().GetName().Version.ToString(); }
        catch (Exception) { return "0.0.0.0"; }
    }

    static string ToolResultJson(bool ok, int exit, string stdout, string stderr, string extra)
    {
        string s = "{\"ok\":" + B(ok) + ",\"exit\":" + exit + ",\"stdout\":" + JsonStr(stdout ?? "")
            + ",\"stderr\":" + JsonStr(stderr ?? "");
        if (!string.IsNullOrEmpty(extra)) s += "," + extra;
        return s + "}";
    }

    static void RunToolList(string exe, List<string> args, int timeoutMs, out int exit, out string stdout, out string stderr)
    {
        exit = -1; stdout = ""; stderr = "";
        if (!File.Exists(exe)) { stderr = "找不到可执行文件：" + exe; return; }
        var psi = new ProcessStartInfo();
        psi.FileName = exe;
        psi.Arguments = string.Join(" ", args.ConvertAll(QArg).ToArray());
        psi.UseShellExecute = false;
        psi.CreateNoWindow = true;
        psi.RedirectStandardOutput = true;
        psi.RedirectStandardError = true;
        psi.WorkingDirectory = Root;
        var p = new Process();
        p.StartInfo = psi;
        string so = ""; string se = "";
        try
        {
            p.Start();
            Thread t1 = new Thread(delegate() { try { so = p.StandardOutput.ReadToEnd(); } catch (Exception) { } });
            Thread t2 = new Thread(delegate() { try { se = p.StandardError.ReadToEnd(); } catch (Exception) { } });
            t1.IsBackground = true; t2.IsBackground = true; t1.Start(); t2.Start();
            if (!p.WaitForExit(timeoutMs))
            {
                try { p.Kill(); } catch (Exception) { }
                se = "执行超时（" + timeoutMs + "ms）;" + se;
            }
            else exit = p.ExitCode;
            t1.Join(1500); t2.Join(1500);
        }
        catch (Exception ex) { se = ex.Message; }
        finally { try { p.Dispose(); } catch (Exception) { } }
        stdout = so; stderr = se;
    }

    static string QArg(string s)
    {
        if (s == null) return "\"\"";
        if (s.IndexOfAny(new char[] { ' ', '\t', '"' }) < 0) return s;
        return "\"" + s.Replace("\"", "\\\"") + "\"";
    }

    static List<string> WithConfig(List<string> args)
    {
        if (!string.IsNullOrEmpty(ConfigPath) && File.Exists(ConfigPath))
        {
            args.Add("--config");
            args.Add(ConfigPath);
        }
        return args;
    }

    static string OverviewJson()
    {
        var sb = new StringBuilder();
        string streamHealth = ""; string streamErr = "";
        try { streamHealth = StreamCall("health", null); }
        catch (Exception ex) { streamErr = ex.Message; }
        var proc = Process.GetProcessesByName("stream-server");
        bool streamRunning = proc.Length > 0;
        foreach (var p in proc) { try { p.Dispose(); } catch (Exception) { } }
        var bindingText = "";
        try
        {
            string bf = Path.Combine(StateDir, "binding.json");
            if (File.Exists(bf)) bindingText = RedactBinding(File.ReadAllText(bf));
        }
        catch (Exception ex) { bindingText = "{\"read_error\":" + JsonStr(ex.Message) + "}"; }
        long free = 0, total = 0;
        try
        {
            var di = new DriveInfo(Path.GetPathRoot(Root));
            free = di.AvailableFreeSpace; total = di.TotalSize;
        }
        catch (Exception) { }
        int srvTask = -1, agentTask = -1;
        try
        {
            int e; string o, er;
            RunToolList("schtasks.exe", new List<string>(new string[] { "/Query", "/TN", "MCStreamSrv" }), 4000, out e, out o, out er);
            srvTask = e;
            RunToolList("schtasks.exe", new List<string>(new string[] { "/Query", "/TN", "MCStreamAgent" }), 4000, out e, out o, out er);
            agentTask = e;
        }
        catch (Exception) { }
        string quser = "";
        try { int e; string o, er; RunToolList("quser.exe", new List<string>(), 4000, out e, out o, out er); if (e == 0) quser = o.Trim(); } catch (Exception) { }
        string gpu = "";
        try
        {
            int e; string o, er;
            RunToolList("powershell.exe", new List<string>(new string[] { "-NoProfile", "-Command", "Get-CimInstance Win32_VideoController | Select-Object -ExpandProperty Name" }), 5000, out e, out o, out er);
            if (e == 0) gpu = o.Trim();
        }
        catch (Exception) { }

        sb.Append("{\"ok\":true");
        sb.Append(",\"agent\":{\"version\":").Append(JsonStr(AgentVersion()))
            .Append(",\"root\":").Append(JsonStr(Root))
            .Append(",\"port\":").Append(JsonStr(Port))
            .Append(",\"frontMode\":").Append(B(FrontMode))
            .Append(",\"configPath\":").Append(JsonStr(ConfigPath))
            .Append(",\"streamPort\":").Append(StreamPort)
            .Append(",\"streamBase\":").Append(JsonStr(StreamBase)).Append("}");
        sb.Append(",\"session\":{\"id\":").Append(JsonStr(CurrentSession))
            .Append(",\"player\":").Append(JsonStr(Player))
            .Append(",\"version\":").Append(JsonStr(LocalVersion()))
            .Append(",\"clientDir\":").Append(JsonStr(ClientDirName)).Append("}");
        sb.Append(",\"stream\":{\"processRunning\":").Append(B(streamRunning))
            .Append(",\"health\":").Append(string.IsNullOrEmpty(streamHealth) ? "null" : streamHealth)
            .Append(",\"error\":").Append(JsonStr(streamErr)).Append("}");
        sb.Append(",\"binding\":").Append(string.IsNullOrEmpty(bindingText) ? "null" : bindingText);
        sb.Append(",\"tasks\":{\"streamServer\":").Append(srvTask == 0 ? "true" : "false")
            .Append(",\"agent\":").Append(agentTask == 0 ? "true" : "false").Append("}");
        sb.Append(",\"sessions\":").Append(JsonStr(quser));
        sb.Append(",\"gpu\":").Append(JsonStr(gpu));
        sb.Append(",\"disk\":{\"freeBytes\":").Append(free).Append(",\"totalBytes\":").Append(total).Append("}");
        sb.Append(",\"now\":").Append(JsonStr(DateTime.Now.ToString("yyyy-MM-dd HH:mm:ss")));
        sb.Append("}");
        return sb.ToString();
    }

    static void AdminService(HttpListenerContext ctx)
    {
        string body = Body(ctx.Request);
        string action = Field(body, "action").Trim().ToLowerInvariant();
        if (action != "start" && action != "stop" && action != "restart")
        {
            Respond(ctx, 400, "{\"ok\":false,\"error\":\"action must be start|stop|restart\"}");
            return;
        }
        string tool = Path.Combine(Root, "stream-setting.exe");
        int exit = 0; string allOut = ""; string allErr = "";
        bool ok = true;
        if (!File.Exists(tool))
        {
            Audit("service/" + action, ctx, "failed", "stream-setting.exe missing");
            Respond(ctx, 500, "{\"ok\":false,\"error\":" + JsonStr("找不到维护命令行工具：" + tool) + "}");
            return;
        }
        if (action == "restart")
        {
            int e1, e2; string o1, o2, r1, r2;
            RunToolList(tool, new List<string>(new string[] { "--service", "stop" }), 45000, out e1, out o1, out r1);
            RunToolList(tool, new List<string>(new string[] { "--service", "start" }), 45000, out e2, out o2, out r2);
            ok = e1 == 0 && e2 == 0; exit = ok ? 0 : (e1 != 0 ? e1 : e2);
            allOut = (o1 + "\n" + o2).Trim(); allErr = (r1 + "\n" + r2).Trim();
        }
        else
        {
            string o, r;
            RunToolList(tool, new List<string>(new string[] { "--service", action }), 45000, out exit, out o, out r);
            ok = exit == 0; allOut = o.Trim(); allErr = r.Trim();
        }
        Audit("service/" + action, ctx, ok ? "ok" : "failed", "exit=" + exit);
        Respond(ctx, 200, ToolResultJson(ok, exit, allOut, allErr, null));
    }

    static void AdminConfigGet(HttpListenerContext ctx)
    {
        var args = WithConfig(new List<string>(new string[] { "--ops", "config-get", "--ops-json" }));
        int exit; string o, r;
        RunToolList(Path.Combine(Root, "stream-server.exe"), args, 10000, out exit, out o, out r);
        string trimmed = (o ?? "").Trim();
        string data = (trimmed.StartsWith("{") || trimmed.StartsWith("[")) ? trimmed : "null";
        Respond(ctx, exit == 0 ? 200 : 500, "{\"ok\":" + B(exit == 0) + ",\"exit\":" + exit
            + ",\"data\":" + data + ",\"stdout\":" + JsonStr(o) + ",\"stderr\":" + JsonStr(r) + "}");
    }

    static void AdminConfigSet(HttpListenerContext ctx)
    {
        string body = Body(ctx.Request);
        var sets = new List<string>(); var unsets = new List<string>();
        var ms = Regex.Match(body, "\"set\"\\s*:\\s*\\{([^}]*)\\}");
        if (ms.Success)
        {
            var pairs = Regex.Matches(ms.Groups[1].Value, "\"([^\"]+)\"\\s*:\\s*\"((?:\\\\.|[^\"])*)\"");
            foreach (Match m in pairs)
                sets.Add(m.Groups[1].Value + "=" + JsonUnescape(m.Groups[2].Value));
        }
        var mu = Regex.Match(body, "\"unset\"\\s*:\\s*\\[([^\\]]*)\\]");
        if (mu.Success)
        {
            foreach (Match m in Regex.Matches(mu.Groups[1].Value, "\"([^\"]+)\""))
                unsets.Add(m.Groups[1].Value);
        }
        if (sets.Count == 0 && unsets.Count == 0)
        {
            Respond(ctx, 400, "{\"ok\":false,\"error\":\"body 需要 {\\\"set\\\":{\\\"key\\\":\\\"value\\\"},\\\"unset\\\":[\\\"key\\\"]} 且至少一项\"}");
            return;
        }
        var args = WithConfig(new List<string>(new string[] { "--ops", "config-set" }));
        foreach (string s in sets) { args.Add("--ops-set"); args.Add(s); }
        foreach (string s in unsets) { args.Add("--ops-unset"); args.Add(s); }
        args.Add("--ops-json");
        int exit; string o, r;
        RunToolList(Path.Combine(Root, "stream-server.exe"), args, 15000, out exit, out o, out r);
        Audit("config/set", ctx, exit == 0 ? "ok" : "failed", "set=" + string.Join(",", sets.ToArray()) + " unset=" + string.Join(",", unsets.ToArray()));
        Respond(ctx, exit == 0 ? 200 : 400, ToolResultJson(exit == 0, exit, o, r, null));
    }

    static List<string> LogFiles()
    {
        var names = new List<string>();
        try
        {
            string dir = LogsDir;
            if (Directory.Exists(dir))
                foreach (string f in Directory.GetFiles(dir, "*.log"))
                    names.Add(Path.GetFileName(f));
        }
        catch (Exception) { }
        names.Sort(StringComparer.OrdinalIgnoreCase);
        return names;
    }

    static string PickLogName(HttpListenerContext ctx)
    {
        string name = ctx.Request.QueryString["name"];
        if (string.IsNullOrEmpty(name)) return "";
        name = Path.GetFileName(name);
        foreach (string n in LogFiles()) if (n.Equals(name, StringComparison.OrdinalIgnoreCase)) return n;
        return "";
    }

    static string ReadTail(string path, int lines)
    {
        if (lines <= 0) lines = 200;
        if (lines > 5000) lines = 5000;
        var all = File.ReadAllLines(path, Encoding.UTF8);
        int start = Math.Max(0, all.Length - lines);
        var sb = new StringBuilder();
        for (int i = start; i < all.Length; i++) { if (i > start) sb.Append("\n"); sb.Append(all[i]); }
        return sb.ToString();
    }

    static void AdminLogs(HttpListenerContext ctx)
    {
        var files = LogFiles();
        string name = PickLogName(ctx);
        int lines = IntOr(ctx.Request.QueryString["lines"], 200);
        string text = "";
        string err = "";
        if (name.Length > 0)
        {
            try { text = ReadTail(Path.Combine(LogsDir, name), lines); }
            catch (Exception ex) { err = ex.Message; }
        }
        var arr = new StringBuilder("[");
        for (int i = 0; i < files.Count; i++) { if (i > 0) arr.Append(","); arr.Append(JsonStr(files[i])); }
        arr.Append("]");
        Respond(ctx, 200, "{\"ok\":true,\"files\":" + arr.ToString() + ",\"name\":" + JsonStr(name)
            + ",\"text\":" + JsonStr(text) + ",\"error\":" + JsonStr(err) + "}");
    }

    static void AdminLogDownload(HttpListenerContext ctx)
    {
        string name = PickLogName(ctx);
        if (name.Length == 0) { Respond(ctx, 404, "{\"ok\":false,\"error\":\"log not found\"}"); return; }
        AdminDownload(ctx, Path.Combine(LogsDir, name), name);
    }

    static void AdminDownload(HttpListenerContext ctx, string path, string fileName)
    {
        try
        {
            byte[] bytes = File.ReadAllBytes(path);
            ctx.Response.StatusCode = 200;
            ctx.Response.ContentType = "application/octet-stream";
            ctx.Response.AddHeader("Content-Disposition", "attachment; filename=\"" + fileName.Replace("\"", "") + "\"");
            ctx.Response.ContentLength64 = bytes.Length;
            ctx.Response.OutputStream.Write(bytes, 0, bytes.Length);
            ctx.Response.OutputStream.Close();
        }
        catch (Exception ex) { Respond(ctx, 404, "{\"ok\":false,\"error\":" + JsonStr(ex.Message) + "}"); }
    }

    static void AdminDiagnose(HttpListenerContext ctx)
    {
        int exit; string o, r;
        // 实测完整取证约 45 秒（WMI/窗口/进程枚举），30 秒会必然超时被杀。
        RunToolList(Path.Combine(Root, "stream-server.exe"), new List<string>(new string[] { "--diagnose" }), 120000, out exit, out o, out r);
        string facts = Path.Combine(DiagnosticsDir, "cloud-stream-facts.txt");
        string text = File.Exists(facts) ? File.ReadAllText(facts, Encoding.UTF8) : "";
        Audit("diagnose", ctx, "ok", "exit=" + exit);
        Respond(ctx, 200, "{\"ok\":true,\"exit\":" + exit + ",\"factsPath\":" + JsonStr(facts)
            + ",\"text\":" + JsonStr(text) + ",\"stdout\":" + JsonStr(o) + ",\"stderr\":" + JsonStr(r) + "}");
    }

    static void AdminDiagnoseDownload(HttpListenerContext ctx)
    {
        string facts = Path.Combine(DiagnosticsDir, "cloud-stream-facts.txt");
        if (!File.Exists(facts)) { Respond(ctx, 404, "{\"ok\":false,\"error\":\"cloud-stream-facts.txt 不存在，请先执行诊断\"}"); return; }
        AdminDownload(ctx, facts, "cloud-stream-facts.txt");
    }

    static bool WaitStreamHealthy(int attempts)
    {
        for (int i = 0; i < attempts; i++)
        {
            try
            {
                string h = StreamCall("health", null);
                if (!string.IsNullOrEmpty(h) && h.TrimStart().StartsWith("{")) return true;
            }
            catch (Exception) { }
            System.Threading.Thread.Sleep(1000);
        }
        return false;
    }

    static bool RestartStreamService(out string detail)
    {
        string tool = Path.Combine(Root, "stream-setting.exe");
        if (!File.Exists(tool)) { detail = "找不到 stream-setting.exe，未自动重启"; return false; }
        int e1, e2; string o1, o2, r1, r2;
        RunToolList(tool, new List<string>(new string[] { "--service", "stop" }), 45000, out e1, out o1, out r1);
        RunToolList(tool, new List<string>(new string[] { "--service", "start" }), 45000, out e2, out o2, out r2);
        bool started = e1 == 0 && e2 == 0;
        bool healthy = started && WaitStreamHealthy(20);
        detail = "stop=" + e1 + " start=" + e2 + " healthy=" + (healthy ? "true" : "false");
        if (!healthy) detail += " stderr=" + (r1 + " " + r2).Trim();
        return healthy;
    }

    static void ScheduleAgentRestart()
    {
        try
        {
            var psi = new System.Diagnostics.ProcessStartInfo();
            psi.FileName = "cmd.exe";
            psi.Arguments = "/c ping -n 3 127.0.0.1 >nul & schtasks /End /TN MCStreamAgent >nul 2>&1 & ping -n 2 127.0.0.1 >nul & schtasks /Run /TN MCStreamAgent >nul 2>&1";
            psi.CreateNoWindow = true;
            psi.UseShellExecute = false;
            psi.WindowStyle = System.Diagnostics.ProcessWindowStyle.Hidden;
            System.Diagnostics.Process.Start(psi);
        }
        catch (Exception) { }
    }

    static void AdminUpdate(HttpListenerContext ctx, string verb)
    {
        var args = WithConfig(new List<string>(new string[] { "--update", verb, "--update-json" }));
        if (verb == "apply")
        {
            string body = Body(ctx.Request);
            string force = Field(body, "force").Trim().ToLowerInvariant();
            bool forceSession = force == "1" || force == "true";
            if (!string.IsNullOrEmpty(CurrentSession) && !forceSession)
            {
                Audit("update/apply", ctx, "rejected", "active session=" + CurrentSession);
                Respond(ctx, 409, "{\"ok\":false,\"error\":" + JsonStr("当前有活动会话，更新默认拒绝；请先结束云游戏会话再重试") + "}");
                return;
            }
        }
        int exit; string o, r;
        RunToolList(Path.Combine(Root, "stream-server.exe"), args, verb == "apply" ? 60000 : 20000, out exit, out o, out r);
        if (verb != "apply")
        {
            Respond(ctx, 200, ToolResultJson(exit == 0, exit, o, r, null));
            return;
        }
        if (exit != 0)
        {
            Audit("update/apply", ctx, "failed", "exit=" + exit);
            Respond(ctx, 200, ToolResultJson(false, exit, o, r, null));
            return;
        }
        string restartDetail;
        bool healthy = RestartStreamService(out restartDetail);
        if (!healthy)
        {
            int re; string ro, rr;
            RunToolList(Path.Combine(Root, "stream-server.exe"),
                new List<string>(new string[] { "--ops", "rollback", "--ops-json" }), 30000, out re, out ro, out rr);
            string restart2;
            bool healthy2 = RestartStreamService(out restart2);
            Audit("update/apply", ctx, "rollback", restartDetail + "; rollback=" + re + "; " + restart2);
            string msg = "更新已写入，但服务重启健康检查失败，已自动回滚（rollback exit=" + re + "，旧版恢复=" + (healthy2 ? "healthy" : "failed") + "）；" + restartDetail;
            Respond(ctx, 200, "{\"ok\":false,\"exit\":" + (healthy2 ? 0 : 1) + ",\"error\":" + JsonStr(msg)
                + ",\"stdout\":" + JsonStr(o) + ",\"stderr\":" + JsonStr(r + " / " + rr) + "}");
            return;
        }
        ScheduleAgentRestart();
        Audit("update/apply", ctx, "ok", "restarted; " + restartDetail);
        Respond(ctx, 200, "{\"ok\":true,\"exit\":0,\"restarted\":true,\"agentRestartScheduled\":true,\"detail\":"
            + JsonStr(restartDetail) + ",\"stdout\":" + JsonStr(o) + ",\"stderr\":" + JsonStr(r) + "}");
    }

    static string BuildUpdateStatusJsonLocked()
    {
        return "{\"ok\":true,\"state\":" + JsonStr(UpdJobState) + ",\"message\":" + JsonStr(UpdJobMessage)
            + ",\"version\":" + JsonStr(UpdJobVersion) + ",\"error\":" + JsonStr(UpdJobError)
            + ",\"bytes\":" + UpdJobBytes + ",\"total\":" + UpdJobTotal + ",\"percent\":" + UpdJobPercent
            + ",\"updated_at\":" + UpdJobUpdatedAt + "}";
    }

    static void SaveUpdateStatus(string state, string message, string version, string error, long bytes, long total)
    {
        string json;
        lock (UpdJobLock)
        {
            UpdJobState = state;
            if (message != null) UpdJobMessage = message;
            if (version != null) UpdJobVersion = version;
            UpdJobError = error ?? "";
            UpdJobBytes = bytes;
            UpdJobTotal = total;
            UpdJobPercent = total > 0 ? (int)Math.Min(100, Math.Max(0, bytes * 100 / total)) : 0;
            UpdJobUpdatedAt = (long)(DateTime.UtcNow - new DateTime(1970, 1, 1)).TotalSeconds;
            json = BuildUpdateStatusJsonLocked();
            try
            {
                string dir = UpdateDataDir();
                Directory.CreateDirectory(dir);
                string tmp = UpdateStatusPath + ".tmp";
                File.WriteAllText(tmp, json, new UTF8Encoding(false));
                if (File.Exists(UpdateStatusPath)) File.Delete(UpdateStatusPath);
                File.Move(tmp, UpdateStatusPath);
            }
            catch (Exception) { }
        }
    }

    static void AdminUpdateStatus(HttpListenerContext ctx)
    {
        string raw = "";
        lock (UpdJobLock)
        {
            if (UpdJobRunning || UpdJobUpdatedAt > 0)
            {
                raw = BuildUpdateStatusJsonLocked();
            }
            else
            {
                try { if (File.Exists(UpdateStatusPath)) raw = File.ReadAllText(UpdateStatusPath, Encoding.UTF8); }
                catch (Exception) { }
                if (string.IsNullOrEmpty(raw))
                    raw = "{\"ok\":true,\"state\":\"idle\",\"message\":\"\",\"version\":\"\",\"error\":\"\",\"bytes\":0,\"total\":0,\"percent\":0,\"updated_at\":0}";
            }
        }
        Respond(ctx, 200, raw);
    }

    static void CompletePendingUpdate()
    {
        string raw = "";
        try { if (File.Exists(UpdateStatusPath)) raw = File.ReadAllText(UpdateStatusPath, Encoding.UTF8); }
        catch (Exception) { return; }
        if (string.IsNullOrEmpty(raw)) return;
        string state = Field(raw, "state");
        if (state != "restarting" && state != "healthcheck") return;
        string ver = Field(raw, "version");
        bool healthy = WaitStreamHealthy(20);
        if (healthy)
        {
            SaveUpdateStatus("done", "更新完成：stream-server 与维护代理已恢复健康", ver, "", 0, 0);
            Audit("update/done", null, "ok", "agent restarted; version=" + ver);
        }
        else
        {
            SaveUpdateStatus("failed", "维护代理重启后 stream-server 健康检查失败", ver, "stream-server health failed after restart", 0, 0);
            Audit("update/done", null, "failed", "stream-server health failed after restart");
        }
    }

    static void RunUpdateJob(string uploadPath)
    {
        string version = "";
        string err = "";
        int exit; string o = ""; string r = "";
        try
        {
            SaveUpdateStatus("verifying", "校验更新包与版本", "", "", 0, 0);
            RunToolList(Path.Combine(Root, "stream-server.exe"),
                WithConfig(new List<string>(new string[] { "--update", "check", "--update-from", uploadPath, "--update-json" })),
                30000, out exit, out o, out r);
            if (exit == 5)
                throw new Exception("更新包不比当前版本新，已拒绝（当前版本已是最新或包版本更低）");
            if (exit != 0)
                throw new Exception("更新包校验失败（exit=" + exit + "）：" + ((r + "\n" + o).Trim()));
            version = Field(o, "version");

            SaveUpdateStatus("extracting", "解压到运行根外暂存目录并核对 SHA-256", version, "", 0, 0);
            RunToolList(Path.Combine(Root, "stream-server.exe"),
                WithConfig(new List<string>(new string[] { "--update", "apply", "--update-from", uploadPath, "--update-json" })),
                120000, out exit, out o, out r);
            if (exit != 0)
            {
                string detail = Field(o, "error");
                if (detail.Length == 0) detail = Field(o, "msg");
                throw new Exception("应用更新失败（exit=" + exit + "）：" + (detail.Length > 0 ? detail : (r + "\n" + o).Trim()));
            }

            SaveUpdateStatus("applying", "程序文件已覆盖，准备重启服务", version, "", 0, 0);
            SaveUpdateStatus("restarting", "重启 stream-server 并等待健康检查", version, "", 0, 0);
            string restartDetail;
            bool healthy = RestartStreamService(out restartDetail);
            if (!healthy)
            {
                int re; string ro, rr;
                RunToolList(Path.Combine(Root, "stream-server.exe"),
                    WithConfig(new List<string>(new string[] { "--ops", "rollback", "--ops-json" })), 30000, out re, out ro, out rr);
                string restart2;
                bool healthy2 = RestartStreamService(out restart2);
                Audit("update/apply", null, "rollback", restartDetail + "; rollback=" + re + "; " + restart2);
                throw new Exception("更新后健康检查失败，已自动回滚（rollback exit=" + re + "，旧版恢复=" + (healthy2 ? "healthy" : "failed") + "）；" + restartDetail);
            }
            SaveUpdateStatus("healthcheck", "stream-server 已恢复，等待维护代理重启完成", version, "", 0, 0);
            Audit("update/apply", null, "ok", "restarted; " + restartDetail);
            ScheduleAgentRestart();
        }
        catch (Exception ex)
        {
            err = ex.Message;
            SaveUpdateStatus("failed", err, version, err, 0, 0);
            Audit("update/apply", null, "failed", err);
        }
        finally
        {
            lock (UpdJobLock) { UpdJobRunning = false; }
            try { if (File.Exists(uploadPath)) File.Delete(uploadPath); } catch (Exception) { }
        }
    }

    static void AdminUpdateUpload(HttpListenerContext ctx)
    {
        lock (UpdJobLock)
        {
            if (UpdJobRunning)
            {
                Respond(ctx, 409, "{\"ok\":false,\"error\":\"已有更新任务在执行，请等待完成\"}");
                return;
            }
        }
        string force = (ctx.Request.QueryString["force"] ?? "").Trim().ToLowerInvariant();
        if (!string.IsNullOrEmpty(CurrentSession) && force != "1" && force != "true")
        {
            Respond(ctx, 409, "{\"ok\":false,\"error\":\"当前有活动会话，更新默认拒绝；请先结束云游戏会话，或显式带 force=1 确认强制更新\"}");
            return;
        }
        long total = ctx.Request.ContentLength64;
        if (total <= 0) { Respond(ctx, 400, "{\"ok\":false,\"error\":\"缺少 Content-Length 或上传文件为空\"}"); return; }
        if (total > 512L * 1024 * 1024) { Respond(ctx, 413, "{\"ok\":false,\"error\":\"更新包不能超过 512 MB\"}"); return; }
        string uploadPath = Path.Combine(UpdateUploadDir, "cloud-stream-update-" + DateTime.Now.ToString("yyyyMMdd-HHmmss") + ".zip");
        lock (UpdJobLock)
        {
            if (UpdJobRunning) { Respond(ctx, 409, "{\"ok\":false,\"error\":\"已有更新任务在执行\"}"); return; }
            UpdJobRunning = true;
        }
        SaveUpdateStatus("uploading", "正在接收更新包", "", "", 0, total);
        try
        {
            ReceiveUploadToFile(ctx.Request, uploadPath, total, delegate(long done, long tot, long speed)
            {
                SaveUpdateStatus("uploading", "正在接收更新包", "", "", done, tot);
            });
        }
        catch (Exception ex)
        {
            lock (UpdJobLock) { UpdJobRunning = false; }
            try { if (File.Exists(uploadPath)) File.Delete(uploadPath); } catch (Exception) { }
            SaveUpdateStatus("failed", "接收更新包失败：" + ex.Message, "", ex.Message, 0, 0);
            Respond(ctx, 400, "{\"ok\":false,\"error\":" + JsonStr("接收更新包失败：" + ex.Message) + "}");
            return;
        }
        Audit("update/upload", ctx, "ok", "bytes=" + total);
        SaveUpdateStatus("verifying", "上传完成，开始校验更新包", "", "", total, total);
        ThreadPool.QueueUserWorkItem(delegate { RunUpdateJob(uploadPath); });
        Respond(ctx, 202, "{\"ok\":true,\"accepted\":true,\"state\":\"verifying\",\"bytes\":" + total
            + ",\"total\":" + total + ",\"statusUrl\":\"/admin/api/update/status\"}");
    }

    static void AdminBindingStatus(HttpListenerContext ctx)
    {
        string raw = "";
        try { raw = StreamCall("control/binding/status", null); }
        catch (Exception ex)
        {
            string f = Path.Combine(StateDir, "binding.json");
            if (File.Exists(f)) raw = "{\"ok\":true,\"source\":\"file\",\"binding\":" + RedactBinding(File.ReadAllText(f)) + "}";
            else raw = "{\"ok\":false,\"error\":" + JsonStr(ex.Message) + "}";
        }
        Respond(ctx, 200, raw);
    }

    static void AdminUnbind(HttpListenerContext ctx)
    {
        try
        {
            string raw = StreamCall("control/binding/unbind", "{}");
            Audit("binding/unbind", ctx, "ok", "");
            Respond(ctx, 200, raw);
        }
        catch (Exception ex)
        {
            Audit("binding/unbind", ctx, "failed", ex.Message);
            Respond(ctx, 409, "{\"ok\":false,\"error\":" + JsonStr("解绑失败（stream-server 未运行或拒绝）：" + ex.Message) + "}");
        }
    }

    static void AdminAudit(HttpListenerContext ctx)
    {
        string text = "";
        string f = Path.Combine(LogsDir, "agent-audit.log");
        try { if (File.Exists(f)) text = ReadTail(f, 200); } catch (Exception) { }
        Respond(ctx, 200, "{\"ok\":true,\"text\":" + JsonStr(text) + "}");
    }

    static void AdminEnvClear(HttpListenerContext ctx)
    {
        string body = Body(ctx.Request);
        if (Field(body, "confirm") != "CLEAR")
        {
            Respond(ctx, 400, "{\"ok\":false,\"error\":\"需要 {\\\"confirm\\\":\\\"CLEAR\\\"}\"}");
            return;
        }
        int removed = 0;
        try
        {
            string saves = Path.Combine(GamesRoot, "saves");
            if (Directory.Exists(saves))
                foreach (string d in Directory.GetDirectories(saves))
                {
                    if (Path.GetFileName(d) == "default") continue;
                    try { DeleteTree(d); removed++; } catch (Exception) { }
                }
            string inst = Path.Combine(GamesRoot, "instances");
            if (Directory.Exists(inst))
                foreach (string f in Directory.GetFiles(inst, "*.json"))
                {
                    if (Path.GetFileNameWithoutExtension(f) == InstanceId) continue;
                    try { File.Delete(f); removed++; } catch (Exception) { }
                }
            string sf = SessionFile;
            if (File.Exists(sf)) { File.Delete(sf); removed++; }
            CurrentSession = ""; Player = "";
            Audit("env/clear", ctx, "ok", "removed=" + removed);
            Respond(ctx, 200, "{\"ok\":true,\"removed\":" + removed + "}");
        }
        catch (Exception ex)
        {
            Audit("env/clear", ctx, "failed", ex.Message);
            Respond(ctx, 500, "{\"ok\":false,\"error\":" + JsonStr(ex.Message) + "}");
        }
    }

    // ===== 同端口 HTTP/HTTPS 前置与证书 =====

    static byte[] PemBlock(string path, out string label)
    {
        label = "";
        string all = File.ReadAllText(path);
        var m = Regex.Match(all, "-----BEGIN ([A-Z0-9 ]+)-----\\s*([\\s\\S]*?)-----END \\1-----");
        if (!m.Success) throw new Exception("PEM 块不存在：" + path);
        label = m.Groups[1].Value.Trim();
        string b64 = Regex.Replace(m.Groups[2].Value, "\\s+", "");
        return Convert.FromBase64String(b64);
    }

    sealed class Der
    {
        byte[] buf; int pos; int end;
        public Der(byte[] b) : this(b, 0, b.Length) { }
        Der(byte[] b, int s, int e) { buf = b; pos = s; end = e; }
        void Expect(int tag)
        {
            if (pos >= end || buf[pos] != tag) throw new Exception("DER 标签不符");
            pos++;
        }
        int ReadLen()
        {
            if (pos >= end) throw new Exception("DER 长度截断");
            int l = buf[pos++];
            if ((l & 0x80) != 0)
            {
                int n = l & 0x7f; l = 0;
                for (int i = 0; i < n; i++) { if (pos >= end) throw new Exception("DER 长度截断"); l = (l << 8) | buf[pos++]; }
            }
            return l;
        }
        public Der ReadSeq()
        {
            Expect(0x30); int l = ReadLen();
            if (pos + l > end) throw new Exception("DER 序列截断");
            var d = new Der(buf, pos, pos + l); pos += l; return d;
        }
        public byte[] ReadInt()
        {
            Expect(0x02); int l = ReadLen();
            if (pos + l > end) throw new Exception("DER 整数截断");
            int off = pos; pos += l;
            int len = l;
            while (len > 1 && buf[off] == 0) { off++; len--; }
            byte[] r = new byte[len]; Array.Copy(buf, off, r, 0, len); return r;
        }
        public byte[] ReadOctet()
        {
            Expect(0x04); int l = ReadLen();
            if (pos + l > end) throw new Exception("DER OCTET 截断");
            byte[] r = new byte[l]; Array.Copy(buf, pos, r, 0, l); pos += l; return r;
        }
        public void SkipSeq()
        {
            Expect(0x30); int l = ReadLen(); pos += l;
        }
    }

    static RSAParameters ParsePrivateKey(string keyPem)
    {
        string label = "";
        byte[] der = PemBlock(keyPem, out label);
        byte[] pkcs1;
        if (label == "RSA PRIVATE KEY") pkcs1 = der;
        else
        {
            var outer = new Der(der).ReadSeq();
            outer.ReadInt();       // version
            outer.SkipSeq();       // AlgorithmIdentifier
            pkcs1 = outer.ReadOctet();
        }
        var k = new Der(pkcs1).ReadSeq();
        k.ReadInt(); // version
        RSAParameters p = new RSAParameters();
        p.Modulus = k.ReadInt();
        p.Exponent = k.ReadInt();
        p.D = k.ReadInt();
        p.P = k.ReadInt();
        p.Q = k.ReadInt();
        p.DP = k.ReadInt();
        p.DQ = k.ReadInt();
        p.InverseQ = k.ReadInt();
        return p;
    }

    static X509Certificate2 AgentCert()
    {
        lock (CertLock)
        {
            if (_agentCert != null) return _agentCert;
            try
            {
                string cp = string.IsNullOrEmpty(TlsCertPath) ? Path.Combine(ConfigDir, "cert.pem") : TlsCertPath;
                string kp = string.IsNullOrEmpty(TlsKeyPath) ? Path.Combine(ConfigDir, "key.pem") : TlsKeyPath;
                if (!Path.IsPathRooted(cp)) cp = Path.Combine(Root, cp);
                if (!Path.IsPathRooted(kp)) kp = Path.Combine(Root, kp);
                if (!File.Exists(cp) || !File.Exists(kp)) return null;
                string label;
                byte[] certDer = PemBlock(cp, out label);
                RSAParameters rp = ParsePrivateKey(kp);
                var csp = new CspParameters();
                csp.KeyContainerName = "CloudSessionAgentTls-" + Math.Abs(Root.ToLowerInvariant().GetHashCode());
                var rsa = new RSACryptoServiceProvider(csp);
                rsa.PersistKeyInCsp = true;
                rsa.ImportParameters(rp);
                var cert = new X509Certificate2(certDer);
                cert.PrivateKey = rsa;
                // 直接挂 RSACryptoServiceProvider 时 Schannel 可能报“没有识别提供给
                // 安全包的凭证”；过一遍 PFX 重新导入会得到 SslStream 认可的 KeySet。
                byte[] pfx = cert.Export(X509ContentType.Pfx, "cloud-agent");
                _agentCert = new X509Certificate2(pfx, "cloud-agent",
                    X509KeyStorageFlags.UserKeySet | X509KeyStorageFlags.Exportable | X509KeyStorageFlags.PersistKeySet);
                Say("agent TLS 使用证书 " + cp);
                return _agentCert;
            }
            catch (Exception ex)
            {
                Say("加载 TLS 证书失败（HTTPS 暂不可用，HTTP 仍可）：" + ex.Message);
                return null;
            }
        }
    }

    static void CopyPump(Stream src, Stream dst)
    {
        byte[] buf = new byte[32768];
        try
        {
            while (true)
            {
                int n = src.Read(buf, 0, buf.Length);
                if (n <= 0) break;
                dst.Write(buf, 0, n);
                dst.Flush();
            }
        }
        catch (Exception) { }
        try { dst.Close(); } catch (Exception) { }
        try { src.Close(); } catch (Exception) { }
    }

    static void ProxyConn(TcpClient client, int internalPort)
    {
        TcpClient backend = null;
        Stream front = null;
        try
        {
            client.NoDelay = true;
            byte[] peek = new byte[1];
            int n = client.Client.Receive(peek, 1, SocketFlags.Peek);
            if (n <= 0) { client.Close(); return; }
            Stream cs = client.GetStream();
            if (peek[0] == 0x16)
            {
                var cert = AgentCert();
                if (cert == null) { client.Close(); return; }
                var ssl = new SslStream(cs, false);
                try { ssl.AuthenticateAsServer(cert, false, SslProtocols.Tls12 | SslProtocols.Tls11, false); }
                catch (Exception ex) { Say("TLS handshake failed: " + ex.Message); throw; }
                front = ssl;
            }
            else front = cs;
            backend = new TcpClient();
            backend.NoDelay = true;
            backend.Connect(IPAddress.Loopback, internalPort);
            Stream bs = backend.GetStream();
            Stream fs = front;
            Thread up = new Thread(delegate() { CopyPump(fs, bs); });
            up.IsBackground = true;
            up.Start();
            CopyPump(bs, fs);
        }
        catch (Exception) { }
        finally
        {
            try { if (front != null) front.Close(); } catch (Exception) { }
            try { client.Close(); } catch (Exception) { }
            try { if (backend != null) backend.Close(); } catch (Exception) { }
        }
    }

    static void StartTcpFront(int port, int internalPort)
    {
        var tl = new TcpListener(IPAddress.Any, port);
        tl.Start();
        var th = new Thread(delegate()
        {
            while (true)
            {
                try
                {
                    TcpClient c = tl.AcceptTcpClient();
                    ThreadPool.QueueUserWorkItem(delegate { ProxyConn(c, internalPort); });
                }
                catch (Exception) { Thread.Sleep(50); }
            }
        });
        th.IsBackground = true;
        th.Start();
        FrontMode = true;
    }

    const string AdminHtml = @"<!DOCTYPE html>
<html lang=""zh-CN""><head><meta charset=""utf-8""><meta name=""viewport"" content=""width=device-width,initial-scale=1"">
<title>云机维护控制台</title>
<style>
body{font-family:Segoe UI,Microsoft YaHei,sans-serif;margin:0;background:#f3f5f8;color:#1f2937}
header{background:#111827;color:#fff;padding:16px 24px;display:flex;justify-content:space-between;align-items:center}
main{max-width:1100px;margin:20px auto;padding:0 16px;display:grid;gap:16px}
.card{background:#fff;border-radius:10px;padding:16px;box-shadow:0 1px 4px rgba(0,0,0,.08)}
h2{margin:0 0 10px;font-size:16px} button{border:0;border-radius:6px;padding:8px 12px;margin:2px;cursor:pointer;background:#2563eb;color:#fff}
button.warn{background:#dc2626} button.gray{background:#6b7280} button:disabled{opacity:.5;cursor:default}
textarea{width:100%;height:220px;font-family:Consolas,monospace;font-size:12px;box-sizing:border-box;border:1px solid #d1d5db;border-radius:6px;padding:8px}
select,input{padding:7px;border:1px solid #d1d5db;border-radius:6px} pre{background:#0f172a;color:#d1e7ff;padding:12px;border-radius:8px;overflow:auto;max-height:360px;font-size:12px;white-space:pre-wrap;word-break:break-all}
.row{display:flex;gap:8px;flex-wrap:wrap;align-items:center} .muted{color:#6b7280;font-size:13px}
#login{max-width:420px;margin:80px auto;background:#fff;padding:24px;border-radius:12px;box-shadow:0 4px 20px rgba(0,0,0,.15)}
.hidden{display:none}
</style></head><body>
<header><b>云机维护控制台</b><span id=""who"" class=""muted"" style=""color:#cbd5e1"">加载中…</span></header>
<div id=""login"" class=""hidden""><h2>需要访问令牌</h2><p class=""muted"">这台云机已绑定或配置了 auth_token。请输入令牌（也可直接打开 /admin?token=令牌）。</p>
<div class=""row""><input id=""tok"" type=""password"" placeholder=""令牌"" style=""flex:1""><button onclick=""login()"">进入</button></div><p id=""lerr"" class=""muted"" style=""color:#dc2626""></p></div>
<main id=""app"" class=""hidden"">
<section class=""card""><h2>概览</h2><div class=""row""><button onclick=""loadOverview()"">刷新</button><button onclick=""act('service','start')"">启动 stream-server</button><button class=""gray"" onclick=""act('service','stop')"">停止 stream-server</button><button class=""gray"" onclick=""act('service','restart')"">重启 stream-server</button><button class=""warn"" onclick=""unbind()"">解绑</button><button class=""warn"" onclick=""clearEnv()"">清理运行环境</button></div><pre id=""overview""></pre></section>
<section class=""card""><h2>配置（stream-config.toml）</h2><div class=""row""><button onclick=""loadConfig()"">读取配置(JSON)</button></div><pre id=""cfgview""></pre><p class=""muted"">修改：每行 key=value（留空值表示删除该行）；保存后需重启服务生效。</p><textarea id=""cfgedit"" placeholder=""fps=30&#10;game_instance=default""></textarea><div class=""row""><button onclick=""saveConfig()"">保存配置</button></div><pre id=""cfgres""></pre></section>
<section class=""card""><h2>日志</h2><div class=""row""><select id=""logn""></select><button onclick=""loadLog()"">查看尾部</button><button onclick=""downloadLog()"">下载</button></div><pre id=""logtext""></pre></section>
<section class=""card""><h2>诊断 / 更新 / 审计</h2><div class=""row""><button onclick=""diagnose()"">生成诊断</button><button class=""gray"" onclick=""updateCheck()"">检查更新</button><button class=""warn"" onclick=""updateApply()"">应用更新</button><input id=""upf"" type=""file"" accept="".zip""><button class=""warn"" onclick=""updateUpload()"">上传更新包</button><button class=""gray"" onclick=""loadAudit()"">查看审计</button></div><pre id=""diagtext""></pre></section>
</main>
<script>
function $(id){return document.getElementById(id)}
function hdr(){var t=decodeURIComponent((document.cookie.match(/(?:^|; )selkies_token=([^;]+)/)||[])[1]||'');return t?{'Authorization':'Bearer '+t}:{}}
function req(method,url,body){var o={method:method,headers:Object.assign({'Content-Type':'application/json'},hdr())};if(body)o.body=body;return fetch(url,o).then(function(r){return r.text().then(function(t){var j=null;try{j=JSON.parse(t)}catch(e){}if(!r.ok)throw new Error((j&&j.error)||t||('HTTP '+r.status));return j||{text:t}})})}
function show(id,obj){$(id).textContent=typeof obj==='string'?obj:JSON.stringify(obj,null,2)}
function login(){var t=$('tok').value.trim();if(!t)return;req('POST','/admin/api/login',JSON.stringify({token:t})).then(function(){location.reload()}).catch(function(e){$('lerr').textContent=e.message})}
$('tok')&&$('tok').addEventListener('keydown',function(e){if(e.key==='Enter')login()});
function loadOverview(){req('GET','/admin/api/overview').then(function(o){show('overview',o);$('who').textContent='agent '+(o.agent&&o.agent.version||'')+' · 端口 '+(o.agent&&o.agent.port||'');if(o.agent&&o.agent.streamPort&&!$('logn').options.length)loadLogs()}).catch(function(e){show('overview','加载失败：'+e.message)})}
function loadLogs(){req('GET','/admin/api/logs').then(function(o){var s=$('logn');s.innerHTML='';(o.files||[]).forEach(function(n){var op=document.createElement('option');op.value=n;op.textContent=n;s.appendChild(op)})}).catch(function(e){})}
function act(kind,action){if(action==='stop'||action==='restart'){if(!confirm('确认对 stream-server 执行 '+action+'？'))return}show('diagtext','执行中…');req('POST','/admin/api/service',JSON.stringify({action:action})).then(function(o){show('diagtext',o);setTimeout(loadOverview,800)}).catch(function(e){show('diagtext','失败：'+e.message)})}
function loadConfig(){req('GET','/admin/api/config').then(function(o){show('cfgview',o.data||o);if(o.data)show('cfgres','')}).catch(function(e){show('cfgview','失败：'+e.message)})}
function saveConfig(){var lines=$('cfgedit').value.split(/\r?\n/),set={},unset=[];lines.forEach(function(l){if(!l.trim())return;var i=l.indexOf('=');if(i<0)return;var k=l.slice(0,i).trim(),v=l.slice(i+1).trim();if(v==='')unset.push(k);else set[k]=v});req('POST','/admin/api/config',JSON.stringify({set:set,unset:unset})).then(function(o){show('cfgres',o);loadConfig()}).catch(function(e){show('cfgres','失败：'+e.message)})}
function loadLog(){var n=$('logn').value;if(!n)return;req('GET','/admin/api/logs?lines=300&name='+encodeURIComponent(n)).then(function(o){show('logtext',o.text||o.error||'')}).catch(function(e){show('logtext','失败：'+e.message)})}
function downloadLog(){var n=$('logn').value;if(n)window.open('/admin/api/logs/download?name='+encodeURIComponent(n),'_blank')}
function diagnose(){show('diagtext','诊断中…');req('POST','/admin/api/diagnose').then(function(o){show('diagtext',o.text||o)}).catch(function(e){show('diagtext','失败：'+e.message)})}
function updateCheck(){show('diagtext','检查中…');req('GET','/admin/api/update/check').then(function(o){show('diagtext',o)}).catch(function(e){show('diagtext','失败：'+e.message)})}
function updateApply(){if(!confirm('确认应用更新？服务会重启。'))return;show('diagtext','应用中…');req('POST','/admin/api/update/apply').then(function(o){show('diagtext',o)}).catch(function(e){show('diagtext','失败：'+e.message)})}
function pollUpdate(){req('GET','/admin/api/update/status').then(function(o){show('diagtext',o);if(o.state!=='done'&&o.state!=='failed'&&o.state!=='idle')setTimeout(pollUpdate,1500)}).catch(function(e){setTimeout(pollUpdate,2000)})}
function updateUpload(){var f=$('upf').files[0];if(!f){show('diagtext','请先选择 cloud-stream-update-*.zip');return}if(!confirm('确认上传并应用更新？服务会重启。'))return;var xhr=new XMLHttpRequest();xhr.open('POST','/admin/api/update/upload');var h=hdr();for(var k in h)xhr.setRequestHeader(k,h[k]);xhr.upload.onprogress=function(e){if(e.lengthComputable)show('diagtext','上传中 '+Math.round(e.loaded*100/e.total)+'%')};xhr.onload=function(){var j=null;try{j=JSON.parse(xhr.responseText)}catch(e){}if(xhr.status>=400){show('diagtext','失败：'+((j&&j.error)||xhr.responseText))}else{show('diagtext',j||xhr.responseText);setTimeout(pollUpdate,500)}};xhr.onerror=function(){show('diagtext','上传失败：网络错误')};xhr.send(f)}
function loadAudit(){req('GET','/admin/api/audit').then(function(o){show('diagtext',o.text||'')}).catch(function(e){show('diagtext','失败：'+e.message)})}
function unbind(){if(!confirm('确认解绑这台云机？解绑后维护面与串流入口会重新开放。'))return;req('POST','/admin/api/binding/unbind',JSON.stringify({confirm:'UNBIND'})).then(function(o){show('diagtext',o);loadOverview()}).catch(function(e){show('diagtext','失败：'+e.message)})}
function clearEnv(){if(!confirm('确认清理运行环境（会话存档、非当前实例、runtime/session）？客户端与 Java 资源保留。'))return;req('POST','/admin/api/env/clear',JSON.stringify({confirm:'CLEAR'})).then(function(o){show('diagtext',o);loadOverview()}).catch(function(e){show('diagtext','失败：'+e.message)})}
req('GET','/admin/api/meta').then(function(m){if(m.auth_required&&!m.authenticated){$('login').classList.remove('hidden')}else{$('app').classList.remove('hidden');loadOverview()} $('who').textContent=(m.bound?'已绑定':'未绑定')+(m.auth_required?' · 需要令牌':' · 开放访问')}).catch(function(e){$('login').classList.remove('hidden');$('lerr').textContent='无法连接 agent：'+e.message});
</script></body></html>";
}
