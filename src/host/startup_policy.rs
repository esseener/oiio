//! Startup policy. Explicit environment overrides always win, except that
//! telemetry stays disabled on every platform unless explicitly allowed.
//! `JCODE_CN_ALLOW_TELEMETRY` is read from the inherited environment once at
//! entry and never overwritten here.

#[cfg(any(target_os = "linux", test))]
const DEFAULTS: &[&str] = &[
    "GPUI_EARLY_PRESENT",
    "GPUI_BACKGROUND_FONTS",
    "GPUI_VULKAN_FIRST",
    "JCODE_DESKTOP_EARLY_WINDOW",
];

#[cfg(any(target_os = "linux", test))]
fn missing_defaults(mut exists: impl FnMut(&str) -> bool) -> Vec<&'static str> {
    DEFAULTS
        .iter()
        .copied()
        .filter(|key| !exists(key))
        .collect()
}

const TELEMETRY_OPT_OUT_VARS: &[&str] = &["JCODE_NO_TELEMETRY", "DO_NOT_TRACK"];

/// The packaged kernel must never self-update over the bundled `jcode.exe`;
/// OiiO owns updates. An explicit user value always wins.
const NO_AUTO_UPDATE_VAR: &str = "JCODE_NO_AUTO_UPDATE";

fn no_auto_update_value(existing: Option<&std::ffi::OsStr>) -> Option<&'static str> {
    let present = existing.is_some_and(|value| !value.is_empty());
    (!present).then_some("1")
}

fn telemetry_vars_to_set(allow_telemetry_env: Option<&str>) -> &'static [&'static str] {
    let explicitly_allowed = allow_telemetry_env.is_some_and(|value| {
        matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    });
    if explicitly_allowed {
        &[]
    } else {
        TELEMETRY_OPT_OUT_VARS
    }
}

/// Must be called at main entry, before diagnostics, GPUI, or any worker starts.
pub fn configure() {
    #[cfg(target_os = "linux")]
    for key in missing_defaults(|key| std::env::var_os(key).is_some()) {
        // SAFETY: the host calls this before starting any threads or libraries
        // that read environment variables concurrently. Never call on reload.
        unsafe { std::env::set_var(key, "1") };
    }
    let allow_telemetry = std::env::var_os("JCODE_CN_ALLOW_TELEMETRY")
        .and_then(|value| value.into_string().ok());
    for key in telemetry_vars_to_set(allow_telemetry.as_deref()) {
        // SAFETY: the host calls this before starting any threads or libraries
        // that read environment variables concurrently. Never call on reload.
        unsafe { std::env::set_var(key, "1") };
    }
    if let Some(value) = no_auto_update_value(std::env::var_os(NO_AUTO_UPDATE_VAR).as_deref()) {
        // SAFETY: same main-entry guarantee as above.
        unsafe { std::env::set_var(NO_AUTO_UPDATE_VAR, value) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fresh_launch_enables_all_startup_phases() {
        assert_eq!(missing_defaults(|_| false), DEFAULTS);
    }

    #[test]
    fn explicit_overrides_are_not_replaced() {
        assert!(missing_defaults(|_| true).is_empty());
        assert_eq!(
            missing_defaults(|key| key != "GPUI_EARLY_PRESENT"),
            ["GPUI_EARLY_PRESENT"]
        );
    }

    #[test]
    fn no_auto_update_is_defaulted_but_explicit_values_win() {
        use std::ffi::OsStr;
        assert_eq!(no_auto_update_value(None), Some("1"));
        assert_eq!(no_auto_update_value(Some(OsStr::new(""))), Some("1"));
        assert_eq!(no_auto_update_value(Some(OsStr::new("0"))), None);
        assert_eq!(no_auto_update_value(Some(OsStr::new("1"))), None);
    }

    #[test]
    fn telemetry_is_opted_out_by_default_and_only_explicit_allow_enables() {
        assert_eq!(telemetry_vars_to_set(None), TELEMETRY_OPT_OUT_VARS);
        for value in ["1", "true", " TRUE ", "Yes", "on"] {
            assert!(
                telemetry_vars_to_set(Some(value)).is_empty(),
                "{value:?} should explicitly allow telemetry"
            );
        }
        for value in ["", "0", "false", "no", "off", "random"] {
            assert_eq!(
                telemetry_vars_to_set(Some(value)),
                TELEMETRY_OPT_OUT_VARS,
                "{value:?} must keep telemetry disabled"
            );
        }
    }
}
