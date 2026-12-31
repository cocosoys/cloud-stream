; ===========================================================================
; cloud-stream 安装器（Inno Setup 6.6+）
;
; 这一层**只做外壳**：向导、目录选择、铺文件、注册控制面板卸载项。
;
; 真正的知识仍然在 stream-setting.exe 里，但卸载不再由它"整段承包" ——
; 卸载器按顺序调五条单步命令：
;   --finish --dir <目录>                              装完后注册防火墙/任务并启动
;   --uninstall-step <步骤> --quiet --dir <目录>        卸载前逐条回收系统集成
;       步骤：task（注销看门狗）/ procs（停进程）/ mic（还录音设备）
;             / firewall（删规则）/ identity（备份机器身份）
;
; 为什么是"卸载器编排、exe 提供能力"：
;
;   * 编排归卸载器 —— 它本来就知道卸载分几步、哪一步失败了还该继续（删文件
;     比"还回录音设备"重要），也只有它能把进度写到卸载页上；
;   * 知识归 stream-setting.exe —— 任务怎么删、规则叫什么名字、录音设备原值
;     存在哪、端口从哪读，这些换个安装器也要一样（MSI 那边调的是同一个 exe
;     的 --uninstall --keep，落到同一批函数）。
;
; 所以"并入 unins000"没有变成第二套实现：搬过去的是**顺序**，不是**判断**。
;
; 构建时由 toolchain\deploy.ps1 设置几个环境变量，见下面的 #define。
; ===========================================================================

#define AppName "cloud-stream"
#define AppExeName "stream-server.exe"
#define ConsoleExe "stream-setting.exe"
#define TaskName "MCStreamSrv"
#define TaskAgentName "MCStreamAgent"
#define AppPublisher "SOYS"

; 安装器自己的图标，也是"应用和功能"里那一行的图标（UninstallDisplayIcon 指
; 的是控制台 exe，它的图标同样来自这个文件）。
;
; 只此一份：仓库根的 res\app.ico。两个 exe 在构建时把同一份文件嵌进 PE，
; MSI 用 ARPPRODUCTICON 指同一份。换图标就是换那一个文件，四个出口一起变。
;
; 相对路径按**本脚本所在目录**解析（Inno 的 SourceDir 默认如此），所以
; ..\..\res\app.ico 正是仓库根下的 res\app.ico。
#ifndef AppIcon
  #define AppIcon "..\..\res\app.ico"
#endif

; ---------------------------------------------------------------------------
; 构建输入（环境变量 → 预处理常量）
;
; 用环境变量而不是命令行 /D：deploy.ps1 那边已经是"设一个变量、跑一个命令"
; 的写法（编安装器时用的 CS_PAYLOAD_DIR 也是这么传的），保持一致。
; ---------------------------------------------------------------------------

#ifndef AppVersion
  #define AppVersion GetEnv("CS_INNO_VERSION")
#endif
#if AppVersion == ""
  #error 缺少 CS_INNO_VERSION（形如 0.4.0）。用 toolchain\deploy.ps1 构建会自动设置。
#endif

#ifndef PayloadDir
  #define PayloadDir GetEnv("CS_INNO_PAYLOAD")
#endif
#if PayloadDir == ""
  #error 缺少 CS_INNO_PAYLOAD（指向 target\output\cloud-stream）。用 toolchain\deploy.ps1 构建会自动设置。
#endif

; 控制台那一份 exe（**不带 embed**）：它要进运行根，替代 payload 里被刻意
; 排除掉的那个。带 embed 的放进来就是"exe 里又有整个包"，白占 8 MB。
#ifndef ConsoleExePath
  #define ConsoleExePath GetEnv("CS_INNO_CONSOLE")
#endif
#if ConsoleExePath == ""
  #error 缺少 CS_INNO_CONSOLE（指向不带 embed 的 stream-setting.exe）。
#endif

#ifndef OutDir
  #define OutDir GetEnv("CS_INNO_OUT")
#endif
#if OutDir == ""
  #define OutDir "..\..\target\output"
#endif

[Setup]
; AppId 是这台机器上的身份：改了它，升级会变成"又装了一份"，控制面板里
; 会出现两条。**永远不要动这一行。**
AppId={{2148B123-EA2A-4B9C-A6A8-FE4854FC1795}
AppName={#AppName}
AppVersion={#AppVersion}
AppVerName={#AppName} {#AppVersion}
AppPublisher={#AppPublisher}
DefaultDirName={autopf}\cloud-stream
DefaultGroupName={#AppName}
DisableProgramGroupPage=yes
; 安装要建计划任务、改防火墙 —— 两件事都只有管理员能做成。不提权装完
; 会得到"文件都在、但没有服务"的状态，那比装失败更难查。
PrivilegesRequired=admin
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
OutputDir={#OutDir}
OutputBaseFilename=cloud-stream-setup
Compression=lzma2/max
SolidCompression=yes
LZMAUseSeparateProcess=yes
; 6.6 起的能力：跟随系统明暗自动切换，套 Windows 11 配色。
; 强制暗色只多 220 KB，dynamic 再多 75 KB —— 比自带一套位图便宜得多。
WizardStyle=modern dynamic windows11
; 装完那几秒是黑盒（注册任务 + 等端口应答），给一句状态文字，别让人以为卡住。
; 真正的进度条在"正在安装"页，由文件复制驱动。
UninstallDisplayName={#AppName}
UninstallDisplayIcon={app}\{#ConsoleExe}
; 向导窗口、安装包自己的图标、以及"应用和功能"里那一行。缺了它 Inno 用自带的
; 默认图标，看起来像别人家的安装器。
SetupIconFile={#AppIcon}
; 我们的 exe 是常驻服务，Inno 的"检测占用程序"会把它当成用户没关的窗口。
; 占用问题自己在 PrepareToInstall 里处理（先 --uninstall --keep）。
CloseApplications=no
RestartApplications=no
SetupLogging=yes
AllowNoIcons=yes
; 版本资源显式写。两件事分清：
;
;   * "应用和功能"那张表读的是 AppVerName / DisplayVersion 这两个注册表值，
;     不读这里 —— 所以这里填错不会让卸载列表显示错版本。
;   * 这里填的是 exe 自己的属性页（右键 → 属性 → 详细信息）。不写会怎样：
;     实测一个只有 AppName/AppVersion 的最小 .iss，编出来的 FileVersion
;     整格是空的，ProductVersion 才有推导值。而这两格正是别人核对"你装的
;     到底是哪一版"的地方（一起发出去的还有便携版与 zip）。
VersionInfoVersion={#AppVersion}.0
VersionInfoProductVersion={#AppVersion}
VersionInfoProductTextVersion={#AppVersion}
VersionInfoTextVersion={#AppVersion}
VersionInfoCompany={#AppPublisher}
VersionInfoProductName={#AppName}
VersionInfoDescription={#AppName} 安装程序
VersionInfoOriginalFileName=cloud-stream-setup.exe
;
; 核对这几个值**别用 PowerShell 的 Format-List**：版本资源的字符串是按定长
; 补空格存的（Inno 有意如此，纯空格填充、没有 NUL），Format-List 遇到超过列宽
; 的值会折行，看起来就像尾巴上多了字符 —— 上一轮据此误判成"Inno 在字符串后
; 加 X"，还以为是加 VersionInfo* 之前的事。要核对就取属性本身
; （$v.FileVersion / $v.ProductName）或看字符编码：实测末尾是 0x20。

[Languages]
Name: "chinesesimp"; MessagesFile: "ChineseSimplified.isl"
Name: "english"; MessagesFile: "compiler:Default.isl"

[Messages]
; 欢迎页第一屏就回答"这玩意会对我做什么" —— 现在的控制台窗口是直接弹出，
; 用户不知道点了"安装"之后系统里会多出什么。
chinesesimp.WelcomeLabel2=这将把 %1 装到这台机器上。%n%n安装时会：%n  • 复制程序文件到您选定的目录%n  • 放行几个防火墙端口（TCP 8080 等）%n  • 注册一个每分钟检查一次的计划任务%n  • 启动服务，并等它应答%n%n整个过程不需要账户密码，也不会改动您的登录设置。
chinesesimp.SelectDirDesc=请选择安装位置。程序会装到该位置下的 cloud-stream 文件夹里。
chinesesimp.SelectDirLabel3=将安装到下面的位置（会自动创建 cloud-stream 子文件夹）：
chinesesimp.FinishedHeadingLabel=安装完成
chinesesimp.FinishedLabel=cloud-stream 已经装好并在运行。%n%n浏览器打开下面的地址就能看到画面。如果是第一次装，Windows 防火墙可能会问一次是否允许，选"允许"即可。

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"; Flags: unchecked

[Files]
; payload 就是运行根本身：2018 个文件，里面没有 stream-setting.exe（构建时刻意
; 排除，否则会出现"exe 里嵌着包含自己的包"）。控制台那一份在下一行补进来。
Source: "{#PayloadDir}\*"; DestDir: "{app}"; Flags: ignoreversion recursesubdirs createallsubdirs; Excludes: "resources\config\stream-config.toml"
Source: "{#PayloadDir}\resources\config\stream-config.toml"; DestDir: "{app}\resources\config"; Flags: ignoreversion onlyifdoesntexist
Source: "{#ConsoleExePath}"; DestDir: "{app}"; Flags: ignoreversion

[InstallDelete]
; 改名遗留（2026-11）：`cloud-setup.exe` 是 `stream-setting.exe` 之前的名字，
; 从老版本装机升级上来的机器上还留着这一份。
;
; 为什么要写出来：Inno 的升级只按**新清单覆盖**，它不比对旧清单，所以"旧版本
; 有、新版本没有"的文件会永远留在 {app} 里。留着的东西不是一份死文件 —— 它是
; 一个还能双击的旧工具箱，按钮是"拍快照 / 回滚 / 安装修复"，而那些能力这一版
; 已经删掉了。用户看到的会是"我升级了，可界面怎么还是旧的"。
;
; 只删这一个文件名：它是我们自己的产物，改名之后不可能再被写出来。
; 等确认没有机器还停在这条升级路径上，整段可以去掉。
Type: files; Name: "{app}\cloud-setup.exe"
; 老版本开始菜单里那一条叫"cloud-stream 控制台"，指向上面那个 exe。不删的话，
; 文件一删它就成了一条点了没反应的死快捷方式。{group} = {autoprograms}\cloud-stream
; （见 DefaultGroupName），旧 .iss 就是这么写的。
Type: files; Name: "{group}\{#AppName} 控制台.lnk"
; #16 起 stream-setting 工具箱被 agent 网页维护控制台（同端口 HTTP/HTTPS 的 /admin）取代：
; 旧版创建的开始菜单/桌面快捷方式升级后必须收走，避免继续把用户带回旧 GUI。
Type: files; Name: "{group}\{#AppName} 工具箱.lnk"
Type: files; Name: "{autodesktop}\{#AppName}.lnk"

; 2026-11 起这两个脚本没了，各自被一个命令取代（同一个理由：升级只覆盖新清单，
; 旧文件会一直留着）：
;   set-password.cmd          -> 配置表单里的"访问口令"一格（写 TOML 的 auth_token）
;   collect-launch-facts.cmd  -> stream-server.exe --diagnose（九节现场取证）
; 留着它们的后果不是"多两个文件"，而是**两个入口指向两个已经不存在的行为**：
; 一个去改 auth-token.txt，而那个文件现在的优先级低于配置 —— 改了不生效；
; 一个收集的是旧版的事实清单。
Type: files; Name: "{app}\set-password.cmd"
Type: files; Name: "{app}\collect-launch-facts.cmd"

[Dirs]
; 提权安装有个副作用：写进 {app} 的文件默认属主是管理员，普通用户改不了。
; 配置在 resources\config，日志/状态在 resources\logs 与 resources\state，都要能写。
; 显式列出运行期目录，避免空目录不随 [Files] 创建。
Name: "{app}"; Permissions: users-modify
Name: "{app}\resources"; Permissions: users-modify
Name: "{app}\resources\config"; Permissions: users-modify
Name: "{app}\resources\logs"; Permissions: users-modify
Name: "{app}\resources\state"; Permissions: users-modify
Name: "{app}\resources\state\backups"; Permissions: users-modify
Name: "{app}\resources\state\upgrade"; Permissions: users-modify
Name: "{app}\resources\state\scripts"; Permissions: users-modify
Name: "{app}\resources\diagnostics"; Permissions: users-modify
Name: "{app}\resources\game"; Permissions: users-modify
Name: "{app}\resources\game\minecraft"; Permissions: users-modify
Name: "{app}\resources\game\minecraft\clients"; Permissions: users-modify
Name: "{app}\resources\game\minecraft\instances"; Permissions: users-modify
Name: "{app}\resources\game\minecraft\runtime"; Permissions: users-modify
Name: "{app}\resources\game\minecraft\java"; Permissions: users-modify

[Icons]
; #16：维护入口统一为 cloud-session-agent 的网页控制台（/admin），
; 安装器不再暴露 stream-setting.exe 快捷方式，也不再安装后自动弹旧工具箱。
; stream-setting.exe 仅保留在运行根供卸载与内部 --service 命令调用。
Name: "{group}\卸载 {#AppName}"; Filename: "{uninstallexe}"

[Run]
; 安装完成后不自动打开旧工具箱；管理员从 ERP「网页维护」或 agent /admin 进入。

; 这里**没有 [UninstallRun]**：卸载那五步改由下面的 CurUninstallStepChanged
; 逐条调用（见 [Code]）。写在 .iss 里而不是一个外部命令行，是为了让每条都能
; 进日志、都能在卸载页上报一句；也因为 [UninstallRun] 只能给"一条命令"，
; 而"回收系统集成"本来就是五件不相干的事。

[UninstallDelete]
; 运行时生成的东西不在安装清单里，Inno 卸载时不会碰它们。
; 新版布局下运行期内容全部在 resources 的子目录中，卸载时整体清掉。
Type: filesandordirs; Name: "{app}\resources\logs"
Type: filesandordirs; Name: "{app}\resources\state"
Type: filesandordirs; Name: "{app}\resources\diagnostics"
Type: filesandordirs; Name: "{app}\resources\game"
Type: filesandordirs; Name: "{app}\resources\web"
Type: filesandordirs; Name: "{app}\resources\agent"
; 安装目录本身也要收掉。`dirifempty` 而不是 `filesandordirs`：装到别人
; 已有的目录里时（比如用户选了 D:\Tools），里面可能有他自己的东西，只删空目录。
; 只靠 Inno 自己的记录不够 —— 目录在安装之前就存在时，它不认为是自己建的。
Type: dirifempty; Name: "{app}"

[Code]
const
  ConsoleName = '{#ConsoleExe}';

/// 跑一条控制台命令并等它返回。
///
/// Filename 从 {app} 取而不是用相对路径：卸载阶段当前目录可能是 System32。
function RunConsole(const Params: String; var Code: Integer): Boolean;
var
  Exe: String;
begin
  Exe := ExpandConstant('{app}\' + ConsoleName);
  Result := FileExists(Exe) and
            Exec(Exe, Params, ExpandConstant('{app}'), SW_HIDE, ewWaitUntilTerminated, Code);
end;

/// 复制文件之前，先把可能还在跑的旧实例收走。
///
/// 不做的直接后果：升级时 stream-server.exe 正被计划任务跑着，Inno 复制到
/// 一半失败 —— 目录里留下新旧混杂的一堆文件，比"装失败"难查得多。
///
/// 失败就中止（返回非空字符串）：硬装下去只会得到更乱的状态。
function HasLegacyLayout(const Dir: String): Boolean;
begin
  Result := (not DirExists(Dir + '\resources')) and
            (FileExists(Dir + '\stream-server.exe') or
             DirExists(Dir + '\selkies-web') or DirExists(Dir + '\games') or
             DirExists(Dir + '\logs') or DirExists(Dir + '\state') or
             DirExists(Dir + '\tools\agent') or
             FileExists(Dir + '\stream-config.toml') or
             FileExists(Dir + '\cert.pem') or FileExists(Dir + '\key.pem'));
end;

function PrepareToInstall(var NeedsRestart: Boolean): String;
var
  Code: Integer;
  OldDir: String;
begin
  Result := '';

  if HasLegacyLayout(ExpandConstant('{app}')) then
  begin
    Result := '检测到旧版 cloud-stream 目录布局。当前版本使用 resources\ 资源目录且不支持旧安装迁移，请先卸载旧版本，再重新安装。';
    Log('旧布局目录，拒绝覆盖安装：' + ExpandConstant('{app}'));
    Exit;
  end;

  if HasLegacyLayout(ExpandConstant('{localappdata}\cloud-stream')) then
  begin
    Result := '检测到旧版 cloud-stream 目录布局（' + ExpandConstant('{localappdata}\cloud-stream') + '）。请先卸载旧版本，再重新安装。';
    Log('旧布局目录：' + ExpandConstant('{localappdata}\cloud-stream'));
    Exit;
  end;

  // 全新安装：目标目录里没有控制台，就没有什么要收的。
  //
  // **认两个名字**。`cloud-setup.exe` 是 2026-11 改名之前的那一份，而"改名"
  // 恰恰是最容易把升级路径弄断的地方：只看新名字，从老版本升级上来的机器会被
  // 判成"全新安装"，于是下面这段停机被整个跳过 —— 旧版本的服务还跑着，
  // Inno 复制 stream-server.exe 时撞上文件占用，装到一半失败。删掉 InstallDelete
  // 那段也不会恢复这个判断：两件事各管一头，都必须在。
  if not (FileExists(ExpandConstant('{app}\' + ConsoleName)) or
          FileExists(ExpandConstant('{app}\cloud-setup.exe'))) then
    Exit;

  // 升级：先把服务停掉，让 Inno 能覆盖 stream-server.exe。
  //
  // 这里**刻意不调** stream-setting.exe --uninstall。目标目录里那一份可能是
  // 旧版本，而旧版本的参数表里没有 --quiet —— 它会把不认识的开关忽略掉，
  // 然后按老规矩弹一个"卸载完成"框。向导背后（尤其静默安装）没有人去点
  // 那个确定，安装就永远停在这一步。**"用被升级的旧程序来完成升级"这件事
  // 本身就不成立**：它的行为是它那个版本的行为。
  //
  // 自己做停机只要两条命令，而且都是幂等的：防火墙规则由 --finish 里的
  // open_inbound 先删后建，任务由 /Create /F 覆盖，所以这里不必清规则。
  Log('停掉可能在跑的旧实例');
  Exec(ExpandConstant('{sys}\schtasks.exe'), '/End /TN {#TaskName}', '', SW_HIDE,
       ewWaitUntilTerminated, Code);
  // agent 同样要停：它开着 8090、锁着 tools\agent\cloud-session-agent.exe。
  // 升级时文件被占用的表现和“装到一半失败”一样，但根因是另一条任务。
  Exec(ExpandConstant('{sys}\schtasks.exe'), '/End /TN {#TaskAgentName}', '', SW_HIDE,
       ewWaitUntilTerminated, Code);
  // `taskkill` 找不到进程时退出码是 128，那是最常见的情况（本来就没跑），
  // 所以只看"起不起得来"，不看退出码。
  Exec(ExpandConstant('{sys}\taskkill.exe'), '/F /IM cloud-session-agent.exe', '', SW_HIDE,
       ewWaitUntilTerminated, Code);
  if not Exec(ExpandConstant('{sys}\taskkill.exe'), '/F /IM {#AppExeName}', '', SW_HIDE,
              ewWaitUntilTerminated, Code) then
  begin
    Result := '停不掉正在运行的 {#AppExeName}。' + #13#10 + #13#10 +
              '先在任务管理器里结束它，再回来装。';
    Exit;
  end;
  // 给文件句柄一点时间真正释放。taskkill 返回时进程通常已经退出，但
  // 最后一两个句柄可能还挂在系统里。
  Sleep(600);
end;

/// 文件铺完之后，让 stream-setting.exe 去做它那四步。
procedure CurStepChanged(CurStep: TSetupStep);
var
  Code: Integer;
begin
  if CurStep <> ssPostInstall then
    Exit;

  Log('文件已就位，开始系统集成（防火墙 / 计划任务 / 启动）');
  if not RunConsole('--finish --quiet --dir "' + ExpandConstant('{app}') + '"', Code) then
  begin
    Log('--finish 起不来');
    if not WizardSilent then
      MsgBox('文件都装好了，但"注册计划任务、放行端口、启动服务"这一步没能执行。' + #13#10 + #13#10 +
             '原因：' + ExpandConstant('{app}\' + ConsoleName) + ' 起不来。' + #13#10 +
             '到那个目录里双击它，看"程序信息"里怎么说；修的话重跑一次本安装器即可。', mbError, MB_OK);
    Exit;
  end;
  if Code <> 0 then
  begin
    Log(Format('--finish 退出码 %d', [Code]));
    if not WizardSilent then
      MsgBox('文件已经装好，但服务没起来（退出码 ' + IntToStr(Code) + '）。' + #13#10 + #13#10 +
             '最常见的原因是这台机器缺 VC++ 运行库（vcruntime140.dll），' + #13#10 +
             '那会让 stream-server.exe 在写第一条日志之前就退出。' + #13#10 + #13#10 +
             '细节在 %ProgramData%\cloud-stream\last-install.txt，' + #13#10 +
             '补装一次运行库后，重跑一次本安装器即可（它会覆盖安装并重新做系统集成）。', mbError, MB_OK);
    Exit;
  end;

  Log('系统集成完成');
end;

// ---------------------------------------------------------------------------
// 卸载：五步系统集成回收
// ---------------------------------------------------------------------------
//
// 每一条都是 `stream-setting.exe --uninstall-step <名字>`，跑完就退。顺序不能
// 换：先收看门狗（否则它每分钟把服务拉起来）、再杀进程，之后才是设备/规则/
// 身份 —— 最后两项读的就是正在被删的那棵树，必须在 Inno 动手之前。
//
// 失败不中止：删文件比"还回录音设备"重要，而且 Inno 走到这一步时，用户点的
// 是"卸载"，不是"修好它"。每条都进 Setup 日志（/LOG 里能查到退出码）。

/// 跑一步并把结论写进日志 / 卸载页。
///
/// `Caption` 是给人看的（"注销看门狗任务…"）。进度页上那句只是"更好看的等待"，
/// 真正的记录在日志里 —— 所以取不到进度页（静默卸载）时不必做任何补救。
procedure RunStep(const Step, Caption: String);
var
  Exe: String;
  Code: Integer;
begin
  Exe := ExpandConstant('{app}\' + ConsoleName);
  if not FileExists(Exe) then
  begin
    // 文件被手工删过：这一步做不了，但 Inno 自己的删除照样能收尾。说清楚，
    // 别让日志里只剩一片空白。
    Log('缺少 ' + Exe + '，跳过 ' + Step + '（任务/规则可能需要手工清）');
    Exit;
  end;
  if UninstallProgressForm <> nil then
    UninstallProgressForm.StatusLabel.Caption := Caption + '…';
  if not Exec(Exe, '--uninstall-step ' + Step + ' --quiet --dir "' + ExpandConstant('{app}') + '"',
              ExpandConstant('{app}'), SW_HIDE, ewWaitUntilTerminated, Code) then
    Log('起不来：' + Step)
  else
    Log(Format('卸载步骤 %s 退出码 %d', [Step, Code]));
end;

procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
begin
  if CurUninstallStep <> usUninstall then
    Exit;
  // usUninstall 是"文件还没被删"的那一刻 —— 五个步骤都要在这一刻做。
  Log('开始回收系统集成（看门狗 / 进程 / 录音设备 / 防火墙 / 身份）');
  RunStep('task', '注销看门狗任务');
  RunStep('procs', '停止服务进程');
  RunStep('mic', '还回默认录音设备');
  RunStep('firewall', '删除防火墙规则');
  RunStep('identity', '备份机器身份');
  Log('系统集成回收完成，接下来由 Inno 删文件');
end;
