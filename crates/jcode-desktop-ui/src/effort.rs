//! Reasoning effort: the selectable ladder for the serving model, stepping
//! for the fast effort keys, and those keys themselves.
//!
//! The ladder comes from `jcode-provider-core`, the same source the TUI uses,
//! so `/effort`, the effort pill menu, and Alt+Left/Right offer exactly the
//! levels the provider accepts. The keys come from the user's Jcode
//! `[keybindings] effort_increase / effort_decrease`, so one setting drives
//! both clients.

use gpui::{App, KeyBinding, Keystroke};

gpui::actions!(effort, [IncreaseEffort, DecreaseEffort]);

/// Offered before the serving model is known, e.g. while a session attaches.
const FALLBACK_LADDER: &[&str] = &["none", "minimal", "low", "medium", "high", "xhigh", "max"];

/// Levels the serving model accepts, weakest first. Empty when the provider
/// has no effort control. Swarm modes follow the real levels, as in the TUI.
pub(crate) fn ladder(provider: Option<&str>, model: Option<&str>) -> Vec<&'static str> {
    ladder_for_route(provider, None, model)
}

/// Route-aware ladder: named custom profiles in config.toml may expose effort
/// and Swarm even when provider-name heuristics know nothing about them.
pub(crate) fn ladder_for_route(
    provider: Option<&str>,
    api_method: Option<&str>,
    model: Option<&str>,
) -> Vec<&'static str> {
    let model = model.map(str::trim).filter(|model| !model.is_empty());
    let Some(model) = model else {
        return FALLBACK_LADDER.to_vec();
    };
    // Desktop model ids can carry a route prefix (`openai:gpt-5.6`) or a
    // provider pin (`claude-opus-4-8@anthropic`); inference keys on the bare id.
    let (prefix, bare) = match model.split_once(':') {
        Some((prefix, bare)) if !prefix.contains('/') => (Some(prefix), bare),
        _ => (None, model),
    };
    let bare = bare.split('@').next().unwrap_or(bare);
    let provider = provider
        .map(str::trim)
        .filter(|provider| !provider.is_empty())
        .or(prefix);
    // Known model families decide first (with family caps), even on custom
    // routes: a `[providers.magpie]` profile declaring reasoning support
    // must not swallow a Gemini route's `xhigh` into the DeepSeek ladder.
    let inferred = family_first_ladder(provider, bare, false);
    if !inferred.is_empty() {
        return inferred;
    }
    if !cfg!(test) {
        let providers = &jcode_base::config::config().providers;
        if let Some(ladder) = named_provider_ladder(providers, provider, api_method, prefix, bare)
        {
            return ladder;
        }
    }
    inferred
}

/// Family-first ladder resolution (pure; no host config read): a known
/// model family's inferred ladder decides, with family caps applied
/// (Gemini routes top out at `xhigh` without `max`; DeepSeek routes top
/// out at `max` without `xhigh`). Only when the family is unknown (empty
/// inferred ladder) does a custom provider profile declaring reasoning
/// support contribute the DeepSeek ladder.
pub(crate) fn family_first_ladder(
    provider: Option<&str>,
    bare_model: &str,
    custom_provider_supports_reasoning: bool,
) -> Vec<&'static str> {
    let inferred = jcode_provider_core::inferred_reasoning_efforts(provider, Some(bare_model));
    // A custom route prefix (`magpie:agy-cli/gemini-4-neon`) can make the
    // provider-scoped inference miss the family; retry on the model-name
    // leaf alone before giving up on the family.
    let leaf = bare_model.rsplit('/').next().unwrap_or(bare_model);
    let inferred = if inferred.is_empty() {
        jcode_provider_core::inferred_reasoning_efforts(None, Some(leaf))
    } else {
        inferred
    };
    // Gemini routes are only inferred under the `antigravity` provider
    // (`agy-cli/gemini-4-neon`); probe that branch for Gemini-named leaves
    // the custom-provider inference missed.
    let inferred = if inferred.is_empty()
        && bare_model.to_ascii_lowercase().contains("gemini")
    {
        // The antigravity branch splits a trailing effort suffix
        // (`gemini-4-neon-low`); probe with `-low` so suffix-less route
        // names still resolve to the family ladder.
        let probe = format!("{leaf}-low");
        jcode_provider_core::inferred_reasoning_efforts(Some("antigravity"), Some(&probe))
    } else {
        inferred
    };
    if !inferred.is_empty() {
        return apply_family_caps(bare_model, inferred);
    }
    if custom_provider_supports_reasoning {
        jcode_provider_core::DEEPSEEK_SELECTABLE_EFFORTS.to_vec()
    } else {
        inferred
    }
}

fn apply_family_caps(bare_model: &str, ladder: Vec<&'static str>) -> Vec<&'static str> {
    let lower = bare_model.to_ascii_lowercase();
    let mut ladder = ladder;
    if lower.contains("gemini") {
        ladder.retain(|level| *level != "max");
    }
    if lower.contains("deepseek") {
        ladder.retain(|level| *level != "xhigh");
    }
    ladder
}

/// Resolve a `[providers.<id>]` profile by route identity and mirror the
/// runtime's exact effort-capability priority. `None` means the profile has no
/// explicit capability answer and callers should fall back to model heuristics.
fn named_provider_ladder(
    providers: &std::collections::BTreeMap<String, jcode_base::config::NamedProviderConfig>,
    provider: Option<&str>,
    api_method: Option<&str>,
    model_prefix: Option<&str>,
    bare_model: &str,
) -> Option<Vec<&'static str>> {
    let strip = |value: &str| {
        let lower = value.to_ascii_lowercase();
        for prefix in ["openai-compatible:", "anthropic-compatible:"] {
            if lower.starts_with(prefix) {
                return value[prefix.len()..].to_string();
            }
        }
        value.to_string()
    };
    let trimmed = |value: Option<&str>| {
        value
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
    };
    let mut candidates: Vec<String> = Vec::new();
    if let Some(api_method) = trimmed(api_method) {
        candidates.push(strip(&api_method));
    }
    if let Some(provider) = trimmed(provider) {
        candidates.push(strip(&provider));
        candidates.push(provider);
    }
    if let Some(prefix) = trimmed(model_prefix) {
        candidates.push(prefix);
    }
    let (profile_id, profile) = candidates.iter().find_map(|candidate| {
        providers
            .iter()
            .find(|(id, _)| id.eq_ignore_ascii_case(candidate))
    })?;
    let model_id = bare_model
        .split_once(':')
        .filter(|(p, _)| p.eq_ignore_ascii_case(profile_id))
        .map_or(bare_model, |(_, rest)| rest);
    let model_reasoning = profile
        .models
        .iter()
        .find(|m| m.id.eq_ignore_ascii_case(model_id))
        .and_then(|m| m.reasoning);
    if model_reasoning == Some(false) {
        return Some(Vec::new());
    }
    if profile.supports_reasoning_effort == Some(true) {
        return Some(jcode_provider_core::DEEPSEEK_SELECTABLE_EFFORTS.to_vec());
    }
    if model_reasoning == Some(true) {
        return Some(jcode_provider_core::OPENAI_SELECTABLE_EFFORTS.to_vec());
    }
    if profile.supports_reasoning_effort == Some(false) {
        return Some(Vec::new());
    }
    None
}

/// The next level in `direction` (positive = stronger), or `None` at either
/// end. With no known current level, stepping starts from `medium`, the
/// providers' usual default, so one press lands on high or low.
pub(crate) fn step(
    ladder: &[&'static str],
    current: Option<&str>,
    direction: i8,
) -> Option<&'static str> {
    let current = current.map(str::trim);
    let index = match current.and_then(|current| ladder.iter().position(|level| *level == current))
    {
        Some(index) => index,
        // Unset or unknown: treat medium as current. A ladder without medium
        // starts from its weakest rung on the first press either way.
        None => match ladder.iter().position(|level| *level == "medium") {
            Some(medium) => medium,
            None => return ladder.first().copied(),
        },
    };
    let target = if direction > 0 {
        index + 1
    } else {
        index.checked_sub(1)?
    };
    ladder.get(target).copied()
}

/// Friendly name for status copy, e.g. `xhigh` reads `xHigh`.
pub(crate) fn label(effort: &str) -> &str {
    match effort {
        "none" => "None",
        "minimal" => "Minimal",
        "low" => "Low",
        "medium" => "Medium",
        "high" => "High",
        "xhigh" => "xHigh",
        "max" => "Max",
        "persistent" => "Persistent",
        "swarm" => "Swarm",
        "swarm-deep" => "Swarm Deep",
        other => other,
    }
}

/// The configured effort chords in GPUI syntax, `(increase, decrease)`.
pub(crate) struct EffortKeys {
    pub increase: Vec<String>,
    pub decrease: Vec<String>,
}

impl EffortKeys {
    pub(crate) fn from_config() -> Self {
        let keys = &jcode_base::config::config().keybindings;
        Self::parse(&keys.effort_increase, &keys.effort_decrease)
    }

    pub(crate) fn parse(increase: &str, decrease: &str) -> Self {
        Self {
            increase: parse_chords(increase, "effort_increase"),
            decrease: parse_chords(decrease, "effort_decrease"),
        }
    }

    /// Display label such as `Alt+Left / Alt+Right`, or `None` when unbound.
    pub(crate) fn label(&self) -> Option<String> {
        let decrease = self.decrease.first()?;
        let increase = self.increase.first()?;
        Some(format!(
            "{} / {}",
            display_chord(decrease),
            display_chord(increase)
        ))
    }
}

/// Jcode config chords (`alt+right`, comma-separated alternatives) become
/// GPUI keystrokes (`alt-right`). `none`/`off`/`disabled` unbind. An empty
/// value falls back to the platform default, matching the TUI.
fn parse_chords(raw: &str, id: &str) -> Vec<String> {
    let raw = raw.trim();
    if matches!(
        raw.to_ascii_lowercase().as_str(),
        "none" | "off" | "disabled"
    ) {
        return Vec::new();
    }
    let raw = if raw.is_empty() {
        default_chord(id)
    } else {
        raw
    };
    raw.split(',').filter_map(to_gpui_chord).collect()
}

/// Jcode's platform defaults (`jcode-config-types` keybinding table): macOS
/// uses Cmd so Option+arrows keep moving by word, elsewhere Alt+arrows.
fn default_chord(id: &str) -> &'static str {
    match (id, cfg!(target_os = "macos")) {
        ("effort_increase", true) => "cmd+right",
        ("effort_increase", false) => "alt+right",
        (_, true) => "cmd+left",
        (_, false) => "alt+left",
    }
}

fn to_gpui_chord(chord: &str) -> Option<String> {
    let chord = chord.trim().to_ascii_lowercase();
    if chord.is_empty() {
        return None;
    }
    let mut parts: Vec<&str> = chord.split('+').map(str::trim).collect();
    let key = parts.pop()?.to_string();
    let mut modifiers = Vec::new();
    for part in parts {
        let modifier = match part {
            "ctrl" | "control" => "ctrl",
            "alt" | "option" | "opt" | "meta" => "alt",
            "shift" => "shift",
            "cmd" | "command" | "super" | "win" | "platform" => "cmd",
            _ => return None,
        };
        if !modifiers.contains(&modifier) {
            modifiers.push(modifier);
        }
    }
    // GPUI's canonical order: ctrl, alt, shift, cmd.
    modifiers.sort_by_key(|modifier| match *modifier {
        "ctrl" => 0,
        "alt" => 1,
        "shift" => 2,
        _ => 3,
    });
    let key = match key.as_str() {
        "pgup" => "pageup".to_string(),
        "pgdn" | "pgdown" => "pagedown".to_string(),
        "esc" => "escape".to_string(),
        "return" => "enter".to_string(),
        "del" => "delete".to_string(),
        "arrowleft" => "left".to_string(),
        "arrowright" => "right".to_string(),
        "arrowup" => "up".to_string(),
        "arrowdown" => "down".to_string(),
        _ => key,
    };
    let mut gpui = modifiers.join("-");
    if !gpui.is_empty() {
        gpui.push('-');
    }
    gpui.push_str(&key);
    Keystroke::parse(&gpui).ok().map(|_| gpui)
}

fn display_chord(chord: &str) -> String {
    chord
        .split('-')
        .map(|part| match part {
            "ctrl" => "Ctrl".to_string(),
            "alt" if cfg!(target_os = "macos") => "⌥".to_string(),
            "alt" => "Alt".to_string(),
            "shift" => "Shift".to_string(),
            "cmd" if cfg!(target_os = "macos") => "Cmd".to_string(),
            "cmd" => "Super".to_string(),
            key => {
                let mut chars = key.chars();
                chars
                    .next()
                    .map(|first| first.to_uppercase().chain(chars).collect())
                    .unwrap_or_default()
            }
        })
        .collect::<Vec<_>>()
        .join("+")
}

/// Bind the fast effort keys in the chat panel and its composer.
///
/// Composer bindings share the `PromptInput` context with word motion and are
/// registered later, so they take precedence there. An input with no effort
/// handler (no chat panel above it) leaves the action unhandled and GPUI falls
/// through to the next binding, so Alt+Left keeps moving by word elsewhere.
/// A chord already claimed by a global workspace binding (Cmd+Left focuses
/// the left panel on macOS) is skipped rather than stolen.
pub(crate) fn bind_keys(cx: &mut App) {
    let keys = EffortKeys::from_config();
    // Unbind previously installed effort chords (same configured chords and
    // contexts) before taken()/rebind, so reassertion never stacks duplicates
    // and a stale chord freed by a window rebind is not misread as taken.
    let mut unbinds = Vec::new();
    for (chords, name) in [
        (&keys.increase, gpui::Action::name(&IncreaseEffort)),
        (&keys.decrease, gpui::Action::name(&DecreaseEffort)),
    ] {
        for chord in chords.iter() {
            for context in ["ChatPanel", "PromptInput"] {
                unbinds.push(KeyBinding::new(chord.as_str(), gpui::Unbind(name.into()), Some(context)));
            }
        }
    }
    if !unbinds.is_empty() {
        cx.bind_keys(unbinds);
    }
    let taken = |chord: &str, cx: &App| {
        let Ok(keystroke) = Keystroke::parse(chord) else {
            return true;
        };
        !cx.key_bindings()
            .borrow()
            .bindings_for_input(&[keystroke], &[])
            .0
            .is_empty()
    };
    let mut bindings = Vec::new();
    for (chords, increase) in [(&keys.increase, true), (&keys.decrease, false)] {
        for chord in chords {
            if taken(chord, cx) {
                continue;
            }
            for context in ["ChatPanel", "PromptInput"] {
                bindings.push(if increase {
                    KeyBinding::new(chord, IncreaseEffort, Some(context))
                } else {
                    KeyBinding::new(chord, DecreaseEffort, Some(context))
                });
            }
        }
    }
    cx.bind_keys(bindings);
}

/// The label of the effort chords that are actually bound, for hints.
pub(crate) fn bound_keys_label(cx: &App) -> Option<String> {
    let keymap = cx.key_bindings();
    let keymap = keymap.borrow();
    let first = |action: &dyn gpui::Action| {
        keymap.bindings_for_action(action).next().map(|binding| {
            binding
                .keystrokes()
                .iter()
                .map(|keystroke| keystroke.inner().unparse())
                .collect::<Vec<_>>()
                .join(" ")
        })
    };
    let decrease = first(&DecreaseEffort)?;
    let increase = first(&IncreaseEffort)?;
    Some(format!(
        "{} / {}",
        display_chord(&decrease),
        display_chord(&increase)
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ladder_follows_the_serving_model() {
        assert_eq!(ladder(None, None), FALLBACK_LADDER);
        let openai = ladder(Some("openai"), Some("gpt-5.6-sol"));
        assert!(openai.contains(&"max") && openai.contains(&"minimal"));
        let claude = ladder(Some("anthropic"), Some("claude-sonnet-4-6"));
        assert!(!claude.contains(&"minimal"), "{claude:?}");
        assert_eq!(
            ladder(None, Some("openai:gpt-5.6-sol")),
            openai,
            "a route prefix names the provider"
        );
        assert_eq!(
            ladder(Some("anthropic"), Some("claude-sonnet-4-6@anthropic")),
            claude
        );
        assert!(ladder(Some("ollama"), Some("llama3")).is_empty());
        // DeepSeek routes use the kernel ladder verbatim: `max` is the
        // strongest rung and `xhigh`/`minimal` are not offered.
        let deepseek = ladder(Some("deepseek"), Some("deepseek-v4-pro"));
        assert_eq!(
            deepseek,
            jcode_provider_core::DEEPSEEK_SELECTABLE_EFFORTS.to_vec()
        );
        assert!(deepseek.contains(&"max"), "{deepseek:?}");
        assert!(!deepseek.contains(&"xhigh"), "{deepseek:?}");
        assert!(!deepseek.contains(&"minimal"), "{deepseek:?}");
    }

    #[test]
    fn custom_provider_support_never_overrides_known_family() {
        // Real-runtime shape: the `magpie` custom route declares reasoning
        // support, which must not swallow known families into the DeepSeek
        // ladder (Gemini would lose `xhigh`).
        let gemini = family_first_ladder(Some("magpie"), "agy-cli/gemini-4-neon", true);
        assert!(gemini.contains(&"xhigh"), "{gemini:?}");
        assert!(!gemini.contains(&"max"), "{gemini:?}");
        let gemini_main = ladder(None, Some("magpie:agy-cli/gemini-4-neon"));
        assert!(gemini_main.contains(&"xhigh"), "{gemini_main:?}");
        assert!(!gemini_main.contains(&"max"), "{gemini_main:?}");
        let deepseek = family_first_ladder(Some("magpie"), "opencode-go/deepseek-v4.1-flash", true);
        assert!(deepseek.contains(&"max"), "{deepseek:?}");
        assert!(!deepseek.contains(&"xhigh"), "{deepseek:?}");
        // Unknown families still fall back to the custom support declaration.
        assert_eq!(
            family_first_ladder(Some("magpie"), "some-unknown-model", true),
            jcode_provider_core::DEEPSEEK_SELECTABLE_EFFORTS.to_vec()
        );
        assert!(family_first_ladder(Some("magpie"), "some-unknown-model", false).is_empty());
    }

    #[test]
    fn named_provider_config_exposes_swarm_effort_for_custom_models() {
        use jcode_base::config::{NamedProviderConfig, NamedProviderModelConfig};
        use std::collections::BTreeMap;

        let profile = |supports: Option<bool>, model: Option<(&str, Option<bool>)>| {
            let mut config = NamedProviderConfig::default();
            config.supports_reasoning_effort = supports;
            if let Some((id, reasoning)) = model {
                config.models.push(NamedProviderModelConfig {
                    id: id.to_string(),
                    reasoning,
                    ..Default::default()
                });
            }
            config
        };

        let mut providers = BTreeMap::new();
        providers.insert(
            "magpie".to_string(),
            profile(Some(true), Some(("auto/gemini-4-neon", None))),
        );
        assert_eq!(
            named_provider_ladder(
                &providers,
                Some("magpie"),
                Some("openai-compatible:magpie"),
                None,
                "auto/gemini-4-neon",
            ),
            Some(jcode_provider_core::DEEPSEEK_SELECTABLE_EFFORTS.to_vec())
        );

        let mut providers = BTreeMap::new();
        providers.insert(
            "magpie".to_string(),
            profile(None, Some(("custom-model", Some(true)))),
        );
        assert_eq!(
            named_provider_ladder(
                &providers,
                Some("magpie"),
                Some("openai-compatible:magpie"),
                None,
                "custom-model",
            ),
            Some(jcode_provider_core::OPENAI_SELECTABLE_EFFORTS.to_vec())
        );

        let mut providers = BTreeMap::new();
        providers.insert(
            "magpie".to_string(),
            profile(Some(true), Some(("custom-model", Some(false)))),
        );
        assert_eq!(
            named_provider_ladder(
                &providers,
                Some("magpie"),
                Some("openai-compatible:magpie"),
                None,
                "custom-model",
            ),
            Some(Vec::<&'static str>::new()),
            "per-model reasoning = false overrides profile support"
        );

        let mut providers = BTreeMap::new();
        providers.insert("magpie".to_string(), profile(Some(false), None));
        assert_eq!(
            named_provider_ladder(
                &providers,
                Some("magpie"),
                Some("openai-compatible:magpie"),
                None,
                "auto/gemini-4-neon",
            ),
            Some(Vec::<&'static str>::new())
        );
    }

    #[test]
    fn step_moves_one_rung_and_stops_at_the_ends() {
        let ladder = ["low", "medium", "high"];
        assert_eq!(step(&ladder, Some("medium"), 1), Some("high"));
        assert_eq!(step(&ladder, Some("medium"), -1), Some("low"));
        assert_eq!(step(&ladder, Some("high"), 1), None);
        assert_eq!(step(&ladder, Some("low"), -1), None);
        // Unset or unknown effort steps from medium.
        assert_eq!(step(&ladder, None, 1), Some("high"));
        assert_eq!(step(&ladder, None, -1), Some("low"));
        assert_eq!(step(&ladder, Some("bogus"), 1), Some("high"));
        assert_eq!(step(&[], Some("low"), 1), None);
        // A ladder without medium starts from its first rung.
        assert_eq!(step(&["low", "high"], None, 1), Some("low"));
    }

    #[test]
    fn config_chords_translate_to_gpui() {
        let keys = EffortKeys::parse("alt+right", "Alt+Left, ctrl+shift+h");
        assert_eq!(keys.increase, ["alt-right"]);
        assert_eq!(keys.decrease, ["alt-left", "ctrl-shift-h"]);
        assert_eq!(EffortKeys::parse("cmd+right", "").increase, ["cmd-right"]);
        assert!(EffortKeys::parse("off", "none").increase.is_empty());
        assert!(EffortKeys::parse("hyper+x", "").increase.is_empty());
        assert!(
            !EffortKeys::parse("", "").decrease.is_empty(),
            "empty falls back to the platform default"
        );
        assert!(EffortKeys::parse("alt+right", "alt+left").label().is_some());
    }

    #[gpui::test]
    fn repeated_rebind_never_duplicates_effort_bindings(cx: &mut gpui::TestAppContext) {
        // Unbind must use the fully-namespaced action name or GPUI's
        // binding_is_unbound never matches the previously installed chords.
        assert_eq!(gpui::Action::name(&IncreaseEffort), "effort::IncreaseEffort");
        assert_eq!(gpui::Action::name(&DecreaseEffort), "effort::DecreaseEffort");
        let counts = |cx: &mut gpui::TestAppContext| {
            cx.update(|cx| {
                let keymap = cx.key_bindings();
                let keymap = keymap.borrow();
                (
                    keymap.bindings_for_action(&IncreaseEffort).count(),
                    keymap.bindings_for_action(&DecreaseEffort).count(),
                )
            })
        };
        cx.update(|cx| bind_keys(cx));
        let (inc, dec) = counts(cx);
        assert!(inc > 0 && dec > 0, "default effort chords bound: {inc}/{dec}");
        for _ in 0..3 {
            cx.update(|cx| bind_keys(cx));
        }
        cx.update(|cx| crate::reassert_component_keys(cx));
        assert_eq!(counts(cx), (inc, dec), "reassert must Unbind old chords, not stack duplicates");
    }
}
