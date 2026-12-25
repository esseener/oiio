//! Native frosted-glass `oiio-ask` question card rendered above the composer.

use std::collections::{BTreeSet, VecDeque};
use std::sync::Arc;

use gpui::{
    App, Context, Entity, FocusHandle, Focusable, FontWeight, KeyDownEvent, MouseButton, Rgba,
    Window, div, prelude::*, px,
};
use jcode_desktop_model::ask_bridge::{
    AskAnswer, AskQuestion, AskStatus, AskUserRequest, AskUserResult, ReplyHandle,
};
use serde_json::json;

use crate::input::PromptInput;
use crate::panel::Panel;
use crate::theme::Theme;

/// Callback invoked after the active card finishes (submitted or cancelled) so
/// `Workspace` can advance the FIFO queue without introducing a view cycle.
pub(crate) type AskFinishCallback = Arc<dyn Fn(u64, &mut App) + 'static>;

/// Returns the frosted background color for the ask card.
/// Translucent/Glass themes clamp alpha to at least `0.84` so the card keeps
/// its frosted feel while staying readable over scrolling transcript text.
pub(crate) fn ask_card_background(theme: &Theme) -> Rgba {
    let mut surface = theme.PANEL_BG;
    if surface.a < 1.0 {
        surface.a = surface.a.max(0.84);
    }
    surface
}

fn srgb_channel_to_linear(channel: f32) -> f32 {
    let c = channel.clamp(0.0, 1.0);
    if c <= 0.04045 {
        c / 12.92
    } else {
        ((c + 0.055) / 1.055).powf(2.4)
    }
}

/// Computes WCAG relative luminance of an RGB color in `0.0..=1.0`.
pub(crate) fn relative_luminance(color: Rgba) -> f32 {
    let r = srgb_channel_to_linear(color.r);
    let g = srgb_channel_to_linear(color.g);
    let b = srgb_channel_to_linear(color.b);
    0.2126 * r + 0.7152 * g + 0.0722 * b
}

/// Picks a high-contrast foreground color for text placed on `accent`.
/// Uses dark ink on light accents (e.g. Glass `#f2f2f2`) and pure white on
/// dark accents (e.g. Paper `#245fa5`), avoiding white-on-white pills.
pub(crate) fn accent_foreground_color(accent: Rgba) -> Rgba {
    if relative_luminance(accent) >= 0.45 {
        gpui::rgb(0x111827)
    } else {
        gpui::rgb(0xffffff)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EnterAction {
    IgnoredHeld,
    AdvancedPage,
    Submit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CancelOutcome {
    ActiveRemoved { next_activated: bool },
    QueuedRemoved,
    NotFound,
}

/// One queued or active `oiio-ask` request owned by `Workspace`.
pub(crate) struct ActiveAskRequest {
    pub(crate) request_id: u64,
    pub(crate) request: AskUserRequest,
    pub(crate) reply: Option<ReplyHandle>,
}

/// Pure FIFO queue for incoming `oiio-ask` requests.
#[derive(Default)]
pub(crate) struct AskQueue {
    pub(crate) active: Option<ActiveAskRequest>,
    pub(crate) pending: VecDeque<ActiveAskRequest>,
}

impl AskQueue {
    /// Enqueues a request. Returns `true` when it becomes the active request
    /// immediately, or `false` when it waits in the FIFO queue.
    pub(crate) fn enqueue(&mut self, item: ActiveAskRequest) -> bool {
        if self.active.is_none() {
            self.active = Some(item);
            true
        } else {
            self.pending.push_back(item);
            false
        }
    }

    pub(crate) fn pending_len(&self) -> usize {
        self.pending.len()
    }

    /// Cancels a request by id. If it was active, the next queued item is
    /// promoted into `active` automatically.
    pub(crate) fn cancel_by_id(&mut self, request_id: u64) -> CancelOutcome {
        if self
            .active
            .as_ref()
            .is_some_and(|item| item.request_id == request_id)
        {
            let _ = self.active.take();
            self.active = self.pending.pop_front();
            return CancelOutcome::ActiveRemoved {
                next_activated: self.active.is_some(),
            };
        }
        if let Some(pos) = self
            .pending
            .iter()
            .position(|item| item.request_id == request_id)
        {
            let _ = self.pending.remove(pos);
            return CancelOutcome::QueuedRemoved;
        }
        CancelOutcome::NotFound
    }

    /// Clears the active request matching `request_id` after submit/cancel and
    /// promotes the next FIFO item, returning `true` if a new request became
    /// active.
    pub(crate) fn finish_active_and_advance(&mut self, request_id: u64) -> bool {
        if self
            .active
            .as_ref()
            .is_some_and(|item| item.request_id == request_id)
        {
            let _ = self.active.take();
            self.active = self.pending.pop_front();
            return self.active.is_some();
        }
        false
    }
}

/// Independent state for one question page so switching pages never leaks
/// selections or custom text across questions.
pub(crate) struct QuestionPageState {
    pub(crate) selected: BTreeSet<usize>,
    pub(crate) custom_text: String,
    pub(crate) custom_input: Option<Entity<PromptInput>>,
}

impl Default for QuestionPageState {
    fn default() -> Self {
        Self {
            selected: BTreeSet::new(),
            custom_text: String::new(),
            custom_input: None,
        }
    }
}

pub(crate) struct AskCardState {
    pub(crate) request_id: u64,
    pub(crate) request: AskUserRequest,
    pub(crate) current_page: usize,
    pub(crate) pages: Vec<QuestionPageState>,
    pub(crate) queued_count: usize,
    pub(crate) reply: Option<ReplyHandle>,
    pub(crate) on_finish: Option<AskFinishCallback>,
    pub(crate) focus_handle: Option<FocusHandle>,
    pub(crate) focus_pending: bool,
}

impl AskCardState {
    pub(crate) fn new(
        request_id: u64,
        request: AskUserRequest,
        queued_count: usize,
        reply: Option<ReplyHandle>,
        on_finish: Option<AskFinishCallback>,
        focus_handle: Option<FocusHandle>,
    ) -> Self {
        let count = request.questions.len();
        let pages = (0..count).map(|_| QuestionPageState::default()).collect();
        Self {
            request_id,
            request,
            current_page: 0,
            pages,
            queued_count,
            reply,
            on_finish,
            focus_handle,
            focus_pending: true,
        }
    }

    pub(crate) fn page_count(&self) -> usize {
        self.request.questions.len()
    }

    pub(crate) fn is_last_page(&self) -> bool {
        let count = self.page_count();
        count == 0 || self.current_page + 1 >= count
    }

    pub(crate) fn current_question(&self) -> Option<&AskQuestion> {
        self.request.questions.get(self.current_page)
    }

    pub(crate) fn has_answer_on(&self, page_index: usize) -> bool {
        self.pages.get(page_index).is_some_and(|page| {
            !page.selected.is_empty() || !page.custom_text.trim().is_empty()
        })
    }

    pub(crate) fn toggle_option(&mut self, opt_index: usize) -> bool {
        let Some(question) = self.request.questions.get(self.current_page) else {
            return false;
        };
        if opt_index >= question.options.len() {
            return false;
        }
        let Some(page) = self.pages.get_mut(self.current_page) else {
            return false;
        };
        if question.multi_select {
            if !page.selected.remove(&opt_index) {
                page.selected.insert(opt_index);
            }
        } else {
            page.selected.clear();
            page.selected.insert(opt_index);
        }
        true
    }

    pub(crate) fn select_page(&mut self, page_index: usize) -> bool {
        if page_index >= self.page_count() || page_index == self.current_page {
            return false;
        }
        self.current_page = page_index;
        self.focus_pending = true;
        true
    }

    pub(crate) fn next_page(&mut self) -> bool {
        if self.is_last_page() {
            return false;
        }
        self.current_page += 1;
        self.focus_pending = true;
        true
    }

    pub(crate) fn prev_page(&mut self) -> bool {
        if self.current_page == 0 {
            return false;
        }
        self.current_page -= 1;
        self.focus_pending = true;
        true
    }

    pub(crate) fn set_custom_text(&mut self, page_index: usize, text: String) {
        if let Some(page) = self.pages.get_mut(page_index) {
            page.custom_text = text;
        }
    }

    /// Synchronously pulls the latest text from each page's embedded `PromptInput`
    /// so `undo`/`redo`/`clear` and same-frame Enter submission never read stale
    /// text behind `app.defer`.
    pub(crate) fn sync_custom_texts(&mut self, cx: &App) {
        for page in &mut self.pages {
            if let Some(input) = &page.custom_input {
                let latest = input.read(cx).content.as_ref();
                if page.custom_text != latest {
                    page.custom_text = latest.to_owned();
                }
            }
        }
    }

    /// Evaluates Enter key presses: held repeats are swallowed to prevent
    /// accidental multi-page skipping or premature submission.
    pub(crate) fn handle_enter(&mut self, is_held: bool) -> EnterAction {
        if is_held {
            return EnterAction::IgnoredHeld;
        }
        if self.is_last_page() {
            EnterAction::Submit
        } else {
            self.current_page += 1;
            self.focus_pending = true;
            EnterAction::AdvancedPage
        }
    }

    /// Builds answers for every question, keeping options in their original
    /// declared order and trimming custom text.
    pub(crate) fn build_answers(&self) -> Vec<AskAnswer> {
        self.request
            .questions
            .iter()
            .enumerate()
            .map(|(page_index, question)| {
                let page = self.pages.get(page_index);
                let selected = page
                    .map(|p| {
                        question
                            .options
                            .iter()
                            .enumerate()
                            .filter(|(opt_idx, _)| p.selected.contains(opt_idx))
                            .map(|(_, opt)| opt.label.clone())
                            .collect()
                    })
                    .unwrap_or_default();
                let custom_text = page
                    .map(|p| p.custom_text.trim().to_string())
                    .unwrap_or_default();
                AskAnswer {
                    id: question.id.clone(),
                    question: question.question.clone(),
                    selected,
                    custom_text,
                }
            })
            .collect()
    }

    pub(crate) fn build_submitted_result(&self) -> AskUserResult {
        AskUserResult {
            status: AskStatus::Submitted,
            answers: self.build_answers(),
            meta: json!({ "source": "oiio-native" }),
        }
    }

    pub(crate) fn build_cancelled_result() -> AskUserResult {
        AskUserResult {
            status: AskStatus::Cancelled,
            answers: Vec::new(),
            meta: json!({ "source": "oiio-native" }),
        }
    }

    fn send_result(&mut self, result: AskUserResult) {
        if let Some(reply) = self.reply.take() {
            let _ = reply.send(result);
        }
    }
}

impl Panel {
    pub(crate) fn has_active_ask_card(&self) -> bool {
        self.ask_card.is_some()
    }

    pub(crate) fn is_ask_card_input_composing(&self, window: &Window, cx: &App) -> bool {
        let Some(card) = self.ask_card.as_ref() else {
            return false;
        };
        card.pages
            .get(card.current_page)
            .and_then(|page| page.custom_input.as_ref())
            .is_some_and(|input| {
                input.read(cx).focus_handle(cx).is_focused(window)
                    && input.read(cx).is_composing()
            })
    }

    pub(crate) fn has_composing_ask_card_input(&self, cx: &App) -> bool {
        let Some(card) = self.ask_card.as_ref() else {
            return false;
        };
        card.pages
            .get(card.current_page)
            .and_then(|page| page.custom_input.as_ref())
            .is_some_and(|input| input.read(cx).is_composing())
    }

    pub(crate) fn show_ask_card(
        &mut self,
        request_id: u64,
        request: AskUserRequest,
        reply: Option<ReplyHandle>,
        queued_count: usize,
        on_finish: Option<AskFinishCallback>,
        cx: &mut Context<Self>,
    ) {
        let focus_handle = cx.focus_handle();
        self.ask_card = Some(AskCardState::new(
            request_id,
            request,
            queued_count,
            reply,
            on_finish,
            Some(focus_handle),
        ));
        cx.notify();
    }

    pub(crate) fn update_ask_card_queued_count(&mut self, queued_count: usize, cx: &mut Context<Self>) {
        if let Some(card) = self.ask_card.as_mut()
            && card.queued_count != queued_count
        {
            card.queued_count = queued_count;
            cx.notify();
        }
    }

    /// Quietly closes the active ask card if it matches `request_id` (used when
    /// the bridge reports client disconnect or timeout).
    pub(crate) fn close_ask_card_quietly(&mut self, request_id: u64, cx: &mut Context<Self>) {
        if self
            .ask_card
            .as_ref()
            .is_some_and(|card| card.request_id == request_id)
        {
            self.ask_card = None;
            cx.notify();
        }
    }

    pub(crate) fn submit_active_ask_card(&mut self, cx: &mut Context<Self>) {
        if let Some(card) = self.ask_card.as_mut() {
            card.sync_custom_texts(cx);
        }
        let Some(mut card) = self.ask_card.take() else {
            return;
        };
        let request_id = card.request_id;
        let on_finish = card.on_finish.take();
        let result = card.build_submitted_result();
        card.send_result(result);
        cx.notify();
        if let Some(cb) = on_finish {
            cx.defer(move |app| cb(request_id, app));
        }
    }

    pub(crate) fn cancel_active_ask_card(&mut self, cx: &mut Context<Self>) {
        let Some(mut card) = self.ask_card.take() else {
            return;
        };
        let request_id = card.request_id;
        let on_finish = card.on_finish.take();
        card.send_result(AskCardState::build_cancelled_result());
        cx.notify();
        if let Some(cb) = on_finish {
            cx.defer(move |app| cb(request_id, app));
        }
    }

    /// Cancels the active ask card synchronously without firing its deferred
    /// callback (used when `Workspace` closes/removes the owning panel and
    /// advances the queue immediately).
    pub(crate) fn cancel_active_ask_card_without_callback(
        &mut self,
        cx: &mut Context<Self>,
    ) -> Option<u64> {
        let mut card = self.ask_card.take()?;
        let request_id = card.request_id;
        let _ = card.on_finish.take();
        card.send_result(AskCardState::build_cancelled_result());
        cx.notify();
        Some(request_id)
    }

    fn ensure_ask_custom_input(
        &mut self,
        page_index: usize,
        cx: &mut Context<Self>,
    ) -> Option<Entity<PromptInput>> {
        let request_id = self.ask_card.as_ref()?.request_id;
        let existing = self
            .ask_card
            .as_ref()?
            .pages
            .get(page_index)?
            .custom_input
            .clone();
        if existing.is_some() {
            return existing;
        }
        let initial_text = self
            .ask_card
            .as_ref()?
            .pages
            .get(page_index)?
            .custom_text
            .clone();
        let panel_weak = cx.weak_entity();
        let placeholder = crate::tr("Add a custom note...");
        let input = cx.new(|icx| {
            let mut input = PromptInput::new(icx, placeholder, move |_, _, _, _| {})
                .without_command_completion()
                .without_chrome()
                .with_on_change(move |text, app| {
                    let text = text.to_owned();
                    let panel_weak = panel_weak.clone();
                    app.defer(move |app| {
                        let Some(panel) = panel_weak.upgrade() else {
                            return;
                        };
                        panel.update(app, |this, cx| {
                            if let Some(card) = this.ask_card.as_mut()
                                && card.request_id == request_id
                            {
                                card.set_custom_text(page_index, text);
                                cx.notify();
                            }
                        });
                    });
                });
            input.set_submission_enabled(false, icx);
            if !initial_text.is_empty() {
                input.set_content(initial_text, icx);
            }
            input
        });
        if let Some(page) = self
            .ask_card
            .as_mut()
            .and_then(|card| card.pages.get_mut(page_index))
        {
            page.custom_input = Some(input.clone());
        }
        Some(input)
    }

    fn handle_ask_card_key_down(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((page_index, custom_input)) = self.ask_card.as_ref().map(|card| {
            (
                card.current_page,
                card.pages
                    .get(card.current_page)
                    .and_then(|page| page.custom_input.clone()),
            )
        }) else {
            return;
        };

        let input_focused = custom_input
            .as_ref()
            .is_some_and(|input| input.read(cx).focus_handle(cx).is_focused(window));
        let input_composing = custom_input
            .as_ref()
            .is_some_and(|input| input.read(cx).is_composing());

        // Never intercept Enter, Escape, or digits while IME composition is active.
        if input_focused && input_composing {
            return;
        }

        let key = event.keystroke.key.as_str();
        let mods = event.keystroke.modifiers;
        let has_cmd_mod = mods.control || mods.alt || mods.platform;

        if key == "enter" && !has_cmd_mod && !mods.shift {
            cx.stop_propagation();
            let action = match self.ask_card.as_mut() {
                Some(card) => {
                    card.sync_custom_texts(cx);
                    card.handle_enter(event.is_held)
                }
                None => return,
            };
            match action {
                EnterAction::IgnoredHeld => {}
                EnterAction::AdvancedPage => {
                    cx.notify();
                }
                EnterAction::Submit => {
                    self.submit_active_ask_card(cx);
                }
            }
            return;
        }

        if key == "escape" {
            cx.stop_propagation();
            self.cancel_active_ask_card(cx);
            return;
        }

        if !input_focused
            && !has_cmd_mod
            && key.len() == 1
            && let Some(ch) = key.chars().next()
            && ('1'..='9').contains(&ch)
        {
            let opt_idx = (ch as u8 - b'1') as usize;
            let changed = self
                .ask_card
                .as_mut()
                .is_some_and(|card| card.current_page == page_index && card.toggle_option(opt_idx));
            if changed {
                cx.stop_propagation();
                cx.notify();
            }
        }
    }

    pub(crate) fn render_ask_card(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<gpui::AnyElement> {
        let (request_id, title, current_page, page_count, queued_count, allow_custom, focus_handle) = {
            let card = self.ask_card.as_ref()?;
            let q = card.current_question()?;
            (
                card.request_id,
                card.request.title.clone(),
                card.current_page,
                card.page_count(),
                card.queued_count,
                q.allow_custom,
                card.focus_handle.clone(),
            )
        };

        if let Some(ref handle) = focus_handle {
            let needs_focus = self
                .ask_card
                .as_ref()
                .is_some_and(|card| card.focus_pending);
            if needs_focus {
                handle.focus(window, cx);
                if let Some(card) = self.ask_card.as_mut() {
                    card.focus_pending = false;
                }
            }
        }

        let custom_input = if allow_custom {
            self.ensure_ask_custom_input(current_page, cx)
        } else {
            None
        };

        if let Some(card) = self.ask_card.as_mut() {
            card.sync_custom_texts(cx);
        }

        let card = self.ask_card.as_ref()?;
        let question = card.current_question()?.clone();
        let page = card.pages.get(current_page)?;
        let selected = page.selected.clone();
        let is_last_page = card.is_last_page();
        let answered_flags: Vec<bool> = (0..page_count).map(|i| card.has_answer_on(i)).collect();

        let theme = Theme::global();
        let bg = ask_card_background(theme);
        let focused = focus_handle
            .as_ref()
            .is_some_and(|h| h.is_focused(window) || h.contains_focused(window, cx));
        let border_color = if focused {
            theme.PANEL_BORDER_FOCUS
        } else {
            theme.INPUT_BORDER
        };
        let accent_fg = accent_foreground_color(theme.ACCENT);

        let mut root = div()
            .id(("ask-card", request_id))
            .debug_selector(|| "ask-card".into())
            .w_full()
            .min_w_0()
            .flex()
            .flex_col()
            .gap_3()
            .p_3()
            .rounded(px(18.0))
            .border_1()
            .border_color(border_color)
            .bg(bg)
            // Stop pointer presses from bubbling into composer-dock so the main
            // chat input never steals focus away from the card.
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .capture_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                this.handle_ask_card_key_down(event, window, cx);
            }));

        if let Some(handle) = focus_handle {
            root = root.track_focus(&handle);
        }

        // Top header bar: title, progress pill, step pills, queue badge, close pill.
        let mut header_meta = div().flex().items_center().gap_1p5().flex_wrap();
        if page_count > 1 {
            header_meta = header_meta.child(
                div()
                    .px_2()
                    .py_0p5()
                    .rounded_full()
                    .bg(theme.TOOL_BG)
                    .border_1()
                    .border_color(theme.INPUT_BORDER)
                    .text_size(crate::ui_scale::px(11.0))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.TEXT_DIM)
                    .child(format!("{} / {}", current_page + 1, page_count)),
            );
            for (idx, answered) in answered_flags.into_iter().enumerate() {
                let is_current = idx == current_page;
                let pill_bg = if is_current {
                    theme.ACCENT
                } else if answered {
                    theme.ACCENT_DIM
                } else {
                    theme.TOOL_BG
                };
                let pill_fg = if is_current {
                    accent_fg
                } else if answered {
                    theme.TEXT
                } else {
                    theme.TEXT_DIM
                };
                let pill_border = if is_current || answered {
                    theme.ACCENT
                } else {
                    theme.INPUT_BORDER
                };
                header_meta = header_meta.child(
                    div()
                        .id(("ask-card-step", idx))
                        .px_2()
                        .py_0p5()
                        .rounded_full()
                        .cursor_pointer()
                        .bg(pill_bg)
                        .border_1()
                        .border_color(pill_border)
                        .text_size(crate::ui_scale::px(11.0))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(pill_fg)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if let Some(card) = this.ask_card.as_mut() {
                                card.sync_custom_texts(cx);
                                if card.select_page(idx) {
                                    cx.notify();
                                }
                            }
                        }))
                        .child(format!("{}", idx + 1)),
                );
            }
        }
        if queued_count > 0 {
            header_meta = header_meta.child(
                div()
                    .px_2()
                    .py_0p5()
                    .rounded_full()
                    .bg(theme.ACCENT_DIM)
                    .border_1()
                    .border_color(theme.ACCENT)
                    .text_size(crate::ui_scale::px(11.0))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.TEXT)
                    .child(format!("+{queued_count}")),
            );
        }

        let header = div()
            .flex()
            .items_center()
            .justify_between()
            .gap_2()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .min_w_0()
                    .flex_wrap()
                    .child(
                        div()
                            .text_size(crate::ui_scale::px(13.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme.TEXT)
                            .child(title),
                    )
                    .child(header_meta),
            )
            .child(
                div()
                    .id("ask-card-close")
                    .px_2p5()
                    .py_0p5()
                    .rounded_full()
                    .cursor_pointer()
                    .border_1()
                    .border_color(theme.INPUT_BORDER)
                    .bg(theme.TOOL_BG)
                    .hover(|s| s.border_color(theme.PANEL_BORDER_FOCUS))
                    .text_size(crate::ui_scale::px(11.0))
                    .text_color(theme.TEXT_DIM)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.cancel_active_ask_card(cx);
                    }))
                    .child(crate::tr("Close")),
            );

        // Question prompt line + select mode pill.
        let mode_label = if question.multi_select {
            crate::tr("Multi-select")
        } else {
            crate::tr("Single select")
        };
        let prompt_row = div()
            .flex()
            .items_start()
            .justify_between()
            .gap_2()
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_size(crate::ui_scale::px(14.0))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.TEXT)
                    .child(question.question.clone()),
            )
            .when(!question.options.is_empty(), |el| {
                el.child(
                    div()
                        .flex_none()
                        .px_2()
                        .py_0p5()
                        .rounded_full()
                        .bg(theme.TOOL_BG)
                        .text_size(crate::ui_scale::px(11.0))
                        .text_color(theme.TEXT_DIM)
                        .child(mode_label),
                )
            });

        // Options list (scrollable when tall).
        let options_list = if question.options.is_empty() {
            None
        } else {
            let mut list = div()
                .id(("ask-card-options", current_page))
                .max_h(px(260.0))
                .overflow_y_scroll()
                .flex()
                .flex_col()
                .gap_1p5();

            for (opt_idx, opt) in question.options.iter().enumerate() {
                let is_selected = selected.contains(&opt_idx);
                let opt_bg = if is_selected {
                    theme.ACCENT_DIM
                } else {
                    theme.INPUT_BG
                };
                let opt_border = if is_selected {
                    theme.ACCENT
                } else {
                    theme.INPUT_BORDER
                };
                let badge_bg = if is_selected {
                    theme.ACCENT
                } else {
                    theme.TOOL_BG
                };
                let badge_fg = if is_selected {
                    accent_fg
                } else {
                    theme.TEXT_DIM
                };
                let state_text = if is_selected {
                    crate::tr("Selected")
                } else {
                    ""
                };

                let mut text_col = div().flex_1().min_w_0().flex().flex_col().gap_0p5().child(
                    div()
                        .text_size(crate::ui_scale::px(13.0))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.TEXT)
                        .child(opt.label.clone()),
                );
                if !opt.description.trim().is_empty() {
                    text_col = text_col.child(
                        div()
                            .text_size(crate::ui_scale::px(12.0))
                            .text_color(theme.TEXT_DIM)
                            .child(opt.description.clone()),
                    );
                }

                let shortcut_label = if opt_idx < 9 {
                    format!("{}", opt_idx + 1)
                } else {
                    "·".to_string()
                };

                list = list.child(
                    div()
                        .id(("ask-card-option", current_page * 1000 + opt_idx))
                        .w_full()
                        .px_3()
                        .py_2()
                        .rounded(px(14.0))
                        .border_1()
                        .border_color(opt_border)
                        .bg(opt_bg)
                        .cursor_pointer()
                        .hover(|s| s.border_color(theme.ACCENT))
                        .flex()
                        .items_center()
                        .gap_2p5()
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if let Some(card) = this.ask_card.as_mut()
                                && card.current_page == current_page
                                && card.toggle_option(opt_idx)
                            {
                                cx.notify();
                            }
                        }))
                        .child(
                            div()
                                .flex_none()
                                .w(px(22.0))
                                .h(px(22.0))
                                .rounded_full()
                                .bg(badge_bg)
                                .flex()
                                .items_center()
                                .justify_center()
                                .text_size(crate::ui_scale::px(11.0))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(badge_fg)
                                .child(shortcut_label),
                        )
                        .child(text_col)
                        .when(!state_text.is_empty(), |el| {
                            el.child(
                                div()
                                    .flex_none()
                                    .px_2()
                                    .py_0p5()
                                    .rounded_full()
                                    .bg(theme.ACCENT)
                                    .text_size(crate::ui_scale::px(11.0))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(accent_fg)
                                    .child(state_text),
                            )
                        }),
                );
            }
            Some(list)
        };

        // Optional custom text input per page (with submission disabled so Enter
        // never clears the input or submits the chat composer).
        let custom_box = custom_input.map(|input| {
            let input_focused = input.read(cx).focus_handle(cx).is_focused(window);
            div()
                .w_full()
                .flex()
                .flex_col()
                .gap_1()
                .child(
                    div()
                        .text_size(crate::ui_scale::px(11.0))
                        .text_color(theme.TEXT_DIM)
                        .child(crate::tr("Custom response")),
                )
                .child(
                    div()
                        .w_full()
                        .px_2p5()
                        .py_0p5()
                        .rounded_full()
                        .bg(theme.INPUT_BG)
                        .border_1()
                        .border_color(if input_focused {
                            theme.PANEL_BORDER_FOCUS
                        } else {
                            theme.INPUT_BORDER
                        })
                        .child(input),
                )
        });

        // Bottom action bar: dynamic shortcut hint, Previous, Cancel, Next / Submit.
        let hint_text = match (question.options.is_empty(), is_last_page) {
            (false, false) => crate::tr("1-9 select · Enter next · Esc cancel"),
            (false, true) => crate::tr("1-9 select · Enter submit · Esc cancel"),
            (true, false) => crate::tr("Enter next · Esc cancel"),
            (true, true) => crate::tr("Enter submit · Esc cancel"),
        };
        let primary_label = if is_last_page {
            crate::tr("Submit")
        } else {
            crate::tr("Next")
        };

        let footer = div()
            .flex()
            .items_center()
            .justify_between()
            .gap_2()
            .flex_wrap()
            .pt_1()
            .child(
                div()
                    .text_size(crate::ui_scale::px(11.0))
                    .text_color(theme.TEXT_FAINT)
                    .child(hint_text),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .when(current_page > 0, |el| {
                        el.child(
                            div()
                                .id("ask-card-prev")
                                .px_3()
                                .py_1()
                                .rounded_full()
                                .cursor_pointer()
                                .border_1()
                                .border_color(theme.INPUT_BORDER)
                                .bg(theme.TOOL_BG)
                                .hover(|s| s.border_color(theme.PANEL_BORDER_FOCUS))
                                .text_size(crate::ui_scale::px(12.0))
                                .text_color(theme.TEXT)
                                .on_click(cx.listener(|this, _, _, cx| {
                                    if let Some(card) = this.ask_card.as_mut() {
                                        card.sync_custom_texts(cx);
                                        if card.prev_page() {
                                            cx.notify();
                                        }
                                    }
                                }))
                                .child(crate::tr("Previous")),
                        )
                    })
                    .child(
                        div()
                            .id("ask-card-cancel")
                            .px_3()
                            .py_1()
                            .rounded_full()
                            .cursor_pointer()
                            .border_1()
                            .border_color(theme.INPUT_BORDER)
                            .bg(theme.TOOL_BG)
                            .hover(|s| s.border_color(theme.PANEL_BORDER_FOCUS))
                            .text_size(crate::ui_scale::px(12.0))
                            .text_color(theme.TEXT_DIM)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.cancel_active_ask_card(cx);
                            }))
                            .child(crate::tr("Cancel")),
                    )
                    .child(
                        div()
                            .id("ask-card-primary")
                            .px_3p5()
                            .py_1()
                            .rounded_full()
                            .cursor_pointer()
                            .bg(theme.ACCENT)
                            .text_size(crate::ui_scale::px(12.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(accent_fg)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if is_last_page {
                                    this.submit_active_ask_card(cx);
                                } else if let Some(card) = this.ask_card.as_mut() {
                                    card.sync_custom_texts(cx);
                                    if card.next_page() {
                                        cx.notify();
                                    }
                                }
                            }))
                            .child(primary_label),
                    ),
            );

        root = root
            .child(header)
            .child(prompt_row)
            .children(options_list)
            .children(custom_box)
            .child(footer);

        Some(root.into_any_element())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use jcode_desktop_model::ask_bridge::AskOption;

    fn sample_request() -> AskUserRequest {
        AskUserRequest {
            title: "Plan confirmation".to_string(),
            timeout_seconds: 60,
            session_id: None,
            cwd: None,
            questions: vec![
                AskQuestion {
                    id: "q1".to_string(),
                    question: "Which architecture?".to_string(),
                    options: vec![
                        AskOption {
                            label: "Modular".to_string(),
                            description: "Split into focused crates".to_string(),
                        },
                        AskOption {
                            label: "Monolith".to_string(),
                            description: "Keep everything in one crate".to_string(),
                        },
                    ],
                    multi_select: false,
                    allow_custom: true,
                },
                AskQuestion {
                    id: "q2".to_string(),
                    question: "Which checks to run?".to_string(),
                    options: vec![
                        AskOption {
                            label: "Unit tests".to_string(),
                            description: String::new(),
                        },
                        AskOption {
                            label: "i18n check".to_string(),
                            description: String::new(),
                        },
                        AskOption {
                            label: "Clippy".to_string(),
                            description: String::new(),
                        },
                    ],
                    multi_select: true,
                    allow_custom: true,
                },
            ],
        }
    }

    fn make_active(request_id: u64, title: &str) -> ActiveAskRequest {
        ActiveAskRequest {
            request_id,
            request: AskUserRequest {
                title: title.to_string(),
                questions: vec![AskQuestion {
                    id: format!("q-{request_id}"),
                    question: "ok?".to_string(),
                    options: Vec::new(),
                    multi_select: false,
                    allow_custom: true,
                }],
                timeout_seconds: 60,
                session_id: None,
                cwd: None,
            },
            reply: None,
        }
    }

    #[test]
    fn multipage_selection_and_custom_text_stay_isolated_and_submit_complete_json() {
        let mut card = AskCardState::new(1, sample_request(), 0, None, None, None);
        assert!(card.toggle_option(1));
        card.set_custom_text(0, "  prefer small diff  ".to_string());

        assert!(card.next_page());
        assert_eq!(card.current_page, 1);
        assert!(card.toggle_option(2));
        assert!(card.toggle_option(0));
        card.set_custom_text(1, "run offline".to_string());

        // Switching back preserves page 0 and page 1 independently.
        assert!(card.prev_page());
        assert_eq!(card.current_page, 0);
        assert_eq!(card.pages[0].selected, BTreeSet::from([1]));
        assert_eq!(card.pages[1].selected, BTreeSet::from([0, 2]));
        assert_eq!(card.pages[0].custom_text, "  prefer small diff  ");
        assert_eq!(card.pages[1].custom_text, "run offline");

        let result = card.build_submitted_result();
        assert_eq!(result.status, AskStatus::Submitted);
        assert_eq!(result.meta, json!({ "source": "oiio-native" }));
        assert_eq!(result.answers.len(), 2);
        assert_eq!(result.answers[0].id, "q1");
        assert_eq!(result.answers[0].selected, vec!["Monolith"]);
        assert_eq!(result.answers[0].custom_text, "prefer small diff");
        // Multi-select labels follow the declared option order.
        assert_eq!(result.answers[1].id, "q2");
        assert_eq!(result.answers[1].selected, vec!["Unit tests", "Clippy"]);
        assert_eq!(result.answers[1].custom_text, "run offline");
    }

    #[test]
    fn enter_advances_non_last_page_submits_last_and_ignores_held_repeat() {
        let mut card = AskCardState::new(2, sample_request(), 0, None, None, None);
        assert_eq!(card.handle_enter(true), EnterAction::IgnoredHeld);
        assert_eq!(card.current_page, 0);

        assert_eq!(card.handle_enter(false), EnterAction::AdvancedPage);
        assert_eq!(card.current_page, 1);

        assert_eq!(card.handle_enter(true), EnterAction::IgnoredHeld);
        assert_eq!(card.current_page, 1);

        assert_eq!(card.handle_enter(false), EnterAction::Submit);
    }

    #[test]
    fn cancel_builds_cancelled_status() {
        let result = AskCardState::build_cancelled_result();
        assert_eq!(result.status, AskStatus::Cancelled);
        assert!(result.answers.is_empty());
        assert_eq!(result.meta, json!({ "source": "oiio-native" }));
    }

    #[test]
    fn fifo_queue_and_bridge_cancellation_advance_and_remove_precisely() {
        let mut queue = AskQueue::default();
        assert!(queue.enqueue(make_active(10, "first")));
        assert!(!queue.enqueue(make_active(11, "second")));
        assert!(!queue.enqueue(make_active(12, "third")));
        assert_eq!(queue.pending_len(), 2);

        // Removing a queued item leaves active untouched.
        assert_eq!(queue.cancel_by_id(11), CancelOutcome::QueuedRemoved);
        assert_eq!(queue.active.as_ref().unwrap().request_id, 10);
        assert_eq!(queue.pending_len(), 1);
        assert_eq!(queue.pending[0].request_id, 12);

        // Cancelling the active item promotes the next FIFO item.
        assert_eq!(
            queue.cancel_by_id(10),
            CancelOutcome::ActiveRemoved {
                next_activated: true
            }
        );
        assert_eq!(queue.active.as_ref().unwrap().request_id, 12);
        assert_eq!(queue.pending_len(), 0);

        // Finishing the last active item clears the queue.
        assert!(!queue.finish_active_and_advance(12));
        assert!(queue.active.is_none());
        assert_eq!(queue.cancel_by_id(999), CancelOutcome::NotFound);
    }

    #[test]
    fn accent_foreground_color_adapts_by_relative_luminance() {
        // Glass accent (#f2f2f2) is bright -> dark ink text.
        assert_eq!(accent_foreground_color(gpui::rgb(0xf2f2f2)), gpui::rgb(0x111827));
        // Paper accent (#245fa5) is dark -> pure white text.
        assert_eq!(accent_foreground_color(gpui::rgb(0x245fa5)), gpui::rgb(0xffffff));
    }

    #[gpui::test]
    fn sync_custom_texts_reads_latest_prompt_input_content_before_submit(
        cx: &mut gpui::TestAppContext,
    ) {
        let input = cx.new(|icx| {
            let mut input = PromptInput::new(icx, "note", |_, _, _, _| {})
                .without_command_completion()
                .without_chrome();
            input.set_submission_enabled(false, icx);
            input.set_content("updated via set_content".to_string(), icx);
            input
        });
        let mut card = AskCardState::new(3, sample_request(), 0, None, None, None);
        card.pages[0].custom_text = "stale".to_string();
        card.pages[0].custom_input = Some(input.clone());

        cx.update(|app| {
            assert!(!card.has_answer_on(1));
            card.sync_custom_texts(app);
        });
        assert_eq!(card.pages[0].custom_text, "updated via set_content");
        let answers = card.build_answers();
        assert_eq!(answers[0].custom_text, "updated via set_content");

        // Clearing via set_content (which does not fire on_change) must sync to empty.
        input.update(cx, |inp, icx| inp.set_content(String::new(), icx));
        cx.update(|app| {
            card.sync_custom_texts(app);
        });
        assert!(!card.has_answer_on(0));
        assert_eq!(card.build_answers()[0].custom_text, "");
    }
}
