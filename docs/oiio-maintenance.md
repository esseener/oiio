# oiio 维护说明

OiiO 桌面壳由 **Jcode** 内核驱动（极简、轻量、高效），基于上游桌面端（MIT）改造。内核继续跟随 Jcode 上游，桌面层由本仓库维护。

## 仓库职责

- `../jcode`：内核（CLI、server、共享 crates）。`origin` 为 `esseener/jcode`，`upstream` 为 `1jehuang/jcode`。
- `oiio`（本仓库，原本地目录名 `jcode-desktop`，GitHub `esseener/oiio`）：OiiO 桌面端。通过 `../../../jcode/crates/*` path 依赖内核 crates，运行期启动 `jcode.exe` 与 `jcode-harness-api-bridge.exe`。

## 内核更新流程

1. 在 `../jcode` 拉取上游并合并到内核分支：
   ```powershell
   git -C "..\jcode" fetch upstream
   git -C "..\jcode" merge upstream/master
   ```
2. 若桌面编译报错，按上游新 API 调整 `oiio` 桌面仓中的调用点（破坏性变更只在此处适配，不改内核公开行为）。
3. 在 `oiio` 桌面仓编译验证与测试：
   ```powershell
   cargo check --config "build.rustc-wrapper=''" --manifest-path Cargo.toml -p jcode-desktop-ui
   ```

## 工作流角色与模型切换（全部配置化）

模型不写在代码或提示词里。角色定义位于用户 `~/.oiio/config.toml`：

```toml
[agents.orchestration.roles.scout]
model = "<provider>/<cheap-fast-model>"   # 省略/="inherit" 则继承 agents.swarm_model 或主管模型
effort = "low"
access = "read_only"                      # read_only | verify | edit
description = "只读侦察"

[agents.orchestration.roles.builder]
model = "<provider>/<capable-worker-model>"
effort = "high"
access = "edit"
description = "有界实现"

[agents.orchestration.roles.reviewer]
model = "<provider>/<review-model>"
effort = "high"
access = "verify"                         # 只读 + bash 跑验证命令
description = "只读评审与验证"
```

- 角色名、数量、模型、effort、access、description 全部可增删改；`swarm` 工具描述与桌面编排中心动态读取这些配置。
- 主管派发时使用 `role="<name>"`，不要同时传 `model`/`effort`；角色 worker 始终 inline/headless，按 `access` 限制工具，并禁止再派生子代理。
- 修改角色模型后，新会话（或刷新后新建的会话）即可生效；旧会话的工具描述缓存不会热更新。

### 降本增效调优（2026-12-22）

- 提示词模板 `docs/oiio-swarm-prompt.md` / `~/.oiio/swarm-prompt.md` 明确分级路由：L0 直接回答；L1 小改动仅 1 个 `builder`，不派 `scout`/`reviewer`/`judge`；L2 才按需 `scout` + 1-2 `builder` + `reviewer`；L3 高风险才允许 `oracle`/`judge`，且 review 最多 2 轮。
- 高成本角色改为按条件升级：`oracle` 仅用于架构决策、连续 2 次修复失败或高风险仲裁；`judge` 仅用于 L3 冲突/高风险验收或用户明确要求严格验收；修复优先复用原 `builder` 会话以保留上下文/缓存，验收后立即 `stop`。
- 默认配置收紧：`agents.swarm_root_effort = "high"`（原 xhigh）、`agents.swarm_max_concurrent_agents = 3`（原 8）、`reviewer.effort = "high"`（原 xhigh）；角色模型保持不变。`judge` 仍保留 `xhigh` 但只在高风险验收时使用。
- 角色 `description` 写明触发条件、禁止事项和返回格式；由于内核当前只把 description 展示给主管、不自动注入 worker prompt，提示词要求主管在每个 worker brief 开头写入简短“角色契约”（角色名、权限边界、文件范围、报告格式）。
- 分发一致性：桌面宿主 `src/host/oiio_defaults.rs` 在主进程启动时把内置提示词写入/升级 `~/.oiio/swarm-prompt.md`（只覆盖空文件或旧的 oiio 提示词，保留自定义提示词），并在 `~/.oiio/config.toml` 缺少 orchestration 配置时补齐默认角色与 `swarm_effort/swarm_root_effort/swarm_max_concurrent_agents/swarm_spawn_mode`（不覆盖已有配置）。角色只带名称、effort、access、description，**不写入任何本地模型绑定**（`model` 留空，由同事自行在编排中心选择其可用模型）。因此便携版与安装版都无需额外文件即可带上同一套编排逻辑；用户的模型账号、Magpie/API key、壁纸与聊天记录不随包分发。
- 面向“对话式编程、用户不写代码”的场景，提示词增加强制需求拆解协议：先用大白话复述目标与完成定义，列全功能需求/约束/明确不做项，用 `scout` 查证代码事实而不是让用户选文件名/API/库；L1 单 brief，L2/L3 拆成 1-4 个可独立验证的原子工作包并做覆盖率检查（每条需求都映射到工作包或明确“不改”）；最终答复用非开发者的语言说明改了什么、覆盖哪些需求、实际验证了什么和剩余风险。
- 实测基线（Magpie `usage.jsonl` 近 24h）：`jcode` 请求 2131 次 `gemini-4-neon xhigh`（约 1003 万输入、132 万输出、7843 万缓存读），而 `muse-ember-1.1 high` 仅 122 次、`deepseek-v4.1-flash` 25 次；说明主管模型占用绝对主导，后续应继续用数据验证调优效果。

## Glass 外观（中性透明磨砂）

- 主界面所有表面/文字/边框/代码高亮都是中性黑白灰，只靠透明度与亮度区分层次；提示词卡片彩虹 tint 关闭。
- 仅保留功能性状态色：`ERROR` 红、`OK` 绿、`WARN` 琥珀。
- 强调色（焦点边框、按钮 accent、selection、编排高亮等）从当前壁纸采样（取主要高饱和色并提升到安全亮度范围）；壁纸切换/轮换时自动刷新；非壁纸模式使用纯中性强调色。壁纸图片本身不改变颜色。
- 实现位置：`jcode-desktop-ui-core/src/theme.rs`（`refresh_wallpaper_accent`）、`theme/palettes.rs`（`glass()` / `apply_glass_code_colors`）、`wallpaper.rs`（`derived_accent`）。

## 打包（便携版 + 安装包）

```powershell
pwsh scripts/package-windows-cn.ps1 -Version 0.8.3-cn.3
```

- 产物在 `dist/windows-cn/`：`oiio-<version>-windows-x86_64.zip`、`oiio-<version>-windows-x86_64-cn-setup.exe`、`SHA256SUMS-windows`、`latest.json`。
- 本次只改桌面层时可复用旧内核包，避免重编引擎：
  ```powershell
  pwsh scripts/package-windows-cn.ps1 -Version <ver> -ReuseEngineZip <旧 zip>
  ```
- 引擎文件名保持 `jcode.exe`、`jcode-harness-api-bridge.exe`、`jcode-weixin-bridge.exe`，不随品牌改名。

## oiio 默认行为

- 严格编排：`%USERPROFILE%\.oiio\swarm-prompt.md`（安装后首次需写入/保留该文件；仓库中的模板见 `docs/oiio-swarm-prompt.md`）。
- 单会话阅读列宽 860px，多会话保持原生 1120px/自适应。
- 只使用 Glass 调色板（低高亮、透明表面）。

## 编排中心布局与任务栏运行指示

- 编排中心按卡片分层：当前会话 → 工作角色 → 全局设置 → 运行中的会话。工作角色默认单行摘要（中文职责名、权限、模型、思考强度），点击展开说明、模型选择与思考强度；回退模型与手动 `/review`、`/judge` 命令收在“高级”折叠区。
- 常见角色名在中文界面映射为侦察 / 执行 / 审查 / 验收 / 顾问，自定义角色名原样显示；description 来自用户配置。
- 运行态：任意面板 `is_busy()` 或 daemon 存在运行中会话时，通过 `ITaskbarList3::SetProgressState(TBPF_INDETERMINATE)` 在 Windows 任务栏按钮下方显示运行进度动效，全部结束后清除。实现：`crates/jcode-desktop-ui/src/taskbar.rs`、`crates/jcode-desktop-sys/src/taskbar.rs`。

## 用户可见命名（OiiO）与上游同步

- 用户侧安装身份统一为 **OiiO**：安装目录 `%LOCALAPPDATA%\Programs\oiio`、主程序 `OiiO.exe`（外部清单 `OiiO.exe.manifest`）、开始菜单/桌面快捷方式 `OiiO`、版本信息与窗口/托盘标题 `OiiO`、`APP_ID = oiio.desktop`。
- 安装包会清理旧的 `Jcode*.lnk` / `oiio*.lnk` 快捷方式，并在安装完成后删除旧默认安装目录 `%LOCALAPPDATA%\Programs\Jcode`（`{app}` 不同时）。
- 为最小化上游合并冲突，内部名称保持不变：Cargo 产物仍是 `jcode-desktop.exe`（打包脚本复制为 `OiiO.exe`），内核仍是 `jcode.exe` / `jcode-harness-api-bridge.exe`。这些内部名称不出现在开始菜单/任务栏。用户数据目录为 `~/.oiio`（由共享的 `jcode_home()` 解析，`OIIO_HOME` / `JCODE_HOME` 可覆盖）；首次启动时目标目录为空则从旧的 `~/.jcode` 安全复制迁移，不覆盖已有数据。
- `-cn.` 版本（oiio 发行包）开启内置在线更新：检查 `esseener/oiio` 的 `desktop-v<ver>` 发布并同步 `desktop-latest` 渠道，下载后校验 SHA256、替换文件并重启生效。设置页「软件更新与关于」提供「检查更新」（随时手动检查）、「立即更新」（下载校验并应用）与「立即重启生效」（更新已就绪时）胶囊按钮，状态行实时显示检查中、已是最新、有新版本、下载中、待重启或失败原因。仅当显式设置 `OIIO_DISABLE_UPDATES` / `JCODE_DESKTOP_DISABLE_UPDATES` 时关闭更新检查；源码构建仍通过 Git 合并 + Ctrl+R 重打包走发行流程。
- 打包相关改动集中在 `packaging/windows/`、`scripts/package-windows-cn.ps1`、`scripts/verify-release-package.py`、`crates/jcode-desktop-ui/src/updates*.rs`、`src/host/tray.rs` 与窗口标题处。

## 图标与品牌素材

- 用户可见图标统一为金色 OiiO 标志、透明底：`assets/app-icon/icon-1024.png`（打包为 `OiiO.png`）、`assets/app-icon/icon-256.png`（内嵌 `assets/icons/jcode.svg` 供 UI 使用）、`packaging/windows/jcode.ico`（16–256 多尺寸，供 exe 资源、托盘、安装包和快捷方式使用）。
- 应用内助手头像与登录页品牌 logo 通过 `jcode_desktop_ui::app_logo_source()` 直接显示透明 PNG，避免 `gpui::svg()` 的 alpha 蒙版把金色染成单色。

## 额度查看器与本地账号读取

- `OpenCode Go` 与 `Antigravity` 的精确额度直接读取 T3 Code 的本地缓存：`~/.t3/caches/opencode.json` 与 `~/.t3/caches/antigravity.json` 中的 `usageLimits.windows`（由 T3 的本地探针刷新：OpenCode 读取本地 OpenCode 工作区用量；Antigravity 用隔离 HOME 复制 `antigravity-oauth-token` 后运行 `agy usage --json`）。
- `jcode-desktop-harness/src/accounts.rs` 在 `jcode usage --json` 之后调用 `merge_local_usage`：用 T3 本地数据覆盖 Antigravity 账号并新建只读的 `OpenCode Go` 本地账号，同时移除 Magpie 中对应的旧缓存上游（`agy-cli` / `opencode-go`），避免重复和 81% 这类陈旧数值。
- 本地账号 `auth_kind = Local quota`，通过 `is_local_quota_only()` / `is_quota_only()` 从登录/账号管理入口隐藏，只出现在额度查看器与用量摘要中；若无 T3 缓存则保留原 CLI/Magpie 数据。
- 额度弹窗和悬停卡改用 `glass_popover_background`（Glass 面板色 + 0.82 透明度）与 `TOOL_BG` 轻卡片，不再使用不透明纸面或嵌套深色底，与整体哑光玻璃一致。

## 首页项目图标

- `workspace_home.rs` 的项目胶囊和“打开项目文件夹”按钮使用单色线框 `HOME_FOLDER_ICON`（随文字色着色），去掉了黄色 `📁` emoji，首页只保留中性玻璃风格。

## 编排中心透明面与展开指示

- 编排中心是透明面板：`workspace.rs` 对 `panel.is_orchestration()` 跳过面板底色与边框，内容直接浮在壁纸磨砂窗口上，不再出现额外圆角背景残留。
- 工作角色行和“高级”行改用贴近内容的实心三角形 `disclosure_triangle` 表示折叠/展开（展开朝上、折叠朝下），移除了远端“展开/收起”文字与“高级”整行底色。
