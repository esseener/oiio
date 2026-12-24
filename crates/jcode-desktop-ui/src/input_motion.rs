//! Composer motion: a typewriter placeholder that shows two example prompts and
//! a caret that glides between positions and breathes instead of blinking.
//!
//! Both are time functions evaluated at paint, driven by one bounded ticker.
//! Motion settles after inactivity (a solid caret and a fully typed example)
//! so an idle window returns to zero draws, and reduced motion disables it.
use std::time::{Duration, Instant};

use gpui::{Pixels, Point, point, px};

/// Generic example prompts. Shown when there is no personalized work to
/// suggest (see `crate::example_prompts`), so they must fit any project.
pub(super) const FALLBACK_PROMPTS: &[&str] = &[
    "Find bugs in this repo",
    "Explain how this codebase is structured",
    "Write tests for the most fragile code",
    "Fix the failing tests",
    "Review my uncommitted changes",
    "Refactor the messiest file here",
    "Document the public API",
    "Speed up the slowest part of this app",
    "Find dead code and remove it",
    "Make the error messages clearer",
    "Summarize what changed this week",
    "Commit and push my changes",
];

const TYPE_PER_CHAR: Duration = Duration::from_millis(42);
const HOLD: Duration = Duration::from_millis(2300);
const DELETE_PER_CHAR: Duration = Duration::from_millis(16);
const GAP: Duration = Duration::from_millis(420);
/// Reduced motion swaps to the second prompt after this long.
const STILL_ROTATE: Duration = Duration::from_secs(5);
/// How many catalog prompts one idle composer shows before settling.
const SHOWN_PROMPTS: usize = 2;

/// Caret stays fully solid this long after it moves, so typing never flickers.
const CARET_SOLID: Duration = Duration::from_millis(550);
const CARET_PERIOD: f32 = 1.25;
/// Breathing stops (solid caret) after this long without input.
pub(super) const CARET_ACTIVE: Duration = Duration::from_secs(20);
/// Short enough that the caret never trails the character just typed.
const GLIDE: Duration = Duration::from_millis(55);

/// Tick interval while any motion is live. Matches the orb and tab ring
/// period so all decorative ticks share one frame on the animation grid.
pub(super) const TICK: Duration = Duration::from_nanos(33_333_334);

/// Frame cadence while the caret itself is gliding. The shared 33ms grid is
/// too coarse for a spring that settles in a few hundred milliseconds, so a
/// live glide ticks the single `Input` entity at display rate (~60fps) and
/// stops the moment it converges. This is strictly positive, so the ticker
/// can never busy-loop, and it is cleared as soon as `animating` ends.
pub(super) const GLIDE_TICK: Duration = Duration::from_millis(16);

/// The prompts one idle composer shows: personalized ones first, then the
/// generic fallback catalog for any remaining slot. `seed` rotates both.
pub(super) fn pick_prompts<S: AsRef<str>>(personal: &[S], seed: usize) -> [&str; SHOWN_PROMPTS] {
    std::array::from_fn(|step| {
        if step < personal.len() {
            personal[(seed + step) % personal.len()].as_ref()
        } else {
            crate::tr(FALLBACK_PROMPTS[(seed + step) % FALLBACK_PROMPTS.len()])
        }
    })
}

/// The first prompt is typed, held and deleted, then the second is typed
/// and stays. Returns the visible prefix, the prompt it belongs to, and
/// whether the placeholder is still animating.
pub(super) fn placeholder_at<'a>(
    elapsed: Duration,
    prompts: [&'a str; SHOWN_PROMPTS],
    reduce_motion: bool,
) -> (&'a str, &'a str, bool) {
    let pick = |step: usize| prompts[step];
    let last = pick(SHOWN_PROMPTS - 1);
    if reduce_motion {
        return if elapsed < STILL_ROTATE {
            (pick(0), pick(0), true)
        } else {
            (last, last, false)
        };
    }
    let mut t = elapsed;
    for step in 0..SHOWN_PROMPTS {
        let prompt = pick(step);
        let chars = prompt.chars().count() as u32;
        let typing = TYPE_PER_CHAR * chars;
        let final_prompt = step + 1 == SHOWN_PROMPTS;
        if final_prompt && t >= typing {
            return (prompt, prompt, false);
        }
        let total = typing + HOLD + DELETE_PER_CHAR * chars + GAP;
        if !final_prompt && t >= total {
            t -= total;
            continue;
        }
        let shown = if t < typing {
            (t.as_millis() / TYPE_PER_CHAR.as_millis()) as usize + 1
        } else if t < typing + HOLD {
            chars as usize
        } else if t < total - GAP {
            let gone = ((t - typing - HOLD).as_millis() / DELETE_PER_CHAR.as_millis()) as usize;
            (chars as usize).saturating_sub(gone + 1)
        } else {
            0
        };
        let end = prompt
            .char_indices()
            .nth(shown)
            .map_or(prompt.len(), |(byte, _)| byte);
        return (&prompt[..end], prompt, true);
    }
    (last, last, false)
}

/// Caret opacity at `since` the caret last moved, and how long until it next
/// changes. Smooth breathing, not an on/off blink, and fully solid while the
/// user is actively typing. The solid phase reports its remaining length
/// rather than asking for frames, because every composer frame re-renders the
/// whole chat panel and those redundant frames compete with keystrokes.
pub(super) fn caret_alpha(since: Duration, reduce_motion: bool) -> (f32, Option<Duration>) {
    if reduce_motion || since >= CARET_ACTIVE {
        return (1.0, None);
    }
    if since < CARET_SOLID {
        return (1.0, Some(CARET_SOLID - since));
    }
    let phase = (since - CARET_SOLID).as_secs_f32() / CARET_PERIOD;
    let wave = 0.5 + 0.5 * (phase * std::f32::consts::TAU).cos();
    // Ease toward the extremes so the caret lingers visible, then dips.
    let eased = wave * wave * (3. - 2. * wave);
    (0.18 + 0.82 * eased, Some(Duration::ZERO))
}

/// Caret glide from its previous position to the new one.
/// Retained only for the legacy glide regression test; production uses
/// `CaretMotion` exclusively.
#[cfg(test)]
#[derive(Clone, Copy, Debug)]
pub(super) struct Glide {
    from: Point<Pixels>,
    to: Point<Pixels>,
    start: Instant,
}

#[cfg(test)]
impl Glide {
    pub(super) fn new(at: Point<Pixels>, now: Instant) -> Self {
        Self {
            from: at,
            to: at,
            start: now - GLIDE,
        }
    }

    /// Retarget toward `to`, starting from wherever the caret is drawn now.
    /// Large jumps (new line, click far away) snap rather than streak.
    pub(super) fn retarget(
        &mut self,
        to: Point<Pixels>,
        line_height: Pixels,
        now: Instant,
        reduce_motion: bool,
    ) {
        if to == self.to {
            return;
        }
        let current = self.position(now).0;
        let far =
            (to.y - current.y).abs() > line_height * 0.5 || (to.x - current.x).abs() > crate::ui_scale::px(240.);
        self.from = if reduce_motion || far { to } else { current };
        self.to = to;
        self.start = now;
    }

    /// Jump straight to `to`. Typing uses this so the caret never trails the
    /// character just inserted.
    pub(super) fn snap(&mut self, to: Point<Pixels>, now: Instant) {
        *self = Self::new(to, now);
    }

    pub(super) fn position(&self, now: Instant) -> (Point<Pixels>, bool) {
        let t = (now.saturating_duration_since(self.start).as_secs_f32() / GLIDE.as_secs_f32())
            .clamp(0., 1.);
        if t >= 1. {
            return (self.to, false);
        }
        // Quartic ease-out: most of the travel lands in the first frame or two.
        let eased = 1. - (1. - t).powi(4);
        (
            point(
                self.from.x + (self.to.x - self.from.x) * eased,
                self.from.y + (self.to.y - self.from.y) * eased,
            ),
            true,
        )
    }
}

/// One painted caret frame: primary position/size plus optional liquid
/// trail ghosts `(dx, dy, alpha)` and ambient glow data, in raw pixels.
#[derive(Clone, Copy, Debug)]
#[allow(dead_code)]
pub(super) struct CaretVisualFrame {
    pub position: Point<Pixels>,
    /// Primary caret width in px (2 when settled).
    pub width: f32,
    /// How far the primary pill extends backward from `position` in x.
    pub stretch_back: f32,
    pub trails: [(f32, f32, f32); 2],
    pub glow_alpha: f32,
    pub glow_spread: f32,
    pub animating: bool,
    pub speed: f32,
}

/// Spring/glide caret state. Classic reproduces the original 55ms glide
/// with edit snapping; SoftGlide uses a longer quartic glide; the other
/// presets integrate a critically damped spring (no overshoot) and keep
/// velocity so stretch/trail/glow can be derived from instantaneous speed.
#[derive(Clone, Copy, Debug)]
pub(super) struct CaretMotion {
    pos_x: f32,
    pos_y: f32,
    vel_x: f32,
    vel_y: f32,
    target_x: f32,
    target_y: f32,
    from_x: f32,
    from_y: f32,
    start: Instant,
    last: Instant,
    born: Instant,
    glide_duration: Duration,
    animating: bool,
}

impl CaretMotion {
    pub(super) fn new(at: Point<Pixels>, now: Instant) -> Self {
        let finite = |value: Pixels| {
            let value = f32::from(value);
            if value.is_finite() { value } else { 0.0 }
        };
        let (x, y) = (finite(at.x), finite(at.y));
        Self {
            pos_x: x,
            pos_y: y,
            vel_x: 0.0,
            vel_y: 0.0,
            target_x: x,
            target_y: y,
            from_x: x,
            from_y: y,
            start: now - GLIDE,
            last: now,
            born: now,
            glide_duration: GLIDE,
            animating: false,
        }
    }

    pub(super) fn snap(&mut self, to: Point<Pixels>, now: Instant) {
        *self = Self {
            born: self.born,
            ..Self::new(to, now)
        };
    }

    fn distance_to_target(&self) -> f32 {
        ((self.target_x - self.pos_x).powi(2) + (self.target_y - self.pos_y).powi(2)).sqrt()
    }

    fn speed(&self) -> f32 {
        (self.vel_x.powi(2) + self.vel_y.powi(2)).sqrt()
    }

    fn settle_if_converged(&mut self) {
        if self.distance_to_target() < 0.15 && self.speed() < 2.0 {
            self.pos_x = self.target_x;
            self.pos_y = self.target_y;
            self.vel_x = 0.0;
            self.vel_y = 0.0;
            self.animating = false;
        }
    }

    /// A non-finite coordinate (from a bad layout point or a poisoned
    /// integration step) must never reach paint or freeze the caret at
    /// NaN forever. Reset to the last finite target, zero the velocity,
    /// and stop animating so the ticker can go idle.
    fn sanitize(&mut self) {
        let finite_or = |value: f32, fallback: f32| {
            if value.is_finite() { value } else { fallback }
        };
        let tx = finite_or(self.target_x, 0.0);
        let ty = finite_or(self.target_y, 0.0);
        let pos_bad = !self.pos_x.is_finite() || !self.pos_y.is_finite();
        let vel_bad = !self.vel_x.is_finite() || !self.vel_y.is_finite();
        self.target_x = tx;
        self.target_y = ty;
        self.pos_x = finite_or(self.pos_x, tx);
        self.pos_y = finite_or(self.pos_y, ty);
        self.from_x = finite_or(self.from_x, self.pos_x);
        self.from_y = finite_or(self.from_y, self.pos_y);
        if vel_bad {
            self.vel_x = 0.0;
            self.vel_y = 0.0;
        }
        if pos_bad || vel_bad {
            self.pos_x = tx;
            self.pos_y = ty;
            self.vel_x = 0.0;
            self.vel_y = 0.0;
            self.animating = false;
        }
    }

    fn advance(
        &mut self,
        now: Instant,
        settings: crate::config::CaretMotionSettings,
        reduced: bool,
    ) {
        self.sanitize();
        let dt = now.saturating_duration_since(self.last).as_secs_f32();
        if dt <= 0.0 {
            return;
        }
        // Cap high (250ms) with the stable 8ms substep below: after a
        // brief OS hiccup or frame skip the spring catches up in one
        // frame instead of trailing behind for several frames.
        let dt = dt.min(0.25);
        self.last = now;
        if !self.animating {
            return;
        }
        let prev_x = self.pos_x;
        let prev_y = self.pos_y;
        if settings.style.uses_spring() && !reduced {
            let omega = 12.0 + 16.0 * settings.smoothness.clamp(0.0, 1.0);
            let steps = ((dt / 0.008).ceil() as u32).max(1);
            let h = dt / steps as f32;
            for _ in 0..steps {
                let ax = -omega * omega * (self.pos_x - self.target_x) - 2.0 * omega * self.vel_x;
                let ay = -omega * omega * (self.pos_y - self.target_y) - 2.0 * omega * self.vel_y;
                self.vel_x += ax * h;
                self.vel_y += ay * h;
                self.pos_x += self.vel_x * h;
                self.pos_y += self.vel_y * h;
            }
        } else {
            let duration = self.glide_duration.as_secs_f32().max(0.001);
            let t = (now.saturating_duration_since(self.start).as_secs_f32() / duration)
                .clamp(0.0, 1.0);
            if t >= 1.0 {
                self.pos_x = self.target_x;
                self.pos_y = self.target_y;
                self.vel_x = 0.0;
                self.vel_y = 0.0;
                self.animating = false;
                return;
            }
            let eased = 1.0 - (1.0 - t).powi(4);
            self.pos_x = self.from_x + (self.target_x - self.from_x) * eased;
            self.pos_y = self.from_y + (self.target_y - self.from_y) * eased;
            self.vel_x = (self.pos_x - prev_x) / dt;
            self.vel_y = (self.pos_y - prev_y) / dt;
        }
        self.sanitize();
        self.settle_if_converged();
    }

    pub(super) fn retarget(
        &mut self,
        to: Point<Pixels>,
        line_height: Pixels,
        now: Instant,
        settings: crate::config::CaretMotionSettings,
        reduced: bool,
    ) {
        let tx = f32::from(to.x);
        let ty = f32::from(to.y);
        self.sanitize();
        if !tx.is_finite() || !ty.is_finite() {
            // Ignore a poisoned target; keep gliding to the last good one.
            return;
        }
        if reduced {
            self.snap(to, now);
            return;
        }
        self.advance(now, settings, reduced);
        if tx == self.target_x && ty == self.target_y {
            return;
        }
        let lh = f32::from(line_height);
        let dx = tx - self.pos_x;
        let dy = ty - self.pos_y;
        match settings.style {
            crate::config::CaretStyle::Classic => {
                let far = dy.abs() > lh * 0.5 || dx.abs() > f32::from(crate::ui_scale::px(240.0));
                if far {
                    self.snap(to, now);
                    return;
                }
                self.glide_duration = GLIDE;
            }
            crate::config::CaretStyle::SoftGlide => {
                self.glide_duration = Duration::from_millis(
                    (80.0 + 80.0 * settings.smoothness.clamp(0.0, 1.0)) as u64,
                );
            }
            _ => {
                if dy.abs() > lh * 2.5 || dx.abs() > 480.0 {
                    // Huge teleport: shorten the travel instead of flying
                    // across the whole composer.
                    let len = (dx * dx + dy * dy).sqrt().max(0.001);
                    let clamped = 240.0_f32.min(len);
                    self.pos_x = tx - dx / len * clamped;
                    self.pos_y = ty - dy / len * clamped;
                    self.vel_x *= 0.25;
                    self.vel_y *= 0.25;
                }
            }
        }
        self.from_x = self.pos_x;
        self.from_y = self.pos_y;
        self.target_x = tx;
        self.target_y = ty;
        self.start = now;
        self.last = now;
        self.animating = self.distance_to_target() > 0.001;
        if settings.style.uses_spring() && self.animating {
            // First-frame kick: the edit frame itself used to freeze the
            // caret at its old spot (retarget set `last = now`, then the
            // same-frame `frame(now)` hit dt == 0), so typing/deleting
            // felt a frame late. Advance one 8ms spring substep toward the
            // new target and rewind the clock, so this frame already shows
            // the caret starting to glide -- a few pixels, never a snap to
            // the target, and the 16ms glide cadence is unchanged.
            self.advance(now + Duration::from_millis(8), settings, reduced);
            self.last = now;
        }
        if !settings.style.uses_spring() {
            self.vel_x = 0.0;
            self.vel_y = 0.0;
        }
    }

    pub(super) fn frame(
        &mut self,
        now: Instant,
        settings: crate::config::CaretMotionSettings,
        reduced: bool,
    ) -> CaretVisualFrame {
        self.sanitize();
        if reduced {
            self.pos_x = self.target_x;
            self.pos_y = self.target_y;
            self.vel_x = 0.0;
            self.vel_y = 0.0;
            self.animating = false;
            self.last = now;
            return CaretVisualFrame {
                position: point(px(self.pos_x), px(self.pos_y)),
                width: 2.0,
                stretch_back: 0.0,
                trails: [(0.0, 0.0, 0.0); 2],
                glow_alpha: 0.0,
                glow_spread: 0.0,
                animating: false,
                speed: 0.0,
            };
        }
        self.advance(now, settings, reduced);
        let speed = self.speed();
        let classic = settings.style == crate::config::CaretStyle::Classic;
        let trail_strength = if classic { 0.0 } else { settings.trail_strength };
        let speed_factor = (speed / 700.0).clamp(0.0, 1.0);
        let width = 2.0 + 8.0 * trail_strength * speed_factor;
        let (dir_x, dir_y) = if speed > 1.0 {
            (self.vel_x / speed, self.vel_y / speed)
        } else {
            (1.0, 0.0)
        };
        let trail_dist = 5.0 + 9.0 * speed_factor;
        let trails = if trail_strength > 0.0 && speed > 1.0 {
            [
                (-dir_x * trail_dist, -dir_y * trail_dist, 0.38 * trail_strength * speed_factor),
                (-dir_x * trail_dist * 1.9, -dir_y * trail_dist * 1.9, 0.18 * trail_strength * speed_factor),
            ]
        } else {
            [(0.0, 0.0, 0.0); 2]
        };
        let glow_strength = if classic { 0.0 } else { settings.glow_strength };
        let (glow_alpha, glow_spread) = if glow_strength > 0.0 {
            let phase = now.saturating_duration_since(self.born).as_secs_f32() / 1.6;
            let wave = 0.5 + 0.5 * (phase * std::f32::consts::TAU).cos();
            let lift = if self.animating { 0.10 } else { 0.0 };
            (
                glow_strength * (0.18 + 0.22 * wave + lift),
                3.0 + 7.0 * glow_strength,
            )
        } else {
            (0.0, 0.0)
        };
        CaretVisualFrame {
            position: point(px(self.pos_x), px(self.pos_y)),
            width,
            stretch_back: if self.vel_x > 0.0 { (width - 2.0).max(0.0) } else { 0.0 },
            trails,
            glow_alpha,
            glow_spread,
            animating: self.animating,
            speed,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::px;

    const NONE: &[&str] = &[];

    #[test]
    fn placeholder_types_holds_deletes_and_advances() {
        let prompts = pick_prompts(NONE, 0);
        let first = FALLBACK_PROMPTS[0];
        let (start, full, live) = placeholder_at(Duration::ZERO, prompts, false);
        assert!(live);
        assert_eq!((start, full), (&first[..1], first));
        let typed = TYPE_PER_CHAR * first.chars().count() as u32;
        assert_eq!(placeholder_at(typed + HOLD / 2, prompts, false).0, first);
        let deleted = typed + HOLD + DELETE_PER_CHAR * first.chars().count() as u32;
        assert_eq!(placeholder_at(deleted + GAP / 2, prompts, false).0, "");
        let (second, full, _) = placeholder_at(deleted + GAP + TYPE_PER_CHAR * 3, prompts, false);
        assert_eq!(full, FALLBACK_PROMPTS[1]);
        assert!(full.starts_with(second) && second.chars().count() == 4);
    }

    #[test]
    fn placeholder_settles_on_the_second_prompt_and_stops_ticking() {
        let prompts = pick_prompts(NONE, 3);
        let first = FALLBACK_PROMPTS[3].chars().count() as u32;
        let second = FALLBACK_PROMPTS[4].chars().count() as u32;
        let settled =
            TYPE_PER_CHAR * first + HOLD + DELETE_PER_CHAR * first + GAP + TYPE_PER_CHAR * second;
        let done = (FALLBACK_PROMPTS[4], FALLBACK_PROMPTS[4], false);
        assert_eq!(placeholder_at(settled, prompts, false), done);
        assert_eq!(
            placeholder_at(settled * 10, prompts, false),
            done,
            "never rotates to a third prompt"
        );
        let prompts = pick_prompts(NONE, 0);
        assert_eq!(
            placeholder_at(Duration::from_secs(1), prompts, true),
            (FALLBACK_PROMPTS[0], FALLBACK_PROMPTS[0], true)
        );
        assert_eq!(
            placeholder_at(Duration::from_secs(6), prompts, true),
            (FALLBACK_PROMPTS[1], FALLBACK_PROMPTS[1], false)
        );
    }

    #[test]
    fn personalized_prompts_lead_and_fallbacks_fill_the_rest() {
        let one = ["Finish the login flow"];
        assert_eq!(
            pick_prompts(&one, 5),
            ["Finish the login flow", FALLBACK_PROMPTS[6]]
        );
        let two = ["Alpha task", "Beta task"];
        assert_eq!(pick_prompts(&two, 0), ["Alpha task", "Beta task"]);
        assert_eq!(pick_prompts(&two, 1), ["Beta task", "Alpha task"]);
    }

    #[test]
    fn fallback_prompts_are_single_line_and_short() {
        for prompt in FALLBACK_PROMPTS {
            assert!(!prompt.contains('\n'));
            assert!(prompt.chars().count() <= 48, "{prompt}");
        }
    }

    #[test]
    fn caret_breathes_smoothly_then_settles_solid() {
        assert_eq!(
            caret_alpha(Duration::from_millis(100), false),
            (1.0, Some(CARET_SOLID - Duration::from_millis(100))),
            "the solid phase sleeps until breathing starts instead of ticking"
        );
        assert_eq!(
            caret_alpha(CARET_SOLID + Duration::from_millis(1), false).1,
            Some(Duration::ZERO)
        );
        let dim = caret_alpha(
            CARET_SOLID + Duration::from_secs_f32(CARET_PERIOD / 2.),
            false,
        )
        .0;
        assert!(dim < 0.25, "caret dips at mid-period: {dim}");
        // Continuous: neighbouring samples never jump like a hard blink.
        let mut last = 1.0;
        for ms in (550..3000).step_by(33) {
            let alpha = caret_alpha(Duration::from_millis(ms), false).0;
            assert!((alpha - last).abs() < 0.2, "jump at {ms}ms");
            last = alpha;
        }
        assert_eq!(caret_alpha(CARET_ACTIVE, false), (1.0, None));
        assert_eq!(caret_alpha(Duration::from_secs(2), true), (1.0, None));
    }

    #[test]
    fn caret_glides_short_moves_and_snaps_line_changes() {
        let now = Instant::now();
        let mut glide = Glide::new(point(px(0.), px(0.)), now);
        glide.retarget(point(px(20.), px(0.)), px(18.), now, false);
        let (mid, live) = glide.position(now + GLIDE / 2);
        assert!(live && mid.x > px(0.) && mid.x < px(20.));
        assert_eq!(glide.position(now + GLIDE).0, point(px(20.), px(0.)));
        glide.retarget(point(px(4.), px(36.)), px(18.), now + GLIDE, false);
        assert_eq!(glide.position(now + GLIDE).0, point(px(4.), px(36.)));
        glide.retarget(point(px(40.), px(36.)), px(18.), now + GLIDE, false);
        glide.snap(point(px(48.), px(36.)), now + GLIDE);
        assert_eq!(
            glide.position(now + GLIDE),
            (point(px(48.), px(36.)), false)
        );
    }

    fn caret_settings(style: crate::config::CaretStyle) -> crate::config::CaretMotionSettings {
        let params = style.default_params();
        crate::config::CaretMotionSettings {
            style,
            smoothness: params.smoothness,
            trail_strength: params.trail_strength,
            glow_strength: params.glow_strength,
            reduce_motion: false,
        }
    }

    #[test]
    fn classic_motion_reproduces_edit_snap_and_55ms_glide() {
        let now = Instant::now();
        let settings = caret_settings(crate::config::CaretStyle::Classic);
        let mut motion = CaretMotion::new(point(px(0.), px(0.)), now);
        motion.snap(point(px(20.), px(0.)), now);
        assert_eq!(motion.frame(now, settings, false).position, point(px(20.), px(0.)));
        motion.retarget(point(px(40.), px(0.)), px(18.), now, settings, false);
        let mid = motion.frame(now + GLIDE / 2, settings, false);
        assert!(mid.animating && f32::from(mid.position.x) > 20.0 && f32::from(mid.position.x) < 40.0);
        assert_eq!(mid.width, 2.0);
        assert_eq!(mid.trails[0].2, 0.0);
        let done = motion.frame(now + GLIDE, settings, false);
        assert!(!done.animating && done.position == point(px(40.), px(0.)));
        motion.retarget(point(px(40.), px(36.)), px(18.), now + GLIDE, settings, false);
        let snapped = motion.frame(now + GLIDE, settings, false);
        assert!(!snapped.animating && snapped.position == point(px(40.), px(36.)));
    }

    #[test]
    fn spring_liquid_typing_glides_with_trail_and_settles_cleanly() {
        let now = Instant::now();
        let settings = caret_settings(crate::config::CaretStyle::SpringLiquid);
        let mut motion = CaretMotion::new(point(px(0.), px(0.)), now);
        motion.retarget(point(px(24.), px(0.)), px(18.), now, settings, false);
        let mut saw_trail = false;
        let mut saw_stretch = false;
        let mut frame = motion.frame(now, settings, false);
        // Not a snap (the old dt == 0 freeze at 0 is also gone): the first
        // frame already starts gliding toward the target.
        let first_x = f32::from(frame.position.x);
        assert!(
            first_x > 0.0 && first_x < 24.0,
            "first frame must start gliding without snapping: {first_x}"
        );
        for step in 1..=120 {
            let t = now + Duration::from_millis(step * 16);
            frame = motion.frame(t, settings, false);
            let x = f32::from(frame.position.x);
            assert!(x <= 25.0, "spring must not overshoot wildly: {x}");
            if frame.trails[0].2 > 0.0 { saw_trail = true; }
            if frame.width > 2.05 { saw_stretch = true; }
            if !frame.animating { break; }
        }
        assert!(saw_trail, "liquid trail expected during motion");
        assert!(saw_stretch, "liquid stretch expected during motion");
        assert!(!frame.animating, "must settle so animation frames stop");
        assert_eq!(frame.position, point(px(24.), px(0.)));
        assert_eq!(frame.width, 2.0);
        assert_eq!(frame.trails[0].2, 0.0);
    }

    #[test]
    fn spring_liquid_first_frame_moves_on_typing_and_deleting() {
        let now = Instant::now();
        let settings = caret_settings(crate::config::CaretStyle::SpringLiquid);
        let mut motion = CaretMotion::new(point(px(0.), px(0.)), now);
        // Typing: the edit frame itself must already move toward the target.
        motion.retarget(point(px(24.), px(0.)), px(18.), now, settings, false);
        let typed = f32::from(motion.frame(now, settings, false).position.x);
        assert!(typed > 0.0 && typed < 24.0, "typing first frame: {typed}");
        // Rapid retype in the same instant keeps advancing, still no snap.
        motion.retarget(point(px(36.), px(0.)), px(18.), now, settings, false);
        let retyped = f32::from(motion.frame(now, settings, false).position.x);
        assert!(retyped > typed && retyped < 36.0, "retype first frame: {retyped}");
        // Settle at the typed position, then delete backwards: the delete
        // frame itself must already move left toward the new target.
        let mut frame = motion.frame(now, settings, false);
        for step in 1..=120 {
            frame = motion.frame(now + Duration::from_millis(step * 16), settings, false);
            if !frame.animating { break; }
        }
        assert_eq!(frame.position, point(px(36.), px(0.)));
        motion.retarget(point(px(12.), px(0.)), px(18.), now, settings, false);
        let deleted = f32::from(motion.frame(now, settings, false).position.x);
        assert!(deleted < 36.0 && deleted > 12.0, "delete first frame: {deleted}");
        for step in 1..=120 {
            frame = motion.frame(now + Duration::from_millis(step * 16), settings, false);
            let x = f32::from(frame.position.x);
            assert!(x >= 11.0, "delete glide overshot wildly: {x}");
            if !frame.animating { break; }
        }
        assert!(!frame.animating);
        assert_eq!(frame.position, point(px(12.), px(0.)));
    }

    #[test]
    fn classic_retarget_has_no_first_frame_kick() {
        let now = Instant::now();
        let settings = caret_settings(crate::config::CaretStyle::Classic);
        let mut motion = CaretMotion::new(point(px(0.), px(0.)), now);
        motion.retarget(point(px(40.), px(0.)), px(18.), now, settings, false);
        assert_eq!(
            motion.frame(now, settings, false).position,
            point(px(0.), px(0.)),
            "classic glide timing must be unchanged"
        );
    }

    #[test]
    fn glow_styles_produce_glow_layers() {
        let now = Instant::now();
        for style in [crate::config::CaretStyle::Glow, crate::config::CaretStyle::SpringGlow] {
            let settings = caret_settings(style);
            let mut motion = CaretMotion::new(point(px(0.), px(0.)), now);
            let frame = motion.frame(now + Duration::from_millis(100), settings, false);
            assert!(frame.glow_alpha > 0.0, "{style:?} glow_alpha");
            assert!(frame.glow_spread > 0.0, "{style:?} glow_spread");
        }
        let classic = caret_settings(crate::config::CaretStyle::Classic);
        let mut motion = CaretMotion::new(point(px(0.), px(0.)), now);
        assert_eq!(motion.frame(now, classic, false).glow_alpha, 0.0);
    }

    #[test]
    fn reduce_motion_snaps_without_trail_or_glow() {
        let now = Instant::now();
        let mut settings = caret_settings(crate::config::CaretStyle::SpringGlow);
        settings.trail_strength = 0.8;
        let mut motion = CaretMotion::new(point(px(0.), px(0.)), now);
        motion.retarget(point(px(60.), px(18.)), px(18.), now, settings, true);
        let frame = motion.frame(now, settings, true);
        assert_eq!(frame.position, point(px(60.), px(18.)));
        assert!(!frame.animating);
        assert_eq!(frame.width, 2.0);
        assert_eq!(frame.trails[0].2, 0.0);
        assert_eq!(frame.glow_alpha, 0.0);
    }

    #[test]
    fn spring_liquid_huge_teleport_shortens_travel() {
        let now = Instant::now();
        let settings = caret_settings(crate::config::CaretStyle::SpringLiquid);
        let mut motion = CaretMotion::new(point(px(0.), px(0.)), now);
        motion.retarget(point(px(2000.), px(0.)), px(18.), now, settings, false);
        let frame = motion.frame(now, settings, false);
        let x = f32::from(frame.position.x);
        assert!(x > 1500.0 && x < 2000.0, "teleport travel shortened, got {x}");
    }

    #[test]
    fn spring_catches_up_after_500ms_jump_frame() {
        assert!(
            GLIDE_TICK > Duration::ZERO && GLIDE_TICK <= TICK,
            "glide cadence must be positive and finer than the 33ms grid"
        );
        let now = Instant::now();
        let settings = caret_settings(crate::config::CaretStyle::SpringLiquid);
        let mut motion = CaretMotion::new(point(px(0.), px(0.)), now);
        motion.retarget(point(px(120.), px(0.)), px(18.), now, settings, false);
        // One frame after a 500ms hiccup: the 250ms dt cap (with 8ms substeps)
        // must land most of the travel now instead of trailing behind for
        // several frames the way the old 50ms cap did.
        let jumped = motion.frame(now + Duration::from_millis(500), settings, false);
        let x = f32::from(jumped.position.x);
        assert!(x > 110.0, "jump frame must catch up most travel, got {x}");
        assert!(x <= 121.0, "catch-up must not overshoot wildly: {x}");
        let mut frame = jumped;
        for step in 1..=120 {
            frame = motion.frame(
                now + Duration::from_millis(500) + Duration::from_millis(step * 16),
                settings,
                false,
            );
            if !frame.animating {
                break;
            }
        }
        assert!(!frame.animating, "spring must settle after catch-up");
        assert_eq!(frame.position, point(px(120.), px(0.)));
    }

    #[test]
    fn non_finite_targets_and_state_never_poison_caret() {
        let now = Instant::now();
        let settings = caret_settings(crate::config::CaretStyle::SpringLiquid);
        let mut motion = CaretMotion::new(point(px(0.), px(0.)), now);
        motion.retarget(point(px(24.), px(0.)), px(18.), now, settings, false);
        motion.retarget(
            point(px(f32::NAN), px(f32::INFINITY)),
            px(18.),
            now,
            settings,
            false,
        );
        let frame = motion.frame(now, settings, false);
        assert!(
            f32::from(frame.position.x).is_finite() && f32::from(frame.position.y).is_finite(),
            "poisoned target must not reach paint: {:?}",
            frame.position
        );
        let mut frame = frame;
        for step in 1..=120 {
            frame = motion.frame(now + Duration::from_millis(step * 16), settings, false);
            if !frame.animating {
                break;
            }
        }
        assert_eq!(frame.position, point(px(24.), px(0.)));
        motion.pos_x = f32::NAN;
        motion.vel_y = f32::INFINITY;
        let recovered = motion.frame(now + Duration::from_secs(1), settings, false);
        assert!(f32::from(recovered.position.x).is_finite());
        assert_eq!(recovered.position, point(px(24.), px(0.)));
        assert!(!recovered.animating);
        let mut fresh = CaretMotion::new(point(px(f32::NAN), px(0.)), now);
        let frame = fresh.frame(now, settings, false);
        assert_eq!(frame.position, point(px(0.), px(0.)));
    }

    #[test]
    fn soft_glide_typing_advances_over_scaled_duration() {
        let now = Instant::now();
        let settings = caret_settings(crate::config::CaretStyle::SoftGlide);
        let mut motion = CaretMotion::new(point(px(0.), px(0.)), now);
        motion.retarget(point(px(20.), px(0.)), px(18.), now, settings, false);
        let mid = motion.frame(now + Duration::from_millis(60), settings, false);
        assert!(mid.animating && f32::from(mid.position.x) > 0.0 && f32::from(mid.position.x) < 20.0);
        let done = motion.frame(now + Duration::from_millis(200), settings, false);
        assert!(!done.animating && done.position == point(px(20.), px(0.)));
    }
}
