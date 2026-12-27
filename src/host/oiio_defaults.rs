//! Seed oiio-only defaults that live outside the binaries: the cost-aware
//! orchestration prompt and the default workflow roles. Existing user-authored
//! prompts and roles are preserved; only missing files/sections are created and
//! a prompt previously written by oiio is refreshed on upgrade.

use std::io::Write;
use std::path::{Path, PathBuf};

const BUILTIN_SWARM_PROMPT: &str = include_str!("../../docs/oiio-swarm-prompt.md");

const LEGACY_PROMPT_OVERLAY_V1: &str = "\
# OiiO 全局交互指引

- 当需要向用户确认方案、做单选/多选决策或收集简短偏好时，优先调用 `oiio-ask` MCP 的 `ask_user` 工具，在 OiiO 输入框上方弹出问答卡片收集结果。
- 若当前会话尚未连接 `oiio-ask`，先调用 `mcp` 工具执行 `action=\"connect\", server=\"oiio-ask\"`，连接后再调用 `ask_user`。
- 不要对纯闲聊、简单是/否确认或无需用户决策的任务滥用弹窗。
- 若弹窗被用户取消、超时或当前环境不可用，则退回正常对话以简洁文字继续沟通。
";

const BUILTIN_PROMPT_OVERLAY: &str = "\
# OiiO 全局交互指引

- 当需要向用户确认方案、做单选/多选决策或收集简短偏好时，优先调用 `oiio-ask` MCP 的 `ask_user` 工具，在 OiiO 输入框上方弹出问答卡片收集结果。
- 若当前会话尚未连接 `oiio-ask`，先调用 `mcp` 工具执行 `action=\"connect\", server=\"oiio-ask\"`，连接后再调用 `ask_user`。
- 不要对纯闲聊、简单是/否确认或无需用户决策的任务滥用弹窗。
- 若弹窗被用户取消、超时或当前环境不可用，则退回正常对话以简洁文字继续沟通。

## Vibe Coding 开发与受控运维编排准则

- 开发任务：遵循互斥文件范围（`allowed_paths`）与并行 `worktree` 物理隔离，先读现有约定再改，运行最小相关测试；多文件或核心逻辑改动后走 `reviewer` 只读核验，高风险改动按需升级 `judge`。
- 运维与 `ssh://` 远端任务：必须交由 `operator` 角色执行五步闭环（1.预检与基线快照/Dry-run -> 2.高危动作触发 `oiio-ask` 审批卡 -> 3.受控执行与审计留痕 -> 4.健康探针验收 -> 5.异常回滚），严禁盲目重放非幂等变更。
- 安全与表达：严格遵守只读/写权限边界与高危命令拦截，禁止使用破折号（em dash）。

## 输出语言要求（最高优先级）
除代码标识符、命令、文件路径、专有名词及原文引用外，你的所有可见输出（包括过程汇报、阶段进度、排查分析、错误说明与最终结论）都必须始终使用自然简洁的简体中文回复，禁止中途切回英文叙述（除非用户明确要求使用其他语言）。
";

const OIIO_ASK_SERVER_NAME: &str = "oiio-ask";
const OIIO_ASK_MCP_FLAG: &str = "--ask-mcp";
const OIIO_ASK_TIMEOUT_SECS: &str = "1800";
const NATIVE_EXE_NAMES: &[&str] = &["oiio.exe", "jcode-desktop.exe", "oiio", "jcode-desktop"];

const DEFAULT_ORCHESTRATION_KEYS: &[(&str, &str)] = &[
    ("strict_coordinator", "true"),
    ("auto_review", "true"),
    ("auto_judge", "false"),
    ("isolate_parallel_worktrees", "true"),
    ("audit_ops_commands", "true"),
    ("max_worker_budget_tokens", "2000000"),
];

const DEFAULT_OPERATOR_ROLE_BLOCK: &str = r#"[agents.orchestration.roles.operator]
effort = "high"
access = "ops"
description = "受控运维与环境执行角色：专职本地服务、容器、数据库、构建发布及 ssh:// 远端运维；严格执行 1.预检与基线快照(Dry-run) -> 2.高危动作触发 oiio-ask 审批卡 -> 3.受控执行与审计留痕 -> 4.健康探针验收(进程/端口/HTTP/日志) -> 5.异常回滚 五步闭环；严禁盲目重放非幂等变更，严禁派发其他 worker。"
"#;

const DEFAULT_ROLE_BLOCK: &str = r#"[agents.orchestration.roles.builder]
effort = "high"
access = "edit"
description = "唯一开发实现角色：仅修改分配给你的互斥文件范围（allowed_paths），并行修改启用独立 worktree 物理隔离；先读现有约定再改，运行最小相关测试；返回改动文件、命令+退出码、风险；严禁派发其他 worker。"

[agents.orchestration.roles.judge]
effort = "xhigh"
access = "read_only"
description = "最终验收角色：仅在 L3 高风险开发、生产运维重大变更、reviewer 与 builder/operator 结论冲突或用户要求严格验收时使用；对照原始需求、测试与健康探针证据给出通过/不通过与未验证项。"

[agents.orchestration.roles.operator]
effort = "high"
access = "ops"
description = "受控运维与环境执行角色：专职本地服务、容器、数据库、构建发布及 ssh:// 远端运维；严格执行 1.预检与基线快照(Dry-run) -> 2.高危动作触发 oiio-ask 审批卡 -> 3.受控执行与审计留痕 -> 4.健康探针验收(进程/端口/HTTP/日志) -> 5.异常回滚 五步闭环；严禁盲目重放非幂等变更，严禁派发其他 worker。"

[agents.orchestration.roles.oracle]
effort = "high"
access = "read_only"
description = "升级仲裁角色：仅用于架构决策、连续 2 次修复失败、跨系统/生产运维/安全/性能高风险判断；只读分析，给出结论、权衡与风险，不写文件、不执行破坏性操作。"

[agents.orchestration.roles.reviewer]
effort = "high"
access = "verify"
description = "验证审查角色：覆盖多文件代码 Diff 审查与运维变更后的健康探针及回滚预案只读核验；受内核只读 Shell 约束，不改文件，按严重度返回具体 findings、探针结果与命令退出码。"

[agents.orchestration.roles.scout]
effort = "low"
access = "read_only"
description = "只读侦察角色：用于代码区域/文档及运维环境拓扑的只读基线摸排；精确定位并返回不超过 10 条关键证据（路径:行号或环境状态+结论），不写方案、不改文件。"
"#;

const DEFAULT_AGENT_KEYS: &[(&str, &str)] = &[
    ("swarm_effort", "high"),
    ("swarm_root_effort", "high"),
    ("swarm_max_concurrent_agents", "3"),
    ("swarm_spawn_mode", "inline"),
];

fn jcode_dir() -> Option<PathBuf> {
    // Single source of truth: `OIIO_HOME` > `JCODE_HOME` > `~/.oiio`.
    jcode_desktop_model::platform_dirs::jcode_home()
}

/// The `JCODE_HOME` value to export, if any. An explicit `JCODE_HOME` is
/// never overwritten; an explicit `OIIO_HOME` is bridged into `JCODE_HOME`
/// (the kernel only reads `JCODE_HOME`); otherwise the resolved home
/// (normally `~/.oiio`, after first-run migration) is exported. Every
/// `jcode.exe` and `jcode-harness-api-bridge.exe` spawned from here
/// inherits the result.
fn jcode_home_value_to_export(
    oiio_home: Option<std::ffi::OsString>,
    jcode_home: Option<std::ffi::OsString>,
    resolved: Option<PathBuf>,
) -> Option<std::ffi::OsString> {
    fn non_empty<'a>(
        value: &'a Option<std::ffi::OsString>,
    ) -> Option<&'a std::ffi::OsString> {
        value.as_ref().filter(|value| !value.is_empty())
    }
    if non_empty(&jcode_home).is_some() {
        return None;
    }
    if let Some(oiio) = non_empty(&oiio_home) {
        return Some(oiio.clone());
    }
    resolved.map(|path| path.into_os_string())
}

fn export_jcode_home_env() {
    let Some(value) = jcode_home_value_to_export(
        std::env::var_os("OIIO_HOME"),
        std::env::var_os("JCODE_HOME"),
        jcode_dir(),
    ) else {
        return;
    };
    // Called once from `ensure()` on the host main thread before any
    // runtime/UI thread is spawned, so no other thread can be reading the
    // environment concurrently yet.
    unsafe { std::env::set_var("JCODE_HOME", &value) };
}

/// Called once on primary host startup before any runtime is launched.
pub fn ensure() {
    if std::env::var("JCODE_DESKTOP_SCREENSHOT").as_deref() == Ok("1") {
        return;
    }
    // First-run copy migration (`~/.jcode` / legacy state dir ->
    // `~/.oiio` / `OiiO` state dir, legacy kept untouched) must run before
    // `JCODE_HOME` is exported below, because the migration guard keys off
    // both variables being unset.
    jcode_desktop_model::platform_dirs::ensure_oiio_dirs_migrated();
    export_jcode_home_env();
    let Some(dir) = jcode_dir() else { return };
    if let Err(error) = ensure_in(&dir) {
        eprintln!("oiio defaults: {error:#}");
    }
}

fn ensure_in(dir: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    ensure_swarm_prompt(dir)?;
    ensure_config_roles(dir)?;
    match std::env::current_exe() {
        Ok(exe) => {
            if let Err(error) = ensure_mcp_config_for_exe(dir, &exe) {
                eprintln!("oiio defaults: failed to update mcp.json: {error:#}");
            }
        }
        Err(error) => {
            eprintln!("oiio defaults: failed to resolve current executable for mcp.json: {error:#}");
        }
    }
    if let Err(error) = ensure_prompt_overlay(dir) {
        eprintln!("oiio defaults: failed to seed prompt-overlay.md: {error:#}");
    }
    Ok(())
}

fn write_atomic(path: &Path, content: &str) -> std::io::Result<()> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)?;
    let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
    tmp.write_all(content.as_bytes())?;
    tmp.flush()?;
    tmp.as_file().sync_all().ok();
    match tmp.persist(path) {
        Ok(_) => Ok(()),
        Err(persist_err) => {
            // Fallback for filesystems where replacing an existing file fails.
            let _ = std::fs::remove_file(path);
            persist_err
                .file
                .persist(path)
                .map(|_| ())
                .map_err(|err| err.error)
        }
    }
}

fn ensure_prompt_overlay(dir: &Path) -> std::io::Result<()> {
    let path = dir.join("prompt-overlay.md");
    let should_write = match std::fs::read_to_string(&path) {
        Ok(content) => {
            let trimmed = content.trim();
            if trimmed.is_empty() {
                true
            } else {
                // Smoothly upgrade unmodified v1 built-in prompt overlay to v2,
                // while preserving any user-authored additions or customizations.
                let normalized = content.replace("\r\n", "\n");
                normalized.trim() == LEGACY_PROMPT_OVERLAY_V1.trim()
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => true,
        Err(error) => return Err(error),
    };
    if should_write {
        write_atomic(&path, BUILTIN_PROMPT_OVERLAY)?;
    }
    Ok(())
}

fn ensure_mcp_config_for_exe(dir: &Path, exe: &Path) -> std::io::Result<()> {
    let path = dir.join("mcp.json");
    let (mut root, existed_non_empty) = match std::fs::read_to_string(&path) {
        Ok(raw) if raw.strip_prefix('\u{feff}').unwrap_or(&raw).trim().is_empty() => (
            JsonValue::Object(vec![("servers".to_string(), JsonValue::Object(Vec::new()))]),
            false,
        ),
        Ok(raw) => match parse_json(&raw) {
            Ok(value) => (value, true),
            Err(error) => {
                eprintln!(
                    "oiio defaults: skipping invalid mcp.json ({}): {error}",
                    path.display()
                );
                return Ok(());
            }
        },
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => (
            JsonValue::Object(vec![("servers".to_string(), JsonValue::Object(Vec::new()))]),
            false,
        ),
        Err(error) => return Err(error),
    };

    let Some(root_entries) = root.as_object_mut() else {
        eprintln!(
            "oiio defaults: skipping mcp.json ({}): top-level value is not an object",
            path.display()
        );
        return Ok(());
    };

    let servers_idx = match root_entries.iter().position(|(k, _)| k == "servers") {
        Some(idx) => {
            if !matches!(root_entries[idx].1, JsonValue::Object(_)) {
                eprintln!(
                    "oiio defaults: skipping mcp.json ({}): \"servers\" field is not an object",
                    path.display()
                );
                return Ok(());
            }
            idx
        }
        None => {
            root_entries.push(("servers".to_string(), JsonValue::Object(Vec::new())));
            root_entries.len() - 1
        }
    };

    let servers_entries = root_entries[servers_idx]
        .1
        .as_object_mut()
        .expect("verified servers is a JSON object");

    let existing_idx = servers_entries
        .iter()
        .position(|(k, _)| k == OIIO_ASK_SERVER_NAME);
    let existing = existing_idx.map(|idx| &servers_entries[idx].1);

    if let Some(existing_val) = existing
        && !should_manage_oiio_ask(existing_val)
    {
        return Ok(());
    }

    let mut target_entries = match existing {
        Some(JsonValue::Object(entries)) => entries.clone(),
        _ => Vec::new(),
    };

    let set_entry = |entries: &mut Vec<(String, JsonValue)>, key: &str, value: JsonValue| {
        if let Some((_, existing_val)) = entries.iter_mut().find(|(k, _)| k == key) {
            *existing_val = value;
        } else {
            entries.push((key.to_string(), value));
        }
    };
    let ensure_entry = |entries: &mut Vec<(String, JsonValue)>, key: &str, value: JsonValue| {
        if !entries.iter().any(|(k, _)| k == key) {
            entries.push((key.to_string(), value));
        }
    };

    set_entry(
        &mut target_entries,
        "command",
        JsonValue::String(exe.to_string_lossy().into_owned()),
    );
    set_entry(
        &mut target_entries,
        "args",
        JsonValue::Array(vec![JsonValue::String(OIIO_ASK_MCP_FLAG.to_string())]),
    );
    ensure_entry(&mut target_entries, "env", JsonValue::Object(Vec::new()));
    ensure_entry(&mut target_entries, "shared", JsonValue::Bool(true));
    ensure_entry(
        &mut target_entries,
        "timeout_secs",
        JsonValue::Number(OIIO_ASK_TIMEOUT_SECS.to_string()),
    );

    let target = JsonValue::Object(target_entries);

    if existed_non_empty && existing == Some(&target) {
        return Ok(());
    }

    match existing_idx {
        Some(idx) => servers_entries[idx].1 = target,
        None => servers_entries.push((OIIO_ASK_SERVER_NAME.to_string(), target)),
    }

    let mut rendered = format_json_pretty(&root);
    rendered.push('\n');
    write_atomic(&path, &rendered)?;
    Ok(())
}

fn should_manage_oiio_ask(existing: &JsonValue) -> bool {
    if !matches!(existing, JsonValue::Object(_)) {
        return false;
    }

    if let Some(JsonValue::Array(args)) = existing.object_get("args") {
        let is_legacy_python = args.iter().any(|arg| {
            matches!(arg, JsonValue::String(s) if s.replace('\\', "/").to_ascii_lowercase().contains("oiio-ask/server.py"))
        });
        if is_legacy_python {
            return true;
        }
        let has_native_flag = args
            .iter()
            .any(|arg| matches!(arg, JsonValue::String(s) if s == OIIO_ASK_MCP_FLAG));
        if has_native_flag {
            return true;
        }
    }

    if let Some(JsonValue::String(command)) = existing.object_get("command") {
        let file_name = command
            .rsplit(['/', '\\'])
            .next()
            .unwrap_or("")
            .to_ascii_lowercase();
        if NATIVE_EXE_NAMES.contains(&file_name.as_str()) {
            return true;
        }
    }

    false
}

fn ensure_swarm_prompt(dir: &Path) -> std::io::Result<()> {
    let path = dir.join("swarm-prompt.md");
    let existing = std::fs::read_to_string(&path).ok();
    let should_write = match existing.as_deref() {
        None => true,
        Some(content) => {
            let trimmed = content.trim();
            let is_builtin_oiio_prompt = trimmed.contains("oiio's orchestrator")
                || trimmed.contains("oiio's cost-aware orchestrator/manager");
            trimmed.is_empty()
                || (is_builtin_oiio_prompt && trimmed.trim_end() != BUILTIN_SWARM_PROMPT.trim_end())
        }
    };
    if should_write {
        std::fs::write(&path, BUILTIN_SWARM_PROMPT)?;
    }
    Ok(())
}

fn format_default_orchestration_block() -> String {
    let mut out = String::from("[agents.orchestration]\n");
    for (key, value) in DEFAULT_ORCHESTRATION_KEYS {
        out.push_str(&format!("{key} = {value}\n"));
    }
    out
}

fn ensure_config_roles(dir: &Path) -> std::io::Result<()> {
    let path = dir.join("config.toml");
    let mut content = std::fs::read_to_string(&path).unwrap_or_default();
    let mut changed = false;

    // Missing file: write a minimal config with agent defaults, orchestration
    // governance keys, and the 6-role dev+ops definitions.
    if content.trim().is_empty() {
        let mut out = String::from(
            "# oiio defaults seeded on first launch. Edit roles in Orchestration Center.\n[agents]\n",
        );
        for (key, value) in DEFAULT_AGENT_KEYS {
            if *key == "swarm_max_concurrent_agents" {
                out.push_str(&format!("{key} = {value}\n"));
            } else {
                out.push_str(&format!("{key} = \"{value}\"\n"));
            }
        }
        out.push('\n');
        out.push_str(&format_default_orchestration_block());
        out.push('\n');
        out.push_str(DEFAULT_ROLE_BLOCK);
        write_atomic(&path, &out)?;
        return Ok(());
    }

    // Existing config: add missing [agents] defaults without touching values
    // the user already set, and insert them directly under the [agents] header.
    if let Some(header_idx) = find_table_header(&content, "agents") {
        let insert_at = content[header_idx..]
            .find('\n')
            .map(|i| header_idx + i + 1)
            .unwrap_or_else(|| {
                content.push('\n');
                content.len()
            });
        let mut additions = String::new();
        for (key, value) in DEFAULT_AGENT_KEYS {
            if !table_has_key(&content, "agents", key) {
                let rendered = if *key == "swarm_max_concurrent_agents" {
                    format!("{key} = {value}\n")
                } else {
                    format!("{key} = \"{value}\"\n")
                };
                additions.push_str(&rendered);
            }
        }
        if !additions.is_empty() {
            content.insert_str(insert_at, &additions);
            changed = true;
        }
    } else {
        if !content.ends_with('\n') {
            content.push('\n');
        }
        let mut additions = String::from("\n[agents]\n");
        for (key, value) in DEFAULT_AGENT_KEYS {
            if *key == "swarm_max_concurrent_agents" {
                additions.push_str(&format!("{key} = {value}\n"));
            } else {
                additions.push_str(&format!("{key} = \"{value}\"\n"));
            }
        }
        content.push_str(&additions);
        changed = true;
    }

    // Seed missing roles for first-time configs, or incrementally append the
    // `operator` role for existing v1 configs while preserving all custom roles.
    if find_first_role_header(&content).is_none() {
        if !content.ends_with('\n') {
            content.push('\n');
        }
        content.push('\n');
        content.push_str(DEFAULT_ROLE_BLOCK);
        changed = true;
    } else if find_table_header(&content, "agents.orchestration.roles.operator").is_none() {
        if !content.ends_with('\n') {
            content.push('\n');
        }
        content.push('\n');
        content.push_str(DEFAULT_OPERATOR_ROLE_BLOCK);
        changed = true;
    }

    // Seed missing [agents.orchestration] governance keys without overriding
    // any explicit user setting.
    if let Some(orch_idx) = find_table_header(&content, "agents.orchestration") {
        let insert_at = content[orch_idx..]
            .find('\n')
            .map(|i| orch_idx + i + 1)
            .unwrap_or_else(|| {
                content.push('\n');
                content.len()
            });
        let mut additions = String::new();
        for (key, value) in DEFAULT_ORCHESTRATION_KEYS {
            if !table_has_key(&content, "agents.orchestration", key) {
                additions.push_str(&format!("{key} = {value}\n"));
            }
        }
        if !additions.is_empty() {
            content.insert_str(insert_at, &additions);
            changed = true;
        }
    } else if let Some(roles_idx) = find_first_role_header(&content) {
        let mut block = format_default_orchestration_block();
        block.push('\n');
        content.insert_str(roles_idx, &block);
        changed = true;
    } else {
        if !content.ends_with('\n') {
            content.push('\n');
        }
        content.push('\n');
        content.push_str(&format_default_orchestration_block());
        changed = true;
    }

    if changed {
        write_atomic(&path, &content)?;
    }
    Ok(())
}

fn find_table_header(content: &str, name: &str) -> Option<usize> {
    let target = format!("[{name}]");
    let mut offset = 0usize;
    for line in content.split_inclusive('\n') {
        let trimmed = line.trim();
        let header = trimmed.split('#').next().unwrap_or("").trim();
        if header == target {
            return Some(offset);
        }
        offset += line.len();
    }
    None
}

fn find_first_role_header(content: &str) -> Option<usize> {
    let mut offset = 0usize;
    for line in content.split_inclusive('\n') {
        let trimmed = line.trim();
        let header = trimmed.split('#').next().unwrap_or("").trim();
        if header.starts_with("[agents.orchestration.roles.") && header.ends_with(']') {
            return Some(offset);
        }
        offset += line.len();
    }
    None
}

fn table_has_key(content: &str, table: &str, key: &str) -> bool {
    let Some(header_idx) = find_table_header(content, table) else {
        return false;
    };
    let after_header = match content[header_idx..].find('\n') {
        Some(rel) => header_idx + rel + 1,
        None => return false,
    };
    for line in content[after_header..].split_inclusive('\n') {
        let trimmed = line.trim();
        if trimmed.starts_with('[') && !trimmed.starts_with('#') {
            break;
        }
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix(key)
            && rest.trim_start().starts_with('=')
        {
            return true;
        }
    }
    false
}

// ---------------------------------------------------------------------------
// Minimal strict RFC 8259 JSON AST for `mcp.json` (the host crate does not
// declare a direct `serde_json` dependency). Preserves key order and exact
// number literals so unrelated MCP server entries remain untouched.
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
enum JsonValue {
    Null,
    Bool(bool),
    Number(String),
    String(String),
    Array(Vec<JsonValue>),
    Object(Vec<(String, JsonValue)>),
}

impl JsonValue {
    fn as_object_mut(&mut self) -> Option<&mut Vec<(String, JsonValue)>> {
        match self {
            JsonValue::Object(entries) => Some(entries),
            _ => None,
        }
    }

    fn object_get(&self, key: &str) -> Option<&JsonValue> {
        match self {
            JsonValue::Object(entries) => entries.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }
}

fn parse_json(input: &str) -> Result<JsonValue, String> {
    let input = input.strip_prefix('\u{feff}').unwrap_or(input);
    let mut parser = JsonParser {
        bytes: input.as_bytes(),
        pos: 0,
    };
    let value = parser.parse_value()?;
    parser.skip_ws();
    if parser.pos != parser.bytes.len() {
        return Err(format!("trailing content at byte {}", parser.pos));
    }
    Ok(value)
}

struct JsonParser<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> JsonParser<'a> {
    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn next(&mut self) -> Option<u8> {
        let b = self.peek()?;
        self.pos += 1;
        Some(b)
    }

    fn skip_ws(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\t' | b'\r' | b'\n')) {
            self.pos += 1;
        }
    }

    fn expect_bytes(&mut self, expected: &[u8]) -> Result<(), String> {
        if self.bytes.get(self.pos..self.pos + expected.len()) == Some(expected) {
            self.pos += expected.len();
            Ok(())
        } else {
            Err(format!("unexpected token at byte {}", self.pos))
        }
    }

    fn parse_value(&mut self) -> Result<JsonValue, String> {
        self.skip_ws();
        match self.peek() {
            Some(b'{') => self.parse_object(),
            Some(b'[') => self.parse_array(),
            Some(b'"') => self.parse_string().map(JsonValue::String),
            Some(b't') => {
                self.expect_bytes(b"true")?;
                Ok(JsonValue::Bool(true))
            }
            Some(b'f') => {
                self.expect_bytes(b"false")?;
                Ok(JsonValue::Bool(false))
            }
            Some(b'n') => {
                self.expect_bytes(b"null")?;
                Ok(JsonValue::Null)
            }
            Some(b'-' | b'0'..=b'9') => self.parse_number().map(JsonValue::Number),
            Some(other) => Err(format!(
                "unexpected byte 0x{other:02x} at byte {}",
                self.pos
            )),
            None => Err("unexpected end of JSON input".to_string()),
        }
    }

    fn parse_object(&mut self) -> Result<JsonValue, String> {
        self.next(); // '{'
        let mut entries = Vec::new();
        self.skip_ws();
        if self.peek() == Some(b'}') {
            self.next();
            return Ok(JsonValue::Object(entries));
        }
        loop {
            self.skip_ws();
            if self.peek() != Some(b'"') {
                return Err(format!("expected object key string at byte {}", self.pos));
            }
            let key = self.parse_string()?;
            self.skip_ws();
            if self.next() != Some(b':') {
                return Err(format!("expected ':' after object key at byte {}", self.pos));
            }
            let value = self.parse_value()?;
            entries.push((key, value));
            self.skip_ws();
            match self.next() {
                Some(b',') => continue,
                Some(b'}') => return Ok(JsonValue::Object(entries)),
                _ => return Err(format!("expected ',' or '}}' at byte {}", self.pos)),
            }
        }
    }

    fn parse_array(&mut self) -> Result<JsonValue, String> {
        self.next(); // '['
        let mut items = Vec::new();
        self.skip_ws();
        if self.peek() == Some(b']') {
            self.next();
            return Ok(JsonValue::Array(items));
        }
        loop {
            items.push(self.parse_value()?);
            self.skip_ws();
            match self.next() {
                Some(b',') => continue,
                Some(b']') => return Ok(JsonValue::Array(items)),
                _ => return Err(format!("expected ',' or ']' at byte {}", self.pos)),
            }
        }
    }

    fn parse_string(&mut self) -> Result<String, String> {
        self.next(); // opening '"'
        let mut out = String::new();
        loop {
            let start = self.pos;
            while let Some(b) = self.peek() {
                if b == b'"' || b == b'\\' {
                    break;
                }
                if b < 0x20 {
                    return Err(format!("unescaped control character at byte {}", self.pos));
                }
                self.pos += 1;
            }
            let slice = &self.bytes[start..self.pos];
            let chunk = std::str::from_utf8(slice)
                .map_err(|_| format!("invalid UTF-8 in string at byte {start}"))?;
            out.push_str(chunk);

            match self.next() {
                Some(b'"') => return Ok(out),
                Some(b'\\') => match self.next() {
                    Some(b'"') => out.push('"'),
                    Some(b'\\') => out.push('\\'),
                    Some(b'/') => out.push('/'),
                    Some(b'b') => out.push('\u{0008}'),
                    Some(b'f') => out.push('\u{000c}'),
                    Some(b'n') => out.push('\n'),
                    Some(b'r') => out.push('\r'),
                    Some(b't') => out.push('\t'),
                    Some(b'u') => {
                        let code = self.parse_hex4()?;
                        if (0xD800..=0xDBFF).contains(&code) {
                            self.expect_bytes(b"\\u")?;
                            let low = self.parse_hex4()?;
                            if !(0xDC00..=0xDFFF).contains(&low) {
                                return Err("invalid UTF-16 low surrogate".to_string());
                            }
                            let scalar = 0x10000
                                + (((code - 0xD800) as u32) << 10)
                                + ((low - 0xDC00) as u32);
                            let ch = char::from_u32(scalar)
                                .ok_or_else(|| "invalid unicode scalar".to_string())?;
                            out.push(ch);
                        } else if (0xDC00..=0xDFFF).contains(&code) {
                            return Err("unexpected UTF-16 low surrogate".to_string());
                        } else {
                            let ch = char::from_u32(code as u32)
                                .ok_or_else(|| "invalid unicode scalar".to_string())?;
                            out.push(ch);
                        }
                    }
                    _ => return Err(format!("invalid escape sequence at byte {}", self.pos)),
                },
                None => return Err("unterminated JSON string".to_string()),
                _ => unreachable!(),
            }
        }
    }

    fn parse_hex4(&mut self) -> Result<u16, String> {
        let mut value = 0u16;
        for _ in 0..4 {
            let b = self
                .next()
                .ok_or_else(|| "incomplete \\u escape".to_string())?;
            let digit = match b {
                b'0'..=b'9' => (b - b'0') as u16,
                b'a'..=b'f' => (b - b'a' + 10) as u16,
                b'A'..=b'F' => (b - b'A' + 10) as u16,
                _ => return Err(format!("invalid hex digit at byte {}", self.pos - 1)),
            };
            value = (value << 4) | digit;
        }
        Ok(value)
    }

    fn parse_number(&mut self) -> Result<String, String> {
        let start = self.pos;
        if self.peek() == Some(b'-') {
            self.pos += 1;
        }
        match self.next() {
            Some(b'0') => {}
            Some(b'1'..=b'9') => {
                while matches!(self.peek(), Some(b'0'..=b'9')) {
                    self.pos += 1;
                }
            }
            _ => return Err(format!("invalid number at byte {start}")),
        }
        if self.peek() == Some(b'.') {
            self.pos += 1;
            if !matches!(self.next(), Some(b'0'..=b'9')) {
                return Err(format!("invalid fraction in number at byte {}", self.pos));
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            self.pos += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            if !matches!(self.next(), Some(b'0'..=b'9')) {
                return Err(format!("invalid exponent in number at byte {}", self.pos));
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        Ok(std::str::from_utf8(&self.bytes[start..self.pos])
            .expect("ASCII number bytes are valid UTF-8")
            .to_string())
    }
}

fn format_json_pretty(value: &JsonValue) -> String {
    let mut out = String::new();
    write_json_pretty(value, 0, &mut out);
    out
}

fn write_json_pretty(value: &JsonValue, indent: usize, out: &mut String) {
    match value {
        JsonValue::Null => out.push_str("null"),
        JsonValue::Bool(true) => out.push_str("true"),
        JsonValue::Bool(false) => out.push_str("false"),
        JsonValue::Number(num) => out.push_str(num),
        JsonValue::String(s) => write_json_string(s, out),
        JsonValue::Array(items) => {
            if items.is_empty() {
                out.push_str("[]");
                return;
            }
            out.push_str("[\n");
            for (i, item) in items.iter().enumerate() {
                push_indent(indent + 1, out);
                write_json_pretty(item, indent + 1, out);
                if i + 1 < items.len() {
                    out.push(',');
                }
                out.push('\n');
            }
            push_indent(indent, out);
            out.push(']');
        }
        JsonValue::Object(entries) => {
            if entries.is_empty() {
                out.push_str("{}");
                return;
            }
            out.push_str("{\n");
            for (i, (key, val)) in entries.iter().enumerate() {
                push_indent(indent + 1, out);
                write_json_string(key, out);
                out.push_str(": ");
                write_json_pretty(val, indent + 1, out);
                if i + 1 < entries.len() {
                    out.push(',');
                }
                out.push('\n');
            }
            push_indent(indent, out);
            out.push('}');
        }
    }
}

fn push_indent(level: usize, out: &mut String) {
    for _ in 0..level {
        out.push_str("  ");
    }
}

fn write_json_string(s: &str, out: &mut String) {
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{0008}' => out.push_str("\\b"),
            '\u{000c}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                out.push_str(&format!("\\u{:04x}", c as u32));
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

#[cfg(test)]
mod tests {
    use super::*;

    fn os(value: &str) -> Option<std::ffi::OsString> {
        Some(std::ffi::OsString::from(value))
    }

    #[test]
    fn judge_default_effort_is_xhigh_and_reviewer_unchanged() {
        // The judge runs on a Gemini route (`magpie:agy-cli/gemini-4-neon` in
        // user config), whose capability ladder tops out at `xhigh`; offering
        // `max` there would send an effort the provider rejects. The reviewer
        // seed binds no model at all (roles inherit the main/session model;
        // the DeepSeek autoreview route's `max` default lives in kernel
        // config, not this seed), so its neutral `high` default stays
        // model-agnostic and correct.
        fn role_effort(block: &str, role: &str) -> Option<String> {
            let header = format!("[agents.orchestration.roles.{role}]\n");
            let start = block.find(&header)? + header.len();
            let section = &block[start..];
            let section = section.split("\n[").next().unwrap_or(section);
            section.lines().find_map(|line| {
                line.trim()
                    .strip_prefix("effort = \"")
                    .and_then(|rest| rest.strip_suffix('"'))
                    .map(str::to_string)
            })
        }
        assert_eq!(role_effort(DEFAULT_ROLE_BLOCK, "judge").as_deref(), Some("xhigh"));
        assert_eq!(role_effort(DEFAULT_ROLE_BLOCK, "reviewer").as_deref(), Some("high"));
        // No seeded role binds a model, reviewer included: there is no
        // DeepSeek binding to align to `max` here.
        assert!(!DEFAULT_ROLE_BLOCK.contains("\nmodel ="));
    }

    #[test]
    fn oiio_home_is_bridged_into_jcode_home() {
        let resolved = Some(PathBuf::from("/h/.oiio"));
        // Neither explicit: export the resolved home.
        assert_eq!(
            jcode_home_value_to_export(None, None, resolved.clone()),
            Some(PathBuf::from("/h/.oiio").into_os_string())
        );
        // OIIO_HOME only: bridge it (the kernel reads JCODE_HOME).
        assert_eq!(
            jcode_home_value_to_export(os("/x"), None, resolved.clone()),
            Some(std::ffi::OsString::from("/x"))
        );
        // Empty OIIO_HOME counts as unset.
        assert_eq!(
            jcode_home_value_to_export(os(""), None, resolved.clone()),
            Some(PathBuf::from("/h/.oiio").into_os_string())
        );
        // Explicit JCODE_HOME always wins and is never overwritten.
        assert_eq!(jcode_home_value_to_export(os("/x"), os("/y"), resolved.clone()), None);
        assert_eq!(jcode_home_value_to_export(None, os("/y"), resolved), None);
    }

    #[test]
    fn empty_dir_initializes_mcp_json_and_prompt_overlay() {
        let dir = tempfile::tempdir().unwrap();
        let exe = Path::new(r"D:\Portable\OiiO\OiiO.exe");

        ensure_mcp_config_for_exe(dir.path(), exe).unwrap();
        ensure_prompt_overlay(dir.path()).unwrap();

        let mcp_raw = std::fs::read_to_string(dir.path().join("mcp.json")).unwrap();
        let root = parse_json(&mcp_raw).unwrap();
        let servers = root.object_get("servers").unwrap();
        let oiio_ask = servers.object_get("oiio-ask").unwrap();

        assert_eq!(
            oiio_ask.object_get("command"),
            Some(&JsonValue::String(r"D:\Portable\OiiO\OiiO.exe".to_string()))
        );
        assert_eq!(
            oiio_ask.object_get("args"),
            Some(&JsonValue::Array(vec![JsonValue::String(
                "--ask-mcp".to_string()
            )]))
        );
        assert_eq!(
            oiio_ask.object_get("env"),
            Some(&JsonValue::Object(Vec::new()))
        );
        assert_eq!(oiio_ask.object_get("shared"), Some(&JsonValue::Bool(true)));
        assert_eq!(
            oiio_ask.object_get("timeout_secs"),
            Some(&JsonValue::Number("1800".to_string()))
        );
        assert!(mcp_raw.ends_with('\n'));

        let overlay = std::fs::read_to_string(dir.path().join("prompt-overlay.md")).unwrap();
        assert_eq!(overlay, BUILTIN_PROMPT_OVERLAY);
    }

    #[test]
    fn preserves_existing_other_mcp_servers_and_top_level_fields() {
        let dir = tempfile::tempdir().unwrap();
        let initial = r#"{
  "version": 2,
  "servers": {
    "node_repl": {
      "command": "node",
      "args": ["repl.js"],
      "env": { "NODE_ENV": "production" }
    },
    "quota_line": {
      "command": "quota-mcp",
      "args": [],
      "timeout_secs": 30
    }
  }
}
"#;
        std::fs::write(dir.path().join("mcp.json"), initial).unwrap();

        let exe = Path::new("/opt/oiio/oiio");
        ensure_mcp_config_for_exe(dir.path(), exe).unwrap();

        let updated_raw = std::fs::read_to_string(dir.path().join("mcp.json")).unwrap();
        let root = parse_json(&updated_raw).unwrap();
        assert_eq!(
            root.object_get("version"),
            Some(&JsonValue::Number("2".to_string()))
        );

        let servers = root.object_get("servers").unwrap();
        assert!(servers.object_get("node_repl").is_some());
        assert_eq!(
            servers
                .object_get("node_repl")
                .unwrap()
                .object_get("env")
                .unwrap()
                .object_get("NODE_ENV"),
            Some(&JsonValue::String("production".to_string()))
        );
        assert_eq!(
            servers
                .object_get("quota_line")
                .unwrap()
                .object_get("timeout_secs"),
            Some(&JsonValue::Number("30".to_string()))
        );
        assert_eq!(
            servers
                .object_get("oiio-ask")
                .unwrap()
                .object_get("command"),
            Some(&JsonValue::String("/opt/oiio/oiio".to_string()))
        );
    }

    #[test]
    fn migrates_legacy_python_oiio_ask_and_preserves_enabled_disabled() {
        let dir = tempfile::tempdir().unwrap();
        let initial = r#"{
  "servers": {
    "oiio-ask": {
      "command": "python",
      "args": ["C:\\Users\\Alice\\tools\\OiiO-Ask\\server.py"],
      "env": { "OIIO_ASK_DEBUG": "1" },
      "enabled": true,
      "disabled": false,
      "timeout_secs": 60
    }
  }
}
"#;
        std::fs::write(dir.path().join("mcp.json"), initial).unwrap();

        let exe = Path::new(r"E:\Apps\OiiO\OiiO.exe");
        ensure_mcp_config_for_exe(dir.path(), exe).unwrap();

        let updated_raw = std::fs::read_to_string(dir.path().join("mcp.json")).unwrap();
        let root = parse_json(&updated_raw).unwrap();
        let oiio_ask = root
            .object_get("servers")
            .unwrap()
            .object_get("oiio-ask")
            .unwrap();

        assert_eq!(
            oiio_ask.object_get("command"),
            Some(&JsonValue::String(r"E:\Apps\OiiO\OiiO.exe".to_string()))
        );
        assert_eq!(
            oiio_ask.object_get("args"),
            Some(&JsonValue::Array(vec![JsonValue::String(
                "--ask-mcp".to_string()
            )]))
        );
        assert_eq!(oiio_ask.object_get("shared"), Some(&JsonValue::Bool(true)));
        assert_eq!(
            oiio_ask
                .object_get("env")
                .unwrap()
                .object_get("OIIO_ASK_DEBUG"),
            Some(&JsonValue::String("1".to_string()))
        );
        assert_eq!(
            oiio_ask.object_get("timeout_secs"),
            Some(&JsonValue::Number("60".to_string()))
        );
        assert_eq!(oiio_ask.object_get("enabled"), Some(&JsonValue::Bool(true)));
        assert_eq!(
            oiio_ask.object_get("disabled"),
            Some(&JsonValue::Bool(false))
        );
    }

    #[test]
    fn parses_mcp_json_with_utf8_bom() {
        let dir = tempfile::tempdir().unwrap();
        let mcp_path = dir.path().join("mcp.json");
        let with_bom = "\u{feff}{\n  \"servers\": {\n    \"node_repl\": {\n      \"command\": \"node\",\n      \"args\": []\n    }\n  }\n}\n";
        std::fs::write(&mcp_path, with_bom).unwrap();

        let exe = Path::new(r"D:\OiiO\OiiO.exe");
        ensure_mcp_config_for_exe(dir.path(), exe).unwrap();

        let updated = std::fs::read_to_string(&mcp_path).unwrap();
        let root = parse_json(&updated).unwrap();
        let servers = root.object_get("servers").unwrap();
        assert!(servers.object_get("node_repl").is_some());
        assert_eq!(
            servers
                .object_get("oiio-ask")
                .unwrap()
                .object_get("command"),
            Some(&JsonValue::String(r"D:\OiiO\OiiO.exe".to_string()))
        );

        // BOM-only file is treated as empty and initialized cleanly.
        std::fs::write(&mcp_path, "\u{feff}   \r\n").unwrap();
        ensure_mcp_config_for_exe(dir.path(), exe).unwrap();
        let reinit = std::fs::read_to_string(&mcp_path).unwrap();
        let root2 = parse_json(&reinit).unwrap();
        assert_eq!(
            root2
                .object_get("servers")
                .unwrap()
                .object_get("oiio-ask")
                .unwrap()
                .object_get("command"),
            Some(&JsonValue::String(r"D:\OiiO\OiiO.exe".to_string()))
        );
    }

    #[test]
    fn updates_moved_portable_exe_path_and_is_idempotent() {
        let dir = tempfile::tempdir().unwrap();
        let mcp_path = dir.path().join("mcp.json");

        let old_exe = Path::new(r"C:\OldDir\OiiO.exe");
        ensure_mcp_config_for_exe(dir.path(), old_exe).unwrap();

        // Simulate portable rename / upgrade with custom executable name carrying --ask-mcp.
        let new_exe = Path::new(r"D:\NewDir\OiiO-v2.exe");
        ensure_mcp_config_for_exe(dir.path(), new_exe).unwrap();

        let after_move = std::fs::read_to_string(&mcp_path).unwrap();
        let root = parse_json(&after_move).unwrap();
        assert_eq!(
            root.object_get("servers")
                .unwrap()
                .object_get("oiio-ask")
                .unwrap()
                .object_get("command"),
            Some(&JsonValue::String(r"D:\NewDir\OiiO-v2.exe".to_string()))
        );

        // Also verify migration triggered solely by native executable filename.
        let name_only = r#"{
  "servers": {
    "oiio-ask": {
      "command": "/prev/jcode-desktop",
      "args": []
    }
  }
}
"#;
        std::fs::write(&mcp_path, name_only).unwrap();
        ensure_mcp_config_for_exe(dir.path(), new_exe).unwrap();
        let after_name_migration = std::fs::read_to_string(&mcp_path).unwrap();
        let root2 = parse_json(&after_name_migration).unwrap();
        assert_eq!(
            root2
                .object_get("servers")
                .unwrap()
                .object_get("oiio-ask")
                .unwrap()
                .object_get("command"),
            Some(&JsonValue::String(r"D:\NewDir\OiiO-v2.exe".to_string()))
        );

        // Idempotent second run must not rewrite the file contents.
        let mtime_before = std::fs::metadata(&mcp_path).unwrap().modified().unwrap();
        let raw_before = std::fs::read_to_string(&mcp_path).unwrap();
        ensure_mcp_config_for_exe(dir.path(), new_exe).unwrap();
        let mtime_after = std::fs::metadata(&mcp_path).unwrap().modified().unwrap();
        let raw_after = std::fs::read_to_string(&mcp_path).unwrap();
        assert_eq!(raw_before, raw_after);
        assert_eq!(mtime_before, mtime_after);
    }

    #[test]
    fn does_not_overwrite_unrelated_custom_oiio_ask_command() {
        let dir = tempfile::tempdir().unwrap();
        let initial = r#"{
  "servers": {
    "oiio-ask": {
      "command": "/usr/local/bin/my-custom-ask",
      "args": ["--stdio"],
      "env": {}
    }
  }
}
"#;
        let mcp_path = dir.path().join("mcp.json");
        std::fs::write(&mcp_path, initial).unwrap();

        ensure_mcp_config_for_exe(dir.path(), Path::new(r"D:\OiiO\OiiO.exe")).unwrap();

        let after = std::fs::read_to_string(&mcp_path).unwrap();
        assert_eq!(after, initial);
    }

    #[test]
    fn does_not_corrupt_invalid_mcp_json() {
        let dir = tempfile::tempdir().unwrap();
        let broken = "{ \"servers\": { \"broken\": [1, 2, }";
        let mcp_path = dir.path().join("mcp.json");
        std::fs::write(&mcp_path, broken).unwrap();

        ensure_mcp_config_for_exe(dir.path(), Path::new(r"D:\OiiO\OiiO.exe")).unwrap();

        let after = std::fs::read_to_string(&mcp_path).unwrap();
        assert_eq!(after, broken);
    }

    #[test]
    fn does_not_overwrite_when_root_or_servers_has_wrong_json_type() {
        let dir = tempfile::tempdir().unwrap();
        let mcp_path = dir.path().join("mcp.json");

        let array_root = "[\"not\", \"an\", \"object\"]";
        std::fs::write(&mcp_path, array_root).unwrap();
        ensure_mcp_config_for_exe(dir.path(), Path::new(r"D:\OiiO\OiiO.exe")).unwrap();
        assert_eq!(std::fs::read_to_string(&mcp_path).unwrap(), array_root);

        let bad_servers = "{ \"servers\": \"invalid\" }";
        std::fs::write(&mcp_path, bad_servers).unwrap();
        ensure_mcp_config_for_exe(dir.path(), Path::new(r"D:\OiiO\OiiO.exe")).unwrap();
        assert_eq!(std::fs::read_to_string(&mcp_path).unwrap(), bad_servers);
    }

    #[test]
    fn prompt_overlay_preserves_non_empty_and_seeds_empty_or_whitespace() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("prompt-overlay.md");

        // User-authored non-empty content must never be overwritten.
        let custom = "# My custom instructions\nAlways answer in haiku.\n";
        std::fs::write(&path, custom).unwrap();
        ensure_prompt_overlay(dir.path()).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), custom);

        // Empty file gets seeded.
        std::fs::write(&path, "").unwrap();
        ensure_prompt_overlay(dir.path()).unwrap();
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            BUILTIN_PROMPT_OVERLAY
        );

        // Whitespace-only file gets seeded.
        std::fs::write(&path, "   \r\n\t  \n").unwrap();
        ensure_prompt_overlay(dir.path()).unwrap();
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            BUILTIN_PROMPT_OVERLAY
        );
    }

    #[test]
    fn ensure_config_roles_seeds_strict_coordinator_and_preserves_explicit_false() {
        let dir = tempfile::tempdir().unwrap();
        let cfg_path = dir.path().join("config.toml");

        // Empty/missing config gets all governance keys and 6 roles including operator.
        ensure_config_roles(dir.path()).unwrap();
        let seeded = std::fs::read_to_string(&cfg_path).unwrap();
        assert_valid_toml_structure(&seeded);
        assert!(seeded.contains("[agents.orchestration]"));
        assert!(seeded.contains("strict_coordinator = true"));
        assert!(seeded.contains("auto_review = true"));
        assert!(seeded.contains("auto_judge = false"));
        assert!(seeded.contains("isolate_parallel_worktrees = true"));
        assert!(seeded.contains("audit_ops_commands = true"));
        assert!(seeded.contains("max_worker_budget_tokens = 2000000"));
        for role in ["builder", "judge", "operator", "oracle", "reviewer", "scout"] {
            assert!(
                seeded.contains(&format!("[agents.orchestration.roles.{role}]")),
                "missing role {role} in seeded config"
            );
        }
        assert!(seeded.contains("access = \"ops\""));

        // Explicit user values must never be overwritten.
        let explicit_false =
            "[agents]\nswarm_effort = \"high\"\n\n[agents.orchestration]\nstrict_coordinator = false\nauto_review = false\nmax_worker_budget_tokens = 500000\n\n[agents.orchestration.roles.builder]\nmodel = \"magpie:agy-cli/custom-model\"\naccess = \"edit\"\n";
        std::fs::write(&cfg_path, explicit_false).unwrap();
        ensure_config_roles(dir.path()).unwrap();
        let after = std::fs::read_to_string(&cfg_path).unwrap();
        assert_valid_toml_structure(&after);
        assert!(after.contains("strict_coordinator = false"));
        assert!(!after.contains("strict_coordinator = true"));
        assert!(after.contains("auto_review = false"));
        assert!(!after.contains("auto_review = true"));
        assert!(after.contains("max_worker_budget_tokens = 500000"));
        assert!(after.contains("model = \"magpie:agy-cli/custom-model\""));
        // Missing governance keys and operator role are incrementally added.
        assert!(after.contains("auto_judge = false"));
        assert!(after.contains("isolate_parallel_worktrees = true"));
        assert!(after.contains("audit_ops_commands = true"));
        assert!(after.contains("[agents.orchestration.roles.operator]"));
        assert!(after.contains("access = \"ops\""));
        assert!(after.contains("五步闭环"));
    }

    #[test]
    fn ensure_config_roles_upgrades_v1_config_without_orchestration_table_and_is_idempotent() {
        let dir = tempfile::tempdir().unwrap();
        let cfg_path = dir.path().join("config.toml");

        let v1_cfg = r#"[agents]
swarm_effort = "medium"
swarm_max_concurrent_agents = 2

[agents.orchestration.roles.builder]
model = "magpie:agy-cli/my-builder"
effort = "high"
access = "edit"

[agents.orchestration.roles.reviewer]
model = "magpie:agy-cli/my-reviewer"
effort = "xhigh"
access = "verify"
"#;
        std::fs::write(&cfg_path, v1_cfg).unwrap();

        ensure_config_roles(dir.path()).unwrap();
        let first = std::fs::read_to_string(&cfg_path).unwrap();
        assert_valid_toml_structure(&first);
        assert!(first.contains("swarm_effort = \"medium\""));
        assert!(first.contains("swarm_max_concurrent_agents = 2"));
        assert!(first.contains("model = \"magpie:agy-cli/my-builder\""));
        assert!(first.contains("model = \"magpie:agy-cli/my-reviewer\""));
        assert!(first.contains("[agents.orchestration]"));
        assert!(first.contains("strict_coordinator = true"));
        assert!(first.contains("isolate_parallel_worktrees = true"));
        assert!(first.contains("audit_ops_commands = true"));
        assert!(first.contains("max_worker_budget_tokens = 2000000"));
        assert!(first.contains("[agents.orchestration.roles.operator]"));

        // Second run must be completely idempotent.
        ensure_config_roles(dir.path()).unwrap();
        let second = std::fs::read_to_string(&cfg_path).unwrap();
        assert_eq!(first, second);
    }

    #[test]
    fn ensure_prompt_overlay_upgrades_unmodified_v1_and_preserves_custom() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("prompt-overlay.md");

        // Unmodified v1 overlay (including CRLF) upgrades smoothly to v2.
        let v1_crlf = LEGACY_PROMPT_OVERLAY_V1.replace('\n', "\r\n");
        std::fs::write(&path, v1_crlf).unwrap();
        ensure_prompt_overlay(dir.path()).unwrap();
        let upgraded = std::fs::read_to_string(&path).unwrap();
        assert_eq!(upgraded, BUILTIN_PROMPT_OVERLAY);
        assert!(upgraded.contains("Vibe Coding 开发与受控运维编排准则"));
        assert!(upgraded.contains("operator"));
        assert!(upgraded.contains("输出语言要求（最高优先级）"));

        // User-extended overlay based on v1 must be preserved untouched.
        let extended = format!("{LEGACY_PROMPT_OVERLAY_V1}\n## 我的自定义规则\nAlways test.\n");
        std::fs::write(&path, &extended).unwrap();
        ensure_prompt_overlay(dir.path()).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), extended);
    }

    /// Structural TOML validator for unit tests (the host crate does not depend
    /// on the `toml` crate directly). Checks table header uniqueness, per-table
    /// key uniqueness, basic `key = value` syntax, and balanced quotes.
    fn assert_valid_toml_structure(input: &str) {
        use std::collections::{HashMap, HashSet};

        let mut seen_tables: HashSet<String> = HashSet::new();
        let mut keys_by_table: HashMap<String, HashSet<String>> = HashMap::new();
        let mut current_table = String::new();

        for (line_idx, raw_line) in input.lines().enumerate() {
            let line = raw_line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            if line.starts_with('[') && line.ends_with(']') {
                let table = line[1..line.len() - 1].trim().to_string();
                assert!(
                    !table.is_empty(),
                    "line {}: empty TOML table header",
                    line_idx + 1
                );
                assert!(
                    seen_tables.insert(table.clone()),
                    "line {}: duplicate TOML table [{table}]",
                    line_idx + 1
                );
                current_table = table;
                continue;
            }
            let Some((key, value)) = line.split_once('=') else {
                panic!("line {}: expected key = value, got: {line}", line_idx + 1);
            };
            let key = key.trim();
            let value = value.trim();
            assert!(!key.is_empty(), "line {}: empty TOML key", line_idx + 1);
            assert!(
                !value.is_empty(),
                "line {}: empty TOML value for {key}",
                line_idx + 1
            );
            assert!(
                !key.contains(' '),
                "line {}: invalid unquoted key {key:?}",
                line_idx + 1
            );
            let table_keys = keys_by_table.entry(current_table.clone()).or_default();
            assert!(
                table_keys.insert(key.to_string()),
                "line {}: duplicate key {key} in table [{current_table}]",
                line_idx + 1
            );
            if value.starts_with('"') {
                assert!(
                    value.len() >= 2 && value.ends_with('"'),
                    "line {}: unbalanced quotes in value for {key}: {value}",
                    line_idx + 1
                );
            }
        }
    }

    #[test]
    fn ensure_config_roles_preserves_unlimited_zero_budget_and_governance_overrides() {
        let dir = tempfile::tempdir().unwrap();
        let initial = "\
[agents]
swarm_model = \"gpt-5.4\"
swarm_root_effort = \"high\"
swarm_effort = \"low\"
swarm_max_concurrent_agents = 4

[agents.orchestration]
strict_coordinator = false
auto_review = true
auto_judge = true
isolate_parallel_worktrees = false
audit_ops_commands = false
max_worker_budget_tokens = 0 # unlimited

[agents.orchestration.roles.operator]
effort = \"high\"
access = \"ops\"
";
        let config_path = dir.path().join("config.toml");
        std::fs::write(&config_path, initial).unwrap();

        ensure_config_roles(dir.path()).unwrap();

        let after = std::fs::read_to_string(&config_path).unwrap();
        assert!(after.contains("max_worker_budget_tokens = 0 # unlimited"));
        assert!(!after.contains("max_worker_budget_tokens = 2000000"));
        assert!(after.contains("auto_judge = true"));
        assert!(after.contains("audit_ops_commands = false"));
        assert!(after.contains("strict_coordinator = false"));
    }
}
