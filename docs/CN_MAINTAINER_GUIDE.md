# OiiO 桌面端（中文轻量发行版）维护者手册

面向维护者（头总）的一页式操作手册：同步上游、补词条、本地打包、自动发版与同事端自动更新。

## 1. 仓库结构与关键文件

发行版由两个并列仓库组成，推荐位于纯英文无空格路径（如 `D:\OiiO\02-code\`），目录约定如下：

- `oiio/`：OiiO 桌面端仓库（本仓，GitHub `esseener/oiio`），分支 `cn-main`。（内部 Cargo crate 仍保持 `jcode-desktop-*` 以最小化上游合并冲突）
- `../jcode/`：Jcode 引擎兄弟仓（GitHub `esseener/jcode`，分支 `cn-main`），与 `oiio/` 同级放置以满足 `../../../jcode/crates/*` 与 `../jcode` 相对依赖，提供 `jcode.exe` 与 `jcode-harness-api-bridge.exe`。

| 路径 | 作用 |
| --- | --- |
| `src/host/startup_policy.rs` | 桌面端启动入口强制注入 `JCODE_NO_TELEMETRY=1` 与 `DO_NOT_TRACK=1`（除非显式设置 `JCODE_CN_ALLOW_TELEMETRY=1`） |
| `../jcode/crates/jcode-telemetry-core/src/lib.rs` | 引擎侧默认禁用遥测（双保险，即使独立运行 `jcode.exe` 也不会外发遥测） |
| `crates/jcode-desktop-i18n/` | 中文词典与 `tr()` 运行时：`Locale`、`JCODE_DESKTOP_LANG`、`dict_core.rs` / `dict_workspace.rs` / `dict_panel.rs` / `dict_account.rs` |
| `crates/jcode-desktop-ui-core/src/config.rs` | `[desktop.appearance] language` 读取与归一化 |
| `crates/jcode-desktop-updater/src/release.rs` | 双通道自动更新链路：`desktop-latest/latest.json`（OiiO 整包）与 `desktop-latest/jcode-latest.json`（Jcode 独立内核） |
| `packaging/windows/jcode-cn.iss` | Inno Setup 6 中文轻量安装向导（每用户免管理员、安装到 `%LOCALAPPDATA%\Programs\oiio`） |
| `packaging/windows/jcode.ico` | OiiO 安装向导与程序图标（含 16/24/32/48/64/128/256 多尺寸） |
| `packaging/windows/jcode-desktop.exe.manifest` | 随绿色包分发并重命名为 `OiiO.exe.manifest` 的清单文件 |
| `scripts/cn-sync-upstream.ps1` | 一键同步官方上游 `1jehuang/jcode-desktop` 与 `1jehuang/jcode` |
| `scripts/cn-check-i18n.py` | 词典自检：UTF-8 字节序排序、重复 key、空译文、`tr()` 覆盖扫描 |
| `scripts/package-windows-cn.ps1` | 本地一键构建并产出 OiiO 绿色包、中文安装包、Jcode 独立内核包与校验清单 |
| `crates/jcode-weixin-bridge/` | 可选独立 Rust 微信 iLink 桥接程序（`jcode-weixin-bridge.exe`），仅随中文安装包分发，不进入绿色 zip |
| `.github/workflows/cn-windows-release.yml` | 推送 `desktop-v*` 标签自动发版 |
| `.github/workflows/cn-upstream-watch.yml` | 每日检查上游新版本并创建/更新追踪 Issue |

### 发行产物命名（严格固定）

输出目录默认 `dist/windows-cn/`（本地打包可指定 `-OutDir` 输出到工作区 `01-安装包`），核心产物名称不可改动：

1. `oiio-<Version>-windows-x86_64.zip`：绿色包，zip 内单一顶层目录同为 `oiio-<Version>-windows-x86_64`，仅含 5 个文件：`OiiO.exe`、`jcode.exe`、`jcode-harness-api-bridge.exe`、`OiiO.exe.manifest`、`OiiO.png`（及内核元信息 `kernel-manifest.json`）。
2. `oiio-<Version>-windows-x86_64-cn-setup.exe`：OiiO 中文轻量安装向导（额外附带可选 `jcode-weixin-bridge.exe`）。
3. `jcode-kernel-windows-x86_64-<Version>.zip`：Jcode 独立内核更新包（`jcode.exe`、`jcode-harness-api-bridge.exe`、`kernel-manifest.json`）。
4. `SHA256SUMS-windows`、`latest.json`、`jcode-latest.json`、`kernel-manifest.json`、`build-provenance.json`：校验与双通道更新元数据。

## 2. 一次性配置上游远程

两个仓库都需要配置 `upstream` 远程，否则同步脚本会直接报错退出：

```powershell
git -C oiio remote add upstream https://github.com/1jehuang/jcode-desktop.git
git -C jcode remote add upstream https://github.com/1jehuang/jcode.git
```

## 3. 一键同步官方上游

同步要求两个仓库工作区都干净（`git status --porcelain` 为空）。

```powershell
# 预演：只拉取 upstream 并显示版本、新增提交数、UI/i18n 相关改动，不改工作区
pwsh scripts/cn-sync-upstream.ps1

# 实际合并：快进本地 main/master，切到 cn-main 合入 upstream/main，并自动运行 i18n 检查
pwsh scripts/cn-sync-upstream.ps1 -Apply
```

执行细节：

- `oiio`（桌面仓）：快进本地 `main` 到 `upstream/main`，当前检出分支不是 `cn-main` 时先切到 `cn-main`，再 `git merge --no-edit upstream/main`。
- `jcode`：快进本地 `master` 到 `upstream/master`；若存在本地 `cn-main` 分支则同步切到 `cn-main` 并执行 `git merge --no-edit upstream/master`（保留默认禁遥测补丁）。
- 发生冲突时脚本打印冲突文件清单并退出码 1，按提示手工解决：
  1. 搜索 `<<<<<<<` / `=======` / `>>>>>>>`。
  2. 词典文件冲突：保留全部中文译文后运行 `python scripts/cn-check-i18n.py --fix-sort`。
  3. UI 冲突：保留中文 `tr("...")` 调用，把上游新增英文文案补进词典。
  4. `git add <文件>` 后 `git commit --no-edit`；放弃合并用 `git merge --abort`。
- 合并成功后自动运行词典检查；检查不通过时补齐词条直至退出码为 0。

## 4. 补齐汉化词条与自检

UI 文案以英文原串为 key，用 `tr("English key")` 或 `tr_str` 引用；中文译文写入 `crates/jcode-desktop-i18n/src/dict_*.rs`，格式为 `("English key", "中文译文"),`。

词典表必须严格按 Rust `&str` 的 **UTF-8 字节序**升序排列（运行时用 `binary_search_by_key` 查找）。英文 key 允许包含 `…`、`’`、`—` 等 Unicode 标点，检查器只做 UTF-8 字节比较，不会误报非法字符。

```powershell
# 全量检查：排序、重复 key、空译文、tr("...") 覆盖；有任意一类问题返回退出码 1
python scripts/cn-check-i18n.py

# 自动按 UTF-8 字节序重排所有乱序词典表（原地修改 dict_*.rs）
python scripts/cn-check-i18n.py --fix-sort

# 列出已不被任何 tr("...") 引用的词条
python scripts/cn-check-i18n.py --unused

# 查看全部参数
python scripts/cn-check-i18n.py --help
```

新增词条的标准流程：

1. 运行 `python scripts/cn-check-i18n.py`，从 `[4/4]` 输出中抄下缺失的英文 key。
2. 在对应 `dict_*.rs` 中补入中文译文。
3. 运行 `python scripts/cn-check-i18n.py --fix-sort` 重排。
4. 再运行一次 `python scripts/cn-check-i18n.py` 确认退出码为 0。

## 5. 本地一键封装双产物

前置条件：Rust 工具链（MSVC 目标 `x86_64-pc-windows-msvc`）、Python 3、`ISCC.exe`（Inno Setup 6）。脚本自动将 `CARGO_BUILD_RUSTC_WRAPPER` 置空并注入 `JCODE_DESKTOP_VERSION`。

```powershell
# 标准构建：编译桌面端与引擎三件套，产出全部四个产物到 dist/windows-cn
pwsh scripts/package-windows-cn.ps1

# 复用已有绿色包或引擎包中的 jcode.exe 与 jcode-harness-api-bridge.exe，只编译桌面端
pwsh scripts/package-windows-cn.ps1 -ReuseEngineZip ..\oiio-0.8.3-cn.29-windows-x86_64.zip -AllowReuseEngineZip:$true

# 仅重打安装包（不编译、跳过已有的桌面端产物检查会失败，需保留 target 产物）
pwsh scripts/package-windows-cn.ps1 -SkipDesktopBuild

# 跳过安装包，只出绿色包 + SHA256SUMS-windows + latest.json
pwsh scripts/package-windows-cn.ps1 -SkipInstaller
```

可选参数：`-Version <版本>`（默认读取 `Cargo.toml`）、`-JcodeRepo <引擎仓路径>`（默认 `../jcode`）、`-OutDir <输出目录>`（默认 `dist/windows-cn`）。

打包流程内置保护：

- staging 目录严格校验恰好 5 个文件，多一个或少一个都会失败。
- 绿色包生成后调用 `python scripts/verify-release-package.py --target x86_64-pc-windows-msvc <zip>` 校验 PE 架构与文件完整性。
- 安装包由 `ISCC.exe` 传入 `/DAppVersion`、`/DNumericVersion`、`/DSourceDir`、`/DOutputDir`、`/DOutputBaseFilename` 编译；安装向导默认安装到 `{localappdata}\Programs\oiio`，`PrivilegesRequired=lowest`，目录用户可写，支持原地热更新。
- `jcode-weixin-bridge.exe` 存在时脚本额外传入 `/DWeixinBridgeExe=<路径>`，安装向导将其装到 `{app}\jcode-weixin-bridge.exe`；`-SkipDesktopBuild` 下缺少该文件会告警并继续，`.iss` 也支持无该定义独立编译。

### 可选微信桥（`jcode-weixin-bridge.exe`）

- 源码位于 `crates/jcode-weixin-bridge`，是独立的可选 Rust iLink 桥接程序，构建产物为 `jcode-weixin-bridge.exe`。
- 仅随 Windows 中文安装包分发（`CloseApplicationsFilter=*.exe` 覆盖其升级/卸载关闭），**不进入绿色 zip**，以保证 `verify-release-package.py` 与 `jcode-desktop-updater` 兼容。
- 运行状态隔离在 `%USERPROFILE%\.oiio\weixin-bridge\`，与 Pi / Hermes 桥互不共享。
- 默认采用单所有者白名单（single-owner allowlist），在设置中启用前零运行时开销。

## 6. GitHub Actions 自动发版与同事自动更新原理

### 自动发版（`.github/workflows/cn-windows-release.yml`）

- 触发：推送 `desktop-v*` 标签，或在 Actions 页面手动 `workflow_dispatch`（可填 `version` 与 `jcode_ref`）。
- 运行器：`windows-latest`，检出 `esseener/oiio` 与兄弟仓 `esseener/jcode`（按工作流内锁定提交构建）。
- 构建环境：`CARGO_BUILD_RUSTC_WRAPPER=""`、`Swatinem/rust-cache` 缓存两个仓库 target、复用或经 Chocolatey 安装 Inno Setup 6。
- 步骤：运行 `python scripts/cn-check-i18n.py` 自检 → 运行 `scripts/package-windows-cn.ps1` 产出完整产物 → 创建或更新 `desktop-v<Version>` Release 并上传全部产物 → 创建或更新 `desktop-latest` Release 上传/覆盖 `latest.json` 与 `jcode-latest.json`。

发版操作：

```powershell
# 1. 确认版本号与 Cargo.toml 一致
# 2. 打标签并推送（在 cn-main 完成同步与自检后）
git tag desktop-v0.8.2
git push origin cn-main
git push origin desktop-v0.8.2
```

仓库需在 Settings → Actions → General 将 Workflow permissions 设为 Read and write，工作流的 `permissions: contents: write` 才能创建 Release 与上传资产。

### 同事端自动更新闭环

内置更新器（`crates/jcode-desktop-updater/src/release.rs`）的默认发布根地址为：

`https://github.com/esseener/oiio/releases/download`

更新流程：

1. 请求 `<根地址>/desktop-latest/latest.json`，解析 `tag_name`，必须是规范格式 `desktop-v<semver>`。
2. 用 semver 比较本地版本与最新版本，仅当最新版本更高时继续。
3. 请求 `<根地址>/desktop-v<Version>/SHA256SUMS-windows` 与 `oiio-<Version>-windows-x86_64.zip`。
4. 校验 SHA-256 后解压到临时目录，启动新 `OiiO.exe` 确认版本号，再由该进程替换安装目录中的旧文件（用户目录可写，无需管理员权限）。

因此 `desktop-v<Version>` 必须同时携带绿色 zip、内核 zip 与 `SHA256SUMS-windows`，而 `desktop-latest` 更新 `latest.json` 与 `jcode-latest.json` 即可让全部同事端发现新版本。

## 7. 上游版本追踪（`.github/workflows/cn-upstream-watch.yml`）

- 触发：每日 UTC `0 2 * * *`（北京时间 10:00）定时运行，也支持手动 `workflow_dispatch`。
- 逻辑：调用 GitHub API 读取 `1jehuang/jcode-desktop` 的非 draft Release tag，选取最高 semver，与本仓 `Cargo.toml` 版本比较。
- 结果：仅当上游更新时，在 `upstream-sync` 标签下查找标题已含该 tag 的 open Issue（防重复创建）；已存在则在原 Issue 下评论提醒，不存在则新建 Issue，正文附同步命令、自检步骤与验收清单。

## 8. 中英文切换

发行版构建默认语言为简体中文（`zh-CN`）。优先级从高到低：

1. 环境变量 `JCODE_DESKTOP_LANG`（取值无法识别时忽略并继续向下回退）。
2. 配置文件 `language` 字段。
3. 发行版默认中文。

配置文件路径：`%OIIO_HOME%\config.toml`（或 `%JCODE_HOME%\config.toml`），未设置环境变量时默认为 `~/.oiio/config.toml`。在其中写入：

```toml
[desktop.appearance]
language = "en"    # 切换英文；改回 "zh-CN" 即恢复中文
```

当设置 `JCODE_DESKTOP_CONFIG` 指向独立配置文件时，配置表名不带 `desktop.` 前缀：

```toml
[appearance]
language = "en"
```

环境变量示例（临时切换，覆盖配置文件）：

```powershell
$env:JCODE_DESKTOP_LANG = "en"     # 切英文
$env:JCODE_DESKTOP_LANG = "zh-CN"  # 切中文
OiiO.exe
```

可识别取值（忽略大小写与首尾空白）：中文 `zh`、`zh-cn`、`zh_cn`、`zh-hans`、`cn`、`chinese`；英文 `en`、`en-us`、`en_us`、`english`。英文模式下 `tr()` 原样返回英文 key。

## 9. 自定义内网更新源

设置环境变量 `JCODE_DESKTOP_RELEASES_URL` 可把更新检查与下载整体指向内网镜像，其目录结构必须与公开渠道一致：

```text
<根地址>/desktop-latest/latest.json
<根地址>/desktop-latest/jcode-latest.json
<根地址>/desktop-v<Version>/oiio-<Version>-windows-x86_64.zip
<根地址>/desktop-v<Version>/jcode-kernel-windows-x86_64-<Version>.zip
<根地址>/desktop-v<Version>/SHA256SUMS-windows
```

示例：

```powershell
$env:JCODE_DESKTOP_RELEASES_URL = "https://releases.example.com/oiio"
OiiO.exe
```

安全约束（由 `release.rs` 强制）：

- 仅接受 `https://` 地址；`http://` 仅允许 `localhost` 或 `127.0.0.1`（用于本地测试）。
- 末尾多余 `/` 会被自动去除；包含空白、缺少主机、非 http/https 协议或为空的值一律回退到默认公开渠道 `https://github.com/esseener/oiio/releases/download`。

## 10. 发版前检查清单

- [ ] `pwsh scripts/cn-sync-upstream.ps1` 预演确认与上游差异已处理。
- [ ] `python scripts/cn-check-i18n.py` 退出码为 0。
- [ ] `Cargo.toml` 版本号与待推送标签 `desktop-v<Version>` 一致。
- [ ] 本地 `pwsh scripts/package-windows-cn.ps1` 可通过，或直接依赖 Actions 产物并核对 `SHA256SUMS-windows`。
- [ ] 推送 `desktop-v<Version>` 标签后，确认 Actions 成功创建 `desktop-v<Version>` 与 `desktop-latest` 两个 Release，且 `desktop-latest/latest.json` 的 `tag_name` 与本次版本一致。
