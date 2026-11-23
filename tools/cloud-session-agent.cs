using System;
using System.Collections.Generic;
using System.Diagnostics;
using System.IO;
using System.IO.Compression;
using System.Net;
using System.Security.Cryptography;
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
    static string CloudKey = "";
    static string StreamBase = "https://127.0.0.1:8080";
    static string GamesRoot = @"C:\cloud-stream\games";
    static string ClientDirName = "1.12.2-Forge_14.23.5.2864";
    static string JavaPath = @"C:\cloud-stream\tools\jdk8\bin\javaw.exe";
    static string Version = "1.12.2-Forge_14.23.5.2864";
    static string ServerHost = "192.168.59.129";
    static int ServerPort = 25574;
    static object Gate = new object();
    static string CurrentSession = "";
    static string Player = "";
    // 会话号落盘：代理是 SYSTEM 计划任务，重启/升级后内存里的 CurrentSession 会丢，
    // 而 WebGame 那边还认为会话在跑——落盘一行就能让双方重新对上（id|player）。
    static string SessionFile { get { return Path.Combine(GamesRoot, "runtime", "session.txt"); } }
    static string ClientDir { get { return Path.Combine(GamesRoot, "clients", ClientDirName); } }
    static string ClientVersionFile { get { return Path.Combine(ClientDir, "cloud-client.version"); } }
    static string RuntimeDir { get { return Path.Combine(GamesRoot, "runtime"); } }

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
        foreach (var a in args)
        {
            if (a.StartsWith("--port=")) Port = a.Substring(7);
            else if (a.StartsWith("--key=")) CloudKey = a.Substring(6);
            else if (a.StartsWith("--root=")) GamesRoot = a.Substring(7);
            else if (a.StartsWith("--java=")) JavaPath = a.Substring(7);
        }
        if (CloudKey.Length == 0) CloudKey = "nWaLriAXchqFKE4RU9nknEQR5tViyc3G";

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
        Console.WriteLine("cloud session restored: '" + CurrentSession + "' player='" + Player + "'");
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

        var listener = new HttpListener();
        listener.Prefixes.Add("http://+:" + Port + "/");
        try { listener.Start(); }
        catch (Exception ex) { Console.WriteLine("listen failed: " + ex.Message); return 1; }
        Console.WriteLine("cloud-session-agent listening on " + Port);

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

    static string Field(string json, string name)
    {
        var m = Regex.Match(json ?? "", "\"" + Regex.Escape(name) + "\"\\s*:\\s*\"([^\"]*)\"");
        return m.Success ? m.Groups[1].Value : "";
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
        try
        {
            if (!Authorized(ctx)) { Respond(ctx, 401, "{\"ok\":false,\"error\":\"unauthorized\"}"); return; }
            if (path == "/health" || path == "")
            {
                Respond(ctx, 200, HealthJson());
                return;
            }
            if (path == "/session/prepare") { Prepare(ctx); return; }
            if (path == "/session/end") { End(ctx); return; }
            if (path == "/session/status") { Respond(ctx, 200, HealthJson()); return; }
            if (path == "/client/verify") { ClientVerify(ctx); return; }
            if (path == "/client/redeploy") { ClientRedeploy(ctx); return; }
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
        string k = ctx.Request.Headers["X-Cloud-Key"];
        return !string.IsNullOrEmpty(k) && k == CloudKey;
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
            var wc = new WebClient();
            wc.Headers["Authorization"] = "Bearer " + CloudKey;
            string raw = wc.DownloadString(StreamBase + "/api/v1/health?token=" + Uri.EscapeDataString(CloudKey));
            // game 里有嵌套对象（last_exit），不能用 [^}]* 截断
            var m = Regex.Match(raw, "\"game\"\\s*:\\s*\\{.*?\"state\"\\s*:\\s*\"([^\"]*)\"", RegexOptions.Singleline);
            string state = m.Success ? m.Groups[1].Value : "unknown";
            var pm = Regex.Match(raw, "\"game\"\\s*:\\s*\\{.*?\"pid\"\\s*:\\s*(\\d+|null)", RegexOptions.Singleline);
            string pid = pm.Success ? pm.Groups[1].Value : "null";
            return "{\"state\":\"" + state + "\",\"pid\":" + pid + "}";
        }
        catch (Exception ex) { return "{\"state\":\"unknown\",\"error\":\"" + Escape(ex.Message) + "\"}"; }
    }

    static void StreamControl(string action)
    {
        var wc = new WebClient();
        wc.Headers["Authorization"] = "Bearer " + CloudKey;
        wc.Headers["Content-Type"] = "application/json";
        wc.UploadString(StreamBase + "/api/v1/control/" + action + "?token=" + Uri.EscapeDataString(CloudKey), "POST", "{}");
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

    // GET /client/verify[?version=期望版本]：只读比对，不下载、不改文件
    static void ClientVerify(HttpListenerContext ctx)
    {
        string want = ctx.Request.QueryString["version"];
        if (string.IsNullOrEmpty(want)) want = Field(Body(ctx.Request), "version");
        string local = LocalVersion();
        bool match = string.IsNullOrEmpty(want) || (want == local);
        int files = 0;
        try { if (Directory.Exists(ClientDir)) files = Directory.GetFiles(ClientDir, "*", SearchOption.AllDirectories).Length; }
        catch (Exception) { }
        Respond(ctx, 200, "{\"ok\":true,\"version\":\"" + Escape(local) + "\",\"expected\":\"" + Escape(want ?? "")
            + "\",\"match\":" + (match ? "true" : "false") + ",\"files\":" + files
            + ",\"busy\":" + (CurrentSession.Length > 0 ? "true" : "false") + "}");
    }

    // POST /client/redeploy {url, sha256, version}：下载 → 校验 sha256 → 解包 → 换目录
    static void ClientRedeploy(HttpListenerContext ctx)
    {
        string body = Body(ctx.Request);
        string url = Field(body, "url");
        string sha = Field(body, "sha256");
        string version = Field(body, "version");
        if (url.Length == 0) { Respond(ctx, 400, "{\"ok\":false,\"error\":\"url required\"}"); return; }
        if (version.Length == 0) { Respond(ctx, 400, "{\"ok\":false,\"error\":\"version required\"}"); return; }

        lock (Gate)
        {
            if (CurrentSession.Length > 0)
            { Respond(ctx, 409, "{\"ok\":false,\"error\":\"busy\",\"session\":\"" + CurrentSession + "\"}"); return; }
            try
            {
                int files = Redeploy(url, sha, version);
                Respond(ctx, 200, "{\"ok\":true,\"version\":\"" + Escape(LocalVersion()) + "\",\"files\":" + files + "}");
            }
            catch (Exception ex)
            {
                Respond(ctx, 500, "{\"ok\":false,\"error\":\"" + Escape(ex.Message) + "\"}");
            }
        }
    }

    // 真正的更新动作：调用方必须已持有 Gate 且确认无会话在跑
    static int Redeploy(string url, string sha, string version)
    {
        Directory.CreateDirectory(RuntimeDir);
        string zipPath = Path.Combine(RuntimeDir, "client-download.zip");
        string stage = Path.Combine(RuntimeDir, "client-stage");
        string backup = ClientDir + ".bak";

        Console.WriteLine("redeploy: downloading " + url);
        var wc = new WebClient();
        wc.Headers["X-Cloud-Key"] = CloudKey;
        wc.DownloadFile(url, zipPath);

        string got = Sha256File(zipPath);
        if (!string.IsNullOrEmpty(sha) && got != sha.ToLowerInvariant())
            throw new Exception("sha256 mismatch: expected " + sha + ", got " + got);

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

        if (Directory.Exists(ClientDir))
        {
            if (Directory.Exists(backup)) DeleteTree(backup);
            Directory.Move(ClientDir, backup);
        }
        Directory.Move(src, ClientDir);
        File.WriteAllText(ClientVersionFile, version, new UTF8Encoding(false));

        try { if (File.Exists(zipPath)) File.Delete(zipPath); } catch (Exception) { }
        try { if (Directory.Exists(stage)) DeleteTree(stage); } catch (Exception) { }
        try { if (Directory.Exists(backup)) DeleteTree(backup); } catch (Exception) { }
        Console.WriteLine("redeploy done: version=" + version + " files=" + files);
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

    static void Prepare(HttpListenerContext ctx)
    {
        string body = Body(ctx.Request);
        string sessionId = Field(body, "sessionId");
        string player = Field(body, "player");
        string wantVersion = Field(body, "clientVersion");
        string pkgUrl = Field(body, "clientUrl");
        string pkgSha = Field(body, "clientSha256");
        bool dry = ctx.Request.QueryString["dry"] == "1";
        if (sessionId.Length == 0 || !Regex.IsMatch(sessionId, "^[A-Za-z0-9_-]{1,64}$"))
        { Respond(ctx, 400, "{\"ok\":false,\"error\":\"invalid sessionId\"}"); return; }
        if (!Regex.IsMatch(player, "^[A-Za-z0-9_]{3,16}$"))
        { Respond(ctx, 400, "{\"ok\":false,\"error\":\"invalid player name\"}"); return; }

        lock (Gate)
        {
            if (CurrentSession.Length > 0)
            { Respond(ctx, 409, "{\"ok\":false,\"error\":\"busy\",\"session\":\"" + CurrentSession + "\"}"); return; }

            // 版本比对：只有 WebGame 明确报出"和我期望的不一样"时才动文件
            string localVersion = LocalVersion();
            if (!dry && wantVersion.Length > 0 && wantVersion != localVersion)
            {
                if (pkgUrl.Length == 0)
                {
                    Respond(ctx, 500, "{\"ok\":false,\"error\":\"client version mismatch (want " + Escape(wantVersion)
                        + ", have " + Escape(localVersion) + ") and no package url\"}");
                    return;
                }
                try
                {
                    Redeploy(pkgUrl, pkgSha, wantVersion);
                    localVersion = LocalVersion();
                }
                catch (Exception ex)
                {
                    Respond(ctx, 500, "{\"ok\":false,\"error\":\"client redeploy failed: " + Escape(ex.Message) + "\"}");
                    return;
                }
            }

            string clientDir = ClientDir;
            string savesRoot = Path.Combine(GamesRoot, "saves");
            string sessionDir = Path.Combine(savesRoot, sessionId);
            try
            {
                // 每次 prepare 先扫掉残留会话目录：上一轮如果收尾被打断（进程被杀、代理重启），
                // 这些目录没人认领，会一直占着几十 MB；默认包 default 必须保留。
                foreach (var dir in Directory.GetDirectories(savesRoot))
                {
                    string leaf = Path.GetFileName(dir);
                    if (leaf == "default" || leaf == sessionId) continue;
                    try { DeleteTree(dir); } catch (Exception) { }
                }
                if (Directory.Exists(sessionDir)) DeleteTree(sessionDir);
                Directory.CreateDirectory(sessionDir);
                CopyTree(Path.Combine(clientDir, "mods"), Path.Combine(sessionDir, "mods"));
                File.WriteAllText(Path.Combine(sessionDir, "options.txt"),
                    "version:1.12.2\r\nfullscreen:true\r\nrenderDistance:8\r\nguiScale:2\r\nfancyGraphics:true\r\nenableVsync:false\r\nmaxFps:120\r\n", new UTF8Encoding(false));
                // log4j 永远写 cwd（=客户端目录），每会话清一次，避免跨会话串日志
                var logDir = Path.Combine(clientDir, "logs");
                if (Directory.Exists(logDir)) DeleteTree(logDir);

                string instanceJson = "{\r\n"
                    + "  \"schema\": 1,\r\n"
                    + "  \"name\": \"cloud session " + sessionId + "\",\r\n"
                    + "  \"client_dir\": \"clients/" + ClientDirName + "\",\r\n"
                    + "  \"saves_dir\": \"saves/" + sessionId + "\",\r\n"
                    + "  \"java\": {\"path\": \"" + JavaPath.Replace("\\", "\\\\") + "\", \"major\": 8, \"heap_mb\": 2048},\r\n"
                    + "  \"game\": {\"version\": \"" + Version + "\", \"player\": \"" + player + "\", \"game_args\": [\"--server\", \"" + ServerHost + "\", \"--port\", \"" + ServerPort + "\"]},\r\n"
                    + "  \"display\": {\"model\": \"exclusive\"},\r\n"
                    + "  \"lifecycle\": {\"stop_timeout_sec\": 15, \"restart_max\": 0}\r\n"
                    + "}\r\n";
                File.WriteAllText(Path.Combine(GamesRoot, "instances", "1.12.2.json"), instanceJson, new UTF8Encoding(false));

                if (!dry) StreamControl("game/start");
                CurrentSession = dry ? "" : sessionId;
                Player = dry ? "" : player;
                if (!dry) SaveSession(sessionId, player);
                Respond(ctx, 200, "{\"ok\":true,\"session\":\"" + sessionId + "\",\"dry\":" + (dry ? "true" : "false")
                    + ",\"version\":\"" + Escape(localVersion) + "\""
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
                var inst = Path.Combine(GamesRoot, "instances", "1.12.2.json");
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
}
