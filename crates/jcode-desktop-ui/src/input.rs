//! Prompt input with full IME support, adapted from gpui's input example.
//! Long prompts soft-wrap in a bounded, scrollable editor. Enter submits via a callback.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet, VecDeque};
use std::ops::Range;
use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::Engine as _;
use gpui::{
    App, Bounds, ClipboardItem, Context, CursorStyle, ElementId, ElementInputHandler, Entity,
    EntityInputHandler, FocusHandle, Focusable, GlobalElementId, KeyBinding, LayoutId, MouseButton,
    MouseDownEvent, MouseMoveEvent, MouseUpEvent, PaintQuad, Pixels, Point, SharedString, Style,
    StyledImage, TextRun, UTF16Selection, UnderlineStyle, Window, actions, div, fill, img, point,
    prelude::*, px, relative, size,
};
use serde::{Deserialize, Serialize};
use unicode_segmentation::UnicodeSegmentation;

#[path = "input_popup.rs"]
mod popup;

#[path = "input_layout.rs"]
mod layout;

#[path = "input_motion.rs"]
mod motion;
use layout::PromptLayout;

#[path = "input_file_drop.rs"]
pub(crate) mod file_drop;
#[path = "input_model_menu.rs"]
pub(crate) mod model_menu;
#[path = "input_model_picker.rs"]
mod model_picker;
#[path = "input_model_search.rs"]
mod model_search;
#[path = "input_paste_preview.rs"]
mod paste_preview;
pub(crate) use paste_preview::{MeasuredBounds as PanelMeasuredBounds, bounds_marker as paste_preview_bounds_marker};

use crate::commands::registered_command_entries;
use crate::theme::{Theme, to_hsla};

const PENDING_COMMAND_NOTICE: &str =
    "Commands are available once connected. Your command is still in the editor.";

const CONTEXT_MENU_WIDTH: f32 = 208.;
const CONTEXT_MENU_ITEM_HEIGHT: f32 = 32.;
const CONTEXT_MENU_ITEMS: f32 = 4.;
/// Undo history bounds: at most this many snapshots, and at most this many
/// total bytes across them. Every edit pushes a full draft copy, so an
/// unbounded stack on a long editing session grows without limit.
const UNDO_MAX_STEPS: usize = 100;
const UNDO_MAX_BYTES: usize = 2 * 1024 * 1024;

pub(crate) fn context_menu_shortcut(key: &str) -> String {
    if cfg!(target_os = "macos") {
        format!("\u{2318}{key}")
    } else {
        format!("Ctrl+{key}")
    }
}

pub(crate) fn clamp_context_menu_position(
    position: Point<Pixels>,
    viewport: gpui::Size<Pixels>,
    width: f32,
    height: f32,
) -> Point<Pixels> {
    let margin = px(8.);
    let max_x = (viewport.width - px(width) - margin).max(margin);
    let max_y = (viewport.height - px(height) - margin).max(margin);
    point(position.x.min(max_x).max(margin), position.y.min(max_y).max(margin))
}

actions!(
    prompt_input,
    [
        Backspace,
        Delete,
        Left,
        Right,
        SelectLeft,
        SelectRight,
        SelectAll,
        Home,
        End,
        Paste,
        Cut,
        Copy,
        InsertNewline,
        MoveWordLeft,
        MoveWordRight,
        SelectWordLeft,
        SelectWordRight,
        DeleteWordBack,
        DeleteWordForward,
        KillToStart,
        KillToEnd,
        Undo,
        Redo,
        HistoryPrev,
        HistoryNext,
        Clear,
        Submit,
        Queue,
    ]
);

pub fn bind_keys(cx: &mut App) {
    if !crate::install_bindings(cx, false) {
        return;
    }
    bind_component_keys(cx);
}

/// Component bindings without the one-shot install gate, for initial bind
/// and for reassertion after window-shortcut rebinds.
pub(crate) fn bind_component_keys(cx: &mut App) {
    crate::text_selection::bind_keys(cx);
    cx.bind_keys([
        KeyBinding::new("backspace", Backspace, Some("PromptInput")),
        KeyBinding::new("delete", Delete, Some("PromptInput")),
        KeyBinding::new("left", Left, Some("PromptInput")),
        KeyBinding::new("right", Right, Some("PromptInput")),
        KeyBinding::new("shift-left", SelectLeft, Some("PromptInput")),
        KeyBinding::new("shift-right", SelectRight, Some("PromptInput")),
        KeyBinding::new("ctrl-left", MoveWordLeft, Some("PromptInput")),
        KeyBinding::new("ctrl-right", MoveWordRight, Some("PromptInput")),
        KeyBinding::new("alt-left", MoveWordLeft, Some("PromptInput")),
        KeyBinding::new("alt-right", MoveWordRight, Some("PromptInput")),
        KeyBinding::new("alt-b", MoveWordLeft, Some("PromptInput")),
        KeyBinding::new("alt-f", MoveWordRight, Some("PromptInput")),
        KeyBinding::new("ctrl-b", MoveWordLeft, Some("PromptInput")),
        KeyBinding::new("ctrl-f", MoveWordRight, Some("PromptInput")),
    ]);
    // Must follow the composer's Alt+B/Ctrl+B word motions: later bindings win
    // at equal context depth, and the handler falls through when idle.
    cx.bind_keys(crate::ui_actions::background_tool_bindings());
    cx.bind_keys([
        KeyBinding::new("ctrl-shift-left", SelectWordLeft, Some("PromptInput")),
        KeyBinding::new("ctrl-shift-right", SelectWordRight, Some("PromptInput")),
        KeyBinding::new("alt-shift-left", SelectWordLeft, Some("PromptInput")),
        KeyBinding::new("alt-shift-right", SelectWordRight, Some("PromptInput")),
        KeyBinding::new("ctrl-a", SelectAll, Some("PromptInput")),
        KeyBinding::new("cmd-a", SelectAll, Some("PromptInput")),
        KeyBinding::new("super-a", SelectAll, Some("PromptInput")),
        KeyBinding::new("ctrl-shift-a", SelectAll, Some("PromptInput")),
        KeyBinding::new("ctrl-v", Paste, Some("PromptInput")),
        KeyBinding::new("cmd-v", Paste, Some("PromptInput")),
        KeyBinding::new("super-v", Paste, Some("PromptInput")),
        KeyBinding::new("alt-v", Paste, Some("PromptInput")),
        KeyBinding::new("ctrl-c", Copy, Some("PromptInput")),
        KeyBinding::new("cmd-c", Copy, Some("PromptInput")),
        KeyBinding::new("super-c", Copy, Some("PromptInput")),
        KeyBinding::new("ctrl-shift-c", Copy, Some("PromptInput")),
        KeyBinding::new("ctrl-x", Cut, Some("PromptInput")),
        KeyBinding::new("cmd-x", Cut, Some("PromptInput")),
        KeyBinding::new("ctrl-z", Undo, Some("PromptInput")),
        KeyBinding::new("cmd-z", Undo, Some("PromptInput")),
        KeyBinding::new("super-z", Undo, Some("PromptInput")),
        KeyBinding::new("ctrl-shift-z", Redo, Some("PromptInput")),
        KeyBinding::new("cmd-shift-z", Redo, Some("PromptInput")),
        KeyBinding::new("ctrl-y", Redo, Some("PromptInput")),
        KeyBinding::new("ctrl-w", DeleteWordBack, Some("PromptInput")),
        KeyBinding::new("ctrl-backspace", DeleteWordBack, Some("PromptInput")),
        KeyBinding::new("alt-backspace", DeleteWordBack, Some("PromptInput")),
        KeyBinding::new("alt-delete", DeleteWordBack, Some("PromptInput")),
        KeyBinding::new("cmd-backspace", DeleteWordBack, Some("PromptInput")),
        KeyBinding::new("ctrl-delete", DeleteWordForward, Some("PromptInput")),
        KeyBinding::new("alt-d", DeleteWordForward, Some("PromptInput")),
        KeyBinding::new("ctrl-u", KillToStart, Some("PromptInput")),
        KeyBinding::new("ctrl-e", End, Some("PromptInput")),
        KeyBinding::new("ctrl-k", HistoryPrev, Some("PromptInput")),
        KeyBinding::new("ctrl-j", HistoryNext, Some("PromptInput")),
        KeyBinding::new("ctrl-[", HistoryPrev, Some("PromptInput")),
        KeyBinding::new("ctrl-]", HistoryNext, Some("PromptInput")),
        KeyBinding::new("up", HistoryPrev, Some("PromptInput")),
        KeyBinding::new("down", HistoryNext, Some("PromptInput")),
        KeyBinding::new("escape", Clear, Some("PromptInput")),
        KeyBinding::new("home", Home, Some("PromptInput")),
        KeyBinding::new("end", End, Some("PromptInput")),
        KeyBinding::new("ctrl-home", Home, Some("PromptInput")),
        KeyBinding::new("ctrl-end", End, Some("PromptInput")),
        KeyBinding::new("enter", Submit, Some("PromptInput")),
        KeyBinding::new("ctrl-enter", Queue, Some("PromptInput")),
        KeyBinding::new("shift-enter", InsertNewline, Some("PromptInput")),
        KeyBinding::new("alt-enter", InsertNewline, Some("PromptInput")),
    ]);
    // Registered after the composer keys so the effort chords outrank word
    // motion in a chat composer. See `effort::bind_keys` for the fallthrough.
    crate::effort::bind_keys(cx);
}

/// Coarse-grained composer state the owning Panel reads during its render.
///
/// The Panel must never read the PromptInput entity itself while rendering:
/// that records the input as an own dependency, so every keystroke (which
/// notifies the input) invalidates the Panel's retained subtree and GPUI
/// rebuilds the whole panel instead of splicing in only the input. This
/// state lives in its own entity and is only republished when a coarse flag
/// actually flips, so plain typing (`"a" -> "ab"`) never touches it and the
/// Panel reuses its retained render around the rebuilt input.
#[derive(Clone, Default, PartialEq)]
pub(crate) struct ComposerChromeState {
    /// Non-whitespace draft text present (empty <-> non-empty).
    pub has_trimmed_text: bool,
    /// Trimmed text or attachments present; drives the send button face.
    pub has_draft: bool,
    /// Exact empty-content flag, distinct from trimmed for whitespace drafts.
    pub content_is_empty: bool,
    pub has_attachments: bool,
    pub has_context_menu: bool,
    pub paste_preview_active: bool,
    pub has_voice_preview: bool,
    /// Visual row count of the editor. A change means the box grew or shrank,
    /// which must rebuild the Panel around it.
    pub visual_line_count: usize,
    /// Available catalog routes for the model popover. Republished only when
    /// the catalog itself changes, never per keystroke.
    pub available_routes: Vec<jcode_sdk::ModelRouteInfo>,
}

impl ComposerChromeState {
    fn initial() -> Self {
        Self {
            content_is_empty: true,
            visual_line_count: 1,
            ..Self::default()
        }
    }
}

impl Render for ComposerChromeState {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        div()
    }
}

/// Cache key for one shaped layout of the editor text. Every input that can
/// change DirectWrite shaping is part of the key, so a hit is exact.
#[derive(PartialEq)]
struct ShapeKey {
    text: SharedString,
    marked_range: Option<Range<usize>>,
    placeholder_full: Option<SharedString>,
    wrap_width_bits: u32,
    font_size_bits: u32,
    line_height_bits: u32,
    font: gpui::Font,
    text_color_bits: (u32, u32, u32, u32),
}

struct ShapeCacheEntry {
    key: ShapeKey,
    line: PromptLayout,
    visual_line_count: usize,
}

pub struct PromptInput {
    pub focus_handle: FocusHandle,
    pub content: SharedString,
    placeholder: SharedString,
    selected_range: Range<usize>,
    /// Open context menu anchor in window coordinates, if any.
    context_menu: Option<Point<Pixels>>,
    selection_reversed: bool,
    marked_range: Option<Range<usize>>,
    last_layout: Option<PromptLayout>,
    last_bounds: Option<Bounds<Pixels>>,
    /// Last caret/IME geometry pushed to the platform IME candidate window,
    /// avoiding redundant `invalidate_character_coordinates` calls on blink ticks.
    last_ime_coords_key: Option<(
        Range<usize>,
        Option<Range<usize>>,
        Bounds<Pixels>,
        Point<Pixels>,
    )>,
    voice_preview: Option<String>,
    voice_preview_scroll: gpui::ScrollHandle,
    composer_bounds: paste_preview::MeasuredBounds,
    visual_line_count: usize,
    is_selecting: bool,
    undo: VecDeque<String>,
    redo: Vec<String>,
    history: Vec<String>,
    history_index: Option<usize>,
    live_draft: String,
    attachments: Vec<Attachment>,
    model_menu_draft: Option<(SharedString, Vec<Attachment>)>,
    attachment_notice: Option<SharedString>,
    /// Short-lived feedback such as `Effort: High`, cleared by a timer.
    transient_notice: Option<SharedString>,
    transient_notice_generation: u64,
    /// The newest paste briefly appears at reading size, then flies into its
    /// thumbnail. The index keeps simultaneous attachments independent.
    attachment_preview: Option<paste_preview::Preview>,
    preview_panel_bounds: paste_preview::MeasuredBounds,
    on_submit: Box<dyn Fn(String, Vec<(String, String)>, bool, &mut Window, &mut App)>,
    on_change: Option<Box<dyn Fn(&str, &mut App)>>,
    on_overlay_cancel: Option<Box<dyn Fn(&mut App) -> bool>>,
    command_models: Vec<String>,
    command_completion: bool,
    /// Chat composers accept newlines; single-line metadata editors do not.
    multiline: bool,
    /// Content for which the user clicked away from the slash suggestions.
    slash_dismissed_for: Option<SharedString>,
    command_selection: usize,
    model_details: HashMap<String, model_menu::ModelDetails>,
    /// Inputs of the last applied `set_model_routes`. RuntimeInfo is
    /// rebroadcast on every usage tick with an unchanged catalog, and
    /// rebuilding plus re-ranking hundreds of routes each time showed up as a
    /// steady share of main-thread time in live profiles.
    applied_model_routes: Option<(Vec<String>, Vec<jcode_sdk::ModelRouteInfo>)>,
    expanded_model_groups: HashSet<String>,
    current_model: Option<String>,
    /// Levels the serving model accepts, for the `/effort` menu.
    effort_ladder: Vec<&'static str>,
    current_effort: Option<String>,
    command_scroll: gpui::ListState,
    suggestions_revision: u64,
    suggestions_cache: RefCell<Option<model_picker::SuggestionsCache>>,
    command_layout_key: Option<(SharedString, usize, gpui::Size<Pixels>)>,
    command_entrance: jcode_desktop_motion::MenuEntrance,
    editor_scroll: gpui::ScrollHandle,
    revealed_caret: Option<(usize, SharedString, gpui::Size<Pixels>)>,
    submission_enabled: bool,
    pending_session: bool,
    spacious: bool,
    /// Right padding reserved for controls the host floats inside the box
    /// (the chat composer's file picker and voice button).
    trailing_inset: f32,
    /// False when a host container draws the box (onboarding email tab).
    chrome: bool,
    /// Cycle example prompts behind an empty chat composer.
    example_prompts: bool,
    /// Project this composer works in. Scopes personalized example prompts.
    working_dir: Option<String>,
    /// Shared with paint and the ticker, outside the entity, so that caret
    /// and placeholder frames do not count as changes to this input: GPUI
    /// retains views between frames and builds again a view whose entities
    /// were updated.
    motion: std::rc::Rc<std::cell::RefCell<MotionState>>,
    /// Coarse Panel-facing state in its own entity (see ComposerChromeState).
    chrome_state: Entity<ComposerChromeState>,
    /// Last published chrome snapshot, to publish only on real flips.
    chrome_cache: ComposerChromeState,
    /// Set when the catalog routes changed and must be republished.
    chrome_routes_dirty: bool,
    /// The one shaped layout retained between frames. Caret glide and blink
    /// frames reuse it instead of reshaping unchanged text.
    shape_cache: RefCell<Option<ShapeCacheEntry>>,
    #[cfg(test)]
    shape_text_calls: std::cell::Cell<usize>,
}

impl Drop for PromptInput {
    fn drop(&mut self) {
        // Cancel the ticker task AFTER releasing the RefCell borrow:
        // taking it inside a short borrow block and dropping it outside
        // keeps task cancellation from re-entering the RefCell, and with
        // the ticker holding only a Weak it cannot keep this state alive.
        let task = {
            let mut state = self.motion.borrow_mut();
            state.waker = None;
            state.ticker.take()
        };
        drop(task);
    }
}

/// Example prompts chosen for one seed, project and personalized catalog.
struct PickedPrompts {
    seed: usize,
    /// Identity of the personalized catalog they were picked from.
    source: Option<usize>,
    working_dir: Option<String>,
    prompts: [SharedString; 2],
}

/// Placeholder typewriter and caret motion. Never snapshotted.
struct MotionState {
    /// Last content or caret change. Motion settles relative to this.
    epoch: Instant,
    key: Option<(SharedString, usize)>,
    seed: usize,
    /// Example prompts picked for `seed`, with the inputs they came from.
    prompts: Option<PickedPrompts>,
    glide: Option<motion::CaretMotion>,
    /// Whether the previous prepaint had an active IME composition.
    was_marked: bool,
    /// Set by `EntityInputHandler` on IME composition, commit, unmark, or
    /// direct non-ASCII IME input so the next prepaint snaps the caret even if
    /// composition started and committed before a paint ran.
    ime_snap_pending: bool,
    /// Delay until the painted motion next changes. `None` once settled.
    next: Option<Duration>,
    /// Bumped on every publish. The ticker races its sleeps against a
    /// change here and parks on `generation != seen` after notifying, so
    /// production's asynchronous draw (publish happens a frame after
    /// `notify`, unlike the test executor's synchronous draw) can never
    /// leave it reading a stale `None` and dropping to the 33ms grid.
    generation: u64,
    /// Waker of the ticker task while it is parked in `poll_fn`, woken by
    /// `publish` so a fresh cadence (or settle) reschedules it at once.
    waker: Option<std::task::Waker>,
    ticker: Option<gpui::Task<()>>,
}

impl MotionState {
    /// Publish the next motion delay (`None` once settled): store it,
    /// bump `generation`, and wake the parked ticker if any.
    fn publish(&mut self, next: Option<Duration>) {
        self.next = next;
        self.generation = self.generation.wrapping_add(1);
        if let Some(waker) = self.waker.take() {
            waker.wake();
        }
    }
}

impl Default for MotionState {
    fn default() -> Self {
        let seed = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |since| since.subsec_nanos() as usize);
        Self {
            epoch: Instant::now(),
            key: None,
            seed,
            prompts: None,
            glide: None,
            was_marked: false,
            ime_snap_pending: false,
            next: None,
            generation: 0,
            waker: None,
            ticker: None,
        }
    }
}

/// Sleep `sleep` unless a fresh publish lands first. Returns `true` when
/// superseded by a new generation (abort and reschedule on the fresh
/// `next`), `false` when the sleep simply elapsed. While parked, the
/// task waker is registered in the state so `publish` wakes it at once:
/// zero polling wakeups during long solid-phase sleeps.
async fn sleep_unless_published(
    shared: std::rc::Weak<RefCell<MotionState>>,
    generation: u64,
    sleep: impl std::future::Future<Output = ()>,
) -> bool {
    let mut sleep = Box::pin(sleep);
    std::future::poll_fn(move |task_cx| {
        {
            let Some(rc) = shared.upgrade() else {
                return std::task::Poll::Ready(true);
            };
            let mut state = rc.borrow_mut();
            if state.generation != generation {
                state.waker = None;
                return std::task::Poll::Ready(true);
            }
            state.waker = Some(task_cx.waker().clone());
        }
        match sleep.as_mut().poll(task_cx) {
            std::task::Poll::Ready(()) => {
                if let Some(rc) = shared.upgrade() {
                    rc.borrow_mut().waker = None;
                }
                std::task::Poll::Ready(false)
            }
            std::task::Poll::Pending => std::task::Poll::Pending,
        }
    })
    .await
}

/// Park until the next publish (generation change) or entity drop. After
/// a notify this is what bridges production's asynchronous draw: the
/// fresh `next` only exists once GPUI actually paints, possibly a frame
/// after the notify, and `publish` always bumps generation (even for
/// `None`) and wakes us.
async fn await_published(
    shared: std::rc::Weak<RefCell<MotionState>>,
    weak: gpui::WeakEntity<PromptInput>,
    generation: u64,
) {
    std::future::poll_fn(move |task_cx| {
        if weak.upgrade().is_none() {
            return std::task::Poll::Ready(());
        }
        let Some(rc) = shared.upgrade() else {
            return std::task::Poll::Ready(());
        };
        let mut state = rc.borrow_mut();
        if state.generation != generation {
            state.waker = None;
            std::task::Poll::Ready(())
        } else {
            state.waker = Some(task_cx.waker().clone());
            std::task::Poll::Pending
        }
    })
    .await;
}

/// Exit hygiene: clear the parked waker and take the ticker task out of
/// the state inside a short borrow, dropping it only after the borrow
/// is released so task cancellation can never re-enter the `RefCell`.
fn stop_caret_ticker(shared: &std::rc::Weak<RefCell<MotionState>>) {
    let Some(rc) = shared.upgrade() else {
        return;
    };
    let task = {
        let mut state = rc.borrow_mut();
        state.waker = None;
        state.ticker.take()
    };
    drop(task);
}

/// The one bounded ticker for placeholder typing, caret breathing, and
/// caret gliding. It notifies only this input entity and exits (clearing
/// `ticker`) as soon as a paint publishes `None`.
fn start_caret_ticker(
    shared: std::rc::Weak<RefCell<MotionState>>,
    weak: gpui::WeakEntity<PromptInput>,
    id: gpui::EntityId,
    cx: &mut Context<PromptInput>,
) -> gpui::Task<()> {
    cx.spawn(async move |_, cx| {
        loop {
            if weak.upgrade().is_none() {
                stop_caret_ticker(&shared);
                break;
            }
            let Some((generation, next)) = shared.upgrade().map(|rc| {
                let state = rc.borrow();
                (state.generation, state.next)
            }) else {
                break;
            };
            let Some(delay) = next else {
                stop_caret_ticker(&shared);
                break;
            };
            // Pace from the freshly published delay: glide frames at
            // GLIDE_TICK (16ms, never the 33ms grid), solid-phase waits
            // for their full remaining delay, breathing/placeholder
            // ticks on the shared grid. Any publish during the sleep
            // (keystroke mid-solid-phase) supersedes it instantly.
            let superseded = if delay == Duration::ZERO {
                sleep_unless_published(
                    shared.clone(),
                    generation,
                    crate::animation_clock::next_tick(cx.background_executor(), motion::TICK),
                )
                .await
            } else {
                sleep_unless_published(
                    shared.clone(),
                    generation,
                    cx.background_executor().timer(delay),
                )
                .await
            };
            if superseded {
                continue;
            }
            if weak.upgrade().is_none() {
                stop_caret_ticker(&shared);
                break;
            }
            let Some(generation_before) = shared
                .upgrade()
                .map(|rc| rc.borrow().generation)
            else {
                break;
            };
            // Notify by id WITHOUT updating the entity: an entity update
            // marks the input dirty and rebuilds the cached panel above
            // it on every tick (measured), while id-notify only repaints
            // the composer subtree. The upgrade check just above (no
            // await in between) covers the dropped-entity case.
            cx.update(|app| app.notify(id));
            await_published(shared.clone(), weak.clone(), generation_before).await;
        }
    })
}

/// Whether an edit lands the caret immediately instead of gliding it.
/// Active IME composition, IME commit/exit (where preedit pinyin collapses
/// into CJK text of a different width), and direct non-ASCII IME commits all
/// snap so the caret and candidate window never drift or recoil during fast
/// Chinese typing.
fn caret_snaps_on_edit(
    reduced: bool,
    style: crate::config::CaretStyle,
    ime_active_or_commit: bool,
) -> bool {
    reduced || style == crate::config::CaretStyle::Classic || ime_active_or_commit
}

fn motion_reduced(cx: &App) -> bool {
    cx.reduce_motion()
        || crate::config::reduce_motion()
        || crate::config::get().appearance.reduce_motion
        || crate::harness::screenshot_mode()
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct CommandSuggestion {
    value: String,
    help: String,
    detail: Option<String>,
    header: Option<String>,
    toggle: Option<String>,
}

fn command_suggestions(input: &str, models: &[String]) -> Vec<CommandSuggestion> {
    command_suggestions_with_efforts(input, models, EffortMenu::default())
}

/// What the `/effort` menu offers: the serving model's ladder and its level.
#[derive(Clone, Copy, Default)]
struct EffortMenu<'a> {
    ladder: Option<&'a [&'static str]>,
    current: Option<&'a str>,
}

fn command_suggestions_with_efforts(
    input: &str,
    models: &[String],
    efforts: EffortMenu<'_>,
) -> Vec<CommandSuggestion> {
    let trimmed = input.trim_start();
    if !trimmed.starts_with('/') || trimmed.contains('\n') {
        return Vec::new();
    }
    // Keep the command in the composer, so typing `/models` remains possible.
    // Model rows replace the command rows in the same suggestion area.
    if trimmed == "/model" || trimmed.starts_with("/model ") {
        let query = trimmed
            .split_once(' ')
            .map(|(_, query)| query.trim().to_ascii_lowercase())
            .unwrap_or_default();
        return models
            .iter()
            .filter(|model| query.is_empty() || model.to_ascii_lowercase().contains(&query))
            .map(|model| CommandSuggestion {
                value: format!("/model {model}"),
                help: crate::tr("Switch this session").into(),
                detail: None,
                header: None,
                toggle: None,
            })
            .collect();
    }
    if trimmed == "/effort" || trimmed.starts_with("/effort ") {
        let query = trimmed
            .split_once(' ')
            .map(|(_, query)| query.trim().to_ascii_lowercase())
            .unwrap_or_default();
        let fallback = crate::effort::ladder(None, None);
        let ladder = efforts.ladder.unwrap_or(&fallback);
        return ladder
            .iter()
            .copied()
            .filter(|effort| query.is_empty() || effort.contains(&query))
            .map(|effort| CommandSuggestion {
                value: format!("/effort {effort}"),
                help: if efforts.current == Some(effort) {
                    crate::tr("Current").into()
                } else {
                    crate::tr("Set reasoning effort").into()
                },
                detail: None,
                header: None,
                toggle: None,
            })
            .collect();
    }
    let query = trimmed.to_ascii_lowercase();
    let mut commands = registered_command_entries()
        .filter_map(|(command, help)| {
            let command_lower = command.to_ascii_lowercase();
            let help_lower = help.to_ascii_lowercase();
            (command_lower.starts_with(&query)
                || command_lower.contains(query.trim_start_matches('/'))
                || help_lower.contains(query.trim_start_matches('/')))
            .then_some((command, help, command_lower.starts_with(&query)))
        })
        .collect::<Vec<_>>();
    commands.sort_by_key(|(_, _, prefix)| !prefix);
    commands
        .into_iter()
        .map(|(value, help, _)| CommandSuggestion {
            value: value.into(),
            help: help.into(),
            detail: None,
            header: None,
            toggle: None,
        })
        .collect()
}

fn accepted_command_submission(
    suggestions: &[CommandSuggestion],
    selection: usize,
) -> Option<String> {
    let suggestion = suggestions.get(selection.min(suggestions.len().saturating_sub(1)))?;
    // Matching includes descriptions, not only command-name prefixes. Enter
    // must select the highlighted result for either kind of search.
    suggestion
        .toggle
        .is_none()
        .then(|| suggestion.value.clone())
}

/// First model row a newly expanded group reveals (the fourth row, since the
/// collapsed group already showed three), clamped to the group's last model.
fn first_revealed_model_index(rows: &[CommandSuggestion], key: &str) -> Option<usize> {
    let toggle_index = rows
        .iter()
        .position(|row| row.toggle.as_deref() == Some(key))?;
    let mut group_start = toggle_index;
    while group_start > 0 && rows[group_start].header.is_none() {
        group_start -= 1;
    }
    let last_model = toggle_index.checked_sub(1)?;
    (last_model >= group_start).then(|| (group_start + 3).min(last_model))
}

#[derive(Clone)]
struct Attachment {
    media_type: String,
    encoded: String,
    label: SharedString,
    preview: Option<Arc<gpui::Image>>,
    bounds: paste_preview::MeasuredBounds,
}

fn preview_image(media_type: &str, bytes: Vec<u8>) -> Option<Arc<gpui::Image>> {
    Some(crate::image_cache::encoded(
        gpui::ImageFormat::from_mime_type(media_type)?,
        bytes,
    ))
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct PromptInputSnapshot {
    pub content: String,
    pub selection_start: usize,
    pub selection_end: usize,
    pub selection_reversed: bool,
    pub history: Vec<String>,
    pub history_index: Option<usize>,
    pub live_draft: String,
    pub attachments: Vec<AttachmentSnapshot>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct AttachmentSnapshot {
    pub media_type: String,
    pub encoded: String,
    pub label: String,
}

impl Attachment {
    /// Reconstruct both persisted drafts and recalled queued prompts. Only
    /// images get a GPUI preview. Video payloads remain opaque base64.
    fn restore(snapshot: AttachmentSnapshot) -> Option<Self> {
        let AttachmentSnapshot {
            media_type,
            encoded,
            label,
        } = snapshot;
        let preview = if media_type.starts_with("video/") {
            let max = jcode_desktop_model::prompt_media::MAX_VIDEO_BYTES as usize;
            if encoded.is_empty() || encoded.len() > base64::encoded_len(max, true)? {
                return None;
            }
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(&encoded)
                .ok()?;
            if bytes.len() > max {
                return None;
            }
            None
        } else {
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(&encoded)
                .ok()?;
            Some(preview_image(&media_type, bytes)?)
        };
        Some(Self {
            media_type,
            encoded,
            label: label.into(),
            preview,
            bounds: Default::default(),
        })
    }
}

impl PromptInput {
    fn update_attachment_count(&mut self) {
        let attachment_types: Vec<&str> = self
            .attachments
            .iter()
            .map(|attachment| attachment.media_type.as_str())
            .collect();
        self.attachment_notice =
            jcode_desktop_model::prompt_media::attachment_count(attachment_types.iter().copied())
                .map(|count| {
                    if jcode_desktop_i18n::is_zh() {
                        let images = attachment_types
                            .iter()
                            .filter(|media_type| !media_type.starts_with("video/"))
                            .count();
                        let videos = attachment_types.len() - images;
                        let label = match (images, videos) {
                            (1, 0) => "1 张图片".to_string(),
                            (n, 0) => format!("{n} 张图片"),
                            (0, 1) => "1 个视频".to_string(),
                            (0, n) => format!("{n} 个视频"),
                            (i, v) => format!("{} 个附件", i + v),
                        };
                        format!("已附加 {label}").into()
                    } else {
                        format!("{count} attached").into()
                    }
                });
    }

    pub fn snapshot(&self) -> PromptInputSnapshot {
        // A transient picker must never replace the user's persisted draft.
        let (content, attachments) = self
            .model_menu_draft
            .as_ref()
            .map(|(content, attachments)| (content, attachments))
            .unwrap_or((&self.content, &self.attachments));
        let selection = if self.model_menu_draft.is_some() {
            content.len()..content.len()
        } else {
            self.selected_range.clone()
        };
        PromptInputSnapshot {
            content: content.to_string(),
            selection_start: selection.start,
            selection_end: selection.end,
            selection_reversed: self.selection_reversed,
            history: self.history.clone(),
            history_index: self.history_index,
            live_draft: self.live_draft.clone(),
            attachments: attachments
                .iter()
                .map(|attachment| AttachmentSnapshot {
                    media_type: attachment.media_type.clone(),
                    encoded: attachment.encoded.clone(),
                    label: attachment.label.to_string(),
                })
                .collect(),
        }
    }

    pub fn restore(&mut self, snapshot: PromptInputSnapshot, cx: &mut Context<Self>) {
        self.model_menu_draft = None;
        self.clear_slash_dismissal();
        let len = snapshot.content.len();
        self.content = snapshot.content.into();
        self.selected_range = snapshot.selection_start.min(len)..snapshot.selection_end.min(len);
        if self.selected_range.end < self.selected_range.start {
            self.selected_range = self.selected_range.end..self.selected_range.start;
        }
        self.selection_reversed = snapshot.selection_reversed;
        self.history = snapshot.history;
        self.history_index = snapshot
            .history_index
            .filter(|index| *index < self.history.len());
        self.live_draft = snapshot.live_draft;
        self.attachments = snapshot
            .attachments
            .into_iter()
            .filter_map(Attachment::restore)
            .collect();
        self.attachment_preview = None;
        self.update_attachment_count();
        self.marked_range = None;
        self.undo.clear();
        self.redo.clear();
        self.sync_chrome(cx);
        cx.notify();
    }

    fn remove_attachment(&mut self, index: usize, cx: &mut Context<Self>) {
        if index >= self.attachments.len() {
            return;
        }
        self.attachments.remove(index);
        self.attachment_preview = None;
        self.update_attachment_count();
        self.sync_chrome(cx);
        cx.notify();
    }

    pub fn new(
        cx: &mut Context<Self>,
        placeholder: impl Into<SharedString>,
        on_submit: impl Fn(String, Vec<(String, String)>, &mut Window, &mut App) + 'static,
    ) -> Self {
        Self::new_with_queue(cx, placeholder, move |text, images, _, window, cx| {
            on_submit(text, images, window, cx)
        })
    }

    pub(crate) fn new_with_queue(
        cx: &mut Context<Self>,
        placeholder: impl Into<SharedString>,
        on_submit: impl Fn(String, Vec<(String, String)>, bool, &mut Window, &mut App) + 'static,
    ) -> Self {
        let chrome_state = cx.new(|_| ComposerChromeState::initial());
        Self {
            focus_handle: cx.focus_handle(),
            content: "".into(),
            placeholder: placeholder.into(),
            selected_range: 0..0,
            context_menu: None,
            selection_reversed: false,
            marked_range: None,
            last_layout: None,
            last_bounds: None,
            last_ime_coords_key: None,
            voice_preview: None,
            voice_preview_scroll: gpui::ScrollHandle::new(),
            composer_bounds: Default::default(),
            visual_line_count: 1,
            is_selecting: false,
            undo: VecDeque::new(),
            redo: Vec::new(),
            history: Vec::new(),
            history_index: None,
            live_draft: String::new(),
            attachments: Vec::new(),
            model_menu_draft: None,
            attachment_notice: None,
            transient_notice: None,
            transient_notice_generation: 0,
            attachment_preview: None,
            preview_panel_bounds: Default::default(),
            on_submit: Box::new(on_submit),
            on_change: None,
            on_overlay_cancel: None,
            command_models: Vec::new(),
            command_completion: true,
            multiline: true,
            slash_dismissed_for: None,
            command_selection: 0,
            model_details: HashMap::new(),
            applied_model_routes: None,
            expanded_model_groups: HashSet::new(),
            current_model: None,
            effort_ladder: crate::effort::ladder(None, None),
            current_effort: None,
            command_scroll: gpui::ListState::new(0, gpui::ListAlignment::Top, px(48.)),
            suggestions_revision: 0,
            suggestions_cache: RefCell::new(None),
            command_layout_key: None,
            command_entrance: jcode_desktop_motion::MenuEntrance::default(),
            editor_scroll: gpui::ScrollHandle::new(),
            revealed_caret: None,
            submission_enabled: true,
            pending_session: false,
            spacious: false,
            trailing_inset: 0.,
            chrome: true,
            example_prompts: false,
            working_dir: None,
            motion: Default::default(),
            chrome_state,
            chrome_cache: ComposerChromeState::initial(),
            chrome_routes_dirty: false,
            shape_cache: RefCell::new(None),
            #[cfg(test)]
            shape_text_calls: std::cell::Cell::new(0),
        }
    }

    /// Chat composers show animated example prompts while empty.
    pub(crate) fn with_example_prompts(mut self) -> Self {
        self.example_prompts = true;
        self
    }

    /// Placeholder shown at `now`, the example it belongs to, and whether it
    /// is still animating.
    fn placeholder_text(
        &self,
        now: Instant,
        cx: &App,
    ) -> (SharedString, Option<SharedString>, bool) {
        if !self.example_prompts {
            return (self.placeholder.clone(), None, false);
        }
        let reduced = motion_reduced(cx);
        let mut state = self.motion.borrow_mut();
        let source = cx
            .try_global::<crate::example_prompts::ExamplePrompts>()
            .map(|global| Arc::as_ptr(&global.0) as usize);
        let fresh = state.prompts.as_ref().is_some_and(|picked| {
            picked.seed == state.seed
                && picked.source == source
                && picked.working_dir == self.working_dir
        });
        if !fresh {
            let personal = crate::example_prompts::for_dir(cx, self.working_dir.as_deref());
            let prompts = motion::pick_prompts(&personal, state.seed).map(SharedString::from);
            if state
                .prompts
                .as_ref()
                .is_some_and(|picked| picked.prompts != prompts)
            {
                // Sessions loaded after the composer appeared. Start the new
                // example from its first letter rather than mid-word.
                state.epoch = now;
            }
            state.prompts = Some(PickedPrompts {
                seed: state.seed,
                source,
                working_dir: self.working_dir.clone(),
                prompts,
            });
        }
        let picked = state
            .prompts
            .as_ref()
            .expect("example prompts were just picked");
        let elapsed = now.saturating_duration_since(state.epoch);
        let prompts = [picked.prompts[0].as_ref(), picked.prompts[1].as_ref()];
        let (shown, full, live) = motion::placeholder_at(elapsed, prompts, reduced);
        let full = picked
            .prompts
            .iter()
            .find(|prompt| prompt.as_ref() == full)
            .cloned();
        let shown = if full.as_ref().is_some_and(|full| full.len() == shown.len()) {
            full.clone().unwrap_or_default()
        } else {
            SharedString::from(shown.to_owned())
        };
        (shown, full, live)
    }

    /// Scope personalized example prompts to this project.
    pub(crate) fn set_working_dir(&mut self, working_dir: Option<&str>) {
        if self.working_dir.as_deref() != working_dir {
            self.working_dir = working_dir.map(str::to_owned);
        }
    }

    pub(crate) fn working_dir(&self) -> Option<&str> {
        self.working_dir.as_deref()
    }

    /// Whether `set_spacious` or `set_trailing_inset` with these values would
    /// change anything. Checked before updating while a frame is drawn.
    pub(crate) fn needs_layout_update(&self, spacious: bool, trailing_inset: f32) -> bool {
        self.spacious != spacious || self.trailing_inset != trailing_inset
    }

    pub(crate) fn has_voice_preview(&self) -> bool {
        self.voice_preview.is_some()
    }

    /// The coarse state entity the owning Panel reads in its render, so a
    /// keystroke never becomes a Panel own-dependency.
    pub(crate) fn composer_chrome(&self) -> Entity<ComposerChromeState> {
        self.chrome_state.clone()
    }

    fn coarse_chrome(&self) -> ComposerChromeState {
        let has_trimmed_text = !self.content.trim().is_empty();
        let has_attachments = !self.attachments.is_empty();
        ComposerChromeState {
            has_trimmed_text,
            has_draft: has_trimmed_text || has_attachments,
            content_is_empty: self.content.is_empty(),
            has_attachments,
            has_context_menu: self.context_menu.is_some(),
            paste_preview_active: self.attachment_preview.is_some(),
            has_voice_preview: self.voice_preview.is_some(),
            visual_line_count: self.visual_line_count,
            available_routes: Vec::new(),
        }
    }

    /// Republish the coarse state only when a flag actually flipped (or the
    /// model catalog changed). Called from every content, attachment, menu
    /// and preview mutation, plus render and paint as a safety net, so the
    /// Panel rebuilds in the same frame as e.g. empty -> non-empty but
    /// never for `"a" -> "ab"` or `"abc" -> "ab"`.
    fn sync_chrome(&mut self, cx: &mut App) {
        let next = self.coarse_chrome();
        let routes_dirty = std::mem::take(&mut self.chrome_routes_dirty);
        let cache = &self.chrome_cache;
        let coarse_changed = next.has_trimmed_text != cache.has_trimmed_text
            || next.has_draft != cache.has_draft
            || next.content_is_empty != cache.content_is_empty
            || next.has_attachments != cache.has_attachments
            || next.has_context_menu != cache.has_context_menu
            || next.paste_preview_active != cache.paste_preview_active
            || next.has_voice_preview != cache.has_voice_preview
            || next.visual_line_count != cache.visual_line_count;
        if !coarse_changed && !routes_dirty {
            return;
        }
        let mut publish = next;
        publish.available_routes = if routes_dirty {
            self.available_model_routes()
        } else {
            self.chrome_cache.available_routes.clone()
        };
        self.chrome_cache = publish.clone();
        let chrome = self.chrome_state.clone();
        chrome.update(cx, |state, cx| {
            *state = publish;
            cx.notify();
        });
    }

    pub(crate) fn set_spacious(&mut self, spacious: bool, cx: &mut Context<Self>) {
        if self.spacious != spacious {
            self.spacious = spacious;
            cx.notify();
        }
    }

    /// Reserve room at the right edge for a host-drawn control.
    pub(crate) fn set_trailing_inset(&mut self, inset: f32, cx: &mut Context<Self>) {
        if self.trailing_inset != inset {
            self.trailing_inset = inset;
            cx.notify();
        }
    }

    /// The host draws the fill, border and corners around this field.
    pub(crate) fn without_chrome(mut self) -> Self {
        self.chrome = false;
        self
    }

    /// Plain metadata editors should not interpret titles as slash commands
    /// and stay strictly single-line.
    pub(crate) fn without_command_completion(mut self) -> Self {
        self.command_completion = false;
        self.multiline = false;
        self
    }

    pub fn with_on_change(mut self, on_change: impl Fn(&str, &mut App) + 'static) -> Self {
        self.on_change = Some(Box::new(on_change));
        self
    }

    /// Explicitly disable submission without disabling editing or focus.
    /// Startup panels instead queue prompts and separately gate slash commands.
    pub fn set_submission_enabled(&mut self, enabled: bool, cx: &mut Context<Self>) {
        self.submission_enabled = enabled;
        cx.notify();
    }

    pub(crate) fn is_composing(&self) -> bool {
        self.marked_range.is_some()
    }

    pub(crate) fn set_pending_session(&mut self, pending: bool, cx: &mut Context<Self>) {
        self.pending_session = pending;
        if !pending && self.attachment_notice.as_deref() == Some(crate::tr(PENDING_COMMAND_NOTICE)) {
            self.attachment_notice = None;
        }
        cx.notify();
    }

    pub fn with_on_overlay_cancel(mut self, cancel: impl Fn(&mut App) -> bool + 'static) -> Self {
        self.on_overlay_cancel = Some(Box::new(cancel));
        self
    }

    pub fn set_command_models(&mut self, models: Vec<String>, cx: &mut Context<Self>) {
        if self.command_models != models {
            self.command_models = models;
            self.applied_model_routes = None;
            self.suggestions_revision += 1;
            self.command_selection = 0;
            cx.notify();
        }
    }

    pub fn set_model_routes(
        &mut self,
        mut models: Vec<String>,
        routes: &[jcode_sdk::ModelRouteInfo],
        current_model: Option<String>,
        cx: &mut Context<Self>,
    ) {
        if self
            .applied_model_routes
            .as_ref()
            .is_some_and(|(applied_models, applied_routes)| {
                *applied_models == models && applied_routes.as_slice() == routes
            })
        {
            self.set_current_model(current_model, cx);
            return;
        }
        let applied = (models.clone(), routes.to_vec());
        let selected = self
            .command_suggestions()
            .get(self.command_selection)
            .cloned();
        self.model_details = model_menu::from_routes(routes);
        self.suggestions_revision += 1;
        self.current_model = current_model;
        if !routes.is_empty() {
            models = self.model_details.keys().cloned().collect();
        }
        model_menu::rank(&mut models, &self.model_details);
        self.set_command_models(models, cx);
        self.applied_model_routes = Some(applied);
        self.chrome_routes_dirty = true;
        if let Some(model) = selected
            .as_ref()
            .and_then(|row| row.value.strip_prefix("/model "))
        {
            if !self
                .command_suggestions()
                .iter()
                .any(|row| row.value == format!("/model {model}"))
                && self
                    .command_models
                    .iter()
                    .any(|candidate| candidate == model)
            {
                self.expanded_model_groups
                    .insert(model_menu::group_key(model, &self.model_details));
                self.suggestions_revision += 1;
            }
        }
        // A background usage update must not move Enter onto a different model.
        if let Some(index) = selected.and_then(|selected| {
            self.command_suggestions().iter().position(|row| {
                if selected.toggle.is_some() {
                    row.toggle == selected.toggle
                } else {
                    row.toggle.is_none() && row.value == selected.value
                }
            })
        }) {
            self.command_selection = index;
            self.reveal_command(index);
        }
        self.sync_chrome(cx);
        cx.notify();
    }

    pub fn set_current_model(&mut self, model: Option<String>, cx: &mut Context<Self>) {
        if self.current_model != model {
            self.current_model = model;
            self.suggestions_revision += 1;
            cx.notify();
        }
    }

    /// Available catalog routes reported by the runtime, for surfaces outside
    /// the composer such as the orchestration center model picker.
    pub(crate) fn available_model_routes(&self) -> Vec<jcode_sdk::ModelRouteInfo> {
        self.applied_model_routes
            .as_ref()
            .map(|(_, routes)| routes.iter().filter(|r| r.available).cloned().collect())
            .unwrap_or_default()
    }

    #[cfg(test)]
    pub fn model_picker_rows(&self) -> Vec<(String, bool)> {
        self.command_suggestions()
            .iter()
            .enumerate()
            .filter_map(|(index, suggestion)| {
                suggestion.value.strip_prefix("/model ").map(|model| {
                    (
                        self.model_details
                            .get(model)
                            .map_or_else(|| model.to_string(), |detail| detail.model.clone()),
                        index == self.command_selection,
                    )
                })
            })
            .collect()
    }

    #[cfg(test)]
    pub(crate) fn command_models(&self) -> &[String] {
        &self.command_models
    }

    /// An available catalog spec for a signed-in provider, preferring the current model.
    pub(crate) fn provider_route_spec(
        &self,
        provider: &str,
        current: Option<&str>,
    ) -> Option<String> {
        provider_route_spec_in(&self.model_details, provider, current)
    }

    fn build_command_suggestions(&self) -> Vec<CommandSuggestion> {
        if !self.command_completion {
            return Vec::new();
        }
        if self.slash_dismissed_for.as_deref() == Some(self.content.as_str()) {
            return Vec::new();
        }
        let now = model_menu::now_unix_secs();
        let current = model_menu::current_spec(
            self.current_model.as_deref(),
            &self.command_models,
            &self.model_details,
        );
        let trimmed = self.content.trim_start();
        let suggestions =
            if !trimmed.contains('\n') && (trimmed == "/model" || trimmed.starts_with("/model ")) {
                let query = trimmed.strip_prefix("/model").unwrap_or_default();
                model_menu::grouped_rows(
                    &self.command_models,
                    &self.model_details,
                    self.current_model.as_deref(),
                    &self.expanded_model_groups,
                    query,
                )
                .into_iter()
                .map(|row| CommandSuggestion {
                    value: row.value,
                    help: String::new(),
                    detail: None,
                    header: row.header,
                    toggle: row.toggle,
                })
                .collect()
            } else {
                command_suggestions_with_efforts(
                    &self.content,
                    &self.command_models,
                    EffortMenu {
                        ladder: Some(&self.effort_ladder),
                        current: self.current_effort.as_deref(),
                    },
                )
            };
        suggestions
            .into_iter()
            .map(|mut suggestion| {
                if let Some(model) = suggestion.value.strip_prefix("/model ") {
                    // Keep the provider and exact model id visible on every
                    // row. Usage history is too often empty to be useful, and
                    // the user needs to tell same-named routes apart.
                    suggestion.detail = Some(if cfg!(test) {
                        self.model_details
                            .get(model)
                            .map(|details| details.label(now))
                            .unwrap_or_else(|| model_menu::usage_label(None, now))
                    } else {
                        self.model_details
                            .get(model)
                            .map(|details| details.provider_and_model_label())
                            .unwrap_or_else(|| model.to_string())
                    });
                    suggestion.help = if current == Some(model) {
                        crate::tr("Current").into()
                    } else {
                        String::new()
                    };
                }
                suggestion
            })
            .collect()
    }

    fn toggle_model_group(&mut self, key: String, cx: &mut Context<Self>) {
        let was_expanded = self.expanded_model_groups.contains(&key);
        if was_expanded {
            self.expanded_model_groups.remove(&key);
        } else {
            self.expanded_model_groups.insert(key.clone());
        }
        self.suggestions_revision += 1;
        let rows = self.command_suggestions();
        if was_expanded {
            // Collapsed: stay on the disclosure the user just clicked.
            if let Some(index) = rows
                .iter()
                .position(|row| row.toggle.as_ref() == Some(&key))
            {
                self.command_selection = index;
                self.reveal_command(index);
            }
        } else if let Some(index) = first_revealed_model_index(&rows, &key) {
            // Expanded: anchor on the first newly revealed model rather than
            // jumping down to the moved disclosure at the bottom of the group.
            self.command_selection = index;
            self.reveal_command(index);
        }
        cx.notify();
    }

    fn submit(&mut self, _: &Submit, window: &mut Window, cx: &mut Context<Self>) {
        self.submit_prompt(false, window, cx);
    }

    fn queue(&mut self, _: &Queue, window: &mut Window, cx: &mut Context<Self>) {
        self.submit_prompt(true, window, cx);
    }

    fn submit_prompt(&mut self, queued: bool, window: &mut Window, cx: &mut Context<Self>) {
        // IME composition in progress (e.g. Chinese Pinyin candidates):
        // Enter selects a candidate, it must never submit the raw
        // marked fragment. Drop the marked state and swallow this one.
        if self.marked_range.is_some() {
            self.unmark_text(window, cx);
            cx.notify();
            return;
        }
        if !self.submission_enabled {
            return;
        }
        if self.pending_session
            && self.command_completion
            && self.content.trim_start().starts_with('/')
            && !(self.attachments.is_empty()
                && (crate::commands::is_resume_command(&self.content)
                    || crate::commands::is_accounts_command(&self.content)
                    || crate::commands::reset_command(&self.content).is_some()))
        {
            self.attachment_notice = Some(crate::tr(PENDING_COMMAND_NOTICE).into());
            cx.notify();
            return;
        }
        let raw_content = self.content.to_string();
        let mut content = raw_content.trim().to_string();
        if content.is_empty() && self.attachments.is_empty() {
            return;
        }
        if self.command_completion && self.attachments.is_empty() {
            let suggestions = self.command_suggestions();
            if let Some(key) = suggestions
                .get(self.command_selection)
                .and_then(|row| row.toggle.clone())
            {
                self.toggle_model_group(key, cx);
                return;
            }
            if (raw_content.trim_start() == "/model"
                || raw_content.trim_start().starts_with("/model "))
                && suggestions.is_empty()
            {
                return;
            }
            if let Some(accepted) =
                accepted_command_submission(&suggestions, self.command_selection)
            {
                content = accepted;
            }
        }
        let content = if content.is_empty() {
            let videos = self
                .attachments
                .iter()
                .filter(|a| a.media_type.starts_with("video/"))
                .count();
            match videos {
                0 => "[image]",
                n if n == self.attachments.len() => "[video]",
                _ => "[image] [video]",
            }
            .to_string()
        } else {
            content
        };
        let images = std::mem::take(&mut self.attachments)
            .into_iter()
            .map(|image| (image.media_type, image.encoded))
            .collect();
        self.attachment_notice = None;
        self.attachment_preview = None;
        self.clear_slash_dismissal();
        self.content = "".into();
        self.expanded_model_groups.clear();
        self.suggestions_revision += 1;
        // The cleared editor is one line immediately. Waiting for its next
        // paint leaves a tall, empty composer after a wrapped prompt submits.
        self.visual_line_count = 1;
        self.selected_range = 0..0;
        self.marked_range = None;
        self.history.push(content.clone());
        self.history_index = None;
        self.live_draft.clear();
        self.command_selection = 0;
        self.sync_chrome(cx);
        (self.on_submit)(content, images, queued, window, cx);
        cx.notify();
    }

    fn left(&mut self, _: &Left, _: &mut Window, cx: &mut Context<Self>) {
        if self.selected_range.is_empty() {
            self.move_to(self.previous_boundary(self.cursor_offset()), cx);
        } else {
            self.move_to(self.selected_range.start, cx)
        }
    }

    fn right(&mut self, _: &Right, _: &mut Window, cx: &mut Context<Self>) {
        if self.selected_range.is_empty() {
            self.move_to(self.next_boundary(self.selected_range.end), cx);
        } else {
            self.move_to(self.selected_range.end, cx)
        }
    }

    fn select_left(&mut self, _: &SelectLeft, _: &mut Window, cx: &mut Context<Self>) {
        self.select_to(self.previous_boundary(self.cursor_offset()), cx);
    }

    fn select_right(&mut self, _: &SelectRight, _: &mut Window, cx: &mut Context<Self>) {
        self.select_to(self.next_boundary(self.cursor_offset()), cx);
    }

    fn select_all(&mut self, _: &SelectAll, _: &mut Window, cx: &mut Context<Self>) {
        self.move_to(0, cx);
        self.select_to(self.content.len(), cx)
    }

    fn home(&mut self, _: &Home, _: &mut Window, cx: &mut Context<Self>) {
        self.move_to(0, cx);
    }

    fn end(&mut self, _: &End, _: &mut Window, cx: &mut Context<Self>) {
        self.move_to(self.content.len(), cx);
    }

    fn backspace(&mut self, _: &Backspace, window: &mut Window, cx: &mut Context<Self>) {
        if self.selected_range.is_empty() {
            let prev = self.previous_boundary(self.cursor_offset());
            if self.cursor_offset() == prev {
                return;
            }
            self.select_to(prev, cx)
        }
        self.replace_text_in_range(None, "", window, cx)
    }

    fn delete(&mut self, _: &Delete, window: &mut Window, cx: &mut Context<Self>) {
        if self.selected_range.is_empty() {
            let next = self.next_boundary(self.cursor_offset());
            if self.cursor_offset() == next {
                return;
            }
            self.select_to(next, cx)
        }
        self.replace_text_in_range(None, "", window, cx)
    }

    fn attach_image(
        &mut self,
        image: crate::clipboard_image::ClipboardImage,
        cx: &mut Context<Self>,
    ) {
        let label = image.label();
        let Some(preview) = preview_image(&image.media_type, image.bytes.clone()) else {
            self.attachment_notice = Some(crate::tr("could not preview pasted image").into());
            cx.notify();
            return;
        };
        self.attachments.push(Attachment {
            media_type: image.media_type,
            encoded: base64::engine::general_purpose::STANDARD.encode(image.bytes),
            label: label.into(),
            preview: Some(preview),
            bounds: Default::default(),
        });
        self.attachment_preview = Some(paste_preview::Preview::new(self.attachments.len() - 1));
        self.update_attachment_count();
        self.sync_chrome(cx);
        cx.notify();
    }

    pub(crate) fn paste(&mut self, _: &Paste, window: &mut Window, cx: &mut Context<Self>) {
        match crate::clipboard_image::read() {
            Ok(Some(image)) => {
                self.attach_image(image, cx);
                return;
            }
            Ok(None) => {}
            Err(error) => {
                self.attachment_notice = Some(if jcode_desktop_i18n::is_zh() {
                    format!("无法粘贴图像：{error}").into()
                } else {
                    format!("image paste unavailable: {error}").into()
                });
            }
        }
        if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
            let text = if self.multiline {
                // Preserve pasted code and logs as multi-line prompts.
                text.replace("\r\n", "\n").replace('\r', "\n")
            } else {
                // Single-line metadata editors flatten pasted line breaks.
                text.replace("\r\n", " ")
                    .replace(['\r', '\n'], " ")
            };
            self.replace_text_in_range(None, &text, window, cx);
        }
    }

    fn insert_newline(&mut self, _: &InsertNewline, window: &mut Window, cx: &mut Context<Self>) {
        if !self.multiline {
            return;
        }
        self.replace_text_in_range(None, "\n", window, cx);
    }

    fn copy(&mut self, _: &Copy, _: &mut Window, cx: &mut Context<Self>) {
        if !self.selected_range.is_empty() {
            cx.write_to_clipboard(ClipboardItem::new_string(
                self.content[self.selected_range.clone()].to_string(),
            ));
        }
    }

    fn cut(&mut self, _: &Cut, window: &mut Window, cx: &mut Context<Self>) {
        if !self.selected_range.is_empty() {
            cx.write_to_clipboard(ClipboardItem::new_string(
                self.content[self.selected_range.clone()].to_string(),
            ));
            self.replace_text_in_range(None, "", window, cx)
        }
    }

    fn word_left(&mut self, _: &MoveWordLeft, _: &mut Window, cx: &mut Context<Self>) {
        self.move_to(self.previous_word_boundary(self.cursor_offset()), cx);
    }

    fn word_right(&mut self, _: &MoveWordRight, _: &mut Window, cx: &mut Context<Self>) {
        self.move_to(self.next_word_boundary(self.cursor_offset()), cx);
    }

    fn select_word_left(&mut self, _: &SelectWordLeft, _: &mut Window, cx: &mut Context<Self>) {
        self.select_to(self.previous_word_boundary(self.cursor_offset()), cx);
    }

    fn select_word_right(&mut self, _: &SelectWordRight, _: &mut Window, cx: &mut Context<Self>) {
        self.select_to(self.next_word_boundary(self.cursor_offset()), cx);
    }

    fn delete_word_back(
        &mut self,
        _: &DeleteWordBack,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.selected_range.is_empty() {
            self.select_to(self.previous_word_boundary(self.cursor_offset()), cx);
        }
        self.replace_text_in_range(None, "", window, cx);
    }

    fn delete_word_forward(
        &mut self,
        _: &DeleteWordForward,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.selected_range.is_empty() {
            self.select_to(self.next_word_boundary(self.cursor_offset()), cx);
        }
        self.replace_text_in_range(None, "", window, cx);
    }

    fn kill_to_start(&mut self, _: &KillToStart, window: &mut Window, cx: &mut Context<Self>) {
        self.select_to(0, cx);
        self.replace_text_in_range(None, "", window, cx);
    }

    fn kill_to_end(&mut self, _: &KillToEnd, window: &mut Window, cx: &mut Context<Self>) {
        self.select_to(self.content.len(), cx);
        self.replace_text_in_range(None, "", window, cx);
    }

    /// Push one undo snapshot, evicting the oldest entries until both the
    /// step cap (`UNDO_MAX_STEPS`) and the total-bytes cap
    /// (`UNDO_MAX_BYTES`) hold. A single snapshot larger than the byte cap
    /// is not retained at all.
    fn push_undo_history(&mut self, entry: String) {
        self.undo.push_back(entry);
        while !self.undo.is_empty()
            && (self.undo.len() > UNDO_MAX_STEPS
                || self.undo.iter().map(String::len).sum::<usize>() > UNDO_MAX_BYTES)
        {
            self.undo.pop_front();
        }
    }

    fn undo(&mut self, _: &Undo, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(previous) = self.undo.pop_back() {
            self.redo.push(self.content.to_string());
            self.set_content(previous, cx);
        }
    }

    fn redo(&mut self, _: &Redo, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(next) = self.redo.pop() {
            self.push_undo_history(self.content.to_string());
            self.set_content(next, cx);
        }
    }

    fn history_prev(&mut self, _: &HistoryPrev, _: &mut Window, cx: &mut Context<Self>) {
        let suggestions = self.command_suggestions();
        if !suggestions.is_empty() {
            self.command_selection = self.command_selection.saturating_sub(1);
            self.reveal_command(self.command_selection);
            cx.notify();
            return;
        }
        if self.history.is_empty() {
            return;
        }
        let index = match self.history_index {
            Some(index) => index.saturating_sub(1),
            None => {
                self.live_draft = self.content.to_string();
                self.history.len() - 1
            }
        };
        self.history_index = Some(index);
        self.set_content(self.history[index].clone(), cx);
    }

    fn history_next(&mut self, _: &HistoryNext, _: &mut Window, cx: &mut Context<Self>) {
        let suggestions = self.command_suggestions();
        if !suggestions.is_empty() {
            self.command_selection = (self.command_selection + 1).min(suggestions.len() - 1);
            self.reveal_command(self.command_selection);
            cx.notify();
            return;
        }
        let Some(index) = self.history_index else {
            return;
        };
        if index + 1 < self.history.len() {
            self.history_index = Some(index + 1);
            self.set_content(self.history[index + 1].clone(), cx);
        } else {
            self.history_index = None;
            self.set_content(self.live_draft.clone(), cx);
        }
    }

    pub(crate) fn has_context_menu(&self) -> bool {
        self.context_menu.is_some()
    }

    pub(crate) fn close_context_menu(&mut self, cx: &mut Context<Self>) {
        if self.context_menu.take().is_some() {
            self.sync_chrome(cx);
            cx.notify();
        }
    }

    fn open_context_menu(&mut self, position: Point<Pixels>, cx: &mut Context<Self>) {
        self.context_menu = Some(position);
        self.sync_chrome(cx);
        cx.notify();
    }

    fn on_context_menu_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        cx.stop_propagation();
        window.focus(&self.focus_handle, cx);
        self.open_context_menu(event.position, cx);
    }

    fn context_menu_item(
        selector: &'static str,
        label: &'static str,
        shortcut: String,
        enabled: bool,
        cx: &mut Context<Self>,
        on_click: impl Fn(&mut Self, &mut Window, &mut Context<Self>) + 'static,
    ) -> gpui::AnyElement {
        let theme = Theme::global();
        let mut item = div()
            .id(selector)
            .debug_selector(move || selector.to_string())
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap(px(16.))
            .w_full()
            .h(px(CONTEXT_MENU_ITEM_HEIGHT))
            .px(px(10.))
            .rounded_full()
            .text_size(crate::ui_scale::px(13.));
        item = if enabled {
            item.cursor_pointer()
                .text_color(theme.TEXT)
                .hover(|el| el.bg(theme.HEADER_BG))
                .on_click(cx.listener(move |this, _, window, cx| on_click(this, window, cx)))
        } else {
            item.cursor_default().text_color(theme.TEXT_FAINT)
        };
        item.child(crate::tr(label))
            .child(
                div()
                    .text_size(crate::ui_scale::px(11.))
                    .text_color(theme.TEXT_FAINT)
                    .child(shortcut),
            )
            .into_any_element()
    }

    fn render_context_menu(&self, window: &mut Window, cx: &mut Context<Self>) -> gpui::AnyElement {
        let Some(position) = self.context_menu else {
            return div().into_any_element();
        };
        let theme = Theme::global();
        let viewport = window.viewport_size();
        let menu_height = CONTEXT_MENU_ITEMS * CONTEXT_MENU_ITEM_HEIGHT + 14.;
        let clamped = clamp_context_menu_position(position, viewport, CONTEXT_MENU_WIDTH, menu_height);
        let has_selection = !self.selected_range.is_empty();
        let has_content = !self.content.is_empty();
        let menu = div()
            .debug_selector(|| "input-context-menu".into())
            .w(px(CONTEXT_MENU_WIDTH))
            .flex()
            .flex_col()
            .gap(px(2.))
            .p(px(4.))
            .rounded_lg()
            .border_1()
            .border_color(theme.PANEL_BORDER)
            .bg(theme.popover_background())
            .shadow_lg()
            .occlude()
            .on_mouse_down(MouseButton::Left, cx.listener(|_, _, _, cx| cx.stop_propagation()))
            .on_mouse_down(MouseButton::Right, cx.listener(|_, _, _, cx| cx.stop_propagation()))
            .child(Self::context_menu_item(
                "input-context-cut",
                "Cut",
                context_menu_shortcut("X"),
                has_selection,
                cx,
                |this, window, cx| {
                    this.cut(&Cut, window, cx);
                    this.close_context_menu(cx);
                },
            ))
            .child(Self::context_menu_item(
                "input-context-copy",
                "Copy",
                context_menu_shortcut("C"),
                has_selection,
                cx,
                |this, window, cx| {
                    this.copy(&Copy, window, cx);
                    this.close_context_menu(cx);
                },
            ))
            .child(Self::context_menu_item(
                "input-context-paste",
                "Paste",
                context_menu_shortcut("V"),
                true,
                cx,
                |this, window, cx| {
                    this.paste(&Paste, window, cx);
                    this.close_context_menu(cx);
                },
            ))
            .child(Self::context_menu_item(
                "input-context-select-all",
                "Select all",
                context_menu_shortcut("A"),
                has_content,
                cx,
                |this, window, cx| {
                    this.select_all(&SelectAll, window, cx);
                    this.close_context_menu(cx);
                },
            ));
        gpui::deferred(
            gpui::anchored()
                .position(point(px(0.), px(0.)))
                .child(
                    div()
                        .relative()
                        .w(viewport.width)
                        .h(viewport.height)
                        .child(
                            div()
                                .id("input-context-menu-backdrop")
                                .absolute()
                                .inset_0()
                                .on_mouse_down(MouseButton::Left, cx.listener(|this, _, _, cx| {
                                    this.close_context_menu(cx);
                                    cx.stop_propagation();
                                }))
                                .on_mouse_down(MouseButton::Right, cx.listener(|this, _, _, cx| {
                                    this.close_context_menu(cx);
                                    cx.stop_propagation();
                                })),
                        )
                        .child(div().absolute().left(clamped.x).top(clamped.y).child(menu)),
                ),
        )
        .with_priority(90)
        .into_any_element()
    }

    fn clear(&mut self, _: &Clear, _: &mut Window, cx: &mut Context<Self>) {
        if self.context_menu.is_some() {
            self.close_context_menu(cx);
            return;
        }
        if let Some(cancel) = &self.on_overlay_cancel {
            if cancel(cx) {
                return;
            }
        }
        if !self.content.is_empty() || self.marked_range.is_some() {
            self.set_content(String::new(), cx);
        }
    }

    /// Last painted composer bounds in window coordinates, if available.
    /// Fall back to the editor viewport, then text bounds before the root is measured.
    pub(crate) fn voice_bounds(&self) -> Option<Bounds<Pixels>> {
        let viewport = self.editor_scroll.bounds();
        let valid = |bounds: &Bounds<Pixels>| {
            f32::from(bounds.origin.x).is_finite()
                && f32::from(bounds.origin.y).is_finite()
                && f32::from(bounds.size.width).is_finite()
                && f32::from(bounds.size.height).is_finite()
                && bounds.size.width > px(0.0)
                && bounds.size.height > px(0.0)
        };
        if let Some(bounds) = self.composer_bounds.get().filter(valid) {
            Some(bounds)
        } else if valid(&viewport) {
            Some(viewport)
        } else {
            self.last_bounds.filter(valid)
        }
    }

    /// Display recognition partials without changing the draft or edit history.
    pub(crate) fn set_voice_preview(&mut self, preview: Option<String>, cx: &mut Context<Self>) {
        if self.voice_preview != preview {
            if preview.is_some() {
                self.voice_preview_scroll.scroll_to_bottom();
            }
            self.voice_preview = preview;
            self.sync_chrome(cx);
            cx.notify();
        }
    }

    /// Append asynchronous dictation on a new line as one undoable edit,
    /// without replacing newer edits or attachments.
    pub(crate) fn append_dictation(&mut self, text: &str, cx: &mut Context<Self>) {
        let text = text.trim();
        if text.is_empty() {
            return;
        }
        self.push_undo_history(self.content.to_string());
        self.redo.clear();
        let mut draft = self.content.to_string();
        if !draft.is_empty() && !draft.ends_with('\n') {
            draft.push('\n');
        }
        draft.push_str(text);
        self.marked_range = None;
        self.history_index = None;
        self.set_content(draft, cx);
        // Dictation completes inside a parent Panel update. Run its callback
        // after that lease ends, just as a later native edit would.
        let input = cx.entity().downgrade();
        cx.defer(move |cx| {
            let _ = input.update(cx, |input, cx| {
                if let Some(on_change) = &input.on_change {
                    on_change(&input.content, cx);
                }
            });
        });
    }

    fn reset_model_groups_after_exit(&mut self) {
        let content = self.content.trim_start();
        if content.contains('\n') || !(content == "/model" || content.starts_with("/model ")) {
            self.expanded_model_groups.clear();
            self.suggestions_revision += 1;
        }
    }

    pub(crate) fn open_model_menu(&mut self, fallback_models: Vec<String>, cx: &mut Context<Self>) {
        // Offline/reconnected inputs may not have received route metadata yet.
        // Never replace the canonical grouped routes once they are available.
        if self.command_models.is_empty() {
            self.set_command_models(fallback_models, cx);
        }
        if self.model_menu_draft.is_none()
            && !(self.content.trim() == "/model"
                || self.content.trim_start().starts_with("/model "))
        {
            self.model_menu_draft =
                Some((self.content.clone(), std::mem::take(&mut self.attachments)));
            self.attachment_preview = None;
        }
        self.set_content("/model ".into(), cx);
    }

    /// Show the `/effort` suggestions, stashing the draft like the model menu.
    pub(crate) fn open_effort_menu(&mut self, cx: &mut Context<Self>) {
        if self.model_menu_draft.is_none() && !self.effort_menu_open() {
            self.model_menu_draft =
                Some((self.content.clone(), std::mem::take(&mut self.attachments)));
            self.attachment_preview = None;
        }
        self.set_content("/effort ".into(), cx);
        // Open on the current level so Enter keeps it and arrows step from it.
        if let Some(index) = self
            .command_suggestions()
            .iter()
            .position(|row| row.help == crate::tr("Current"))
        {
            self.command_selection = index;
            self.reveal_command(index);
        }
    }

    /// Short feedback under the composer that clears itself, e.g. after an
    /// effort key. A newer notice restarts the timer.
    pub fn set_transient_notice(&mut self, notice: String, cx: &mut Context<Self>) {
        self.transient_notice_generation += 1;
        let generation = self.transient_notice_generation;
        self.transient_notice = Some(notice.into());
        cx.notify();
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(std::time::Duration::from_millis(2_500))
                .await;
            let _ = this.update(cx, |input, cx| {
                if input.transient_notice_generation == generation {
                    input.transient_notice = None;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    #[cfg(test)]
    pub(crate) fn transient_notice(&self) -> Option<&str> {
        self.transient_notice.as_deref()
    }

    /// The serving model's effort ladder and level, for the `/effort` menu.
    pub fn set_effort_state(
        &mut self,
        ladder: Vec<&'static str>,
        current: Option<String>,
        cx: &mut Context<Self>,
    ) {
        if self.effort_ladder != ladder || self.current_effort != current {
            self.effort_ladder = ladder;
            self.current_effort = current;
            self.suggestions_revision += 1;
            cx.notify();
        }
    }

    pub(crate) fn effort_menu_open(&self) -> bool {
        let content = self.content.trim_start();
        content == "/effort" || content.starts_with("/effort ")
    }

    /// Restore the stashed draft after the effort menu closes or submits.
    pub(crate) fn close_effort_menu(&mut self, cx: &mut Context<Self>) {
        if let Some((draft, attachments)) = self.model_menu_draft.take() {
            self.attachments = attachments;
            self.set_content(draft.to_string(), cx);
        } else if self.effort_menu_open() {
            self.set_content(String::new(), cx);
        }
    }

    pub(crate) fn close_model_menu(&mut self, cx: &mut Context<Self>) {
        if let Some((draft, attachments)) = self.model_menu_draft.take() {
            self.attachments = attachments;
            self.set_content(draft.to_string(), cx);
        } else if self.content.trim() == "/model"
            || self.content.trim_start().starts_with("/model ")
        {
            self.set_content(String::new(), cx);
        }
    }

    /// Put a recalled queued prompt back into the composer for editing. Any
    /// existing draft is kept ahead of it so nothing typed is lost.
    pub(crate) fn recall_prompt(
        &mut self,
        content: &str,
        images: Vec<(String, String)>,
        cx: &mut Context<Self>,
    ) {
        let draft = self.content.trim_end();
        let merged = if draft.is_empty() {
            content.to_string()
        } else {
            format!("{draft}\n\n{content}")
        };
        for (media_type, encoded) in images {
            let label = if media_type.starts_with("video/") {
                media_type.clone()
            } else if jcode_desktop_i18n::is_zh() {
                format!("图片 {}", self.attachments.len() + 1)
            } else {
                format!("image {}", self.attachments.len() + 1)
            };
            if let Some(attachment) = Attachment::restore(AttachmentSnapshot {
                media_type,
                encoded,
                label,
            }) {
                self.attachments.push(attachment);
            }
        }
        self.update_attachment_count();
        self.set_content(merged, cx);
    }

    fn clear_slash_dismissal(&mut self) {
        if self.slash_dismissed_for.take().is_some() {
            self.suggestions_revision += 1;
        }
    }

    fn dismiss_slash_completion(&mut self, cx: &mut Context<Self>) {
        if self.slash_dismissed_for.as_deref() != Some(self.content.as_str()) {
            self.slash_dismissed_for = Some(self.content.clone());
            self.suggestions_revision += 1;
            cx.notify();
        }
    }

    pub(crate) fn set_content(&mut self, content: String, cx: &mut Context<Self>) {
        self.clear_slash_dismissal();
        self.content = content.into();
        self.reset_model_groups_after_exit();
        self.command_selection = 0;
        self.reveal_command(0);
        self.selected_range = self.content.len()..self.content.len();
        self.selection_reversed = false;
        self.marked_range = None;
        self.sync_chrome(cx);
        cx.notify();
    }

    fn on_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // The editor owns this gesture, including repeated clicks. Do not let
        // it reach a caption-background listener behind a header-area composer.
        // Focus explicitly because stopping propagation also skips track_focus.
        window.focus(&self.focus_handle, cx);
        cx.stop_propagation();
        self.is_selecting = true;
        let offset = self.index_for_mouse_position(event.position, window.line_height());
        if event.modifiers.shift {
            self.select_to(offset, cx);
        } else if event.click_count == 2 {
            self.selected_range = clicked_word_range(&self.content, offset);
            self.selection_reversed = false;
            cx.notify();
        } else {
            self.move_to(offset, cx)
        }
    }

    fn on_mouse_up(&mut self, _: &MouseUpEvent, _window: &mut Window, _: &mut Context<Self>) {
        self.is_selecting = false;
    }

    fn on_mouse_move(
        &mut self,
        event: &MouseMoveEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.is_selecting {
            self.select_to(
                self.index_for_mouse_position(event.position, window.line_height()),
                cx,
            );
        }
    }

    fn move_to(&mut self, offset: usize, cx: &mut Context<Self>) {
        self.selected_range = offset..offset;
        cx.notify()
    }

    fn cursor_offset(&self) -> usize {
        if self.selection_reversed {
            self.selected_range.start
        } else {
            self.selected_range.end
        }
    }

    fn index_for_mouse_position(&self, position: Point<Pixels>, line_height: Pixels) -> usize {
        if self.content.is_empty() {
            return 0;
        }
        let (Some(bounds), Some(line)) = (self.last_bounds.as_ref(), self.last_layout.as_ref())
        else {
            return 0;
        };
        if position.y < bounds.top() {
            return 0;
        }
        if position.y > bounds.bottom() {
            return self.content.len();
        }
        line.closest_index_for_position(position - bounds.origin, line_height)
            .unwrap_or_else(|index| index)
    }

    fn select_to(&mut self, offset: usize, cx: &mut Context<Self>) {
        if self.selection_reversed {
            self.selected_range.start = offset
        } else {
            self.selected_range.end = offset
        };
        if self.selected_range.end < self.selected_range.start {
            self.selection_reversed = !self.selection_reversed;
            self.selected_range = self.selected_range.end..self.selected_range.start;
        }
        cx.notify()
    }

    fn offset_from_utf16(&self, offset: usize) -> usize {
        let mut utf8_offset = 0;
        let mut utf16_count = 0;
        for ch in self.content.chars() {
            if utf16_count >= offset {
                break;
            }
            utf16_count += ch.len_utf16();
            utf8_offset += ch.len_utf8();
        }
        utf8_offset
    }

    fn offset_to_utf16(&self, offset: usize) -> usize {
        let mut utf16_offset = 0;
        let mut utf8_count = 0;
        for ch in self.content.chars() {
            if utf8_count >= offset {
                break;
            }
            utf8_count += ch.len_utf8();
            utf16_offset += ch.len_utf16();
        }
        utf16_offset
    }

    fn range_to_utf16(&self, range: &Range<usize>) -> Range<usize> {
        self.offset_to_utf16(range.start)..self.offset_to_utf16(range.end)
    }

    /// `range` ordered, inside `content`, and on character boundaries. Marked
    /// and selected ranges can go stale when content changes outside the IME
    /// (history recall, dictation, a session switch), so IME edits clamp them
    /// rather than slicing with them blindly.
    fn clamp_byte_range(&self, range: Range<usize>) -> Range<usize> {
        let floor = |mut offset: usize| {
            offset = offset.min(self.content.len());
            while !self.content.is_char_boundary(offset) {
                offset -= 1;
            }
            offset
        };
        let start = floor(range.start.min(range.end));
        start..floor(range.start.max(range.end)).max(start)
    }

    /// Byte range for a platform UTF-16 range, always ordered and on character
    /// boundaries so slicing `content` with it cannot panic.
    fn range_from_utf16(&self, range_utf16: &Range<usize>) -> Range<usize> {
        let start = self.offset_from_utf16(range_utf16.start);
        start..self.offset_from_utf16(range_utf16.end).max(start)
    }

    fn previous_boundary(&self, offset: usize) -> usize {
        self.content
            .grapheme_indices(true)
            .rev()
            .find_map(|(idx, _)| (idx < offset).then_some(idx))
            .unwrap_or(0)
    }

    fn next_boundary(&self, offset: usize) -> usize {
        self.content
            .grapheme_indices(true)
            .find_map(|(idx, _)| (idx > offset).then_some(idx))
            .unwrap_or(self.content.len())
    }

    fn previous_word_boundary(&self, offset: usize) -> usize {
        previous_word_boundary(&self.content, offset)
    }

    fn next_word_boundary(&self, offset: usize) -> usize {
        next_word_boundary(&self.content, offset)
    }
}

fn clicked_word_range(text: &str, offset: usize) -> Range<usize> {
    // Hit testing returns UTF-8 boundaries. At the end of a line/document,
    // select the final segment rather than an empty word after the text.
    let probe = offset.min(text.len().saturating_sub(1));
    text.split_word_bound_indices()
        .find_map(|(start, word)| {
            let end = start + word.len();
            (start <= probe && probe < end).then_some(start..end)
        })
        .unwrap_or(0..0)
}

fn previous_word_boundary(text: &str, offset: usize) -> usize {
    let prefix = &text[..offset];
    let trimmed = prefix.trim_end_matches(char::is_whitespace);
    trimmed
        .char_indices()
        .rev()
        .find_map(|(index, ch)| ch.is_whitespace().then_some(index + ch.len_utf8()))
        .unwrap_or(0)
}

/// Byte offset of a UTF-16 offset within `text`, clamped to `text.len()`. An
/// offset that splits a surrogate pair rounds down to the character start.
fn utf16_to_byte_offset(text: &str, offset: usize) -> usize {
    let mut utf16 = 0;
    for (index, ch) in text.char_indices() {
        if utf16 + ch.len_utf16() > offset {
            return index;
        }
        utf16 += ch.len_utf16();
    }
    text.len()
}

fn next_word_boundary(text: &str, offset: usize) -> usize {
    let suffix = &text[offset..];
    let word_end = suffix
        .char_indices()
        .find_map(|(index, ch)| ch.is_whitespace().then_some(index))
        .unwrap_or(suffix.len());
    let rest = &suffix[word_end..];
    offset
        + word_end
        + rest
            .char_indices()
            .find_map(|(index, ch)| (!ch.is_whitespace()).then_some(index))
            .unwrap_or(rest.len())
}

impl EntityInputHandler for PromptInput {
    fn text_for_range(
        &mut self,
        range_utf16: Range<usize>,
        actual_range: &mut Option<Range<usize>>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<String> {
        let range = self.range_from_utf16(&range_utf16);
        actual_range.replace(self.range_to_utf16(&range));
        Some(self.content[range].to_string())
    }

    fn selected_text_range(
        &mut self,
        _ignore_disabled_input: bool,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        Some(UTF16Selection {
            range: self.range_to_utf16(&self.selected_range),
            reversed: self.selection_reversed,
        })
    }

    fn marked_text_range(
        &self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Range<usize>> {
        self.marked_range
            .as_ref()
            .map(|range| self.range_to_utf16(range))
    }

    fn unmark_text(&mut self, _window: &mut Window, _cx: &mut Context<Self>) {
        if self.marked_range.take().is_some() {
            self.motion.borrow_mut().ime_snap_pending = true;
        }
    }

    fn replace_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let committed_from_ime =
            self.marked_range.is_some() || (!new_text.is_empty() && !new_text.is_ascii());
        let range = range_utf16
            .as_ref()
            .map(|range_utf16| self.range_from_utf16(range_utf16))
            .or(self.marked_range.clone())
            .map(|range| self.clamp_byte_range(range))
            .unwrap_or_else(|| self.clamp_byte_range(self.selected_range.clone()));

        self.push_undo_history(self.content.to_string());
        self.redo.clear();
        self.clear_slash_dismissal();
        self.content =
            (self.content[0..range.start].to_owned() + new_text + &self.content[range.end..])
                .into();
        self.reset_model_groups_after_exit();
        self.selected_range = range.start + new_text.len()..range.start + new_text.len();
        self.marked_range.take();
        if committed_from_ime {
            self.motion.borrow_mut().ime_snap_pending = true;
        }
        self.command_selection = 0;
        self.reveal_command(0);
        if let Some(on_change) = &self.on_change {
            on_change(&self.content, cx);
        }
        self.sync_chrome(cx);
        cx.notify();
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        new_selected_range_utf16: Option<Range<usize>>,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let range = range_utf16
            .as_ref()
            .map(|range_utf16| self.range_from_utf16(range_utf16))
            .or(self.marked_range.clone())
            .map(|range| self.clamp_byte_range(range))
            .unwrap_or_else(|| self.clamp_byte_range(self.selected_range.clone()));

        self.clear_slash_dismissal();
        self.content =
            (self.content[0..range.start].to_owned() + new_text + &self.content[range.end..])
                .into();
        self.reset_model_groups_after_exit();
        if !new_text.is_empty() {
            self.marked_range = Some(range.start..range.start + new_text.len());
        } else {
            self.marked_range = None;
        }
        // The IME's selection is UTF-16 offsets into `new_text`, not into the
        // whole document. Converting it against the document (as this once
        // did) lands past the end or inside a multi-byte character as soon as
        // CJK text precedes the composition, and the next slice panics. On
        // macOS that panic aborts the app from inside `setMarkedText:` (#6).
        self.selected_range = new_selected_range_utf16
            .as_ref()
            .map(|selected| {
                let start = utf16_to_byte_offset(new_text, selected.start);
                let end = utf16_to_byte_offset(new_text, selected.end).max(start);
                range.start + start..range.start + end
            })
            .unwrap_or_else(|| range.start + new_text.len()..range.start + new_text.len());
        self.selection_reversed = false;
        self.motion.borrow_mut().ime_snap_pending = true;

        self.command_selection = 0;
        self.reveal_command(0);
        if let Some(on_change) = &self.on_change {
            on_change(&self.content, cx);
        }
        self.sync_chrome(cx);

        cx.notify();
    }

    fn bounds_for_range(
        &mut self,
        range_utf16: Range<usize>,
        bounds: Bounds<Pixels>,
        window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        let last_layout = self.last_layout.as_ref()?;
        let range = self.range_from_utf16(&range_utf16);
        let start = last_layout.position_for_index_clamped(range.start, window.line_height())?;
        let end = last_layout.position_for_index_clamped(range.end, window.line_height())?;
        Some(Bounds::from_corners(
            bounds.origin + start,
            point(
                bounds.left() + end.x,
                bounds.top() + end.y + window.line_height(),
            ),
        ))
    }

    fn character_index_for_point(
        &mut self,
        point: gpui::Point<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<usize> {
        let local = self.last_bounds?.localize(&point)?;
        let last_layout = self.last_layout.as_ref()?;
        let utf8_index = last_layout
            .closest_index_for_position(local, _window.line_height())
            .unwrap_or_else(|index| index);
        Some(self.offset_to_utf16(utf8_index))
    }
}

struct TextElement {
    input: Entity<PromptInput>,
}

struct PrepaintState {
    line: Option<PromptLayout>,
    cursor: Option<PaintQuad>,
    cursor_extra: Vec<PaintQuad>,
    selection: Vec<PaintQuad>,
    text_bounds: Bounds<Pixels>,
    caret_target: Point<Pixels>,
    /// Horizontal gap between the caret and placeholder text, so the caret
    /// never overlaps the first placeholder glyph.
    text_indent: Pixels,
    visual_line_count: usize,
}

/// Space kept between the caret and the example placeholder.
const PLACEHOLDER_INDENT: Pixels = px(6.);
/// Fresh-session composer height: one 16px line plus its 16px padding.
pub(crate) const SPACIOUS_MIN_HEIGHT: f32 = 58.;

fn selection_quads(
    line: &PromptLayout,
    range: Range<usize>,
    bounds: Bounds<Pixels>,
    line_height: Pixels,
) -> Vec<PaintQuad> {
    let Some(start) = line.position_for_index(range.start, line_height) else {
        return Vec::new();
    };
    let Some(end) = line.position_for_index(range.end, line_height) else {
        return Vec::new();
    };
    let first_row = (start.y / line_height) as usize;
    let last_row = (end.y / line_height) as usize;
    (first_row..=last_row)
        .map(|row| {
            let left = if row == first_row { start.x } else { px(0.) };
            let right = if row == last_row {
                end.x
            } else {
                bounds.size.width
            };
            fill(
                Bounds::new(
                    point(bounds.left() + left, bounds.top() + line_height * row),
                    size((right - left).max(px(0.)), line_height),
                ),
                to_hsla(Theme::global().SELECTION),
            )
        })
        .collect()
}

impl IntoElement for TextElement {
    type Element = Self;
    fn into_element(self) -> Self::Element {
        self
    }
}

impl Element for TextElement {
    type RequestLayoutState = ();
    type PrepaintState = PrepaintState;

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&gpui::InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let mut style = Style::default();
        style.size.width = relative(1.).into();
        let line_count = self.input.read(cx).visual_line_count.max(1);
        style.size.height = (window.line_height() * line_count).into();
        (window.request_layout(style, [], cx), ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&gpui::InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        // The executor clock, so motion and its sleeping ticker share one
        // time source (real time in production, simulated in tests).
        let now = cx.background_executor().now();
        let input = self.input.read(cx);
        let content = input.content.clone();
        let selected_range = input.selected_range.clone();
        let cursor = input.cursor_offset();
        let style = window.text_style();

        let mut placeholder_full = None;
        let mut placeholder_live = false;
        let text_indent = if content.is_empty() {
            PLACEHOLDER_INDENT
        } else {
            px(0.)
        };
        let wrap_width = (bounds.size.width - text_indent).max(px(0.));
        let (display_text, text_color) = if content.is_empty() {
            let (mut text, full, live) = input.placeholder_text(now, cx);
            placeholder_full = full.clone();
            // Only an active window animates. Background windows show the
            // whole example rather than freezing mid-word.
            placeholder_live = live && window.is_window_active();
            if live && !placeholder_live {
                if let Some(full) = &full {
                    text = full.clone();
                }
            }
            (text, to_hsla(Theme::global().TEXT_DIM))
        } else {
            (content, style.color)
        };

        let run = TextRun {
            len: display_text.len(),
            font: style.font(),
            color: text_color,
            background_color: None,
            underline: None,
            strikethrough: None,
        };
        // Only underline a composition that actually lies in the shown text.
        // A placeholder or stale range would otherwise underflow the run math.
        let marked_range = input.marked_range.as_ref().filter(|marked| {
            !input.content.is_empty()
                && marked.start <= marked.end
                && marked.end <= display_text.len()
                && display_text.is_char_boundary(marked.start)
                && display_text.is_char_boundary(marked.end)
        });
        let runs = if let Some(marked_range) = marked_range {
            vec![
                TextRun {
                    len: marked_range.start,
                    ..run.clone()
                },
                TextRun {
                    len: marked_range.end - marked_range.start,
                    underline: Some(UnderlineStyle {
                        color: Some(run.color),
                        thickness: px(1.0),
                        wavy: false,
                    }),
                    ..run.clone()
                },
                TextRun {
                    len: display_text.len() - marked_range.end,
                    ..run
                },
            ]
            .into_iter()
            .filter(|run| run.len > 0)
            .collect()
        } else {
            vec![run]
        };

        let font_size = style.font_size.to_pixels(window.rem_size());
        let line_height = window.line_height();
        // Reuse the previous frame's shaped layout when nothing that
        // affects shaping changed: caret glide and blink frames then cost
        // zero DirectWrite calls. The key covers the shown text, IME
        // marked range, placeholder reservation, wrap width, font, size,
        // line height and text color; any change reshapes exactly once.
        let key = ShapeKey {
            text: display_text.clone(),
            marked_range: marked_range.cloned(),
            placeholder_full: placeholder_full.clone(),
            wrap_width_bits: f32::from(wrap_width).to_bits(),
            font_size_bits: f32::from(font_size).to_bits(),
            line_height_bits: f32::from(line_height).to_bits(),
            font: style.font(),
            text_color_bits: (
                text_color.h.to_bits(),
                text_color.s.to_bits(),
                text_color.l.to_bits(),
                text_color.a.to_bits(),
            ),
        };
        let cached = {
            let cache = input.shape_cache.borrow();
            cache
                .as_ref()
                .filter(|entry| entry.key == key)
                .map(|entry| (entry.line.clone(), entry.visual_line_count))
        };
        let (line, visual_line_count) = if let Some(hit) = cached {
            hit
        } else {
            #[cfg(test)]
            input
                .shape_text_calls
                .set(input.shape_text_calls.get() + 1);
            let line = PromptLayout::new(
                window
                    .text_system()
                    .shape_text(display_text, font_size, &runs, Some(wrap_width), None)
                    .expect("prompt text should shape"),
            );
            let mut visual_line_count = line.visual_line_count();
            if let Some(full) = placeholder_full.filter(|full| !full.is_empty()) {
                // Reserve the fully typed prompt's height so typing never resizes
                // the composer mid-word at narrow widths.
                #[cfg(test)]
                input
                    .shape_text_calls
                    .set(input.shape_text_calls.get() + 1);
                let full_lines = window
                    .text_system()
                    .shape_text(
                        full.clone(),
                        font_size,
                        &[TextRun {
                            len: full.len(),
                            font: style.font(),
                            color: text_color,
                            background_color: None,
                            underline: None,
                            strikethrough: None,
                        }],
                        Some(wrap_width),
                        None,
                    )
                    .map(|lines| PromptLayout::new(lines).visual_line_count())
                    .unwrap_or(1);
                visual_line_count = visual_line_count.max(full_lines);
            }
            *input.shape_cache.borrow_mut() = Some(ShapeCacheEntry {
                key,
                line: line.clone(),
                visual_line_count,
            });
            (line, visual_line_count)
        };
        let target = line
            .position_for_index(cursor, line_height)
            .unwrap_or_default();
        let text_bounds = Bounds::new(
            bounds.origin,
            size(bounds.size.width, line_height * visual_line_count),
        );
        let focused = self.input.read(cx).focus_handle.is_focused(window);
        let reduced = motion_reduced(cx);
        let caret_settings = crate::config::caret_motion_settings();
        let (caret_visual, caret_alpha, caret_next, caret_gliding) = {
            let input = self.input.read(cx);
            let mut state = input.motion.borrow_mut();
            let state = &mut *state;
            let key = (input.content.clone(), cursor);
            let mut edited = false;
            if state.key.as_ref() != Some(&key) {
                edited = state.key.as_ref().is_some_and(|(old, _)| *old != key.0);
                if key.0.is_empty() && state.key.as_ref().is_some_and(|(old, _)| !old.is_empty()) {
                    // Emptying the composer starts a fresh example.
                    state.seed = state.seed.wrapping_add(1);
                }
                state.key = Some(key);
                state.epoch = now;
            }
            let epoch = state.epoch;
            let glide = state
                .glide
                .get_or_insert_with(|| motion::CaretMotion::new(target, now));
            let is_marked = input.marked_range.is_some();
            let ime_snap = is_marked || state.was_marked || state.ime_snap_pending;
            state.was_marked = is_marked;
            state.ime_snap_pending = false;
            let snap_on_edit = caret_snaps_on_edit(reduced, caret_settings.style, ime_snap);
            if ime_snap || (edited && snap_on_edit) {
                // Active IME composition (including cursor movement inside
                // preedit), IME commit/exit, or Classic/reduced edits: land
                // the caret this frame with zero spring recoil or drift.
                glide.snap(target, now);
            } else {
                glide.retarget(target, line_height, now, caret_settings, reduced);
            }
            let visual = glide.frame(now, caret_settings, reduced);
            let (alpha, next) = motion::caret_alpha(now.saturating_duration_since(epoch), reduced);
            (
                visual,
                alpha,
                next.filter(|_| focused),
                focused && visual.animating,
            )
        };
        // No window-level animation frame while gliding: that notified the
        // whole window/panel chain every frame and competed with the next
        // keystroke. The single-entity ticker in `paint` drives glide
        // frames at `GLIDE_TICK` instead and stops once converged.
        let motion_next = if caret_gliding {
            Some(motion::GLIDE_TICK)
        } else if placeholder_live {
            Some(Duration::ZERO)
        } else {
            caret_next
        };
        self.input.read(cx).motion.borrow_mut().publish(motion_next);
        let (selection, cursor, cursor_extra) = if selected_range.is_empty() {
            let base_color = to_hsla(Theme::global().CURSOR);
            let mut color = base_color;
            color.a *= caret_alpha;
            let origin = text_bounds.origin + caret_visual.position;
            let mut extras: Vec<PaintQuad> = Vec::new();
            // Ambient glow: two soft halo quads under the primary caret.
            if caret_visual.glow_alpha > 0.001 {
                for shrink in [0.55_f32, 1.0] {
                    let spread = px(caret_visual.glow_spread * shrink);
                    let mut glow = base_color;
                    glow.a *= caret_visual.glow_alpha * caret_alpha * shrink;
                    extras.push(gpui::quad(
                        Bounds::new(
                            origin - point(spread, spread),
                            size(px(caret_visual.width) + spread * 2.0, line_height + spread * 2.0),
                        ),
                        px(caret_visual.glow_spread * shrink + 1.0),
                        glow,
                        px(0.),
                        gpui::transparent_black(),
                        gpui::BorderStyle::default(),
                    ));
                }
            }
            // Liquid trail ghosts trailing the velocity vector.
            for (dx, dy, trail_alpha) in caret_visual.trails {
                if trail_alpha > 0.003 {
                    let mut trail_color = base_color;
                    trail_color.a *= caret_alpha * trail_alpha;
                    extras.push(gpui::quad(
                        Bounds::new(
                            origin + point(px(dx), px(dy)),
                            size(px(caret_visual.width.max(2.0)), line_height),
                        ),
                        px(1.),
                        trail_color,
                        px(0.),
                        gpui::transparent_black(),
                        gpui::BorderStyle::default(),
                    ));
                }
            }
            (
                Vec::new(),
                Some(gpui::quad(
                    Bounds::new(
                        origin - point(px(caret_visual.stretch_back), px(0.)),
                        size(px(caret_visual.width.max(2.0)), line_height),
                    ),
                    px((caret_visual.width.max(2.0) * 0.5).min(f32::from(line_height) * 0.5)),
                    color,
                    px(0.),
                    gpui::transparent_black(),
                    gpui::BorderStyle::default(),
                )),
                extras,
            )
        } else {
            (
                selection_quads(&line, selected_range, text_bounds, line_height),
                None,
                Vec::new(),
            )
        };
        PrepaintState {
            line: Some(line),
            cursor,
            cursor_extra,
            selection,
            text_bounds,
            caret_target: target,
            text_indent,
            visual_line_count,
        }
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&gpui::InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let focus_handle = self.input.read(cx).focus_handle.clone();
        window.handle_input(
            &focus_handle,
            ElementInputHandler::new(bounds, self.input.clone()),
            cx,
        );
        for selection in prepaint.selection.drain(..) {
            window.paint_quad(selection)
        }
        let line = prepaint.line.take().unwrap();
        line.paint(
            prepaint.text_bounds.origin + point(prepaint.text_indent, px(0.)),
            window.line_height(),
            window,
            cx,
        )
        .unwrap();

        if focus_handle.is_focused(window) {
            for extra in prepaint.cursor_extra.drain(..) {
                window.paint_quad(extra);
            }
            if let Some(cursor) = prepaint.cursor.take() {
                window.paint_quad(cursor);
            }
        }

        self.input.update(cx, |input, _cx| {
            // Reveal edits and keyboard navigation, but do not undo wheel scrolling
            // on every paint. Include viewport size so resizing reveals the caret.
            let viewport = input.editor_scroll.bounds();
            let caret_key = (input.cursor_offset(), input.content.clone(), viewport.size);
            if input.revealed_caret.as_ref() != Some(&caret_key) {
                if let Some(caret) =
                    line.position_for_index(input.cursor_offset(), window.line_height())
                {
                    let top = prepaint.text_bounds.top() + caret.y;
                    let bottom = top + window.line_height();
                    let adjustment = if top < viewport.top() {
                        viewport.top() - top
                    } else if bottom > viewport.bottom() {
                        viewport.bottom() - bottom
                    } else {
                        px(0.)
                    };
                    if adjustment != px(0.) {
                        let offset = input.editor_scroll.offset();
                        input
                            .editor_scroll
                            .set_offset(point(px(0.), (offset.y + adjustment).min(px(0.))));
                        let entity = _cx.entity();
                        _cx.defer(move |cx| entity.update(cx, |_, cx| cx.notify()));
                    }
                }
                input.revealed_caret = Some(caret_key);
            }
            input.last_layout = Some(line);
            input.last_bounds = Some(prepaint.text_bounds);
            if focus_handle.is_focused(window) {
                let ime_coords_key = (
                    input.selected_range.clone(),
                    input.marked_range.clone(),
                    prepaint.text_bounds,
                    prepaint.caret_target,
                );
                if input.last_ime_coords_key.as_ref() != Some(&ime_coords_key) {
                    input.last_ime_coords_key = Some(ime_coords_key);
                    window.invalidate_character_coordinates();
                }
            } else {
                input.last_ime_coords_key = None;
            }
            let needs_ticker = {
                let state = input.motion.borrow();
                state.next.is_some() && state.ticker.is_none()
            };
            if needs_ticker {
                // One bounded ticker (generation+waker paced, see
                // `start_caret_ticker`) drives placeholder typing, caret
                // breathing, and caret gliding on this entity alone.
                let ticker = start_caret_ticker(
                    std::rc::Rc::downgrade(&input.motion),
                    _cx.entity().downgrade(),
                    _cx.entity_id(),
                    _cx,
                );
                input.motion.borrow_mut().ticker = Some(ticker);
            }
            if input.visual_line_count != prepaint.visual_line_count {
                // Layout used the previous height this frame. Retry revealing the
                // caret after the new scroll extent exists, even at the height cap.
                input.revealed_caret = None;
                input.visual_line_count = prepaint.visual_line_count;
                input.sync_chrome(_cx);
                let entity = _cx.entity();
                _cx.defer(move |cx| entity.update(cx, |_, cx| cx.notify()));
            }
        });
    }
}

impl Render for PromptInput {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // Safety net for mutations that bypass the editing choke points
        // (e.g. paste-preview expiry): publish any coarse flip not yet sent.
        self.sync_chrome(cx);
        let _render_scope = crate::render_stats::scope("PromptInput");
        #[cfg(test)]
        crate::render_stats::test_renders::record(cx.entity_id());
        let focused = self.focus_handle.is_focused(window);
        let editor_height = (f32::from(window.viewport_size().height) * 0.25).clamp(28., 160.);
        let spacious = self.spacious
            && self.voice_preview.is_none()
            && window.viewport_size().height >= px(400.);
        let suggestions = self.command_suggestions();
        if self.command_selection >= suggestions.len() {
            self.command_selection = 0;
        }
        let slash_dismissed =
            self.slash_dismissed_for.as_deref() == Some(self.content.as_str());
        let command_visible = self.command_completion
            && !slash_dismissed
            && (!suggestions.is_empty() || self.content.trim_start().starts_with("/model "));
        let menu_duration = jcode_desktop_motion::policy(
            crate::transition::Transition::Menu,
            crate::config::reduce_motion() || crate::config::get().appearance.reduce_motion || cx.reduce_motion(),
        )
        .duration;
        let menu_progress =
            self.command_entrance
                .update(command_visible, Instant::now(), menu_duration);
        if self.command_entrance.is_animating() {
            window.request_animation_frame();
        }
        let command_layout_key = (!suggestions.is_empty()).then(|| {
            (
                self.content.clone(),
                suggestions.len(),
                window.viewport_size(),
            )
        });
        if self.command_layout_key != command_layout_key {
            self.command_layout_key = command_layout_key;
            // List geometry is updated during layout, after render.
            // One follow-up frame keeps the thumb correct without idle polling.
            let input = cx.entity().downgrade();
            window.on_next_frame(move |_, cx| {
                let _ = input.update(cx, |_, cx| cx.notify());
            });
        }
        let attachment_overlay = self.render_paste_preview(window);
        let context_menu_overlay = self.render_context_menu(window, cx);
        let preview_index = attachment_overlay.as_ref().and_then(|_| {
            self.attachment_preview
                .as_ref()
                .map(|preview| preview.index)
        });
        let attachments = self
            .attachments
            .iter()
            .enumerate()
            .map(|(index, attachment)| {
                let label =
                    if attachment.preview.is_none() && crate::config::display().screenshot_mode {
                        attachment.media_type.clone().into()
                    } else {
                        attachment.label.clone()
                    };
                div()
                    .id(("attachment", index))
                    .max_w_full()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .gap_1()
                    .p_1()
                    .bg(Theme::global().USER_BG)
                    .text_size(crate::ui_scale::px(11.0))
                    .text_color(Theme::global().TEXT_DIM)
                    .when(attachment.preview.is_none(), |el| {
                        el.debug_selector(|| "video-attachment".into())
                            .rounded_full()
                            .px_3()
                            .child(crate::tr("Video"))
                    })
                    .when_some(attachment.preview.clone(), |el, preview| {
                        el.rounded_md().child(
                            div()
                                .relative()
                                .flex_none()
                                .w(px(64.0))
                                .h(px(52.0))
                                .child(
                                    img(crate::image_cache::source(preview))
                                        .size_full()
                                        .opacity(if preview_index == Some(index) {
                                            0.0
                                        } else {
                                            1.0
                                        })
                                        .object_fit(gpui::ObjectFit::Contain)
                                        .rounded_sm(),
                                )
                                .child(paste_preview::bounds_marker(attachment.bounds.clone())),
                        )
                    })
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .min_w_0()
                            .gap_1()
                            .child(div().truncate().child(label))
                            .child(
                                div()
                                    .text_color(Theme::global().TEXT_FAINT)
                                    .child(crate::tr("remove ×")),
                            ),
                    )
                    .cursor_pointer()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _, _, cx| {
                            this.remove_attachment(index, cx);
                        }),
                    )
            });
        div()
            .debug_selector(|| "prompt-input".into())
            .children(attachment_overlay)
            .child(context_menu_overlay)
            .flex()
            .flex_col()
            .key_context("PromptInput")
            .track_focus(&self.focus_handle(cx))
            .relative()
            .child({
                let measured = self.composer_bounds.clone();
                gpui::canvas(
                    |_, _, _| (),
                    move |bounds, _, _, _| {
                        // Absolute children fill the padding box. Include the root's
                        // one-pixel border so reparenting preserves its exact footprint.
                        measured.set(Some(Bounds::new(
                            bounds.origin - point(px(1.0), px(1.0)),
                            size(bounds.size.width + px(2.0), bounds.size.height + px(2.0)),
                        )));
                    },
                )
                .absolute()
                .top_0()
                .left_0()
                .size_full()
            })
            .when(command_visible, |el| {
                el.child(
                    gpui::deferred(popup::Popup::new(
                        div()
                            .id("slash-command-suggestions")
                            .debug_selector(|| "slash-command-overlay".into())
                            .w_full()
                            .max_h_full()
                            .opacity(0.65 + 0.35 * menu_progress)
                            .flex()
                            .flex_col()
                            .rounded_lg()
                            .border_1()
                            .border_color(Theme::global().PANEL_BORDER_FOCUS)
                            .bg(Theme::global().HEADER_BG)
                            .shadow_lg()
                            .occlude()
                            .on_mouse_down_out(cx.listener(
                                |this, event: &MouseDownEvent, _, cx| {
                                    // Clicks inside the prompt editor are edits,
                                    // not dismissal gestures.
                                    if this
                                        .composer_bounds
                                        .get()
                                        .is_some_and(|bounds| bounds.contains(&event.position))
                                    {
                                        return;
                                    }
                                    if this.model_menu_draft.is_some()
                                        || this.content.trim_start().starts_with("/model")
                                    {
                                        this.close_model_menu(cx);
                                    } else if this.effort_menu_open() {
                                        this.close_effort_menu(cx);
                                    } else if this.content.trim_start().starts_with('/') {
                                        this.dismiss_slash_completion(cx);
                                    }
                                },
                            ))
                            .on_scroll_wheel(cx.listener(|_, event: &gpui::ScrollWheelEvent, _, cx| {
                                if crate::ui_scale::is_zoom_modifier(event.modifiers) {
                                    return;
                                }
                                cx.stop_propagation();
                                cx.notify();
                            }))
                            .child(
                                div()
                                    .relative()
                                    .flex()
                                    .flex_col()
                                    .min_h_0()
                                    .p_1()
                                    .child(
                                        div()
                                            .id("slash-command-scroll")
                                            .debug_selector(|| "slash-command-scroll".into())
                                            .min_h_0()
                                            .flex()
                                            .flex_col()
                                            .max_h(popup::scroll_height(
                                                window.viewport_size().height,
                                                self.content.trim_start().starts_with("/model"),
                                            ))
                                            .on_scroll_wheel(cx.listener(|_, event: &gpui::ScrollWheelEvent, _, cx| {
                                                if crate::ui_scale::is_zoom_modifier(event.modifiers) {
                                                    return;
                                                }
                                                cx.stop_propagation();
                                                cx.notify();
                                            }))
                                            .pr(px(crate::scrollbar::GUTTER - 4.0))
                                            .when(suggestions.is_empty(), |el| {
                                                el.child(
                                                    div()
                                                        .px_3()
                                                        .py_2()
                                                        .text_size(crate::ui_scale::px(12.0))
                                                        .text_color(Theme::global().TEXT_FAINT)
                                                        .child(crate::tr("No models match")),
                                                )
                                            })
                                            .when(!suggestions.is_empty(), |el| {
                                                let input = cx.entity();
                                                el.child(
                                                    gpui::list(
                                                        self.command_scroll.clone(),
                                                        move |index, _, cx| {
                                                            input.update(cx, |input, cx| {
                                                                input.render_command_row(
                                                                    index,
                                                                    suggestions[index].clone(),
                                                                    cx,
                                                                )
                                                            })
                                                        },
                                                    )
                                                    .with_sizing_behavior(
                                                        gpui::ListSizingBehavior::Infer,
                                                    )
                                                    .min_h_0()
                                                    .w_full(),
                                                )
                                            }),
                                    )
                                    .child(crate::scrollbar::vertical_list(
                                        &self.command_scroll,
                                        "slash-command-scrollbar",
                                    )),
                            ),
                        px(4.0 + 6.0 * (1.0 - menu_progress)),
                    ))
                    .with_priority(1),
                )
            })
            .cursor(CursorStyle::IBeam)
            .on_action(cx.listener(Self::backspace))
            .on_action(cx.listener(Self::delete))
            .on_action(cx.listener(Self::left))
            .on_action(cx.listener(Self::right))
            .on_action(cx.listener(Self::select_left))
            .on_action(cx.listener(Self::select_right))
            .on_action(cx.listener(Self::select_all))
            .on_action(cx.listener(Self::home))
            .on_action(cx.listener(Self::end))
            .on_action(cx.listener(Self::paste))
            .on_action(cx.listener(Self::cut))
            .on_action(cx.listener(Self::copy))
            .on_action(cx.listener(Self::word_left))
            .on_action(cx.listener(Self::word_right))
            .on_action(cx.listener(Self::select_word_left))
            .on_action(cx.listener(Self::select_word_right))
            .on_action(cx.listener(Self::delete_word_back))
            .on_action(cx.listener(Self::delete_word_forward))
            .on_action(cx.listener(Self::kill_to_start))
            .on_action(cx.listener(Self::kill_to_end))
            .on_action(cx.listener(Self::undo))
            .on_action(cx.listener(Self::redo))
            .on_action(cx.listener(Self::history_prev))
            .on_action(cx.listener(Self::history_next))
            .on_action(cx.listener(Self::clear))
            .on_action(cx.listener(Self::submit))
            .on_action(cx.listener(Self::queue))
            .on_action(cx.listener(Self::insert_newline))
            .on_mouse_down(MouseButton::Left, cx.listener(Self::on_mouse_down))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .on_mouse_up_out(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .on_mouse_move(cx.listener(Self::on_mouse_move))
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(Self::on_context_menu_mouse_down),
            )
            .on_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, _, cx| {
                if event.keystroke.key == "escape" && this.has_context_menu() {
                    this.close_context_menu(cx);
                    cx.stop_propagation();
                }
            }))
            .w_full()
            .min_w_0()
            .flex_none()
            .when(self.chrome, |el| el.bg(Theme::global().INPUT_BG))
            .border_1()
            .border_color(if !self.chrome {
                gpui::transparent_black().into()
            } else if focused {
                Theme::global().PANEL_BORDER_FOCUS
            } else {
                Theme::global().INPUT_BORDER
            })
            // Near-pill corners. A single-line composer is ~38px tall, so an
            // 18px radius reads as fully round while multi-line drafts keep
            // straight sides instead of turning into an ellipse.
            .rounded(px(18.0))
            .when(!self.attachments.is_empty(), |el| {
                el.child(
                    div()
                        .id("prompt-attachments")
                        .max_h(px(editor_height))
                        .overflow_y_scroll()
                        .flex()
                        .flex_wrap()
                        .gap_1()
                        .px_2()
                        .pt_2()
                        .when(self.trailing_inset > 0., |el| {
                            el.pr(px(self.trailing_inset))
                        })
                        .children(attachments),
                )
            })
            .children(
                self.attachment_notice
                    .clone()
                    .or_else(|| self.transient_notice.clone())
                    .map(|notice| {
                        div()
                            .debug_selector(|| "composer-notice".into())
                            .px_3()
                            .when(self.trailing_inset > 0., |el| {
                                el.pr(px(self.trailing_inset))
                            })
                            .pt_1()
                            .text_size(crate::ui_scale::px(10.0))
                            .text_color(Theme::global().TEXT_FAINT)
                            .child(notice)
                    }),
            )
            .child(
                div()
                    .w_full()
                    .flex()
                    .items_start()
                    .px_4()
                    .py_2()
                    .text_size(crate::ui_scale::px(14.0))
                    .when(spacious, |el| {
                        // One line of 16px text plus padding.
                        el.min_h(px(SPACIOUS_MIN_HEIGHT))
                            .px_4()
                            .py_4()
                            .text_size(crate::ui_scale::px(16.0))
                    })
                    .when(self.trailing_inset > 0., |el| {
                        el.pr(px(self.trailing_inset))
                    })
                    .child(
                        div()
                            .id("prompt-editor")
                            .debug_selector(|| "prompt-editor".into())
                            .flex_1()
                            .min_w_0()
                            .max_h(px(editor_height))
                            .overflow_y_scroll()
                            .track_scroll(&self.editor_scroll)
                            .text_color(Theme::global().TEXT)
                            .child(TextElement { input: cx.entity() }),
                    ),
            )
            .children(self.voice_preview.as_ref().map(|preview| {
                div()
                    .id("prompt-voice-preview")
                    .debug_selector(|| "voice-live-transcript".into())
                    .flex()
                    .flex_col()
                    .w_full()
                    .max_h(px(120.0))
                    .overflow_y_scroll()
                    .track_scroll(&self.voice_preview_scroll)
                    .px_3()
                    .pb_2()
                    .text_size(crate::ui_scale::px(14.0))
                    .text_color(Theme::global().TEXT_DIM)
                    .when(!self.content.is_empty(), |el| {
                        el.child(div().text_size(crate::ui_scale::px(10.0)).child(crate::tr("Appending on a new line")))
                    })
                    .child(div().flex_none().child(if preview.trim().is_empty() {
                        crate::tr("Listening…").to_owned()
                    } else {
                        preview.clone()
                    }))
            }))
    }
}

impl Focusable for PromptInput {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{TestAppContext, WindowOptions};

    #[test]
    fn double_click_word_ranges_are_unicode_safe_and_exclude_adjacent_space() {
        for (text, offset, selected) in [
            ("hello world", 1, "hello"),
            ("hello world", 5, " "),
            ("hello world", 7, "world"),
            ("hello world", 11, "world"),
            ("hello, world", 5, ","),
            ("héllo 猫 🚀", 2, "héllo"),
            ("héllo 猫 🚀", 7, "猫"),
            ("héllo 猫 🚀", usize::MAX, "🚀"),
            ("", 0, ""),
        ] {
            assert_eq!(&text[clicked_word_range(text, offset)], selected);
        }
    }

    #[gpui::test]
    fn ticker_wakes_on_async_publish_and_exits_on_settle(cx: &mut TestAppContext) {
        let handle = input_window(cx);
        handle
            .update(cx, |input, _, cx| input.set_content("ab".into(), cx))
            .unwrap();
        cx.run_until_parked();
        let (motion, input_id) = handle
            .update(cx, |input, _, cx| (input.motion.clone(), cx.entity_id()))
            .unwrap();
        let renders =
            |cx: &mut TestAppContext| crate::render_stats::test_renders::count(input_id);
        assert!(
            motion.borrow().ticker.is_some(),
            "paint must spawn the ticker while motion is live"
        );
        // Simulate production: a paint publishes a long solid-phase delay
        // AFTER the ticker is already parked, with no synchronous draw.
        motion.borrow_mut().publish(Some(Duration::from_millis(550)));
        cx.run_until_parked();
        let before = renders(cx);
        cx.executor().advance_clock(Duration::from_millis(100));
        cx.run_until_parked();
        assert_eq!(renders(cx), before, "solid-phase sleep must not notify or paint");
        // A fresh publish (keystroke starting a glide) wakes the parked
        // ticker immediately via its waker, with no clock advance and no
        // slice polling, and paces the next frame at GLIDE_TICK.
        motion.borrow_mut().publish(Some(motion::GLIDE_TICK));
        cx.run_until_parked();
        cx.executor().advance_clock(motion::GLIDE_TICK);
        cx.run_until_parked();
        assert!(
            renders(cx) > before,
            "async GLIDE_TICK publish must tick after 16ms, not the 550ms sleep"
        );
        // Publishing None wakes the parked ticker and exits it cleanly.
        motion.borrow_mut().publish(None);
        cx.run_until_parked();
        assert!(
            motion.borrow().ticker.is_none(),
            "publishing None must exit the ticker"
        );
    }

    #[gpui::test]
    fn dropping_input_while_ticker_parked_releases_motion_state(cx: &mut TestAppContext) {
        let handle = input_window(cx);
        handle
            .update(cx, |input, _, cx| input.set_content("ab".into(), cx))
            .unwrap();
        cx.run_until_parked();
        let (motion_rc, weak_state) = handle
            .update(cx, |input, _, _| {
                (input.motion.clone(), std::rc::Rc::downgrade(&input.motion))
            })
            .unwrap();
        assert!(weak_state.upgrade().is_some());
        assert!(motion_rc.borrow().ticker.is_some(), "ticker must be live");
        // Park the ticker in a long sleep, then drop the only strong Rc
        // holder by closing the window (which drops the PromptInput).
        motion_rc.borrow_mut().publish(Some(Duration::from_millis(550)));
        drop(motion_rc);
        cx.run_until_parked();
        handle
            .update(cx, |_, window, _| window.remove_window())
            .unwrap();
        cx.run_until_parked();
        assert!(
            weak_state.upgrade().is_none(),
            "MotionState must be released when its PromptInput is dropped, \
             even with the ticker parked (no Rc cycle leak)"
        );
    }

    #[test]
    fn caret_snaps_for_ime_and_classic_but_glides_on_plain_edits() {
        use crate::config::CaretStyle;
        // Active IME composition or commit/exit: snap cleanly so the caret
        // never recoils across preedit->CJK width changes or chases the
        // candidate window.
        assert!(caret_snaps_on_edit(false, CaretStyle::SpringLiquid, true));
        assert!(caret_snaps_on_edit(false, CaretStyle::SpringGlow, true));
        // Plain non-IME edits still glide with the configured spring/glide style.
        assert!(!caret_snaps_on_edit(false, CaretStyle::SpringLiquid, false));
        assert!(!caret_snaps_on_edit(false, CaretStyle::SoftGlide, false));
        // Classic and reduced motion always snap regardless of IME state.
        assert!(caret_snaps_on_edit(false, CaretStyle::Classic, false));
        assert!(caret_snaps_on_edit(true, CaretStyle::SpringLiquid, false));
    }

    #[gpui::test]
    fn chinese_ime_composition_commit_and_punctuation_snap_without_drift(cx: &mut TestAppContext) {
        let handle = input_window(cx);
        let settings = crate::config::CaretMotionSettings {
            style: crate::config::CaretStyle::SpringLiquid,
            ..crate::config::caret_motion_settings()
        };
        handle
            .update(cx, |input, window, cx| {
                window.focus(&input.focus_handle, cx);
                input.replace_and_mark_text_in_range(None, "nihaoshijie", Some(11..11), window, cx);
            })
            .unwrap();
        cx.run_until_parked();

        // Moving the cursor inside active pinyin without changing content must snap.
        handle
            .update(cx, |input, window, cx| {
                input.replace_and_mark_text_in_range(None, "nihaoshijie", Some(5..5), window, cx);
            })
            .unwrap();
        cx.run_until_parked();
        handle
            .update(cx, |input, _, cx| {
                let now = cx.background_executor().now();
                let mut state = input.motion.borrow_mut();
                let frame = state
                    .glide
                    .as_mut()
                    .expect("caret motion initialized")
                    .frame(now, settings, false);
                assert!(
                    !frame.animating,
                    "cursor movement inside IME preedit must snap instead of drifting"
                );
                assert!(
                    input.last_ime_coords_key.is_some(),
                    "focused paint must track and sync IME candidate coordinates"
                );
            })
            .unwrap();

        // Committing CJK text collapses wide pinyin ("nihaoshijie") to narrower
        // Hanzi ("你好世界"); caret must snap directly without spring recoil.
        handle
            .update(cx, |input, window, cx| {
                let before_bounds = input.last_bounds.expect("painted bounds");
                input.replace_text_in_range(None, "你好世界", window, cx);
                // Even before the next paint reshapes, bounds_for_range must not fail.
                assert!(
                    input
                        .bounds_for_range(4..4, before_bounds, window, cx)
                        .is_some(),
                    "bounds_for_range must clamp safely before next paint"
                );
            })
            .unwrap();
        cx.run_until_parked();
        handle
            .update(cx, |input, _, cx| {
                let now = cx.background_executor().now();
                let mut state = input.motion.borrow_mut();
                let frame = state
                    .glide
                    .as_mut()
                    .expect("caret motion initialized")
                    .frame(now, settings, false);
                assert!(
                    !frame.animating,
                    "IME commit must snap cleanly without backward spring recoil"
                );
            })
            .unwrap();

        // Direct full-width Chinese punctuation (sent via GCS_RESULTSTR with no
        // prior marked_range on Windows) must also snap cleanly.
        handle
            .update(cx, |input, window, cx| {
                input.replace_text_in_range(None, "，", window, cx);
            })
            .unwrap();
        cx.run_until_parked();
        handle
            .update(cx, |input, _, cx| {
                let now = cx.background_executor().now();
                let mut state = input.motion.borrow_mut();
                let frame = state
                    .glide
                    .as_mut()
                    .expect("caret motion initialized")
                    .frame(now, settings, false);
                assert!(
                    !frame.animating,
                    "direct Chinese punctuation commit must snap cleanly"
                );
            })
            .unwrap();
    }

    #[test]
    fn slash_palette_filters_commands_and_models() {
        let models = vec!["gpt-5.6-sol".into(), "claude-fable-5".into()];
        let commands = command_suggestions("/m", &models);
        assert_eq!(commands[0].value, "/model");
        assert!(commands.iter().any(|entry| entry.value == "/models"));

        let picker = command_suggestions("/model claude", &models);
        assert_eq!(picker.len(), 1);
        assert_eq!(picker[0].value, "/model claude-fable-5");
        assert!(command_suggestions("hello /model", &models).is_empty());

        let effort = command_suggestions("/effort x", &models);
        assert_eq!(effort[0].value, "/effort xhigh");

        let tui_commands = command_suggestions("/session", &models);
        assert!(tui_commands.iter().any(|entry| entry.value == "/sessions"));
        assert!(
            command_suggestions("/logical commits", &models)
                .iter()
                .any(|entry| entry.value == "/commit")
        );
    }

    #[test]
    fn slash_palette_keeps_every_command_reachable_by_scrolling() {
        let suggestions = command_suggestions("/", &[]);
        let registered = registered_command_entries().collect::<Vec<_>>();
        assert!(registered.len() > 12);
        assert_eq!(suggestions.len(), registered.len());
        for (suggestion, (command, _)) in suggestions.iter().zip(registered) {
            assert_eq!(suggestion.value, command);
        }
    }

    #[test]
    fn enter_accepts_highlighted_description_match() {
        let suggestions = command_suggestions("/logical commits", &[]);
        assert_eq!(
            accepted_command_submission(&suggestions, 0).as_deref(),
            Some("/commit")
        );
        let aliases = command_suggestions("/models", &[]);
        assert_eq!(
            accepted_command_submission(&aliases, 0).as_deref(),
            Some("/models")
        );
    }

    #[test]
    fn filtered_model_search_accepts_the_full_selected_model_id() {
        let models = vec!["gpt-5.6-sol".into(), "gpt-5.6-luna".into()];
        let suggestions = command_suggestions("/model luna", &models);

        assert_eq!(suggestions.len(), 1);
        assert_eq!(
            accepted_command_submission(&suggestions, 0).as_deref(),
            Some("/model gpt-5.6-luna")
        );
    }

    fn input_window(cx: &mut TestAppContext) -> gpui::WindowHandle<PromptInput> {
        cx.update(|cx| bind_keys(cx));
        let window = cx.update(|cx| {
            cx.open_window(WindowOptions::default(), |_, cx| {
                cx.new(|cx| PromptInput::new(cx, "test", |_, _, _, _| {}))
            })
            .unwrap()
        });
        window
            .update(cx, |input, window, cx| {
                window.focus(&input.focus_handle, cx)
            })
            .unwrap();
        window
    }

    #[gpui::test]
    fn composer_double_click_selects_a_word_and_preserves_shift_extension(cx: &mut TestAppContext) {
        let handle = input_window(cx);
        handle
            .update(cx, |input, _, cx| {
                input.set_content("hello world".into(), cx)
            })
            .unwrap();
        cx.run_until_parked();
        handle
            .update(cx, |input, window, cx| {
                let origin = input.last_bounds.unwrap().origin;
                let position = origin
                    + input
                        .last_layout
                        .as_ref()
                        .unwrap()
                        .position_for_index(2, window.line_height())
                        .unwrap();
                let event = MouseDownEvent {
                    button: MouseButton::Left,
                    position: position + point(px(0.), window.line_height() / 2.),
                    modifiers: Default::default(),
                    click_count: 2,
                    first_mouse: false,
                };
                input.on_mouse_down(&event, window, cx);
                assert_eq!(input.selected_range, 0..5);
                assert!(input.focus_handle.is_focused(window));
                let mut shift_event = event;
                shift_event.modifiers.shift = true;
                input.on_mouse_down(&shift_event, window, cx);
                assert_eq!(input.selected_range, 0..2);
            })
            .unwrap();
    }

    #[gpui::test]
    fn pinyin_composition_after_cjk_text_does_not_panic(cx: &mut TestAppContext) {
        // Issue #6: macOS Pinyin marks "ni", "ni h", "ni hao" with a caret at
        // the end of the composition, then commits the candidate. Earlier CJK
        // text made the selection math slice inside a character and abort.
        let window = input_window(cx);
        window
            .update(cx, |input, window, cx| {
                input.replace_text_in_range(None, "你好，", window, cx);
                for marked in ["n", "ni", "ni h", "ni hao"] {
                    let caret = marked.encode_utf16().count();
                    input.replace_and_mark_text_in_range(
                        None,
                        marked,
                        Some(caret..caret),
                        window,
                        cx,
                    );
                    assert_eq!(input.content.as_ref(), format!("你好，{marked}"));
                    let start = "你好，".len();
                    assert_eq!(input.marked_range, Some(start..start + marked.len()));
                    assert_eq!(
                        input.selected_range,
                        start + marked.len()..start + marked.len()
                    );
                    assert_eq!(
                        input.marked_text_range(window, cx),
                        Some(3..3 + marked.encode_utf16().count())
                    );
                }
                // A CJK composition with an out-of-range selection is clamped.
                input.replace_and_mark_text_in_range(None, "你好", Some(1..9), window, cx);
                assert_eq!(input.content.as_ref(), "你好，你好");
                let start = "你好，".len();
                assert_eq!(input.selected_range, start + 3..start + 6);
                input.replace_text_in_range(None, "你好🚀", window, cx);
                assert_eq!(input.content.as_ref(), "你好，你好🚀");
                assert!(input.marked_range.is_none());
                assert_eq!(
                    input.selected_range,
                    input.content.len()..input.content.len()
                );

                // Stale marked text and ranges that split characters or run
                // past the end are clamped, never sliced blindly.
                input.marked_range = Some(1..400);
                input.replace_and_mark_text_in_range(None, "zh", Some(2..2), window, cx);
                assert_eq!(input.content.as_ref(), "zh");
                input.replace_text_in_range(Some(1..1000), "中", window, cx);
                assert_eq!(input.content.as_ref(), "z中");
                input.replace_text_in_range(Some(5..2), "文", window, cx);
                assert_eq!(input.content.as_ref(), "z中文");
                let mut actual = None;
                assert_eq!(
                    input.text_for_range(1..99, &mut actual, window, cx),
                    Some("中文".into())
                );
                assert_eq!(actual, Some(1..3));
            })
            .unwrap();
        cx.run_until_parked();
    }

    #[gpui::test]
    fn enter_during_ime_composition_does_not_submit_marked_text(cx: &mut TestAppContext) {
        let submitted = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = submitted.clone();
        cx.update(|cx| bind_keys(cx));
        let window = cx.update(|cx| {
            cx.open_window(WindowOptions::default(), |_, cx| {
                cx.new(|cx| {
                    PromptInput::new(cx, "test", move |text, _, _, _| {
                        seen.lock().unwrap().push(text)
                    })
                })
            })
            .unwrap()
        });
        window
            .update(cx, |input, window, cx| {
                window.focus(&input.focus_handle, cx)
            })
            .unwrap();

        // Simulate an in-progress Pinyin composition: "ni hao" is still
        // marked text, not committed input. Submitting now (the Enter
        // that picks a candidate) must not send the raw fragment.
        window
            .update(cx, |input, window, cx| {
                let caret = "ni hao".encode_utf16().count();
                input.replace_and_mark_text_in_range(
                    None,
                    "ni hao",
                    Some(caret..caret),
                    window,
                    cx,
                );
                assert!(input.marked_range.is_some());
                input.submit_prompt(false, window, cx);
                assert!(submitted.lock().unwrap().is_empty());
                assert!(input.marked_range.is_none());
                assert_eq!(input.content.as_ref(), "ni hao");
            })
            .unwrap();
        // Once the composition is gone, Enter submits the committed text.
        cx.simulate_keystrokes(*window, "enter");
        assert_eq!(&*submitted.lock().unwrap(), &["ni hao"]);
    }

    #[gpui::test]
    fn dictation_appends_newline_without_replacing_existing_draft(cx: &mut TestAppContext) {
        let input = cx.new(|cx| PromptInput::new(cx, "test", |_, _, _, _| {}));
        for (before, expected) in [
            ("", "spoken words"),
            ("typed", "typed\nspoken words"),
            ("typed ", "typed \nspoken words"),
            ("typed\t", "typed\t\nspoken words"),
            ("typed\n", "typed\nspoken words"),
            ("typed\n\n", "typed\n\nspoken words"),
            ("你好 🚀", "你好 🚀\nspoken words"),
        ] {
            input.update(cx, |input, cx| {
                input.set_content(before.into(), cx);
                input.undo.clear();
                input.redo = vec!["old redo".into()];
                input.selected_range = 0..input.content.len();
                input.marked_range = Some(0..input.content.len());
                input.history_index = Some(0);
                input.append_dictation("  spoken words\n", cx);
                assert_eq!(input.content.as_ref(), expected);
                assert_eq!(input.undo.len(), 1);
                assert_eq!(input.undo[0], before);
                assert!(input.redo.is_empty());
                assert_eq!(input.selected_range, expected.len()..expected.len());
                assert!(input.marked_range.is_none());
                assert!(input.history_index.is_none());
            });
        }
    }

    #[gpui::test]
    fn dictation_is_one_undoable_edit_and_preserves_attachments(cx: &mut TestAppContext) {
        let window = input_window(cx);
        cx.simulate_input(*window, "typed");
        window
            .update(cx, |input, _, cx| {
                input.attachments.push(Attachment {
                    media_type: "image/png".into(),
                    encoded: "cG5n".into(),
                    label: "4×3".into(),
                    preview: preview_image("image/png", Vec::new()),
                    bounds: Default::default(),
                });
                let previous_edits = input.undo.len();
                input.append_dictation("first line\nsecond line", cx);
                assert_eq!(input.undo.len(), previous_edits + 1);
                assert_eq!(input.content.as_ref(), "typed\nfirst line\nsecond line");
            })
            .unwrap();
        cx.simulate_keystrokes(*window, "ctrl-z");
        window
            .update(cx, |input, _, _| {
                assert_eq!(input.content.as_ref(), "typed");
                assert_eq!(input.attachments.len(), 1);
            })
            .unwrap();
        cx.simulate_keystrokes(*window, "ctrl-shift-z");
        window
            .update(cx, |input, _, _| {
                assert_eq!(input.content.as_ref(), "typed\nfirst line\nsecond line");
                assert_eq!(input.attachments[0].encoded, "cG5n");
            })
            .unwrap();
    }

    #[gpui::test]
    fn model_menu_restores_draft_and_images_after_selection_or_cancel(cx: &mut TestAppContext) {
        let input = cx.new(|cx| PromptInput::new(cx, "test", |_, _, _, _| {}));
        input.update(cx, |input, cx| {
            input.set_content("unfinished prompt".into(), cx);
            input.attachments.push(Attachment {
                media_type: "image/png".into(),
                encoded: "cG5n".into(),
                label: "4×3".into(),
                preview: preview_image("image/png", Vec::new()),
                bounds: Default::default(),
            });
            for selected in [false, true] {
                input.open_model_menu(Vec::new(), cx);
                input.open_model_menu(Vec::new(), cx); // Reopening must not replace the saved draft.
                assert_eq!(input.content.as_ref(), "/model ");
                assert!(input.attachments.is_empty());
                let snapshot = input.snapshot();
                assert_eq!(snapshot.content, "unfinished prompt");
                assert_eq!(snapshot.attachments.len(), 1);
                if selected {
                    input.set_content(String::new(), cx);
                }
                input.close_model_menu(cx);
                assert_eq!(input.content.as_ref(), "unfinished prompt");
                assert_eq!(input.attachments.len(), 1);
                assert_eq!(input.attachments[0].encoded, "cG5n");
            }
        });
    }

    #[gpui::test]
    fn empty_dictation_and_partials_leave_content_and_undo_untouched(cx: &mut TestAppContext) {
        let input = cx.new(|cx| PromptInput::new(cx, "test", |_, _, _, _| {}));
        input.update(cx, |input, cx| {
            input.set_content("keep this ".into(), cx);
            input.selected_range = 0..4;
            input.undo = VecDeque::from(["previous".into()]);
            input.redo = vec!["next".into()];
            input.append_dictation(" \n\t", cx);
            for preview in [Some(String::new()), Some("partial words".into()), None] {
                input.set_voice_preview(preview.clone(), cx);
                assert_eq!(input.voice_preview, preview);
                assert_eq!(input.content.as_ref(), "keep this ");
                assert_eq!(input.selected_range, 0..4);
                assert_eq!(input.undo.len(), 1);
                assert_eq!(input.undo[0], "previous");
                assert_eq!(input.redo, vec!["next"]);
            }
        });
    }

    #[gpui::test]
    fn shape_cache_reuses_layout_until_text_or_width_changes(cx: &mut TestAppContext) {
        let (input, vcx) =
            cx.add_window_view(|_, cx| PromptInput::new(cx, "test", |_, _, _, _| {}));
        vcx.update(|window, cx| {
            input.update(cx, |input, cx| {
                input.focus_handle.focus(window, cx);
                input.set_content("hello".into(), cx);
            })
        });
        vcx.run_until_parked();
        let calls = |vcx: &mut gpui::VisualTestContext| {
            input.read_with(vcx, |input, _| input.shape_text_calls.get())
        };
        let before = calls(vcx);
        assert!(before > 0, "initial frame must shape once");
        // Caret-only frames (notify with no text/layout change) must not
        // call shape_text again: glide and blink reuse the cached layout.
        for _ in 0..3 {
            input.update(vcx, |_, cx| cx.notify());
            vcx.run_until_parked();
        }
        assert_eq!(calls(vcx), before, "unchanged text reshaped");
        // A real content change reshapes exactly on the next frame.
        input.update(vcx, |input, cx| input.set_content("hello!".into(), cx));
        vcx.run_until_parked();
        assert_eq!(calls(vcx), before + 1, "edit must reshape once");
        input.update(vcx, |_, cx| cx.notify());
        vcx.run_until_parked();
        assert_eq!(calls(vcx), before + 1, "post-edit frame reshaped again");
        // A wrap-width change is part of the key and must reshape.
        vcx.simulate_resize(gpui::size(px(640.), px(480.)));
        vcx.run_until_parked();
        let after_resize = calls(vcx);
        assert!(after_resize > before + 1, "resize must reshape");
        input.update(vcx, |_, cx| cx.notify());
        vcx.run_until_parked();
        assert_eq!(calls(vcx), after_resize, "resized layout must then hit");
    }

    #[gpui::test]
    fn chrome_state_tracks_only_coarse_flips(cx: &mut TestAppContext) {
        let (input, vcx) =
            cx.add_window_view(|_, cx| PromptInput::new(cx, "test", |_, _, _, _| {}));
        let chrome = input.read_with(vcx, |input, _| input.composer_chrome());
        let state = |vcx: &mut gpui::VisualTestContext| {
            chrome.read_with(vcx, |state, _| state.clone())
        };
        let initial = state(vcx);
        assert!(initial.content_is_empty && !initial.has_draft && !initial.has_trimmed_text);
        // empty -> non-empty flips synchronously in the editing call.
        input.update(vcx, |input, cx| input.set_content("a".into(), cx));
        let typed = state(vcx);
        assert!(typed.has_draft && typed.has_trimmed_text && !typed.content_is_empty);
        // Whitespace-only: trimmed flips back, exact-empty stays false.
        input.update(vcx, |input, cx| input.set_content("   ".into(), cx));
        let blank = state(vcx);
        assert!(!blank.has_trimmed_text && !blank.has_draft && !blank.content_is_empty);
        input.update(vcx, |input, cx| input.set_content(String::new(), cx));
        assert!(state(vcx).content_is_empty);
        // Attachment + paste preview flips.
        let image = crate::clipboard_image::ClipboardImage {
            media_type: "image/png".into(),
            bytes: include_bytes!("../../../assets/previews/image-preview.png").to_vec(),
            width: 640,
            height: 480,
        };
        input.update(vcx, |input, cx| input.attach_image(image, cx));
        let attached = state(vcx);
        assert!(attached.has_attachments && attached.has_draft && attached.paste_preview_active);
        input.update(vcx, |input, cx| input.remove_attachment(0, cx));
        let removed = state(vcx);
        assert!(!removed.has_attachments && !removed.paste_preview_active && !removed.has_draft);
        // Context menu flips.
        input.update(vcx, |input, cx| {
            input.open_context_menu(gpui::point(px(1.), px(1.)), cx)
        });
        assert!(state(vcx).has_context_menu);
        input.update(vcx, |input, cx| input.close_context_menu(cx));
        assert!(!state(vcx).has_context_menu);
        // Voice preview flips.
        input.update(vcx, |input, cx| input.set_voice_preview(Some("hi".into()), cx));
        assert!(state(vcx).has_voice_preview);
        input.update(vcx, |input, cx| input.set_voice_preview(None, cx));
        assert!(!state(vcx).has_voice_preview);
        // Catalog routes publish through the same coarse channel.
        let route = jcode_sdk::ModelRouteInfo {
            api_method: "openai-api-key".into(),
            model: "openai:test".into(),
            provider: "openai".into(),
            available: true,
            detail: String::new(),
            usage: None,
        };
        input.update(vcx, |input, cx| {
            input.set_model_routes(vec!["openai:test".into()], &[route], None, cx)
        });
        assert_eq!(state(vcx).available_routes.len(), 1);
    }

    #[gpui::test]
    fn undo_history_is_bounded_by_steps_and_bytes(cx: &mut TestAppContext) {
        let input = cx.new(|cx| PromptInput::new(cx, "test", |_, _, _, _| {}));
        input.update(cx, |input, _cx| {
            // Step cap: oldest snapshots are evicted first.
            for index in 0..(UNDO_MAX_STEPS + 50) {
                input.push_undo_history(format!("entry-{index}"));
            }
            assert_eq!(input.undo.len(), UNDO_MAX_STEPS);
            assert_eq!(input.undo[0], "entry-50");
            assert_eq!(input.undo.back().unwrap(), "entry-149");

            // Byte cap: five 512KiB snapshots exceed 2MiB, so the oldest
            // one goes and exactly four remain.
            input.undo.clear();
            for index in 0..5 {
                input.push_undo_history(format!("{index}{}", "x".repeat(512 * 1024 - 1)));
            }
            assert_eq!(input.undo.len(), 4);
            assert!(input.undo[0].starts_with('1'));
            assert!(input.undo.iter().map(String::len).sum::<usize>() <= UNDO_MAX_BYTES);

            // A single snapshot over the byte cap is not retained.
            input.push_undo_history("y".repeat(UNDO_MAX_BYTES + 1));
            assert!(input.undo.is_empty());
        });
    }

    #[gpui::test]
    fn voice_bounds_requires_a_valid_measurement(cx: &mut TestAppContext) {
        let input = cx.new(|cx| PromptInput::new(cx, "test", |_, _, _, _| {}));
        input.update(cx, |input, _| {
            assert!(input.voice_bounds().is_none());
            let bounds = Bounds::new(point(px(10.0), px(20.0)), size(px(100.0), px(30.0)));
            input.last_bounds = Some(bounds);
            assert_eq!(input.voice_bounds(), Some(bounds));
            input.last_bounds = Some(Bounds::new(bounds.origin, size(px(0.0), px(30.0))));
            assert!(input.voice_bounds().is_none());
            input.last_bounds = Some(Bounds::new(point(px(f32::NAN), px(0.0)), bounds.size));
            assert!(input.voice_bounds().is_none());
        });
    }

    #[gpui::test]
    fn voice_preview_renders_below_editor_and_uses_measured_composer(cx: &mut TestAppContext) {
        let (input, vcx) =
            cx.add_window_view(|_, cx| PromptInput::new(cx, "test", |_, _, _, _| {}));
        input.update(vcx, |input, cx| {
            input.spacious = true;
            input.set_voice_preview(Some(String::new()), cx);
        });
        vcx.run_until_parked();
        let editor = vcx.debug_bounds("prompt-editor").unwrap();
        let preview = vcx.debug_bounds("voice-live-transcript").unwrap();
        assert!(preview.top() >= editor.bottom());
        assert!(preview.top() - editor.bottom() <= px(20.0));
        assert!(preview.size.height <= px(120.0));
        let composer = vcx.debug_bounds("prompt-input").unwrap();
        input.read_with(vcx, |input, _| {
            assert_eq!(input.voice_bounds(), Some(composer));
        });
        for lines in [30, 60] {
            input.update(vcx, |input, cx| {
                input.set_voice_preview(Some("recognized words\n".repeat(lines)), cx);
            });
            vcx.run_until_parked();
            assert!(
                vcx.debug_bounds("voice-live-transcript")
                    .unwrap()
                    .size
                    .height
                    <= px(120.0)
            );
            input.read_with(vcx, |input, _| {
                assert!(input.voice_preview_scroll.offset().y < px(0.0));
                assert!(input.content.is_empty());
                assert!(input.undo.is_empty());
            });
        }
        input.update(vcx, |input, cx| input.set_voice_preview(None, cx));
        vcx.run_until_parked();
        assert!(vcx.debug_bounds("voice-live-transcript").is_none());
    }

    #[gpui::test]
    fn model_groups_expand_with_enter_without_submitting_and_preserve_exact_routes(
        cx: &mut TestAppContext,
    ) {
        let window = input_window(cx);
        let routes: Vec<_> = (1..=5)
            .map(|n| jcode_sdk::ModelRouteInfo {
                model: format!("atlas-{n}"),
                provider: "OpenAI".into(),
                api_method: "openai-api-key".into(),
                available: true,
                detail: String::new(),
                usage: None,
            })
            .collect();
        window
            .update(cx, |input, _, cx| {
                input.set_model_routes(Vec::new(), &routes, None, cx);
                input.set_content("/model".into(), cx);
                assert_eq!(input.model_picker_rows().len(), 3);
                input.command_selection = 3;
                assert!(accepted_command_submission(&input.command_suggestions(), 3).is_none());
            })
            .unwrap();
        cx.simulate_keystrokes(*window, "enter");
        window
            .update(cx, |input, _, cx| {
                assert_eq!(input.content.as_ref(), "/model");
                assert!(input.history.is_empty());
                assert_eq!(input.model_picker_rows().len(), 5);
                // Expansion anchors on the first newly revealed model, never
                // the disclosure at the bottom of the group.
                assert_eq!(input.command_selection, 3);
                input.toggle_model_group("OpenAI · openai-api-key".into(), cx);
                assert_eq!(input.model_picker_rows().len(), 3);
                // Collapsing stays on the disclosure the user clicked.
                assert_eq!(input.command_selection, 3);
                input.toggle_model_group("OpenAI · openai-api-key".into(), cx);
                input.set_content("/model atlas-5".into(), cx);
                assert!(!input.expanded_model_groups.is_empty());
                assert_eq!(
                    input.command_suggestions()[0].value,
                    "/model openai-api:atlas-5"
                );
            })
            .unwrap();
        cx.simulate_keystrokes(*window, "enter");
        window
            .update(cx, |input, _, _| {
                assert_eq!(
                    input.history.last().map(String::as_str),
                    Some("/model openai-api:atlas-5")
                );
                assert!(input.content.is_empty());
                assert!(input.expanded_model_groups.is_empty());
            })
            .unwrap();
        window
            .update(cx, |input, _, cx| {
                input.set_content("/model".into(), cx);
                input.toggle_model_group("OpenAI · openai-api-key".into(), cx);
                input.set_content(String::new(), cx);
                input.set_content("/model".into(), cx);
                assert_eq!(input.model_picker_rows().len(), 3);
            })
            .unwrap();
    }

    #[gpui::test]
    fn model_group_refresh_reveals_selected_choice_if_it_falls_below_top_three(
        cx: &mut TestAppContext,
    ) {
        let window = input_window(cx);
        let routes = |favored: &str| {
            (1..=5)
                .map(|n| {
                    let model = format!("atlas-{n}");
                    jcode_sdk::ModelRouteInfo {
                        usage: Some(jcode_sdk::ModelUsage {
                            count: if model == favored { 99 } else { n },
                            ..Default::default()
                        }),
                        model,
                        provider: "OpenAI".into(),
                        api_method: "openai-oauth".into(),
                        available: true,
                        detail: String::new(),
                    }
                })
                .collect::<Vec<_>>()
        };
        window
            .update(cx, |input, _, cx| {
                input.set_model_routes(Vec::new(), &routes("atlas-1"), None, cx);
                input.set_content("/model".into(), cx);
                assert_eq!(
                    input.command_suggestions()[0].value,
                    "/model openai-oauth:atlas-1"
                );
                input.set_model_routes(Vec::new(), &routes("atlas-5"), None, cx);
                assert_eq!(
                    input.command_suggestions()[input.command_selection].value,
                    "/model openai-oauth:atlas-1"
                );
                assert_eq!(input.model_picker_rows().len(), 5);
            })
            .unwrap();
    }

    #[gpui::test]
    fn model_usage_ranking_preserves_the_highlighted_choice_on_refresh(cx: &mut TestAppContext) {
        let window = input_window(cx);
        let route = |model: &str, count| jcode_sdk::ModelRouteInfo {
            model: model.into(),
            provider: "openai".into(),
            api_method: "oauth".into(),
            available: true,
            detail: String::new(),
            usage: Some(jcode_sdk::ModelUsage {
                count,
                last_used_unix_secs: Some(100),
                tracking_started_unix_secs: Some(1),
                selection_count: 0,
                last_selected_unix_secs: None,
            }),
        };
        window
            .update(cx, |input, _, cx| {
                input.set_model_routes(
                    vec!["a-rare".into(), "z-favorite".into()],
                    &[route("a-rare", 1), route("z-favorite", 12)],
                    Some("z-favorite".into()),
                    cx,
                );
                input.set_content("/model".into(), cx);
                let suggestions = input.command_suggestions();
                assert_eq!(suggestions[0].value, "/model z-favorite");
                assert_eq!(suggestions[0].help, "Current");
                assert!(
                    suggestions[0]
                        .detail
                        .as_ref()
                        .unwrap()
                        .contains("12 tracked turns")
                );
            })
            .unwrap();
        cx.simulate_keystrokes(*window, "down");
        window
            .update(cx, |input, _, cx| {
                assert_eq!(
                    input.command_suggestions()[input.command_selection].value,
                    "/model a-rare"
                );
                input.set_model_routes(
                    vec!["a-rare".into(), "z-favorite".into()],
                    &[route("a-rare", 20), route("z-favorite", 12)],
                    Some("z-favorite".into()),
                    cx,
                );
                let suggestions = input.command_suggestions();
                assert_eq!(input.command_selection, 1);
                assert_eq!(
                    accepted_command_submission(&suggestions, input.command_selection).as_deref(),
                    Some("/model a-rare")
                );
                input.set_content("/model favorite".into(), cx);
                assert_eq!(input.command_suggestions()[0].value, "/model z-favorite");
            })
            .unwrap();
    }

    #[gpui::test]
    fn appended_dictation_is_laid_out_below_existing_draft(cx: &mut TestAppContext) {
        let window = input_window(cx);
        cx.simulate_input(*window, "Existing draft");
        window
            .update(cx, |input, _, cx| {
                input.append_dictation("Dictated words", cx)
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |input, window, _| {
                assert_eq!(input.content.as_ref(), "Existing draft\nDictated words");
                assert_eq!(
                    input.visual_line_count, 2,
                    "both explicit lines must render"
                );
                let layout = input.last_layout.as_ref().unwrap();
                let caret = layout
                    .position_for_index(input.content.len(), window.line_height())
                    .expect("appended text must have a visible caret position");
                assert_eq!(caret.y, window.line_height());
            })
            .unwrap();
    }

    #[gpui::test]
    fn multiline_layout_preserves_blank_lines_unicode_and_hit_testing(cx: &mut TestAppContext) {
        let window = input_window(cx);
        window
            .update(cx, |input, _, cx| {
                input.set_content("αβ\n\n猫 text\n".into(), cx)
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |input, window, _| {
                let height = window.line_height();
                let layout = input.last_layout.as_ref().unwrap();
                assert_eq!(input.visual_line_count, 4);
                for (index, row) in [(0, 0), (5, 1), (6, 2), (15, 3)] {
                    let position = layout.position_for_index(index, height).unwrap();
                    assert_eq!(position, point(px(0.), height * row));
                    let hit = layout
                        .closest_index_for_position(position + point(px(0.), height / 2.), height)
                        .unwrap_or_else(|index| index);
                    assert_eq!(hit, index);
                }
                assert!(
                    layout
                        .position_for_index(input.content.len() + 1, height)
                        .is_none()
                );
                assert_eq!(
                    selection_quads(
                        layout,
                        0..input.content.len(),
                        input.last_bounds.unwrap(),
                        height
                    )
                    .len(),
                    4
                );
            })
            .unwrap();
    }

    #[gpui::test]
    fn appended_dictation_scrolls_into_view_after_multiline_growth(cx: &mut TestAppContext) {
        let window = input_window(cx);
        window
            .update(cx, |input, _, cx| {
                input.set_content("Original line\n".repeat(30), cx)
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |input, _, cx| {
                input.append_dictation("New dictated line\nAnother dictated line", cx)
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |input, window, _| {
                let height =
                    input.last_bounds.unwrap().size.height / input.visual_line_count as f32;
                let caret = input
                    .last_layout
                    .as_ref()
                    .unwrap()
                    .position_for_index(input.content.len(), height)
                    .unwrap();
                let top = input.last_bounds.unwrap().top() + caret.y;
                let viewport = input.editor_scroll.bounds();
                assert!(top >= viewport.top() - px(1.));
                assert!(
                    top + height <= viewport.bottom() + px(1.),
                    "dictation caret must be visible: {top:?} {viewport:?}"
                );
            })
            .unwrap();
    }

    #[gpui::test]
    fn long_prompts_wrap_and_expand_vertically(cx: &mut TestAppContext) {
        let window = input_window(cx);
        cx.simulate_input(*window, &"a long prompt ".repeat(200));
        cx.run_until_parked();

        window
            .update(cx, |input, _, _| {
                assert!(
                    input.visual_line_count > 1,
                    "long prompt should occupy multiple visual lines"
                );
            })
            .unwrap();
    }

    /// The workspace binds Ctrl+B to ToggleSidebar while the prompt binds it to
    /// MoveWordLeft. The prompt's context-scoped binding must win while the
    /// prompt has focus, otherwise typing would silently move window chrome.
    #[gpui::test]
    fn ctrl_b_moves_by_word_in_the_prompt_despite_the_sidebar_shortcut(cx: &mut TestAppContext) {
        let window = input_window(cx);
        cx.update(|cx| crate::bind_workspace_keys(cx));
        cx.simulate_input(*window, "one two three");
        cx.run_until_parked();

        let mut cx = gpui::VisualTestContext::from_window(*window, cx);
        cx.simulate_keystrokes("ctrl-b");
        cx.run_until_parked();

        window
            .update(&mut cx, |input, _, _| {
                assert_eq!(
                    &input.content[input.selected_range.start..],
                    "three",
                    "Ctrl+B should move the caret one word left inside the prompt"
                );
            })
            .unwrap();
    }

    #[test]
    fn word_motion_crosses_words_and_whitespace() {
        let text = "one   two three";
        assert_eq!(next_word_boundary(text, 0), 6);
        assert_eq!(next_word_boundary(text, 6), 10);
        assert_eq!(next_word_boundary(text, text.len()), text.len());
        assert_eq!(previous_word_boundary(text, text.len()), 10);
        assert_eq!(previous_word_boundary(text, 10), 6);
        assert_eq!(previous_word_boundary(text, 0), 0);
    }

    #[test]
    fn word_motion_never_splits_multibyte_text() {
        let text = "你好  world 🚀";
        let second_word = next_word_boundary(text, 0);
        assert_eq!(&text[second_word..], "world 🚀");
        let emoji = next_word_boundary(text, second_word);
        assert_eq!(&text[emoji..], "🚀");
        assert_eq!(previous_word_boundary(text, text.len()), emoji);
        for offset in [second_word, emoji, previous_word_boundary(text, emoji)] {
            assert!(text.is_char_boundary(offset));
        }
    }

    #[gpui::test]
    fn ported_editing_chords_dispatch_through_the_real_keymap(cx: &mut TestAppContext) {
        let window = input_window(cx);
        cx.simulate_input(*window, "one two");
        cx.simulate_keystrokes(*window, "alt-b ctrl-w");
        window
            .update(cx, |input, _, _| assert_eq!(input.content.as_ref(), "two"))
            .unwrap();

        cx.simulate_keystrokes(*window, "ctrl-z ctrl-shift-z ctrl-u");
        window
            .update(cx, |input, _, _| assert!(input.content.is_empty()))
            .unwrap();
    }

    #[gpui::test]
    fn ctrl_enter_preserves_images_and_respects_empty_and_disabled_input(cx: &mut TestAppContext) {
        let submitted = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = submitted.clone();
        cx.update(bind_keys);
        let (input, vcx) = cx.add_window_view(|_, cx| {
            PromptInput::new_with_queue(cx, "test", move |text, images, queued, _, _| {
                seen.lock().unwrap().push((text, images, queued));
            })
        });
        vcx.update(|window, cx| {
            window.focus(&input.read(cx).focus_handle.clone(), cx);
        });
        vcx.simulate_keystrokes("ctrl-enter");
        assert!(submitted.lock().unwrap().is_empty());
        input.update(vcx, |input, cx| {
            input.attachments.push(Attachment {
                media_type: "image/png".into(),
                encoded: "cG5n".into(),
                label: "4×3".into(),
                preview: preview_image("image/png", Vec::new()),
                bounds: Default::default(),
            });
            input.set_submission_enabled(false, cx);
        });
        vcx.simulate_keystrokes("ctrl-enter");
        assert!(submitted.lock().unwrap().is_empty());
        input.update(vcx, |input, cx| {
            assert_eq!(input.attachments.len(), 1);
            input.set_submission_enabled(true, cx);
        });
        vcx.simulate_keystrokes("ctrl-enter");
        assert_eq!(
            &*submitted.lock().unwrap(),
            &[(
                "[image]".into(),
                vec![("image/png".into(), "cG5n".into())],
                true
            )]
        );
        input.read_with(vcx, |input, _| {
            assert!(input.attachments.is_empty());
            assert_eq!(input.visual_line_count, 1);
            assert_eq!(input.history, vec!["[image]"]);
        });
    }

    #[gpui::test]
    fn history_and_escape_dispatch_through_the_real_keymap(cx: &mut TestAppContext) {
        let submitted = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = submitted.clone();
        cx.update(|cx| bind_keys(cx));
        let window = cx.update(|cx| {
            cx.open_window(WindowOptions::default(), |_, cx| {
                cx.new(|cx| {
                    PromptInput::new(cx, "test", move |text, _, _, _| {
                        seen.lock().unwrap().push(text)
                    })
                })
            })
            .unwrap()
        });
        window
            .update(cx, |input, window, cx| {
                window.focus(&input.focus_handle, cx)
            })
            .unwrap();

        cx.simulate_input(*window, "first");
        cx.simulate_keystrokes(*window, "enter");
        cx.simulate_input(*window, "draft");
        cx.simulate_keystrokes(*window, "ctrl-[ ctrl-] up escape");

        assert_eq!(&*submitted.lock().unwrap(), &["first"]);
        window
            .update(cx, |input, _, _| assert!(input.content.is_empty()))
            .unwrap();
    }

    #[gpui::test]
    fn closed_session_todos_become_the_rendered_example_prompts(cx: &mut TestAppContext) {
        let home = std::env::temp_dir().join(format!(
            "jcode-desktop-example-prompts-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(home.join("todos")).unwrap();
        std::fs::write(
            home.join("todos/closed.json"),
            r#"[{"content":"Ship the onboarding flow","status":"pending"},
                {"content":"Fix the parser crash","status":"in_progress"},
                {"content":"Already done","status":"completed"}]"#,
        )
        .unwrap();
        std::fs::write(
            home.join("todos/running.json"),
            r#"[{"content":"Still being worked on","status":"pending"}]"#,
        )
        .unwrap();
        let session = |id: &str, status: &str| {
            let mut info: jcode_sdk::SessionInfo = serde_json::from_value(serde_json::json!({
                "session_id": id,
                "status": status,
                "working_dir": "/repo/app",
            }))
            .unwrap();
            info.title = Some(id.into());
            info
        };
        let prompts = crate::example_prompts::load_from(
            &home,
            &[session("closed", "idle"), session("running", "running")],
        );
        std::fs::remove_dir_all(&home).unwrap();

        let (input, vcx) = cx.add_window_view(|_, cx| {
            let mut input =
                PromptInput::new(cx, "Type something…", |_, _, _, _| {}).with_example_prompts();
            input.set_working_dir(Some("/repo/app"));
            input
        });
        vcx.update(|_, cx| crate::example_prompts::set(prompts, cx));
        vcx.run_until_parked();
        let picked = |vcx: &mut gpui::VisualTestContext| {
            input.update(vcx, |input, _| {
                let state = input.motion.borrow();
                let picked = state
                    .prompts
                    .as_ref()
                    .expect("composer painted its examples");
                (picked.prompts[0].to_string(), picked.prompts[1].to_string())
            })
        };
        let (first, second) = picked(vcx);
        let mut shown = [first.as_str(), second.as_str()];
        shown.sort();
        assert_eq!(
            shown,
            ["Fix the parser crash", "Ship the onboarding flow"],
            "closed-session todos replace the generic examples, without running or done work"
        );

        // A composer in another project falls back to the generic catalog.
        input.update(vcx, |input, cx| {
            input.set_working_dir(Some("/elsewhere"));
            cx.notify();
        });
        vcx.run_until_parked();
        let (first, second) = picked(vcx);
        assert!(
            motion::FALLBACK_PROMPTS.contains(&first.as_str()),
            "{first}"
        );
        assert!(
            motion::FALLBACK_PROMPTS.contains(&second.as_str()),
            "{second}"
        );
    }

    #[gpui::test]
    fn composer_editor_has_no_prompt_prefix_in_compact_or_spacious_mode(cx: &mut TestAppContext) {
        let (input, vcx) =
            cx.add_window_view(|_, cx| PromptInput::new(cx, "Type something…", |_, _, _, _| {}));
        for spacious in [false, true] {
            input.update(vcx, |input, cx| {
                input.spacious = spacious;
                cx.notify();
            });
            vcx.run_until_parked();
            let composer = vcx.debug_bounds("prompt-input").unwrap();
            let editor = vcx.debug_bounds("prompt-editor").unwrap();
            let left = editor.left() - composer.left();
            let right = composer.right() - editor.right();
            assert!(
                f32::from(left - right).abs() < 1.0,
                "editor must not reserve extra left padding for a prompt marker"
            );
        }
    }

    #[gpui::test]
    fn submitting_wrapped_prompt_resets_height_before_the_next_paint(cx: &mut TestAppContext) {
        let (input, vcx) =
            cx.add_window_view(|_, cx| PromptInput::new(cx, "test", |_, _, _, _| {}));
        vcx.update(|window, cx| {
            input.update(cx, |input, cx| {
                input.content = "A wrapped prompt occupying several visual lines".into();
                input.visual_line_count = 12;
                input.submit(&Submit, window, cx);
                assert!(input.content.is_empty());
                assert_eq!(
                    input.visual_line_count, 1,
                    "cleared editor retained old wrapped height"
                );
            });
        });
    }

    #[gpui::test]
    fn image_only_prompt_submits_the_attachment_and_clears_the_composer(cx: &mut TestAppContext) {
        let submitted = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = submitted.clone();
        cx.update(|cx| bind_keys(cx));
        let window = cx.update(|cx| {
            cx.open_window(WindowOptions::default(), |_, cx| {
                cx.new(|cx| {
                    PromptInput::new(cx, "test", move |text, images, _, _| {
                        seen.lock().unwrap().push((text, images));
                    })
                })
            })
            .unwrap()
        });
        window
            .update(cx, |input, window, cx| {
                input.attachments.push(Attachment {
                    media_type: "image/png".into(),
                    encoded: "cG5n".into(),
                    label: "4×3".into(),
                    preview: preview_image("image/png", Vec::new()),
                    bounds: Default::default(),
                });
                window.focus(&input.focus_handle, cx);
            })
            .unwrap();

        cx.simulate_keystrokes(*window, "enter");

        assert_eq!(
            &*submitted.lock().unwrap(),
            &[(
                "[image]".to_string(),
                vec![("image/png".to_string(), "cG5n".to_string())]
            )]
        );
        window
            .update(cx, |input, _, _| {
                assert!(input.content.is_empty());
                assert!(input.attachments.is_empty());
            })
            .unwrap();
    }

    #[gpui::test]
    fn removing_an_attachment_updates_the_visible_count(cx: &mut TestAppContext) {
        let window = input_window(cx);
        window
            .update(cx, |input, _, cx| {
                for label in ["4×3", "8×6"] {
                    input.attachments.push(Attachment {
                        media_type: "image/png".into(),
                        encoded: "cG5n".into(),
                        label: label.into(),
                        preview: preview_image("image/png", Vec::new()),
                        bounds: Default::default(),
                    });
                }
                input.remove_attachment(0, cx);
                assert_eq!(input.attachments.len(), 1);
                assert_eq!(input.attachments[0].label.as_ref(), "8×6");
                assert_eq!(input.attachment_notice.as_deref(), Some("1 image attached"));
            })
            .unwrap();
    }
}

#[cfg(test)]
#[path = "input_responsive_tests.rs"]
mod responsive_tests;

#[cfg(test)]
mod pending_session_tests {
    use super::*;

    #[gpui::test]
    fn pending_commands_preserve_editor_and_explain_readiness(cx: &mut gpui::TestAppContext) {
        cx.update(bind_keys);
        let (input, vcx) = cx.add_window_view(|_, cx| {
            let mut input = PromptInput::new(cx, "test", |_, _, _, _| {
                panic!("pending commands must not invoke submit callbacks");
            });
            input.set_pending_session(true, cx);
            input
        });
        vcx.update(|window, cx| {
            window.focus(&input.read(cx).focus_handle.clone(), cx);
        });
        for command in ["/clear", "/login", "/changelog", "/onboarding-sim"] {
            input.update(vcx, |input, cx| {
                input.content = command.into();
                input.selected_range = command.len()..command.len();
                cx.notify();
            });
            vcx.simulate_keystrokes("enter");
            vcx.simulate_keystrokes("ctrl-enter");
            input.read_with(vcx, |input, _| {
                assert_eq!(input.content.as_ref(), command);
                assert_eq!(
                    input.attachment_notice.as_deref(),
                    Some(PENDING_COMMAND_NOTICE)
                );
            });
        }
        input.update(vcx, |input, cx| {
            input.set_pending_session(false, cx);
            assert!(input.attachment_notice.is_none());
            assert_eq!(input.content.as_ref(), "/onboarding-sim");
        });
    }
}

#[cfg(test)]
#[path = "input_model_profile_tests.rs"]
mod model_profile_tests;

#[cfg(test)]
#[path = "input_model_picker_tests.rs"]
mod model_picker_tests;

/// Pick the route spec to switch to when the user selects `provider`.
///
/// Keeps the current model when the target provider serves it. Otherwise
/// lands on the provider's newest flagship using the daemon's shared ranking
/// (`preferred_model_for_provider`), not the alphabetically first route, which
/// previously put Copilot users on `claude-opus-4.6`.
fn provider_route_spec_in(
    details: &HashMap<String, model_menu::ModelDetails>,
    provider: &str,
    current: Option<&str>,
) -> Option<String> {
    let wanted = provider_route_methods(provider);
    let mut matches: Vec<_> = details
        .iter()
        .filter(|(_, detail)| {
            let method = detail.api_method.to_ascii_lowercase();
            let owner = detail.provider.to_ascii_lowercase();
            wanted.iter().any(|wanted| {
                method == *wanted || method.starts_with(&format!("{wanted}-")) || owner == *wanted
            })
        })
        .collect();
    if let Some((spec, _)) = matches
        .iter()
        .find(|(_, detail)| current.is_some_and(|model| detail.model == model))
    {
        return Some((*spec).clone());
    }
    let candidates: Vec<&str> = matches
        .iter()
        .map(|(_, detail)| detail.model.as_str())
        .collect();
    if let Some(best) =
        jcode_base::auth::lifecycle::preferred_model_for_provider(provider, &candidates)
        && let Some((spec, _)) = matches.iter().find(|(_, detail)| detail.model == best)
    {
        return Some((*spec).clone());
    }
    matches.sort_by(|(a, left), (b, right)| {
        right
            .recommended
            .cmp(&left.recommended)
            .then_with(|| a.cmp(b))
    });
    matches.first().map(|(spec, _)| (*spec).clone())
}

#[cfg(test)]
mod provider_route_spec_tests {
    use super::*;

    fn details(routes: &[(&str, &str, &str)]) -> HashMap<String, model_menu::ModelDetails> {
        routes
            .iter()
            .map(|(model, provider, method)| {
                (
                    format!("{method}:{model}"),
                    model_menu::ModelDetails {
                        model: (*model).into(),
                        recommended: false,
                        provider: (*provider).into(),
                        api_method: (*method).into(),
                        usage: None,
                    },
                )
            })
            .collect()
    }

    #[test]
    fn switching_provider_lands_on_newest_flagship() {
        let catalog = details(&[
            ("claude-haiku-4.5", "Copilot", "copilot"),
            ("claude-opus-4.6", "Copilot", "copilot"),
            ("claude-opus-5.5", "Copilot", "copilot"),
            ("anthropic/claude-sonnet-4", "auto", "openrouter"),
            ("anthropic/claude-opus-4.8", "auto", "openrouter"),
            ("grok-code-fast-1", "Grok Build", "grok-build-acp"),
            ("grok-4.7", "Grok Build", "grok-build-acp"),
            ("claude-opus-4-6", "Anthropic", "claude-oauth"),
            ("claude-opus-5-5", "Anthropic", "claude-oauth"),
            ("gpt-5.5", "OpenAI", "openai-oauth"),
            ("gpt-6-astra", "OpenAI", "openai-oauth"),
        ]);
        let cases = [
            ("copilot", "copilot:claude-opus-5.5"),
            ("openrouter", "openrouter:anthropic/claude-opus-4.8"),
            ("grok-build", "grok-build-acp:grok-4.7"),
            ("claude", "claude-oauth:claude-opus-5-5"),
            ("openai", "openai-oauth:gpt-6-astra"),
        ];
        for (provider, expected) in cases {
            assert_eq!(
                provider_route_spec_in(&catalog, provider, Some("some-other-model")).as_deref(),
                Some(expected),
                "{provider}"
            );
        }
    }

    #[test]
    fn switching_provider_keeps_current_model_when_served() {
        let catalog = details(&[
            ("claude-opus-4.6", "Copilot", "copilot"),
            ("claude-opus-5.5", "Copilot", "copilot"),
        ]);
        assert_eq!(
            provider_route_spec_in(&catalog, "copilot", Some("claude-opus-4.6")).as_deref(),
            Some("copilot:claude-opus-4.6")
        );
    }
}

fn provider_route_methods(provider: &str) -> Vec<String> {
    match provider {
        "openai" => vec!["openai-oauth".into()],
        "openai-api" => vec!["openai-api-key".into(), "openai-api".into()],
        "claude" => vec!["claude-oauth".into()],
        "anthropic-api" => vec![
            "anthropic-api-key".into(),
            "anthropic-api".into(),
            "claude-api".into(),
        ],
        other => vec![other.into()],
    }
}
