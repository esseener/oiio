//! Seed oiio-only defaults that live outside the binaries: the cost-aware
//! orchestration prompt and the default workflow roles. Existing user-authored
//! prompts and roles are preserved; only missing files/sections are created and
//! a prompt previously written by oiio is refreshed on upgrade.

use std::path::{Path, PathBuf};

const BUILTIN_SWARM_PROMPT: &str = include_str!("../../docs/oiio-swarm-prompt.md");

const DEFAULT_ROLE_BLOCK: &str = r#"[agents.orchestration.roles.builder]
effort = "high"
access = "edit"
description = "唯一实现角色：仅修改分配给你的互斥文件范围，先读现有约定再改，运行最小相关测试；返回改动文件、命令+退出码、风险；不要派发其他 worker。"

[agents.orchestration.roles.judge]
effort = "xhigh"
access = "read_only"
description = "最终验收角色：仅在 L3 高风险、reviewer 与 builder 结论冲突或用户要求严格验收时使用；对照原始需求与证据给出通过/不通过与未验证项。"

[agents.orchestration.roles.oracle]
effort = "high"
access = "read_only"
description = "升级仲裁角色：仅用于架构决策、连续 2 次修复失败、跨系统/安全/性能高风险判断；只读分析，给出结论、权衡与风险，不写文件。"

[agents.orchestration.roles.reviewer]
effort = "high"
access = "verify"
description = "验证审查角色：仅用于多文件/核心逻辑改动的集成审查；只读不改文件，检查 diff 并运行验证命令，按严重度返回具体 findings + 命令退出码。"

[agents.orchestration.roles.scout]
effort = "low"
access = "read_only"
description = "只读侦察角色：仅在代码区域/文档不熟悉时使用；精确定位并返回不超过 10 条关键证据（路径:行号+结论），不写方案、不改文件。"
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

fn env_non_empty(name: &str) -> bool {
    std::env::var_os(name).is_some_and(|value| !value.is_empty())
}

/// Point the kernel at the OiiO home without touching the kernel repo:
/// when neither `OIIO_HOME` nor `JCODE_HOME` was explicitly provided, export
/// the resolved home (normally `~/.oiio`, after first-run migration) as
/// `JCODE_HOME` in this process, so every `jcode.exe` and
/// `jcode-harness-api-bridge.exe` spawned from here inherits it.
/// Explicit values (tests, CLI isolation) are never overwritten.
fn export_jcode_home_env() {
    if env_non_empty("OIIO_HOME") || env_non_empty("JCODE_HOME") {
        return;
    }
    let Some(home) = jcode_dir() else { return };
    // Called once from `ensure()` on the host main thread before any
    // runtime/UI thread is spawned, so no other thread can be reading the
    // environment concurrently yet.
    unsafe { std::env::set_var("JCODE_HOME", &home) };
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
    Ok(())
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

fn ensure_config_roles(dir: &Path) -> std::io::Result<()> {
    let path = dir.join("config.toml");
    let mut content = std::fs::read_to_string(&path).unwrap_or_default();
    let mut changed = false;

    // Missing file: write a minimal config with both agent defaults and roles.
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
        out.push_str(DEFAULT_ROLE_BLOCK);
        std::fs::write(&path, out)?;
        return Ok(());
    }

    // Existing config: add missing [agents] defaults without touching values
    // the user already set, and insert them directly under the [agents] header.
    if let Some(header_idx) = find_table_header(&content, "agents") {
        let line_end = content[header_idx..].find('\n').map(|i| header_idx + i + 1);
        if let Some(insert_at) = line_end {
            let mut additions = String::new();
            for (key, value) in DEFAULT_AGENT_KEYS {
                let present = content.lines().any(|line| {
                    line.trim_start().starts_with(&format!("{key} ="))
                        || line.trim_start().starts_with(&format!("{key}="))
                });
                if !present {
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
        }
    } else {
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

    if !content.contains("[agents.orchestration.roles.") {
        if !content.ends_with('\n') {
            content.push('\n');
        }
        content.push('\n');
        content.push_str(DEFAULT_ROLE_BLOCK);
        changed = true;
    }

    if changed {
        std::fs::write(&path, content)?;
    }
    Ok(())
}

fn find_table_header(content: &str, name: &str) -> Option<usize> {
    let mut offset = 0usize;
    for line in content.split_inclusive('\n') {
        let trimmed = line.trim();
        let header = trimmed.split('#').next().unwrap_or("").trim();
        if header == format!("[{name}]") {
            return Some(offset);
        }
        offset += line.len();
    }
    None
}
