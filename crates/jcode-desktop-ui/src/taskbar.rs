//! Taskbar running indicator (Windows indeterminate progress bar), tracked
//! independently per top-level window.
//!
//! State model: every window HWND owns a [`WindowState`] holding the set of
//! panels currently reported busy *in that window* plus a daemon-busy flag
//! scoped to that window. A panel has exactly one owning HWND at a time
//! (`panel_owner`); when a panel renders in a different window (detached into
//! a `PanelWindow`, or re-attached to a workspace) its ownership moves and
//! both windows are reconciled, so a busy flag can never leak onto a stale
//! window. A window shows progress while any of its panels is busy or its
//! own daemon sessions are running, and clears only when all of them finish.
//! Closing a window unregisters only that HWND; other windows are untouched.
//!
//! Panels report their own busy state as they render (`set_panel_busy`), and
//! each workspace additionally syncs (`sync_workspace`) the full set of its
//! open panels, the busy subset (including background tabs that did not
//! render this frame), and whether daemon-running sessions belong to *that*
//! window. The sync is authoritative for panels owned by the syncing window,
//! which is what makes hidden background tabs clear promptly when their
//! runs finish.

use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, OnceLock};

use gpui::{EntityId, Window};
use jcode_desktop_sys::TaskbarProgress;

/// Per-window taskbar state.
#[derive(Default)]
struct WindowState {
    /// Panels reported busy whose owning window is this one.
    busy_panels: HashSet<EntityId>,
    /// Daemon is running a turn for a session owned by this window.
    daemon_busy: bool,
    /// Last busy value pushed to the shell for this HWND, so unchanged
    /// states do not re-call `SetProgressState` on every frame.
    applied: Option<bool>,
}

impl WindowState {
    fn busy(&self) -> bool {
        self.daemon_busy || !self.busy_panels.is_empty()
    }
}

/// Pure per-HWND registry. Mutations return the `(hwnd, busy)` transitions
/// prone to apply to the shell, which keeps the logic unit-testable without
/// a real window or COM.
#[derive(Default)]
struct Registry {
    windows: HashMap<isize, WindowState>,
    /// Panel -> HWND that currently owns/rendered it. At most one entry per
    /// panel, so moving a panel reconciles the old window automatically.
    panel_owner: HashMap<EntityId, isize>,
}

impl Registry {
    fn window_mut(&mut self, hwnd: isize) -> &mut WindowState {
        self.windows.entry(hwnd).or_default()
    }

    /// Collect transitions for `hwnds` whose busy state differs from what
    /// was last applied, marking them applied.
    fn collect(&mut self, hwnds: &[isize]) -> Vec<(isize, bool)> {
        let mut changes = Vec::new();
        let mut seen: HashSet<isize> = HashSet::new();
        for &hwnd in hwnds {
            if hwnd == 0 || !seen.insert(hwnd) {
                continue;
            }
            if let Some(window) = self.windows.get_mut(&hwnd) {
                let busy = window.busy();
                if window.applied != Some(busy) {
                    window.applied = Some(busy);
                    changes.push((hwnd, busy));
                }
            }
        }
        changes
    }

    fn set_panel_busy(&mut self, hwnd: isize, panel: EntityId, busy: bool) -> Vec<(isize, bool)> {
        if hwnd == 0 {
            return Vec::new();
        }
        let mut affected = Vec::new();
        if let Some(&old_hwnd) = self.panel_owner.get(&panel)
            && old_hwnd != hwnd
        {
            if let Some(old) = self.windows.get_mut(&old_hwnd) {
                old.busy_panels.remove(&panel);
            }
            affected.push(old_hwnd);
        }
        affected.push(hwnd);
        self.panel_owner.insert(panel, hwnd);
        let window = self.window_mut(hwnd);
        if busy {
            window.busy_panels.insert(panel);
        } else {
            window.busy_panels.remove(&panel);
        }
        self.collect(&affected)
    }

    /// Authoritative sync from the workspace owning `hwnd`:
    /// - forget panels this window owned that are no longer open,
    /// - register newly open panels that have no owner yet (never steal a
    ///   panel owned by another window, e.g. one detached to a PanelWindow),
    /// - align this window's busy set with `busy_panels` (covers background
    ///   tabs whose panels did not render this frame),
    /// - set this window's daemon-busy flag.
    fn sync_window(
        &mut self,
        hwnd: isize,
        daemon_busy: bool,
        open_panels: &[EntityId],
        busy_panels: &[EntityId],
    ) -> Vec<(isize, bool)> {
        if hwnd == 0 {
            return Vec::new();
        }
        let open: HashSet<EntityId> = open_panels.iter().copied().collect();

        // Panels owned here but no longer open in this window are gone
        // (closed tab) - drop their ownership and busy flag.
        let stale: Vec<EntityId> = self
            .panel_owner
            .iter()
            .filter(|(panel, owner)| **owner == hwnd && !open.contains(panel))
            .map(|(panel, _)| *panel)
            .collect();
        for panel in stale {
            self.panel_owner.remove(&panel);
        }
        if let Some(window) = self.windows.get_mut(&hwnd) {
            window
                .busy_panels
                .retain(|panel| self.panel_owner.get(panel).is_some_and(|o| *o == hwnd));
        }

        // Register open panels that nobody owns yet.
        for panel in open_panels {
            self.panel_owner.entry(*panel).or_insert(hwnd);
        }

        // Align the busy set for panels owned by this window with the
        // workspace snapshot. Panels owned elsewhere are left to their
        // owning window's own reports.
        let desired: HashSet<EntityId> = busy_panels
            .iter()
            .copied()
            .filter(|panel| self.panel_owner.get(panel).is_some_and(|o| *o == hwnd))
            .collect();
        let window = self.window_mut(hwnd);
        window.busy_panels.retain(|panel| desired.contains(panel));
        window.busy_panels.extend(desired);
        window.daemon_busy = daemon_busy;
        self.collect(&[hwnd])
    }

    /// Forget panels entirely (their owning workspace/panel window is being
    /// dropped), reconciling whichever window owned each one.
    fn forget_panels(&mut self, panels: &[EntityId]) -> Vec<(isize, bool)> {
        let mut affected = Vec::new();
        for panel in panels {
            if let Some(hwnd) = self.panel_owner.remove(panel) {
                if let Some(window) = self.windows.get_mut(&hwnd) {
                    window.busy_panels.remove(panel);
                }
                affected.push(hwnd);
            }
        }
        self.collect(&affected)
    }

    /// Unregister a closing window: drop its state and every panel it owned,
    /// emitting a single clear transition if it was showing progress.
    /// Other windows are not affected.
    fn unregister_window(&mut self, hwnd: isize) -> Vec<(isize, bool)> {
        if hwnd == 0 {
            return Vec::new();
        }
        self.panel_owner.retain(|_, owner| *owner != hwnd);
        match self.windows.remove(&hwnd) {
            Some(window) if window.applied == Some(true) => vec![(hwnd, false)],
            _ => Vec::new(),
        }
    }

    #[cfg(test)]
    fn is_busy(&self, hwnd: isize) -> bool {
        self.windows.get(&hwnd).is_some_and(WindowState::busy)
    }

    #[cfg(test)]
    fn panel_owner(&self, panel: EntityId) -> Option<isize> {
        self.panel_owner.get(&panel).copied()
    }
}

fn registry() -> &'static Mutex<Registry> {
    static REGISTRY: OnceLock<Mutex<Registry>> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(Registry::default()))
}

fn window_hwnd(window: &Window) -> isize {
    #[cfg(target_os = "windows")]
    {
        use raw_window_handle::RawWindowHandle;

        if let Ok(handle) = raw_window_handle::HasWindowHandle::window_handle(window)
            && let RawWindowHandle::Win32(handle) = handle.as_raw()
        {
            return handle.hwnd.get() as isize;
        }
    }
    let _ = window;
    0
}

fn apply(changes: Vec<(isize, bool)>) {
    for (hwnd, busy) in changes {
        jcode_desktop_sys::set_taskbar_progress(
            hwnd,
            if busy {
                TaskbarProgress::Indeterminate
            } else {
                TaskbarProgress::None
            },
        );
    }
}

fn with_registry<R>(f: impl FnOnce(&mut Registry) -> R) -> R {
    let mut registry = registry()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    f(&mut registry)
}

/// Report whether one panel is currently processing a turn. Called from
/// `Panel::render` with the window the panel is actually rendering in, so a
/// panel detached into its own window reports there.
pub(crate) fn set_panel_busy(window: &Window, panel: EntityId, busy: bool) {
    let hwnd = window_hwnd(window);
    if hwnd == 0 {
        return;
    }
    apply(with_registry(|r| r.set_panel_busy(hwnd, panel, busy)));
}

/// Sync one workspace window: `daemon_busy` must already be scoped by the
/// caller to sessions owned by this window, `open_panels` is every non-closing
/// slot panel of this window, and `busy_panels` is the subset currently busy
/// (including background tabs that did not render).
pub(crate) fn sync_workspace(
    window: &Window,
    daemon_busy: bool,
    open_panels: &[EntityId],
    busy_panels: &[EntityId],
) {
    let hwnd = window_hwnd(window);
    if hwnd == 0 {
        return;
    }
    apply(with_registry(|r| {
        r.sync_window(hwnd, daemon_busy, open_panels, busy_panels)
    }));
}

/// Unregister a closing window's HWND and clear its taskbar progress without
/// disturbing any other open window.
pub(crate) fn unregister_window(window: &Window) {
    let hwnd = window_hwnd(window);
    if hwnd == 0 {
        return;
    }
    apply(with_registry(|r| r.unregister_window(hwnd)));
}

/// Forget panels whose owning view is being dropped (workspace/panel-window
/// teardown), reconciling their previous window(s).
pub(crate) fn forget_panels(panels: &[EntityId]) {
    if panels.is_empty() {
        return;
    }
    apply(with_registry(|r| r.forget_panels(panels)));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn panel(id: u64) -> EntityId {
        EntityId::from(id)
    }

    const A: isize = 1001;
    const B: isize = 1002;

    #[test]
    fn concurrent_runs_in_one_window_stay_busy_until_all_finish() {
        let mut r = Registry::default();
        assert_eq!(r.set_panel_busy(A, panel(1), true), vec![(A, true)]);
        // Second concurrent run: already busy, no duplicate transition.
        assert!(r.set_panel_busy(A, panel(2), true).is_empty());
        assert!(r.is_busy(A));
        // One of two finishes: window stays busy.
        assert!(r.set_panel_busy(A, panel(1), false).is_empty());
        assert!(r.is_busy(A));
        // Last one finishes: clears.
        assert_eq!(r.set_panel_busy(A, panel(2), false), vec![(A, false)]);
        assert!(!r.is_busy(A));
    }

    #[test]
    fn multiple_windows_are_independent() {
        let mut r = Registry::default();
        assert_eq!(r.set_panel_busy(A, panel(1), true), vec![(A, true)]);
        assert!(!r.is_busy(B), "window B must not inherit A's progress");
        assert_eq!(r.set_panel_busy(B, panel(2), true), vec![(B, true)]);
        assert!(r.is_busy(A) && r.is_busy(B));
        // A finishing clears only A.
        assert_eq!(r.set_panel_busy(A, panel(1), false), vec![(A, false)]);
        assert!(!r.is_busy(A));
        assert!(r.is_busy(B), "window B keeps its own progress");
        assert_eq!(r.set_panel_busy(B, panel(2), false), vec![(B, false)]);
    }

    #[test]
    fn panel_moving_windows_reconciles_both_hwnds() {
        let mut r = Registry::default();
        r.set_panel_busy(A, panel(1), true);
        // Panel re-renders in window B (detached): A clears, B lights.
        let changes = r.set_panel_busy(B, panel(1), true);
        assert_eq!(changes, vec![(A, false), (B, true)]);
        assert!(!r.is_busy(A));
        assert!(r.is_busy(B));
        assert_eq!(r.panel_owner(panel(1)), Some(B));
        // Moving back while idle leaves no stale busy flag anywhere.
        r.set_panel_busy(B, panel(1), false);
        assert!(r.set_panel_busy(A, panel(1), false).is_empty());
        assert_eq!(r.panel_owner(panel(1)), Some(A));
        assert!(!r.is_busy(A) && !r.is_busy(B));
    }

    #[test]
    fn workspace_sync_covers_background_tabs_and_daemon() {
        let mut r = Registry::default();
        let open = [panel(1), panel(2)];
        // Background tab (panel 2) busy without rendering; sync lights A.
        // Daemon sessions not owned by A are the caller's concern: here
        // daemon_busy=false means none of A's sessions are daemon-running.
        assert_eq!(r.sync_window(A, false, &open, &[panel(2)]), vec![(A, true)]);
        assert!(r.is_busy(A));
        assert_eq!(r.panel_owner(panel(2)), Some(A));
        // Background run finishes: next sync clears promptly.
        assert_eq!(r.sync_window(A, false, &open, &[]), vec![(A, false)]);
        assert!(!r.is_busy(A));
        // Daemon running a session owned by A lights it even with no busy panel.
        assert_eq!(r.sync_window(A, true, &open, &[]), vec![(A, true)]);
        assert_eq!(r.sync_window(A, false, &open, &[]), vec![(A, false)]);
        // Window B syncing idle does not clear or light A.
        assert!(
            r.sync_window(B, false, &[panel(3)], &[])
                .iter()
                .all(|(h, _)| *h != A)
        );
        assert!(!r.is_busy(B));
    }

    #[test]
    fn workspace_sync_does_not_steal_panel_owned_by_other_window() {
        let mut r = Registry::default();
        // Panel 1 lives in a PanelWindow (B).
        r.set_panel_busy(B, panel(1), true);
        // Source workspace A still lists it as an open, busy slot. Sync must
        // not light A for it, nor move its ownership away from B.
        let changes = r.sync_window(A, false, &[panel(1)], &[panel(1)]);
        assert!(changes.iter().all(|(h, busy)| *h == A && !*busy));
        assert!(!r.is_busy(A));
        assert!(r.is_busy(B));
        assert_eq!(r.panel_owner(panel(1)), Some(B));
    }

    #[test]
    fn closing_open_tab_forgets_its_busy_flag() {
        let mut r = Registry::default();
        r.set_panel_busy(A, panel(1), true);
        r.set_panel_busy(A, panel(2), true);
        // Panel 1 closed: removed from open set. Panel 2 still busy, so no
        // visible change yet, but ownership of panel 1 is gone.
        assert!(r.sync_window(A, false, &[panel(2)], &[panel(2)]).is_empty());
        assert_eq!(r.panel_owner(panel(1)), None);
        assert!(r.is_busy(A));
        // Last busy panel closes: clears.
        assert_eq!(r.sync_window(A, false, &[], &[]), vec![(A, false)]);
    }

    #[test]
    fn window_close_unregisters_only_that_hwnd() {
        let mut r = Registry::default();
        r.set_panel_busy(A, panel(1), true);
        r.set_panel_busy(B, panel(2), true);
        // Close A: exactly one clear for A, B untouched.
        assert_eq!(r.unregister_window(A), vec![(A, false)]);
        assert!(!r.windows.contains_key(&A));
        assert_eq!(r.panel_owner(panel(1)), None);
        assert!(r.is_busy(B));
        assert_eq!(r.panel_owner(panel(2)), Some(B));
        // Idempotent: closing again is a no-op.
        assert!(r.unregister_window(A).is_empty());
        // Closing an idle registered window emits nothing.
        r.sync_window(B, false, &[panel(2)], &[]);
        assert!(r.unregister_window(B).is_empty());
    }

    #[test]
    fn forget_panels_reconciles_owning_window() {
        let mut r = Registry::default();
        r.set_panel_busy(A, panel(1), true);
        r.set_panel_busy(A, panel(2), true);
        r.set_panel_busy(B, panel(3), true);
        assert!(
            r.forget_panels(&[panel(1)]).is_empty(),
            "panel 2 still busy in A"
        );
        assert_eq!(r.forget_panels(&[panel(2)]), vec![(A, false)]);
        assert!(r.is_busy(B), "forgetting A's panels must not touch B");
        assert_eq!(r.panel_owner(panel(3)), Some(B));
    }

    #[test]
    fn updates_are_idempotent() {
        let mut r = Registry::default();
        assert_eq!(r.set_panel_busy(A, panel(1), true), vec![(A, true)]);
        assert!(r.set_panel_busy(A, panel(1), true).is_empty());
        assert!(r.sync_window(A, false, &[panel(1)], &[panel(1)]).is_empty());
        assert!(r.sync_window(A, false, &[panel(1)], &[panel(1)]).is_empty());
        assert_eq!(r.set_panel_busy(A, panel(1), false), vec![(A, false)]);
        assert!(r.set_panel_busy(A, panel(1), false).is_empty());
        assert!(r.forget_panels(&[panel(99)]).is_empty());
        assert!(r.unregister_window(9999).is_empty());
        // HWND 0 is always ignored.
        assert!(r.set_panel_busy(0, panel(1), true).is_empty());
        assert!(r.sync_window(0, true, &[panel(1)], &[panel(1)]).is_empty());
        assert!(r.unregister_window(0).is_empty());
    }
}
