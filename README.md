# OiiO

**OiiO** 是由 **Jcode** 内核驱动的中文桌面 AI 编程工作台（极简、轻量、高效），面向对话式编程与多角色协作场景。

> **公告**：本仓库 `cn-main` 分支及后续 Releases 已切换为 OiiO 桌面端发布渠道，默认分支同步调整为 `cn-main`。原 Jcode Desktop 历史提交与上游致谢继续保留；后续桌面端按 OiiO 产品节奏维护，内核继续跟随 `esseener/jcode` / 上游 Jcode 更新并按需合并汉化。

## 主要特性

- **无色磨砂玻璃界面**：中性黑白灰 + 透明度分层，壁纸保持原色，强调色自动从当前壁纸采样
- **编排中心**：可视化配置角色、模型、思考强度与工具权限；主管拆解需求、角色代理执行、按风险审查/验收
- **成本优化**：L0-L3 分级路由，简单任务不派发多余代理，昂贵角色只在升级/高风险时触发
- **额度查看器**：读取 T3 Code 本地缓存展示 Antigravity 与 OpenCode Go 精确额度
- **中文体验**：完整中文界面与中文状态提示，面向非开发者优化需求拆解与验收报告
- **Windows 双形态**：便携版 zip 与安装版 setup，安装版包含微信桥接
- **自动初始化**：首次启动自动写入成本感知编排提示词与默认工作流角色（不包含任何本地模型绑定）
- **OiiO 品牌资产**：透明底金色 OiiO 图标、自定义窗口/托盘/安装器身份

## 下载

最新版本见 **[Releases](https://github.com/esseener/oiio/releases/latest)**：

- `oiio-<version>-windows-x86_64.zip`：便携版（解压后运行 `OiiO.exe`）
- `oiio-<version>-windows-x86_64-cn-setup.exe`：安装版（安装到 `%LOCALAPPDATA%\Programs\oiio`）
- `SHA256SUMS-windows` / `latest.json`：校验与更新元数据

## 架构与更新策略

- **定位**：OiiO 桌面壳由 **Jcode** 内核驱动（极简、轻量、高效）；桌面端按 OiiO 产品节奏维护，内核跟随上游 Jcode 更新并按需合并汉化。
- **数据目录**：用户状态默认位于 `~/.oiio`（`OIIO_HOME` / `JCODE_HOME` 可覆盖）；首次启动时若目标目录为空，会从旧的 `~/.jcode` 安全复制迁移（不覆盖已有数据）。
- **在线更新**：通过 `/update` 或设置页「软件更新与关于」（Settings -> Update）的「检查更新」与「立即更新」胶囊按钮触发；发布走 `desktop-v<ver>` 版本标签并同步 `desktop-latest` 渠道标签，应用内自动检查、下载、校验 SHA256 并重启生效。
- **桌面端**：本仓库（OiiO 自定义分支 `cn-main`），按 OiiO 产品节奏维护并选择性吸收上游有用功能与汉化
- **内核**：独立仓库 [`esseener/jcode`](https://github.com/esseener/jcode) 的 `cn-main`，持续合并上游 Jcode 更新与 OiiO 内核定制（可配置编排角色、bridge 修复等）
- 运行时结构：`OiiO.exe` ↔ `jcode-harness-api-bridge.exe` ↔ `jcode.exe`。更新为整包原子升级：更新器下载经 SHA256 校验的完整绿色包（严格 5 文件：`OiiO.exe`、`OiiO.exe.manifest`、`OiiO.png`、`jcode.exe`、`jcode-harness-api-bridge.exe`）并整体替换后重启生效，桌面端与内核不独立升级，只会随整包一起更新（安装版可选的微信桥不在绿色包内）

## 开发与打包

维护说明见 [docs/oiio-maintenance.md](docs/oiio-maintenance.md)。

```powershell
# 校验翻译词典
python scripts/cn-check-i18n.py

# Windows 便携版 + 安装版
pwsh scripts/package-windows-cn.ps1 -Version 0.8.3-cn.18
```

## 致谢

基于 [1jehuang/jcode](https://github.com/1jehuang/jcode) 与 [1jehuang/jcode-desktop](https://github.com/1jehuang/jcode-desktop)（MIT License）修改，保留原始版权与许可证。
