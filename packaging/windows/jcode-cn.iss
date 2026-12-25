; ============================================================================
; oiioWindows 轻量安装向导（Inno Setup 6）
;
; 设计约束：
;   - 每用户免管理员安装到 {localappdata}\Programs\Jcode，目录用户可写，
;     100% 兼容内置 jcode-desktop-updater 原地热更新。
;   - 复制绿色包 5 个官方核心文件；传入 /DWeixinBridgeExe 时另加可选
;     jcode-weixin-bridge.exe（微信 iLink 桥接程序，默认禁用时零运行时开销）。
;     绿色 zip 仍严格保持官方 5 文件，不含微信桥。
;   - 固定 AppId，新版覆盖升级自动识别旧版，不会重复安装两份。
;   - 可通过 iscc /D 传参：
;       /DAppVersion=0.8.2
;       /DNumericVersion=0.8.2.0
;       /DSourceDir=<staging 目录>
;       /DOutputDir=<产物输出目录>
;       /DOutputBaseFilename=oiio-0.8.2-windows-x86_64-cn-setup
;       /DWeixinBridgeExe=<jcode-weixin-bridge.exe 完整路径，可选>
; ============================================================================

#ifndef AppVersion
  #define AppVersion "0.8.2"
#endif
#ifndef NumericVersion
  #define NumericVersion "0.8.2.0"
#endif
#ifndef SourceDir
  #define SourceDir "..\..\dist\windows-cn\oiio-" + AppVersion + "-windows-x86_64"
#endif
#ifndef OutputDir
  #define OutputDir "..\..\dist\windows-cn"
#endif
#ifndef OutputBaseFilename
  #define OutputBaseFilename "oiio-" + AppVersion + "-windows-x86_64-cn-setup"
#endif

; 本机或 CI 的 Inno Setup 语言目录存在简体中文语言包时直接引用；
; 不存在时退回内置英文默认语言，并由下方 [Messages]/[CustomMessages] 覆盖简体中文文案。
#if FileExists(CompilerPath + "\Languages\ChineseSimplified.isl")
  #define HasChineseIsl 1
#else
  #define HasChineseIsl 0
#endif

[Setup]
; 固定稳定 GUID。Inno Setup 中 "{{" 转义为字面量 "{"，因此实际 AppId 为
; {8F6D5A7E-4B1C-4E93-9B2D-7C8A4E6F1D09}；末尾不能再写第二个 "}"。
AppId={{8F6D5A7E-4B1C-4E93-9B2D-7C8A4E6F1D09}
AppName=oiio
AppVersion={#AppVersion}
AppVerName=oiio{#AppVersion}
AppPublisher=oiio
AppPublisherURL=https://github.com/esseener/jcode-desktop
AppSupportURL=https://github.com/esseener/jcode-desktop/issues
AppUpdatesURL=https://github.com/esseener/jcode-desktop/releases
VersionInfoVersion={#NumericVersion}
VersionInfoDescription=oiio安装程序
VersionInfoProductName=oiio
DefaultDirName={localappdata}\Programs\oiio
DefaultGroupName=oiio
DisableProgramGroupPage=yes
PrivilegesRequired=lowest
PrivilegesRequiredOverridesAllowed=dialog
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
Compression=lzma2/ultra64
SolidCompression=yes
LZMANumBlockThreads=4
SetupIconFile=jcode.ico
UninstallDisplayIcon={app}\OiiO.exe
CloseApplications=no
RestartApplications=no
; *.exe 覆盖 jcode-desktop.exe、jcode.exe、jcode-harness-api-bridge.exe
; 以及可选的 jcode-weixin-bridge.exe，升级/卸载时自动关闭占用进程。
CloseApplicationsFilter=*.exe
OutputDir={#OutputDir}
OutputBaseFilename={#OutputBaseFilename}
WizardStyle=modern
UsePreviousAppDir=no
UsePreviousTasks=yes
; 让 Inno Setup 在安装/覆盖升级结束时调用 SHChangeNotify(SHCNE_ASSOCCHANGED)，
; 通知 Windows Explorer 立即刷新桌面与开始菜单快捷方式图标缓存。
ChangesAssociations=yes
ChangesEnvironment=no

[Languages]
#if HasChineseIsl
Name: "chinesesimplified"; MessagesFile: "compiler:Languages\ChineseSimplified.isl"
#else
Name: "english"; MessagesFile: "compiler:Default.isl"
#endif

[CustomMessages]
CreateDesktopIcon=创建桌面快捷方式(&D)
AdditionalIcons=附加快捷方式：
LaunchProgram=立即启动 oiio
UninstallDisplayName=OiiO

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"; Flags: checkedonce

[Files]
Source: "{#SourceDir}\OiiO.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#SourceDir}\jcode.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#SourceDir}\jcode-harness-api-bridge.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#SourceDir}\OiiO.exe.manifest"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#SourceDir}\OiiO.png"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#SourceDir}\kernel-manifest.json"; DestDir: "{app}"; Flags: ignoreversion
; 可选的微信 iLink 桥接程序：按需在设置中启用，未启用时零运行时开销。
; 未传入 /DWeixinBridgeExe 时自动跳过，.iss 仍可独立编译。
#ifdef WeixinBridgeExe
Source: "{#WeixinBridgeExe}"; DestDir: "{app}"; DestName: "jcode-weixin-bridge.exe"; Flags: ignoreversion
#endif

[InstallDelete]
Type: files; Name: "{autoprograms}\Jcode*.lnk"
Type: files; Name: "{autoprograms}\oiio*.lnk"
Type: files; Name: "{autodesktop}\Jcode*.lnk"
Type: files; Name: "{autodesktop}\oiio*.lnk"

[Icons]
Name: "{autoprograms}\OiiO"; Filename: "{app}\OiiO.exe"; IconFilename: "{app}\OiiO.exe"; IconIndex: 0
Name: "{autodesktop}\OiiO"; Filename: "{app}\OiiO.exe"; IconFilename: "{app}\OiiO.exe"; IconIndex: 0; Tasks: desktopicon

[Run]
Filename: "{app}\OiiO.exe"; Description: "{cm:LaunchProgram}"; Flags: nowait postinstall skipifsilent

[Messages]
; 这些中文文案在两种语言路径下都生效：
; 有 ChineseSimplified.isl 时覆盖为统一措辞；没有时把默认英文界面替换为中文。
SetupAppTitle=安装
SetupWindowTitle=%1 安装程序
UninstallAppTitle=卸载
UninstallAppFullTitle=%1 卸载程序
InformationTitle=提示
ConfirmTitle=确认
ErrorTitle=错误
ButtonBack=< 上一步(&B)
ButtonNext=下一步(&N) >
ButtonInstall=安装(&I)
ButtonOK=确定
ButtonCancel=取消
ButtonYes=是(&Y)
ButtonNo=否(&N)
ButtonFinish=完成(&F)
ButtonBrowse=浏览(&B)...
ButtonNewFolder=新建文件夹(&M)
ClickNext=单击“下一步”继续，或单击“取消”退出安装。
WelcomeLabel1=欢迎使用 [name] 安装向导
WelcomeLabel2=本向导将在您的电脑上安装 [name/ver]。%n%n建议在继续之前关闭其他正在运行的程序。
WizardSelectDir=选择安装位置
SelectDirDesc=将 [name] 安装到哪里？
SelectDirLabel3=安装程序将把 [name] 安装到以下文件夹。
SelectDirBrowseLabel=单击“下一步”继续；如需选择其他文件夹，请单击“浏览”。
DiskSpaceGBLabel=至少需要 [gb] GB 的可用磁盘空间。
DiskSpaceMBLabel=至少需要 [mb] MB 的可用磁盘空间。
WizardSelectTasks=选择附加任务
SelectTasksDesc=需要执行哪些附加任务？
SelectTasksLabel2=选择安装 [name] 时要执行的附加任务，然后单击“下一步”。
WizardReady=准备安装
ReadyLabel1=安装程序已准备好，即将在您的电脑上安装 [name]。
ReadyLabel2a=单击“安装”继续，或单击“上一步”查看或更改设置。
ReadyLabel2b=单击“安装”继续。
ReadyMemoDir=安装位置：
ReadyMemoGroup=开始菜单文件夹：
ReadyMemoTasks=附加任务：
ReadyMemoType=安装类型：
ReadyMemoComponents=已选组件：
WizardInstalling=正在安装
InstallingLabel=正在安装 [name]，请稍候。
FinishedHeadingLabel=[name] 安装完成
FinishedLabelNoIcons=[name] 已成功安装到您的电脑。
FinishedLabel=[name] 已成功安装到您的电脑，可通过已创建的快捷方式启动。
ClickFinish=单击“完成”退出安装程序。
FinishedRestartLabel=要完成 [name] 的安装，必须重新启动电脑。是否立即重启？
FinishedRestartMessage=要完成 [name] 的安装，必须重新启动电脑。%n%n是否立即重启？
YesRadio=是，立即重启电脑(&Y)
NoRadio=否，稍后手动重启(&N)
RunEntryExec=运行 %1
ApplicationsFound=以下程序正在使用安装程序需要更新的文件。建议允许安装程序自动关闭这些程序。
CloseApplications=自动关闭这些程序(&A)
DontCloseApplications=不关闭这些程序(&D)
SetupAppRunningError=安装程序检测到 %1 正在运行。%n%n请立即关闭所有正在运行的实例，然后单击“确定”继续，或单击“取消”退出。
UninstallAppRunningError=卸载程序检测到 %1 正在运行。%n%n请立即关闭所有正在运行的实例，然后单击“确定”继续，或单击“取消”退出。
ExitSetupTitle=退出安装
ExitSetupMessage=安装尚未完成。如果现在退出，程序将不会被安装。%n%n您可以在稍后重新运行安装程序以完成安装。%n%n确定退出安装吗？
ConfirmUninstall=确定要完全卸载 %1 及其所有组件吗？
WizardUninstalling=卸载状态
UninstallStatusLabel=正在从您的电脑中卸载 %1，请稍候。
UninstalledAll=%1 已从您的电脑中成功卸载。
UninstalledMost=%1 卸载完成。%n%n部分内容无法自动删除，您可以手动删除。
UninstalledAndNeedsRestart=要完成 %1 的卸载，必须重新启动电脑。%n%n是否立即重启？
StatusExtractFiles=正在解压文件...
StatusCreateIcons=正在创建快捷方式...
StatusSavingUninstall=正在保存卸载信息...
StatusRunProgram=正在完成安装...
StatusRollback=正在回滚更改...
ConfirmDeleteSharedFileTitle=删除共享文件？


[UninstallRun]
Filename: "{sys}\taskkill.exe"; Parameters: "/F /IM OiiO.exe"; Flags: runhidden; RunOnceId: "kill-oiio-exe"
Filename: "{sys}\taskkill.exe"; Parameters: "/F /IM jcode-desktop.exe"; Flags: runhidden; RunOnceId: "kill-desktop"
Filename: "{sys}\taskkill.exe"; Parameters: "/F /IM oiio-desktop.exe"; Flags: runhidden; RunOnceId: "kill-oiio-desktop"
Filename: "{sys}\taskkill.exe"; Parameters: "/F /IM jcode.exe"; Flags: runhidden; RunOnceId: "kill-engine"
Filename: "{sys}\taskkill.exe"; Parameters: "/F /IM jcode-harness-api-bridge.exe"; Flags: runhidden; RunOnceId: "kill-bridge"
Filename: "{sys}\taskkill.exe"; Parameters: "/F /IM jcode-weixin-bridge.exe"; Flags: runhidden; RunOnceId: "kill-weixin"

[Code]
function PrepareToInstall(var NeedsRestart: Boolean): String;
var
  ResultCode: Integer;
  I: Integer;
begin
  NeedsRestart := False;
  WizardForm.StatusLabel.Caption := '正在关闭旧的 oiio / JCode 进程...';
  for I := 1 to 3 do
  begin
    // 不使用 /T：从 OiiO 聊天窗口点击安装链接时，安装程序本身位于 OiiO.exe 子进程树下，
    // 带 /T 会把安装程序自己和用户打开的外部程序一并强杀。
    Exec(ExpandConstant('{sys}\taskkill.exe'), '/F /IM OiiO.exe', '', SW_HIDE, ewWaitUntilTerminated, ResultCode);
    Exec(ExpandConstant('{sys}\taskkill.exe'), '/F /IM jcode-desktop.exe', '', SW_HIDE, ewWaitUntilTerminated, ResultCode);
    Exec(ExpandConstant('{sys}\taskkill.exe'), '/F /IM oiio-desktop.exe', '', SW_HIDE, ewWaitUntilTerminated, ResultCode);
    Exec(ExpandConstant('{sys}\taskkill.exe'), '/F /IM jcode.exe', '', SW_HIDE, ewWaitUntilTerminated, ResultCode);
    Exec(ExpandConstant('{sys}\taskkill.exe'), '/F /IM jcode-harness-api-bridge.exe', '', SW_HIDE, ewWaitUntilTerminated, ResultCode);
    Exec(ExpandConstant('{sys}\taskkill.exe'), '/F /IM jcode-weixin-bridge.exe', '', SW_HIDE, ewWaitUntilTerminated, ResultCode);
    Sleep(400);
  end;
  Result := '';
end;

procedure CurStepChanged(CurStep: TSetupStep);
var
  LegacyDir: String;
  Ignored: Boolean;
begin
  if CurStep = ssPostInstall then
  begin
    LegacyDir := ExpandConstant('{localappdata}\Programs\Jcode');
    if CompareText(LegacyDir, ExpandConstant('{app}')) <> 0 then
      Ignored := DelTree(LegacyDir, True, True, True);
  end;
end;
