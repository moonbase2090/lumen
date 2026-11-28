//! What a window drives: a session, a renderer and the size in pixels.
//!
//! The window code only turns its events into calls on [`App`] and presents
//! the frame [`App::view`] returns, so everything it does is tested here
//! without a window.

use crate::actions::{self, Action};
use crate::boundary::{Boundaries, Seen};
#[cfg(feature = "links-clipboard")]
use crate::clipboard::Clipboard;
use crate::design::{Appearance, Fonts, ThemeChoice};
use crate::document::{Block, Event};
use crate::glide::Glide;
use crate::input_line::{Facts, InputLine, Mode, Outcome as Line};
use crate::keys::{Key, Mods};
use crate::layer::Layer;
use crate::layout::{GUTTER_COLUMNS, HEADER_ROWS, STRIP_COLLAPSED_ROWS};
use crate::mouse::{Button, Held, Reporter, Wheel};
use crate::notify::{Desk, Notifier, OsSink, Place, Settings, Toast};
#[cfg(feature = "links-clipboard")]
use crate::paste::{self, Decision, Hold, Pasted, Rejection};
use crate::pty::SpawnError;
use crate::raster::{Frame, INPUT_MAX_LINES, InputView, PreeditView, Renderer, Window};
use crate::scroll::Scroll;
use crate::select::{self, Pos, Selection};
use crate::session::{MAX_COLUMNS, MAX_ROWS, Session};

/// What [`App::paste`] did.
#[cfg(feature = "links-clipboard")]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PasteOutcome {
    /// The paste was sent.
    Sent,
    /// The program has not enabled bracketed paste and the text has a line break
    /// or another control: nothing was sent until the user chooses.
    Held(Hold),
    /// The paste was refused (it carries a frame introducer).
    Rejected(Rejection),
}

/// What the window does after an action.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// Nothing changed.
    Nothing,
    /// The view changed: draw again.
    Redraw,
    /// The paste was refused, and nothing was sent.
    Refused,
    /// The application should end.
    Exit,
}

/// The state of link activation: the question on screen, the opener, and
/// whether the press that took the prompt is still down.
#[cfg(feature = "links-clipboard")]
struct Links {
    prompt: Option<crate::linkprompt::Prompt>,
    opener: Box<dyn crate::linkprompt::LinkOpener + Send>,
    /// Where a confirmed copy of a link's address goes.
    clipboard: Box<dyn Clipboard + Send>,
    press_down: bool,
    /// The link the keyboard has focused: its screen row and what it is.
    focus: Option<LinkStop>,
    /// The renderer the question is drawn and hit with when the window's own
    /// does not make it fit (text zoomed so far that the whole question is taller
    /// than the window).
    fit: FitCache,
    /// The first line of the question's text shown, when it is too long for the
    /// window even at the smallest size and is shown a page at a time.
    scroll: usize,
}

/// A link in the rows the window shows now (the scrolled view, not the live
/// screen), as a screen reader hears of it.
#[cfg(feature = "links-clipboard")]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ViewLink {
    /// What the link is: its target, its text and where it sits.
    hit: crate::linkhit::Hit,
    /// The row of the view it starts on, from the top: the index of the row in
    /// the text the window gives.
    pub view_row: usize,
    /// The row of the view it ends on (past `view_row` when it wraps).
    last_view_row: usize,
    /// Where it starts: its line in the live grid (negative in the scrollback)
    /// and its first column.
    first: (i64, usize),
    /// Its last line in the live grid.
    last_line: i64,
    /// Whether the keyboard has it focused.
    pub focused: bool,
}

#[cfg(feature = "links-clipboard")]
impl ViewLink {
    /// Where it goes, as the program wrote it or as the text reads.
    #[must_use]
    pub fn target(&self) -> &str {
        &self.hit.target
    }

    /// The text on the screen.
    #[must_use]
    pub fn text(&self) -> &str {
        &self.hit.visible
    }
}

/// One place the keyboard can stop on: a link, with the screen rows and columns
/// it starts and ends on. A link the terminal soft-wrapped over several rows is
/// one stop.
#[cfg(feature = "links-clipboard")]
#[derive(Debug, Clone, PartialEq, Eq)]
struct LinkStop {
    first: (usize, usize),
    last: (usize, usize),
    hit: crate::linkhit::Hit,
}

#[cfg(feature = "links-clipboard")]
impl Links {
    /// Whether the focused stop is still one of `stops`.
    fn focus_is_current(&self, stops: &[LinkStop]) -> bool {
        self.focus.as_ref().is_some_and(|f| stops.contains(f))
    }
}

#[cfg(feature = "links-clipboard")]
impl Default for Links {
    fn default() -> Self {
        Self {
            prompt: None,
            opener: Box::new(crate::linkprompt::SystemOpener),
            clipboard: Box::new(crate::clipboard::SystemClipboard),
            press_down: false,
            focus: None,
            fit: FitCache::default(),
            scroll: 0,
        }
    }
}

/// The live grid's history as it was before output arrived while the view was
/// held: how many blocks there were, where the grid starts in the flow, and a
/// fingerprint of each history row.
struct HistoryBefore {
    blocks: usize,
    top: u32,
    prints: Vec<u64>,
}

/// The context menu the terminal draws itself: the one open now, the choice
/// made and not yet carried out, and whether the press that took the menu is
/// still down.
#[derive(Default)]
struct MenuState {
    open: Option<crate::contextmenu::ContextMenu>,
    choice: Option<Action>,
    press_down: bool,
    /// The link under the pointer when the menu was asked for, which Open Link
    /// and Copy Address act on. It is set at every right click (to nothing off
    /// a link), so a choice from the menu that click built always has the link
    /// that click was on.
    #[cfg(feature = "links-clipboard")]
    link: Option<crate::linkhit::Hit>,
    /// The renderer the menu is drawn with when the window's does not fit it.
    fit: FitCache,
}

/// Which renderer an overlay is drawn with, once worked out: `None` while it
/// has not been, then either the window's own or a smaller one.
#[derive(Default)]
struct FitCache(std::cell::RefCell<Option<Fit>>);

impl FitCache {
    fn take(&self) {
        self.0.take();
    }
}

enum Fit {
    Window,
    Smaller(Box<Renderer>),
}

/// Run `f` with the renderer an overlay is drawn and hit with. It is `base`
/// when the overlay `fits` the window with it. Otherwise it is the largest
/// smaller size at which it fits, never below `floor` (the display's own size:
/// zooming out past it would make the text smaller than the user chose for the
/// display), or the floor itself when none does: text zoomed so far that the
/// whole overlay is larger than the window must not push its end, and the
/// buttons or entries there, off the screen. The answer is kept in `cache`
/// until it is cleared.
fn with_fit<R>(
    base: &Renderer,
    scale: u32,
    floor: u32,
    cache: &FitCache,
    fits: impl Fn(&Renderer) -> bool,
    f: impl FnOnce(&Renderer) -> R,
) -> R {
    let floor = floor.clamp(actions::MIN_SCALE, scale.max(actions::MIN_SCALE));
    let mut cache = cache.0.borrow_mut();
    let chosen = cache.get_or_insert_with(|| {
        if fits(base) {
            return Fit::Window;
        }
        let mut smaller = Fit::Window;
        for size in (floor..scale).rev() {
            let Ok(r) = Renderer::with_fonts(size, base.theme().clone(), base.fonts()) else {
                continue;
            };
            let done = fits(&r) || size == floor;
            smaller = Fit::Smaller(Box::new(r));
            if done {
                break;
            }
        }
        smaller
    });
    match chosen {
        Fit::Window => f(base),
        Fit::Smaller(r) => f(r),
    }
}

/// A terminal in a window of `width` by `height` pixels.
#[allow(
    clippy::struct_excessive_bools,
    reason = "independent window states: selecting, redraw, exited, focus"
)]
pub struct App {
    session: Session,
    renderer: Renderer,
    width: u32,
    height: u32,
    notifier: Notifier,
    sink: Box<dyn OsSink + Send>,
    desk: Desk,
    input_notice: Option<InputNotice>,
    /// What the user's policy, settings and theme files said that could not be
    /// used. Drawn first and kept until the files change: nothing dismisses it.
    config_notices: Vec<String>,
    /// Whether this pane draws `config_notices`. A window draws them once:
    /// in a tab of several panes only the pane at the window's top right
    /// corner does (see [`App::set_draws_config_notices`]).
    draws_config_notices: bool,
    /// The terminal's own notice that the shell layer has no sealing keys.
    seal_notice: Option<SealNotice>,
    /// The terminal's own notice that something the user asked the window to
    /// do did not happen, such as opening the settings file.
    action_notice: Option<ActionNotice>,
    /// The render scale the display asked for, and the one in use now.
    base_scale: u32,
    scale: u32,
    /// A scale the user fixed with an option: the display does not change it.
    scale_pinned: bool,
    mouse: Reporter,
    theme_choice: ThemeChoice,
    appearance: Appearance,
    /// Whether the system asks for more contrast.
    more_contrast: bool,
    selection: Option<Selection>,
    selecting: bool,
    selection_changed: bool,
    copy_on_select: bool,
    copy_pending: bool,
    /// A mouse selection finished and has not been asked about yet: on Linux
    /// it goes to the primary selection, whatever the copy setting.
    selection_finished: bool,
    scroll: Scroll,
    /// The program's reporting modes as last seen, and the foreground process
    /// group when they came on: reports and bracketed paste go only while the
    /// same group is still in front.
    reporting: Reporting,
    /// What is left of a wheel's move that the view is easing through.
    glide: Glide,
    /// Whether a wheel step eases the view instead of jumping it.
    smooth_scroll: bool,
    /// The system asks for less motion: the wheel jumps and the cursor does not blink.
    reduce_motion: bool,
    /// How many times the view moved since the host last asked.
    view_moves: u32,
    /// The find bar and its matches, while it is open.
    find: Option<crate::search::Find>,
    /// What was typed in the find bar when it was last closed, so reopening it,
    /// or going to the next or previous match, searches for it again.
    find_kept: String,
    /// When the cursor last moved the blink back to its on half: output or a key.
    cursor_epoch_ms: u64,
    /// The blink half the last frame was drawn with, so a change asks for a new frame.
    cursor_phase: bool,
    /// The program has ended: its screen has no cursor any more.
    exited: bool,
    attention: crate::attention::Attention,
    preedit: Option<Preedit>,
    /// What the terminal is asking about a link, and how it opens one.
    #[cfg(feature = "links-clipboard")]
    links: Links,
    menu: MenuState,
    /// The input box: what the user is typing, and where keys go.
    input: InputLine,
    /// Rows the editor has now: its border and one row per line of its text.
    box_rows: u32,
    /// The name of the program in front, by process group, for the status row.
    front_name: Option<(i32, String)>,
    /// The program the terminal started, cut to a plain word.
    started_as: String,
    /// What the terminal's own child is called now, while it is in front: it
    /// can have executed another program since it started.
    child_name: ChildName,
    /// The sealed layer's boundary frames: whether the shell said, sealed,
    /// that it is at a prompt.
    boundaries: Boundaries,
    /// Whether the layer had sealing keys when last asked.
    sealed_keys: bool,
    /// Enters forwarded for the user while the shell was in front.
    forwarded_enters: u64,
    /// On a sealed layer, the lines of one write still to go, each ending
    /// with its Enter: each is sent only once the shell is back at a sealed
    /// prompt and has passed the checks again.
    queued: std::collections::VecDeque<Vec<u8>>,
    /// The queued lines are the box's own text, sent whole.
    queued_whole: bool,
    /// The typed-line mark the pointer is over, by record index.
    typed_hover: Option<usize>,
    /// What the box typed for each sealed command.
    typed: crate::typed::Typed,
    /// The records the box recalls with Up, by [`Typed::made`]; `None` while
    /// it recalls its own history.
    ///
    /// [`Typed::made`]: crate::typed::Typed::made
    recalling: Option<u64>,
}

/// The render scale for a display's scale factor: the nearest whole number,
/// at least 1 and at most the largest zoom. A factor that is not a finite
/// positive number is 1.
#[must_use]
pub fn display_scale(factor: f64) -> u32 {
    if !factor.is_finite() || factor < 1.0 {
        return 1;
    }
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "a finite factor of at least 1, rounded and capped, fits"
    )]
    let whole = factor.round().min(f64::from(actions::MAX_SCALE)) as u32;
    whole.max(1)
}

/// The longest preedit, in characters, the app keeps. An input method sends a
/// few words at most; the cap keeps a misbehaving one from growing it.
pub const PREEDIT_MAX_CHARS: usize = 256;

/// Which foreground process group switched the reporting modes on.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum Grant {
    /// No reporting mode is on, so there is nothing to grant.
    #[default]
    Unasked,
    /// The group in front of the terminal when the modes came on.
    Group(i32),
    /// The system could not say which group was in front: nothing is reported.
    Unknown,
}

/// One reporting mode as last seen, and who asked for it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Granted<T> {
    asked: Option<T>,
    group: Grant,
}

impl<T> Default for Granted<T> {
    fn default() -> Self {
        Self {
            asked: None,
            group: Grant::Unasked,
        }
    }
}

impl<T: Copy + PartialEq> Granted<T> {
    /// Note the mode's state now (`None` when it is off). The grant is taken
    /// from `front` only when the mode comes on or changes, so a change in one
    /// mode never passes its group on to another.
    fn note(&mut self, now: Option<T>, front: impl FnOnce() -> Grant) {
        match now {
            None => *self = Self::default(),
            Some(v) if self.asked != Some(v) => {
                self.asked = Some(v);
                self.group = front();
            }
            Some(_) => {}
        }
    }
}

/// The reporting modes, each with the group that asked for it: bracketed
/// paste and the mouse modes are tracked apart.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Reporting {
    paste: Granted<()>,
    mouse: Granted<crate::mouse::Modes>,
}

/// Text an input method is composing and has not committed yet: it is shown to
/// the user and sent to the program only when composition finishes.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Preedit {
    text: String,
    /// The caret or selection inside `text`, as byte offsets.
    cursor: Option<(usize, usize)>,
}

mod find;

/// Rows of text one wheel step scrolls.
pub const WHEEL_ROWS: u32 = 3;

/// How long the notice that input was not sent stays after the last refusal,
/// and how long the notice that a window action did not happen stays.
pub const INPUT_NOTICE_MS: u64 = 4000;

/// How long a blinking cursor stays on, and then off, in milliseconds. A key or output from the
/// program starts a new cycle with the cursor on.
pub const CURSOR_BLINK_MS: u64 = 530;

/// Whether a blinking cursor is in its on half at `now`, its cycle having
/// restarted at `epoch`. With less motion asked for it is always on.
fn cursor_on(now: u64, epoch: u64, reduce_motion: bool) -> bool {
    reduce_motion || (now.saturating_sub(epoch) / CURSOR_BLINK_MS).is_multiple_of(2)
}

#[cfg(test)]
mod motion_tests {
    #[cfg(unix)]
    use super::App;
    use super::{CURSOR_BLINK_MS, cursor_on};
    #[cfg(unix)]
    use crate::{Block, Passthrough};
    #[cfg(unix)]
    use std::time::{Duration, Instant};

    #[cfg(unix)]
    fn blinking_app() -> App {
        let mut app = App::start(
            Box::new(Passthrough),
            "/bin/sh",
            &["-c", "printf 'hi\\033[1 q'; sleep 30"],
            1,
            640,
            400,
        )
        .unwrap_or_else(|e| unreachable!("sh starts: {e}"));
        let end = Instant::now() + Duration::from_secs(20);
        loop {
            app.pump();
            let up = app.session().document().blocks().iter().any(|b| match b {
                Block::Grid(g) => g.cursor().blink && g.text_rows().iter().any(|r| r == "hi"),
                Block::Rich(_) => false,
            });
            if up {
                break;
            }
            let left = end.saturating_duration_since(Instant::now());
            assert!(!left.is_zero(), "the program set a blinking cursor");
            app.pump_wait(left);
        }
        app.set_focused(true);
        app
    }

    #[cfg(unix)]
    #[test]
    fn less_motion_brings_a_cursor_caught_in_its_off_half_back_on_and_asks_for_a_frame() {
        let mut app = blinking_app();
        app.cursor_phase = false;
        assert!(app.set_reduce_motion(true), "a frame is needed");
        assert!(app.cursor_phase, "the cursor is on");
        assert!(
            !app.set_reduce_motion(true),
            "the same setting again changes nothing"
        );
        // And it no longer blinks, so a later tick takes it for steady.
        assert!(!app.cursor_blinks());
    }

    #[cfg(unix)]
    #[test]
    fn less_motion_asks_for_no_frame_when_the_cursor_is_already_on() {
        let mut app = blinking_app();
        app.cursor_phase = true;
        assert!(!app.set_reduce_motion(true));
        assert!(app.cursor_phase);
    }

    #[cfg(unix)]
    #[test]
    fn turning_less_motion_off_again_lets_the_cursor_blink() {
        let mut app = blinking_app();
        let _ = app.set_reduce_motion(true);
        assert!(!app.cursor_blinks());
        let _ = app.set_reduce_motion(false);
        assert!(app.cursor_blinks());
    }

    #[test]
    fn a_cursor_blinks_through_its_cycle_unless_less_motion_is_asked_for() {
        let half = CURSOR_BLINK_MS;
        assert!(cursor_on(0, 0, false));
        assert!(!cursor_on(half, 0, false));
        assert!(cursor_on(2 * half, 0, false));
        for t in [0, half, 2 * half, 7 * half + 1] {
            assert!(cursor_on(t, 0, true), "steady at {t}");
        }
    }
}

/// Why input could not be sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Refusal {
    /// The program has left too much of what was typed unread.
    NotReading,
    /// The program's input can no longer be written.
    Gone,
}

/// The terminal's own notice that typed input was not sent. It is drawn as a
/// toast, in the notification area and never in the trust margin, and its text
/// is fixed here: the program cannot choose a word of it.
#[derive(Debug, Clone, Copy)]
struct InputNotice {
    reason: Refusal,
    refused: u64,
    last_ms: u64,
}

impl InputNotice {
    fn text(&self) -> String {
        let why = match self.reason {
            Refusal::NotReading => "the program is not reading its input",
            Refusal::Gone => "the program is no longer reading",
        };
        format!("Input not sent: {why} ({} dropped)", self.refused)
    }
}

/// The terminal's own notice that a shell layer runs without sealing keys:
/// either it never had them, or it lost them. It is drawn as a toast, first,
/// and stays until the user dismisses it or the program ends. Its text is
/// fixed here and the reason is the terminal's own: the program cannot choose
/// a word of it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct SealNotice {
    text: String,
    shown_ms: u64,
}

/// The terminal's own notice that a window action did not happen. Its text is
/// the terminal's: no program output reaches it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ActionNotice {
    text: String,
    shown_ms: u64,
}

/// The layer id of the terminal's own toast: not the id of any layer.
const TERMINAL_LAYER: u32 = 0;

/// The most notices about ignored files that are drawn at once.
pub const MAX_CONFIG_NOTICES: usize = 4;

/// The label of the one layer a window has: its position in the layout, which a
/// program cannot choose.
pub const PANE_LABEL: &str = "pane 1";

/// The layer's id in the notifier.
const LAYER: u32 = 1;

/// An [`OsSink`] that drops everything: what a window has until the user turns
/// operating-system notifications on.
#[derive(Debug, Default)]
pub struct NoSink;

impl OsSink for NoSink {
    fn send(&mut self, _: &crate::notify::OsNotification) {}
}

/// Where the session runs, as far as the terminal can tell. It is never
/// [`Place::Local`]: a local layer is one whose foreground process tree is shown
/// to be local, and the terminal has no way to show that yet (the program may
/// start `ssh` or a multiplexer at any time), so nothing a user passes can make
/// it so. A terminal that is itself inside `ssh` or a multiplexer says so, and
/// everything else is unknown. Shell integration is what will supply a local
/// place, through [`App::configure_notifications`]. `set` says whether an
/// environment variable is set.
#[must_use]
pub fn place_of(set: impl Fn(&str) -> bool) -> Place {
    if set("SSH_CONNECTION") || set("SSH_TTY") || set("SSH_CLIENT") {
        Place::Ssh
    } else if set("TMUX") || set("STY") {
        Place::MultiplexerPane
    } else {
        Place::Unknown
    }
}

/// The columns and rows that fit `width` by `height` pixels at `cell` size, at
/// least 1 by 1 and at most the session's limits.
#[must_use]
pub fn cells_for(width: u32, height: u32, cell: (u32, u32)) -> (usize, usize) {
    let columns = (width / cell.0.max(1)).clamp(1, u32::try_from(MAX_COLUMNS).unwrap_or(1));
    let rows = (height / cell.1.max(1)).clamp(1, u32::try_from(MAX_ROWS).unwrap_or(1));
    (columns as usize, rows as usize)
}

/// Rows of the input editor.
pub const EDITOR_ROWS: u32 = 2;

/// The window, in cells, for `columns` by `rows` of the whole window: the
/// editor sits above the one row kept for the background strip.
#[must_use]
pub fn window_for(columns: usize, rows: usize) -> Window {
    window_for_box(columns, rows, EDITOR_ROWS)
}

/// [`window_for`] with an editor of `editor_rows` rows, as the input box grows
/// with its text.
#[must_use]
pub fn window_for_box(columns: usize, rows: usize, editor_rows: u32) -> Window {
    let cols = u32::try_from(columns).unwrap_or(u32::MAX);
    let rows = u32::try_from(rows).unwrap_or(u32::MAX);
    Window {
        cols,
        rows,
        editor_row: rows.saturating_sub(editor_rows + STRIP_COLLAPSED_ROWS),
        editor_rows,
    }
}

/// The cells of the block area of a window of `columns` by `rows`: what is
/// left of the window after the gutter, the header, the editor and the strip
/// row. At least 1 by 1.
#[must_use]
pub fn block_cells(columns: usize, rows: usize) -> (usize, usize) {
    block_cells_for(columns, rows, EDITOR_ROWS)
}

/// [`block_cells`] with an editor of `editor_rows` rows.
#[must_use]
pub fn block_cells_for(columns: usize, rows: usize, editor_rows: u32) -> (usize, usize) {
    let win = window_for_box(columns, rows, editor_rows);
    let usable_columns = win.cols.saturating_sub(GUTTER_COLUMNS).max(1);
    let usable_rows = win.editor_row.saturating_sub(HEADER_ROWS).max(1);
    (usable_columns as usize, usable_rows as usize)
}

/// The name of the terminal's own child as last read, and when to read it
/// again. A shell wrapper (`sh -c vim`) becomes the program it executes, so the
/// name is read again: soon after the start, then ever less often, so a shell
/// that waits at its prompt is not asked about every few milliseconds.
#[derive(Default)]
struct ChildName {
    name: Option<String>,
    next: Option<std::time::Instant>,
    gap: std::time::Duration,
}

impl ChildName {
    const FIRST: std::time::Duration = std::time::Duration::from_millis(100);
    const LAST: std::time::Duration = std::time::Duration::from_secs(5);

    fn reset(&mut self) {
        *self = Self::default();
    }

    fn due(&self, now: std::time::Instant) -> bool {
        self.next.is_none_or(|at| now >= at)
    }

    fn read(&mut self, now: std::time::Instant, name: String) {
        self.name = Some(name);
        self.gap = if self.gap.is_zero() {
            Self::FIRST
        } else {
            (self.gap * 2).min(Self::LAST)
        };
        self.next = Some(now + self.gap);
    }
}

/// A program's file name cut to a plain word: a program cannot put text of
/// its choosing in the terminal's own chrome.
fn plain_name(program: &str) -> String {
    program
        .rsplit('/')
        .next()
        .unwrap_or("")
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
        .take(24)
        .collect()
}

/// Whether `name` (a process name cut to a plain word) is a login shell.
fn is_shell_name(name: &str) -> bool {
    let name = name.trim_start_matches('-');
    matches!(
        name,
        "sh" | "bash" | "zsh" | "fish" | "dash" | "ksh" | "tcsh" | "csh" | "nu" | "pwsh"
    )
}

/// The columns and rows of a window of `width` by `height` pixels drawn by
/// `renderer`, whose text column starts a gutter padding right of the gutter
/// and ends a right inset short of the window's edge, with a bottom inset
/// under the last row. The gutter's layout columns are counted at the width
/// they are drawn in.
#[must_use]
pub fn window_cells(width: u32, height: u32, renderer: &Renderer) -> (usize, usize) {
    let (cell_w, _) = renderer.cell();
    let (right, bottom) = renderer.insets();
    let text = width
        .saturating_sub(renderer.content_left())
        .saturating_sub(right);
    cells_for(
        text.saturating_add(GUTTER_COLUMNS.saturating_mul(cell_w)),
        height.saturating_sub(bottom),
        renderer.cell(),
    )
}

impl App {
    /// Run `program` behind `layer` in a window of `width` by `height` pixels,
    /// drawn at `scale`.
    ///
    /// # Errors
    ///
    /// Returns why the renderer or the program could not be started.
    pub fn start<S: AsRef<std::ffi::OsStr>>(
        layer: Box<dyn Layer + Send>,
        program: &str,
        arguments: &[S],
        scale: u32,
        width: u32,
        height: u32,
    ) -> Result<Self, SpawnError> {
        Self::start_with_shell(
            layer,
            program,
            arguments,
            scale,
            width,
            height,
            crate::shellint::ShellOptions::default(),
        )
    }

    /// [`start`](Self::start) with the shell's options given: whether a shell
    /// started directly gets the prompt-mark hooks.
    ///
    /// # Errors
    ///
    /// Returns why the renderer or the program could not be started.
    pub fn start_with_shell<S: AsRef<std::ffi::OsStr>>(
        layer: Box<dyn Layer + Send>,
        program: &str,
        arguments: &[S],
        scale: u32,
        width: u32,
        height: u32,
        shell: crate::shellint::ShellOptions,
    ) -> Result<Self, SpawnError> {
        let renderer = Renderer::new(scale, crate::design::theme()).map_err(SpawnError)?;
        let (columns, rows) = window_cells(width, height, &renderer);
        let (block_columns, block_rows) = block_cells(columns, rows);
        let session =
            Session::start_with_shell(layer, block_columns, block_rows, program, arguments, shell)?;
        let mut app = Self::with_session(session, renderer, scale, width, height);
        app.started_as = plain_name(program);
        Ok(app)
    }

    /// [`start`](Self::start) with the sealed layer's settings given: a listed
    /// shell started directly gets a sealed layer if the sealing conditions
    /// hold.
    ///
    /// # Errors
    ///
    /// Returns why the renderer or the program could not be started.
    #[cfg(target_os = "linux")]
    pub fn start_with_seal<S: AsRef<std::ffi::OsStr>>(
        layer: Box<dyn Layer + Send>,
        program: &str,
        arguments: &[S],
        (scale, width, height): (u32, u32, u32),
        config: &crate::seal::Config,
    ) -> Result<Self, SpawnError> {
        let mut renderer = Renderer::new(scale, crate::design::theme()).map_err(SpawnError)?;
        // Sized for the marks a sealed layer shows; corrected below if the
        // layer comes up without its keys.
        renderer.set_gutter_full(true);
        let (columns, rows) = window_cells(width, height, &renderer);
        let (block_columns, block_rows) = block_cells(columns, rows);
        let session =
            Session::start_with_seal(layer, block_columns, block_rows, program, arguments, config)?;
        let mut app = Self::with_session(session, renderer, scale, width, height);
        app.started_as = plain_name(program);
        Ok(app)
    }

    fn with_session(
        mut session: Session,
        renderer: Renderer,
        scale: u32,
        width: u32,
        height: u32,
    ) -> Self {
        // Each sealed frame is acted on where it came in the stream: the
        // checks at a command start see the screen and the shell as they were
        // then, not after output that came later in the same read.
        session.pause_at_sealed(true);
        let mut app = Self {
            session,
            renderer,
            width,
            height,
            notifier: Notifier::new(Settings::default()),
            sink: Box::new(NoSink),
            // Focused until the window says otherwise: a notification that
            // would be an OS one needs the window to be shown unfocused.
            desk: Desk::default(),
            input_notice: None,
            config_notices: Vec::new(),
            draws_config_notices: true,
            seal_notice: None,
            action_notice: None,
            base_scale: scale,
            scale,
            scale_pinned: false,
            mouse: Reporter::default(),
            theme_choice: ThemeChoice::System,
            appearance: Appearance::Light,
            more_contrast: false,
            selection: None,
            selecting: false,
            selection_changed: false,
            copy_on_select: true,
            copy_pending: false,
            selection_finished: false,
            scroll: Scroll::Follow,
            reporting: Reporting::default(),
            glide: Glide::new(),
            smooth_scroll: true,
            reduce_motion: false,
            view_moves: 0,
            find: None,
            find_kept: String::new(),
            cursor_epoch_ms: 0,
            cursor_phase: true,
            exited: false,
            attention: crate::attention::Attention::new(),
            preedit: None,
            #[cfg(feature = "links-clipboard")]
            links: Links::default(),
            menu: MenuState::default(),
            input: InputLine::new(),
            box_rows: EDITOR_ROWS,
            front_name: None,
            started_as: String::new(),
            child_name: ChildName::default(),
            boundaries: Boundaries::new(),
            sealed_keys: false,
            forwarded_enters: 0,
            queued: std::collections::VecDeque::new(),
            queued_whole: false,
            typed_hover: None,
            typed: crate::typed::Typed::new(),
            recalling: None,
        };
        app.sealed_keys = app.session.has_sealed_keys();
        if app.renderer.gutter_full() != app.sealed_keys {
            app.renderer.set_gutter_full(app.sealed_keys);
            // A program that cannot be told keeps its size until the next resize.
            let _ = app.resize(width, height);
        }
        if let Some(why) = app.session.seal_off_reason() {
            app.seal_notice = Some(SealNotice {
                text: format!("Shell not sealed: {why}"),
                shown_ms: app.session.now_ms(),
            });
        }
        app.configure_notifications(Settings::default(), Place::Unknown, Box::new(NoSink));
        app
    }

    /// The system now shows `appearance`. With [`ThemeChoice::System`] the look
    /// follows it at once, with no restart. Returns whether the look changed,
    /// so the window knows to draw again.
    pub fn set_appearance(&mut self, appearance: Appearance) -> bool {
        self.appearance = appearance;
        self.apply_theme()
    }

    /// The system now asks for more contrast, or no longer does. With
    /// [`ThemeChoice::System`] the look is the high-contrast palette while it
    /// does, at once; a palette the user fixed is kept. Returns whether the look
    /// changed.
    pub fn set_more_contrast(&mut self, more: bool) -> bool {
        self.more_contrast = more;
        self.apply_theme()
    }

    /// Use `choice` from now on. Returns whether the look changed.
    pub fn set_theme_choice(&mut self, choice: ThemeChoice) -> bool {
        self.theme_choice = choice;
        self.apply_theme()
    }

    /// The user's choice of look.
    #[must_use]
    pub fn theme_choice(&self) -> ThemeChoice {
        self.theme_choice
    }

    /// Use `fonts` from the next frame on, with no restart: the cells are
    /// measured again and the program's grid is resized to fit the window.
    /// Returns whether anything changed.
    ///
    /// # Errors
    ///
    /// Returns why a face could not be read or the program could not be
    /// resized. The fonts in use are kept when a face cannot be read.
    pub fn set_fonts(&mut self, fonts: &Fonts) -> Result<bool, SpawnError> {
        if self.renderer.fonts() == fonts {
            return Ok(false);
        }
        let mut renderer =
            Renderer::with_fonts(self.renderer.scale(), self.renderer.theme().clone(), fonts)
                .map_err(SpawnError)?;
        renderer.set_gutter_full(self.renderer.gutter_full());
        self.renderer = renderer;
        self.resize(self.width, self.height)?;
        Ok(true)
    }

    /// Draw, and answer colour queries, in the palette the choice and the
    /// appearance give.
    fn apply_theme(&mut self) -> bool {
        let theme = self
            .theme_choice
            .palette_for(self.appearance, self.more_contrast)
            .theme();
        if *self.renderer.theme() == theme {
            return false;
        }
        #[cfg(feature = "colour-replies")]
        self.session.set_theme(theme.clone());
        self.renderer.set_theme(theme);
        // An overlay drawn at a smaller size holds a copy of the old palette.
        #[cfg(feature = "links-clipboard")]
        self.links.fit.take();
        self.menu.fit.take();
        true
    }

    /// Set what the layer's notifications may do. `settings` is the user's, off
    /// by default; `place` is where the session runs; `sink` shows an
    /// operating-system notification and is called only when the settings and
    /// the notifier's conditions allow one. Replaces any earlier notifier.
    pub fn configure_notifications(
        &mut self,
        settings: Settings,
        place: Place,
        sink: Box<dyn OsSink + Send>,
    ) {
        let mut notifier = Notifier::new(settings);
        notifier.set_desk(self.desk);
        notifier.add_layer(LAYER, PANE_LABEL, place);
        self.notifier = notifier;
        self.sink = sink;
    }

    /// Apply the user's `images` setting: `false` always shows the alt text.
    pub fn use_images(&mut self, on: bool) {
        self.session.set_images_setting(on);
    }

    /// Apply the user's notification settings. The operating-system sink is
    /// made only if `os_notifications` is on; otherwise nothing that could show
    /// one exists. The place is [`place_of`] the environment, which is never
    /// local, so until something can show the foreground process tree is local
    /// no unsigned toast and no operating-system notification is shown.
    pub fn use_settings(&mut self, settings: Settings) {
        let place = place_of(|name| std::env::var_os(name).is_some());
        let sink: Box<dyn OsSink + Send> = if settings.os_notifications {
            Box::new(crate::os_backend::SystemSink::new())
        } else {
            Box::new(NoSink)
        };
        self.configure_notifications(settings, place, sink);
    }

    /// The window gained or lost the focus.
    pub fn set_focused(&mut self, focused: bool) {
        self.desk.focused = focused;
        self.cursor_epoch_ms = self.session.now_ms();
        self.notifier.set_desk(self.desk);
    }

    /// Route the document's events to the notifier, as [`pump`](Self::pump)
    /// does with what the program wrote.
    pub fn route(&mut self, events: &[Event]) {
        for event in events {
            if let Event::Sealed { kind, body } = event {
                let seen = self.boundaries.see(*kind, body);
                match seen {
                    Seen::Applied => {
                        if let Ok(frame) = lumen_sealed::types::parse(*kind, body) {
                            let session = &self.session;
                            self.typed
                                .see_checked(&frame, |record| record_shown(session, record));
                        }
                    }
                    Seen::Refused => self.typed.stop(),
                    Seen::Other => {}
                }
                // The shell-replacement check runs at every authenticated
                // command start too, not only at a forwarded Enter.
                // So does a prompt while lines are queued: the next one is due.
                let queued_due =
                    *kind == lumen_sealed::types::KIND_PROMPT && !self.queued.is_empty();
                if seen == Seen::Applied
                    && (*kind == lumen_sealed::types::KIND_COMMAND_START || queued_due)
                {
                    self.session.recheck_seal();
                    self.refresh_seal();
                }
            }
        }
        let now = self.session.now_ms();
        self.notifier.route(now, LAYER, events, self.sink.as_mut());
    }

    /// The toasts that are drawn, top down: the terminal's own notices first
    /// (that the shell layer has no sealing keys, that input was not sent,
    /// then that a window action did not happen), then the notifier's. The terminal's are first so that nothing a
    /// program does can push them out of the area.
    #[must_use]
    pub fn toasts(&self) -> Vec<Toast> {
        let mut toasts =
            Vec::with_capacity(self.notifier.shown().len() + self.config_notices.len() + 2);
        for text in self.drawn_config_notices() {
            toasts.push(Toast {
                layer: TERMINAL_LAYER,
                text: text.clone(),
                unsigned: false,
                shown_ms: 0,
                whole: true,
            });
        }
        if let Some(notice) = &self.seal_notice {
            toasts.push(Toast {
                layer: TERMINAL_LAYER,
                text: notice.text.clone(),
                unsigned: false,
                shown_ms: notice.shown_ms,
                whole: false,
            });
        }
        if let Some(notice) = &self.input_notice {
            toasts.push(Toast {
                layer: TERMINAL_LAYER,
                text: notice.text(),
                unsigned: false,
                shown_ms: notice.last_ms,
                whole: false,
            });
        }
        if let Some(notice) = &self.action_notice {
            toasts.push(Toast {
                layer: TERMINAL_LAYER,
                text: notice.text.clone(),
                unsigned: false,
                shown_ms: notice.shown_ms,
                whole: false,
            });
        }
        toasts.extend_from_slice(self.notifier.shown());
        toasts
    }

    /// The user pressed the primary button at pixel `(x, y)`. A press on a toast
    /// dismisses it and returns `true` (the window draws again); a press on a
    /// typed-line mark puts that line back in the input box, unsent; a press
    /// anywhere else does nothing here. Only the user's own action dismisses a
    /// toast before its time is up: no output from the program does.
    pub fn click(&mut self, x: u32, y: u32) -> bool {
        if self.menu.open.is_some() {
            return false;
        }
        let Some(mut index) = self.click_would_hit(x, y) else {
            if let Some(record) = self.typed_mark_at(x, y) {
                self.edit_again(record);
                return true;
            }
            return self.click_box(x, y);
        };
        let config = self.drawn_config_notices().len();
        if index < config {
            // A file the terminal ignored stays on screen until the file is
            // fixed: a click does not hide it.
            return false;
        }
        index -= config;
        if self.seal_notice.is_some() {
            if index == 0 {
                self.seal_notice = None;
                return true;
            }
            index -= 1;
        }
        if self.input_notice.is_some() {
            if index == 0 {
                self.input_notice = None;
                return true;
            }
            index -= 1;
        }
        if self.action_notice.is_some() {
            if index == 0 {
                self.action_notice = None;
                return true;
            }
            index -= 1;
        }
        self.notifier.dismiss(index);
        true
    }

    /// Edit again: put the line a record holds back in the input box, ahead of
    /// anything the box holds now. Nothing is sent: the user sends it, or not.
    fn edit_again(&mut self, index: usize) {
        if let Some(record) = self.typed.records().get(index) {
            let text = record.typed.clone();
            self.input.put_back(&text);
            self.sync_box();
        }
    }

    /// Use `opener` to open links the user confirms.
    #[cfg(feature = "links-clipboard")]
    pub fn use_link_opener(&mut self, opener: Box<dyn crate::linkprompt::LinkOpener + Send>) {
        self.links.opener = opener;
    }

    /// Use `clipboard` for the address of a link the user confirms copying.
    #[cfg(feature = "links-clipboard")]
    pub fn use_link_clipboard(&mut self, clipboard: Box<dyn Clipboard + Send>) {
        self.links.clipboard = clipboard;
    }

    /// The question the terminal is drawing about a link, if there is one.
    #[cfg(feature = "links-clipboard")]
    #[must_use]
    pub fn link_prompt(&self) -> Option<&crate::linkprompt::Prompt> {
        self.links.prompt.as_ref()
    }

    /// Where the link prompt is drawn and its buttons, if there is one.
    #[cfg(feature = "links-clipboard")]
    #[must_use]
    pub fn link_prompt_box(&self) -> Option<crate::raster::PromptBox> {
        let prompt = self.links.prompt.as_ref()?;
        Some(self.with_prompt_renderer(prompt, |r| {
            r.link_prompt_box(self.width, self.height, prompt, self.links.scroll)
        }))
    }

    /// Run `f` with the renderer the question is drawn and hit with: the
    /// window's own unless the question is taller than the window at that text
    /// size (see [`with_fit`]). The question is the user's only look at where a
    /// link goes, so its whole target and its buttons stay on screen and under
    /// the pointer.
    #[cfg(feature = "links-clipboard")]
    fn with_prompt_renderer<R>(
        &self,
        prompt: &crate::linkprompt::Prompt,
        f: impl FnOnce(&Renderer) -> R,
    ) -> R {
        with_fit(
            &self.renderer,
            self.scale,
            self.base_scale,
            &self.links.fit,
            |r| {
                r.link_prompt_box(self.width, self.height, prompt, 0)
                    .fits(self.width, self.height)
            },
            f,
        )
    }

    /// Move the question's text by `steps` lines, or pages when `pages`, if it
    /// is too long for the window and is shown a page at a time. Returns whether
    /// the page changed.
    #[cfg(feature = "links-clipboard")]
    fn scroll_prompt(&mut self, steps: isize, pages: bool) -> bool {
        let Some(prompt) = &self.links.prompt else {
            return false;
        };
        let shown = self.with_prompt_renderer(prompt, |r| {
            r.link_prompt_box(self.width, self.height, prompt, self.links.scroll)
        });
        if !shown.scrolls {
            return false;
        }
        let page = shown.lines.len().saturating_sub(1).max(1);
        let by = if pages {
            steps.saturating_mul(isize::try_from(page).unwrap_or(1))
        } else {
            steps
        };
        let last = shown.total.saturating_sub(page);
        let next = isize::try_from(shown.first)
            .unwrap_or(0)
            .saturating_add(by)
            .clamp(0, isize::try_from(last).unwrap_or(0));
        let next = usize::try_from(next).unwrap_or(0);
        if next == shown.first {
            return false;
        }
        self.links.scroll = next;
        self.view_moves = self.view_moves.wrapping_add(1);
        true
    }

    /// The link under pixel `(x, y)` of the live grid, if there is one.
    #[cfg(feature = "links-clipboard")]
    #[must_use]
    pub fn link_at(&self, x: u32, y: u32) -> Option<crate::linkhit::Hit> {
        let (col, row) = self.live_point(x, y)?;
        let col = usize::try_from(col).ok()?;
        self.hits_in_live_row(row)
            .into_iter()
            .find(|hit| hit.columns.contains(&col))
    }

    /// The link under pixel `(x, y)` that a right click acts on: one on the
    /// live grid, or a web address written in a rich block's text.
    #[cfg(feature = "links-clipboard")]
    #[must_use]
    pub fn menu_link_at(&self, x: u32, y: u32) -> Option<crate::linkhit::Hit> {
        self.link_at(x, y).or_else(|| self.rich_link_at(x, y))
    }

    /// The web address written in a rich block's text under pixel `(x, y)`, if
    /// there is one. The block wraps its text to the window, so a line cut
    /// inside a word is read joined to the next, as a copy joins it, and an
    /// address the wrap cut is found whole. A code line the container cut
    /// short is read whole from the block's source.
    #[cfg(feature = "links-clipboard")]
    fn rich_link_at(&self, x: u32, y: u32) -> Option<crate::linkhit::Hit> {
        let (cx, cy) = self.flow_pixel(x, y)?;
        let lines = self.flow();
        let blocks = self.session.document().blocks();
        let at = lines
            .iter()
            .position(|l| cy >= l.top && cy < l.top + l.height)?;
        let line = &lines[at];
        let Some(Block::Rich(rich)) = blocks.get(line.block) else {
            return None;
        };
        let col = self.renderer.char_under(line, cx.checked_sub(line.left)?)?;
        // A code line is cut at the container's edge, not wrapped, so the
        // address is read from the whole source line: the pointer is on the
        // part that shows, and the target is never the shown part alone.
        if let lumen_track0::Block::Code { text, .. } = &rich.content {
            let block_first = lines.iter().position(|l| l.block == line.block)?;
            let source = text.lines().nth(at - block_first)?;
            return crate::linkhit::text_links(source)
                .into_iter()
                .find(|hit| hit.columns.contains(&col));
        }
        let cut = |l: &select::FlowLine, next: &select::FlowLine| {
            l.join == select::Join::Cut && l.block == next.block
        };
        let mut first = at;
        while first > 0 && cut(&lines[first - 1], &lines[first]) {
            first -= 1;
        }
        let mut last = at;
        while last + 1 < lines.len() && cut(&lines[last], &lines[last + 1]) {
            last += 1;
        }
        let before: usize = lines[first..at]
            .iter()
            .map(|l| l.text.chars().count())
            .sum();
        let text: String = lines[first..=last]
            .iter()
            .map(|l| l.text.as_str())
            .collect();
        let place = before + col;
        crate::linkhit::text_links(&text)
            .into_iter()
            .find(|hit| hit.columns.contains(&place))
    }

    /// The links on line `row` of the live grid, left to right; a negative line
    /// is scrollback, counted up from the screen's top.
    #[cfg(feature = "links-clipboard")]
    fn hits_in_live_row(&self, row: i64) -> Vec<crate::linkhit::Hit> {
        let Some(Block::Grid(live)) = self.session.document().blocks().last() else {
            return Vec::new();
        };
        if row < 0 {
            let back = usize::try_from(row.unsigned_abs())
                .ok()
                .and_then(|up| live.history_rows().checked_sub(up));
            return back.map_or_else(Vec::new, |back| {
                crate::linkhit::history_links(live.screen(), back)
            });
        }
        usize::try_from(row).map_or_else(
            |_| Vec::new(),
            |row| crate::linkhit::row_links(live.screen(), row),
        )
    }

    /// The top left pixel of cell `(col, row)` of the live screen, if it is in view.
    #[cfg(feature = "links-clipboard")]
    fn live_pixel(&self, col: usize, row: usize) -> Option<(u32, u32)> {
        let (cw, ch) = self.renderer.cell();
        let doc = self.session.document();
        let (area, content_columns, total) = self.content_metrics();
        let screen_top = self.renderer.live_screen_top(doc, content_columns)?;
        let x = self
            .renderer
            .content_left()
            .saturating_add(u32::try_from(col).ok()?.saturating_mul(cw));
        let in_flow =
            u64::from(screen_top) + u64::try_from(row).ok()?.saturating_mul(u64::from(ch));
        let in_view = in_flow.checked_sub(u64::from(self.scroll.top(total, area)))?;
        let in_view = u32::try_from(in_view).ok()?;
        (in_view < area).then(|| (x, HEADER_ROWS.saturating_mul(ch).saturating_add(in_view)))
    }

    /// Move the keyboard's link focus to the next (or previous) link on the
    /// screen, in reading order, wrapping at the ends, and show it selected.
    /// Returns whether a link is now focused.
    #[cfg(feature = "links-clipboard")]
    pub fn focus_link(&mut self, forward: bool) -> bool {
        self.follow();
        let all = self.link_stops();
        if all.is_empty() {
            self.clear_link_focus();
            return false;
        }
        let at = self
            .links
            .focus
            .as_ref()
            .and_then(|f| all.iter().position(|stop| stop == f));
        let n = all.len();
        let next = match (at, forward) {
            (Some(i), true) => (i + 1) % n,
            (Some(i), false) => (i + n - 1) % n,
            (None, true) => 0,
            (None, false) => n - 1,
        };
        let stop = all[next].clone();
        self.select_cells(stop.first, stop.last);
        self.links.focus = Some(stop);
        self.view_moves = self.view_moves.wrapping_add(1);
        true
    }

    /// The links on the live screen in reading order, a soft-wrapped link as
    /// one stop from where it starts to where it ends.
    #[cfg(feature = "links-clipboard")]
    fn link_stops(&self) -> Vec<LinkStop> {
        let Some(Block::Grid(live)) = self.session.document().blocks().last() else {
            return Vec::new();
        };
        let screen = live.screen();
        let history = screen.max_view_scroll();
        let mut stops: Vec<LinkStop> = Vec::new();
        for row in 0..screen.rows() {
            for hit in crate::linkhit::row_links(screen, row) {
                let continues = stops.last().is_some_and(|prev| {
                    prev.last.0 + 1 == row
                        && prev.last.1 == screen.columns()
                        && hit.columns.start == 0
                        && prev.hit.target == hit.target
                        && prev.hit.visible == hit.visible
                        && !screen.alt_active()
                        && screen.history_line_wrapped(history + prev.last.0)
                });
                if continues {
                    if let Some(prev) = stops.last_mut() {
                        prev.last = (row, hit.columns.end);
                    }
                } else {
                    stops.push(LinkStop {
                        first: (row, hit.columns.start),
                        last: (row, hit.columns.end),
                        hit,
                    });
                }
            }
        }
        stops
    }

    /// Select from cell `(row, column)` `from` to the cell edge `to`, as the
    /// pointer would drag.
    #[cfg(feature = "links-clipboard")]
    fn select_cells(&mut self, from: (usize, usize), to: (usize, usize)) {
        let (Some((x0, y0)), Some((x1, y1))) =
            (self.live_pixel(from.1, from.0), self.live_pixel(to.1, to.0))
        else {
            return;
        };
        self.begin_selection(x0 + 1, y0 + 1);
        self.extend_selection(x1, y1 + 1);
        self.selecting = false;
    }

    /// Drop the keyboard's link focus and the selection that shows it.
    #[cfg(feature = "links-clipboard")]
    fn clear_link_focus(&mut self) {
        if self.links.focus.take().is_some() {
            self.clear_selection();
            self.view_moves = self.view_moves.wrapping_add(1);
        }
    }

    /// The links in the rows the window shows now, top down, a soft-wrapped link
    /// once: the same viewport the rows come from, so what a reader is told and
    /// what it can act on are what is on the screen, scrolled back or not.
    #[cfg(feature = "links-clipboard")]
    #[must_use]
    pub fn view_links(&self) -> Vec<ViewLink> {
        let Some(Block::Grid(live)) = self.session.document().blocks().last() else {
            return Vec::new();
        };
        let (area, content_columns, total) = self.content_metrics();
        let lines = self.renderer.view_row_lines(
            self.session.document(),
            content_columns,
            self.scroll.top(total, area),
            area,
        );
        let screen = live.screen();
        let history = i64::try_from(live.history_rows()).unwrap_or(i64::MAX);
        let columns = live.size().0;
        let focus = self.links.focus.as_ref();
        let mut out: Vec<ViewLink> = Vec::new();
        for (i, line) in lines.into_iter().enumerate() {
            let Some(row) = line else { continue };
            for hit in self.hits_in_live_row(row) {
                // A link goes on from the row above only across a real soft
                // wrap: the row above wrapped, the link filled it to the last
                // column and this row starts with the same link.
                let continues = out.last().is_some_and(|prev| {
                    prev.last_view_row + 1 == i
                        && prev.last_line + 1 == row
                        && hit.columns.start == 0
                        && prev.hit.columns.end == columns
                        && prev.hit.target == hit.target
                        && prev.hit.visible == hit.visible
                        && !screen.alt_active()
                        && screen.history_line_wrapped(
                            usize::try_from(history + prev.last_line).unwrap_or(usize::MAX),
                        )
                });
                if continues {
                    if let Some(prev) = out.last_mut() {
                        prev.last_view_row = i;
                        prev.last_line = row;
                        prev.hit.columns = hit.columns;
                    }
                    continue;
                }
                let focused = focus.is_some_and(|f| {
                    i64::try_from(f.first.0).is_ok_and(|r| r == row)
                        && f.first.1 == hit.columns.start
                });
                out.push(ViewLink {
                    view_row: i,
                    last_view_row: i,
                    first: (row, hit.columns.start),
                    last_line: row,
                    hit,
                    focused,
                });
            }
        }
        out
    }

    /// Ask about the `place`th link of [`App::view_links`], as a press or Enter
    /// on it does: the terminal's question comes up and nothing opens. Returns
    /// whether there is one.
    #[cfg(feature = "links-clipboard")]
    pub fn ask_about_view_link(&mut self, place: usize) -> bool {
        let Some(link) = self.view_links().into_iter().nth(place) else {
            return false;
        };
        self.clear_link_focus();
        self.links.prompt = Some(crate::linkprompt::Prompt::for_hit(&link.hit));
        self.links.fit.take();
        self.links.scroll = 0;
        self.view_moves = self.view_moves.wrapping_add(1);
        true
    }

    /// Focus the `place`th link of [`App::view_links`] with the keyboard, as Next
    /// Link would, when it is a link of the live screen. Returns whether it is.
    #[cfg(feature = "links-clipboard")]
    pub fn focus_view_link(&mut self, place: usize) -> bool {
        let Some(link) = self.view_links().into_iter().nth(place) else {
            return false;
        };
        let Ok(row) = usize::try_from(link.first.0) else {
            return false;
        };
        let Some(at) = self
            .link_stops()
            .iter()
            .position(|stop| stop.first == (row, link.first.1))
        else {
            return false;
        };
        self.follow();
        let Some(stop) = self.link_stops().into_iter().nth(at) else {
            return false;
        };
        self.select_cells(stop.first, stop.last);
        self.links.focus = Some(stop);
        self.view_moves = self.view_moves.wrapping_add(1);
        true
    }

    /// The link the keyboard has focused, if any.
    #[cfg(feature = "links-clipboard")]
    #[must_use]
    pub fn focused_link(&self) -> Option<&crate::linkhit::Hit> {
        self.links.focus.as_ref().map(|stop| &stop.hit)
    }

    /// The user pressed the link modifier with the primary button at pixel
    /// `(x, y)`. Over a link, the terminal asks before anything opens, and the
    /// press is the terminal's, not the program's: returns `true`. Nothing is
    /// opened here.
    #[cfg(feature = "links-clipboard")]
    pub fn link_press(&mut self, x: u32, y: u32) -> bool {
        if self.links.prompt.is_some() {
            return self.prompt_click(x, y);
        }
        let Some(hit) = self.link_at(x, y) else {
            return false;
        };
        self.links.prompt = Some(crate::linkprompt::Prompt::for_hit(&hit));
        self.links.fit.take();
        self.links.scroll = 0;
        self.links.press_down = true;
        self.view_moves = self.view_moves.wrapping_add(1);
        true
    }

    /// A press at pixel `(x, y)` while a link prompt is shown. A press on the
    /// open button opens, on the cancel button or away from the box closes,
    /// and elsewhere on the box does nothing. Returns whether the press was
    /// the prompt's.
    #[cfg(feature = "links-clipboard")]
    pub fn prompt_click(&mut self, x: u32, y: u32) -> bool {
        use crate::raster::PromptHit;
        let Some(prompt) = &self.links.prompt else {
            return false;
        };
        self.links.press_down = true;
        match self.with_prompt_renderer(prompt, |r| {
            r.link_prompt_at(self.width, self.height, prompt, self.links.scroll, x, y)
        }) {
            PromptHit::Open => {
                let _ = self.answer_link(true);
            }
            PromptHit::Cancel | PromptHit::Outside => {
                let _ = self.answer_link(false);
            }
            PromptHit::Box => {}
        }
        true
    }

    /// The user answered the link prompt: `true` to open, `false` to close it.
    /// Returns whether a link was handed to the system. A prompt that only
    /// informs never opens.
    ///
    /// # Errors
    ///
    /// Returns why the system opener could not be started.
    #[cfg(feature = "links-clipboard")]
    pub fn answer_link(&mut self, open: bool) -> std::io::Result<bool> {
        let Some(prompt) = self.links.prompt.take() else {
            return Ok(false);
        };
        self.links.fit.take();
        self.view_moves = self.view_moves.wrapping_add(1);
        if open && prompt.purpose == crate::linkprompt::Purpose::Copy {
            // Only the checked target the question showed is copied, never the
            // text the link displayed, and only after a yes.
            return match prompt.copy_text() {
                Some(text) if self.links.clipboard.set_text(text) => Ok(false),
                Some(_) => Err(std::io::Error::other("the clipboard could not be written")),
                None => Ok(false),
            };
        }
        match (open, prompt.target()) {
            (true, Some(target)) => self.links.opener.open(target).map(|()| true),
            _ => Ok(false),
        }
    }

    /// Ask about the link the last right click was on, which a menu item chose.
    /// Asking never opens or copies by itself: the terminal's question comes
    /// first, every time.
    #[cfg(feature = "links-clipboard")]
    fn ask_about_menu_link(&mut self, purpose: crate::linkprompt::Purpose) -> Outcome {
        let Some(hit) = self.menu.link.take() else {
            return Outcome::Nothing;
        };
        self.ask_about_link(&hit, purpose);
        Outcome::Redraw
    }

    /// Ask the user about `hit` for `purpose`: the terminal's question comes up
    /// and nothing opens or is copied until it is answered.
    #[cfg(feature = "links-clipboard")]
    fn ask_about_link(&mut self, hit: &crate::linkhit::Hit, purpose: crate::linkprompt::Purpose) {
        self.links.prompt = Some(match purpose {
            crate::linkprompt::Purpose::Open => crate::linkprompt::Prompt::for_hit(hit),
            crate::linkprompt::Purpose::Copy => crate::linkprompt::Prompt::for_copy(hit),
        });
        self.links.fit.take();
        self.links.scroll = 0;
        self.view_moves = self.view_moves.wrapping_add(1);
    }

    /// Open the context menu at pixel `(x, y)`, turned on for what is true now
    /// (Copy needs a selection, Paste needs `can_paste`). Returns whether it
    /// opened: it does not while a link question is on screen, which owns the
    /// input. A menu already open moves to the new point.
    pub fn open_context_menu(&mut self, x: u32, y: u32, can_paste: bool) -> bool {
        #[cfg(feature = "links-clipboard")]
        if self.links.prompt.is_some() {
            return false;
        }
        let state = self.context_state(x, y, can_paste);
        self.menu.open = Some(crate::contextmenu::ContextMenu::new((x, y), state));
        self.menu.fit.take();
        self.menu.press_down = true;
        self.view_moves = self.view_moves.wrapping_add(1);
        true
    }

    /// What the context menu offers for a right click at pixel `(x, y)`: Copy
    /// needs a selection, Paste needs `can_paste`, and over a link, on the grid
    /// or written in a rich block, Open Link and Copy Address are added, on only
    /// when the terminal would act on the link's target. The link is remembered for the choice that follows, whether
    /// the menu is the terminal's own or the system's.
    pub fn context_state(
        &mut self,
        x: u32,
        y: u32,
        can_paste: bool,
    ) -> crate::contextmenu::ContextState {
        use crate::contextmenu::LinkItems;
        #[cfg(feature = "links-clipboard")]
        let link = {
            let hit = self.menu_link_at(x, y);
            let items = match &hit {
                None => LinkItems::Absent,
                Some(hit) => match crate::link::check(&hit.target, &hit.visible) {
                    crate::link::Verdict::Confirm(_) => LinkItems::On,
                    _ => LinkItems::Off,
                },
            };
            self.menu.link = hit;
            items
        };
        #[cfg(not(feature = "links-clipboard"))]
        let link = {
            let _ = (x, y);
            LinkItems::Absent
        };
        crate::contextmenu::ContextState {
            can_copy: self.has_selection(),
            can_paste,
            link,
            settings: crate::contextmenu::OFFERS_SETTINGS,
        }
    }

    /// The context menu the terminal is drawing, if one is open.
    #[must_use]
    pub fn context_menu(&self) -> Option<&crate::contextmenu::ContextMenu> {
        self.menu.open.as_ref()
    }

    /// Where the context menu is drawn and each entry's rectangle, if it is open.
    #[must_use]
    pub fn context_menu_box(&self) -> Option<crate::raster::MenuBox> {
        let menu = self.menu.open.as_ref()?;
        Some(with_fit(
            &self.renderer,
            self.scale,
            self.base_scale,
            &self.menu.fit,
            |r| {
                r.context_menu_box(self.width, self.height, menu)
                    .fits(self.width, self.height)
            },
            |r| r.context_menu_box(self.width, self.height, menu),
        ))
    }

    /// The action the user chose from the context menu, once, for the window to
    /// carry out. The menu is closed by then.
    pub fn take_menu_choice(&mut self) -> Option<Action> {
        self.menu.choice.take()
    }

    /// A press at pixel `(x, y)` while the context menu is open. A press on an
    /// entry that is on chooses it; on one that is off, on a separator or on the
    /// border it does nothing; anywhere else it closes the menu and goes no
    /// further. Returns whether the press was the menu's (it always is while the
    /// menu is open).
    pub fn menu_click(&mut self, x: u32, y: u32) -> bool {
        use crate::raster::MenuHit;
        let Some(menu) = &self.menu.open else {
            return false;
        };
        self.menu.press_down = true;
        match with_fit(
            &self.renderer,
            self.scale,
            self.base_scale,
            &self.menu.fit,
            |r| {
                r.context_menu_box(self.width, self.height, menu)
                    .fits(self.width, self.height)
            },
            |r| r.context_menu_at(self.width, self.height, menu, x, y),
        ) {
            MenuHit::Item(i) => {
                if let Some(action) = menu.action_at(i) {
                    self.menu.choice = Some(action);
                    self.menu.open = None;
                }
            }
            MenuHit::Box => {}
            MenuHit::Outside => self.menu.open = None,
        }
        self.view_moves = self.view_moves.wrapping_add(1);
        true
    }

    /// Close the context menu without choosing. Returns whether one was open.
    pub fn close_context_menu(&mut self) -> bool {
        let was = self.menu.open.take().is_some();
        if was {
            self.view_moves = self.view_moves.wrapping_add(1);
        }
        was
    }

    /// The pointer moved to `(x, y)` while the context menu is open: the entry
    /// under it is highlighted. Returns whether the highlight changed.
    fn menu_hover(&mut self, x: u32, y: u32) -> bool {
        use crate::raster::MenuHit;
        let Some(menu) = &mut self.menu.open else {
            return false;
        };
        let at = match with_fit(
            &self.renderer,
            self.scale,
            self.base_scale,
            &self.menu.fit,
            |r| {
                r.context_menu_box(self.width, self.height, menu)
                    .fits(self.width, self.height)
            },
            |r| r.context_menu_at(self.width, self.height, menu, x, y),
        ) {
            MenuHit::Item(i) => Some(i),
            MenuHit::Box | MenuHit::Outside => None,
        };
        let changed = menu.set_hover(at);
        self.sync_menu_page();
        changed
    }

    /// Keep the page of a menu taller than the window where the highlighted
    /// entry is on it.
    fn sync_menu_page(&mut self) {
        let Some(shown) = self.context_menu_box() else {
            return;
        };
        if shown.scrolls
            && let Some(menu) = &mut self.menu.open
        {
            menu.set_first(shown.first);
        }
    }

    /// Move the page of a menu taller than the window by `by` entries, taking
    /// the highlight off so it does not hold the page. Returns whether the page
    /// moved.
    fn scroll_menu(&mut self, by: isize) -> bool {
        let Some(shown) = self.context_menu_box() else {
            return false;
        };
        if !shown.scrolls {
            return false;
        }
        let next = isize::try_from(shown.first)
            .unwrap_or(0)
            .saturating_add(by)
            .max(0);
        let next = usize::try_from(next).unwrap_or(0);
        if let Some(menu) = &mut self.menu.open {
            menu.set_hover(None);
            menu.set_first(next);
        }
        let after = self.context_menu_box().map_or(shown.first, |b| b.first);
        if after != shown.first {
            self.view_moves = self.view_moves.wrapping_add(1);
        }
        self.sync_menu_page();
        after != shown.first
    }

    /// A key while the context menu is open: Up and Down move the highlight,
    /// Enter chooses it, Escape closes the menu, and nothing reaches the program.
    fn menu_key(&mut self, key: Key) {
        let Some(menu) = &mut self.menu.open else {
            return;
        };
        match key {
            Key::Up => menu.step(false),
            Key::Down | Key::Tab => menu.step(true),
            Key::Enter | Key::KeypadEnter => {
                if let Some(action) = menu.chosen() {
                    self.menu.choice = Some(action);
                    self.menu.open = None;
                }
            }
            Key::Escape => self.menu.open = None,
            _ => {}
        }
        self.sync_menu_page();
        self.view_moves = self.view_moves.wrapping_add(1);
    }

    /// A press in the input box while it edits puts the caret at the cell
    /// pressed. Returns whether the box changed.
    fn click_box(&mut self, x: u32, y: u32) -> bool {
        if self.input_mode() != Mode::Editing {
            return false;
        }
        let (cell_w, cell_h) = self.renderer.cell();
        let (columns, rows) = window_cells(self.width, self.height, &self.renderer);
        let win = window_for_box(columns, rows, self.box_rows);
        let top = win.editor_row * cell_h;
        let left = self.renderer.content_left() + 3 * cell_w;
        let inside = y >= top && y < (win.editor_row + win.editor_rows) * cell_h;
        if !inside || x < left || cell_h == 0 || cell_w == 0 {
            return false;
        }
        let row = ((y - top) / cell_h) as usize;
        let column = ((x - left) / cell_w) as usize;
        let view = self.input_view();
        let first = view.visible_first_line((self.box_rows.saturating_sub(1) as usize).max(1));
        let line = (first + row).min(view.lines.len().saturating_sub(1));
        self.input
            .set_caret_at(line, view.character_at_cell(line, column));
        true
    }

    /// Whether a pane of `width` by `height` pixels would give its program at
    /// least `columns` by `rows` cells, counted as `resize` counts them.
    #[must_use]
    pub fn pane_has(&self, width: u32, height: u32, columns: usize, rows: usize) -> bool {
        let (across, down) = window_cells(width, height, &self.renderer);
        let (across, down) = block_cells_for(across, down, self.box_rows);
        across >= columns && down >= rows
    }

    /// The height of a cell in pixels.
    #[must_use]
    pub fn cell_height(&self) -> u32 {
        self.renderer.cell().1
    }

    /// The size in pixels the app was last given to draw in.
    #[must_use]
    pub fn size(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    /// The width of a cell in pixels.
    #[must_use]
    pub fn cell_width(&self) -> u32 {
        self.renderer.cell().0
    }

    /// Add the terminal-owned tab strip above this tab's contents.
    #[must_use]
    pub fn view_with_tabs(&self, titles: &[String], active: usize, height: u32) -> Frame {
        self.tabs_over(&self.view(), titles, active, height)
    }

    /// Put the tab strip above `content`, which is the tab's whole drawing: one
    /// pane's view, or [`compose_panes`](Self::compose_panes).
    #[must_use]
    pub fn tabs_over(
        &self,
        content: &Frame,
        titles: &[String],
        active: usize,
        height: u32,
    ) -> Frame {
        self.renderer.with_tabs(content, titles, active, height)
    }

    /// Draw `views`, one per pane, in the places `layout` gives them in an area
    /// of `size`, with the dividers between and a mark on the pane `focus`.
    #[must_use]
    pub fn compose_panes(
        &self,
        size: (u32, u32),
        layout: &crate::panes::Layout,
        views: &[Frame],
        focus: usize,
    ) -> Frame {
        self.renderer.compose_panes(size, layout, views, focus)
    }

    /// The content area's height in pixels, the columns it is drawn in and the
    /// height of the flow of blocks it shows.
    fn content_metrics(&self) -> (u32, usize, u32) {
        let (columns, rows) = window_cells(self.width, self.height, &self.renderer);
        let win = window_for_box(columns, rows, self.box_rows);
        let area = win
            .editor_row
            .saturating_sub(HEADER_ROWS)
            .saturating_mul(self.renderer.cell().1);
        let content_columns = usize::try_from(win.cols.saturating_sub(GUTTER_COLUMNS)).unwrap_or(1);
        let total = self
            .renderer
            .content_height(self.session.document(), content_columns);
        (area, content_columns, total)
    }

    /// The cell of the live grid block under pixel `(x, y)`, from 0, or `None`
    /// when the pointer is not over it. The live block is the newest block,
    /// when it is a grid: the one the program writes to. Its place is the one the
    /// renderer gives it in the flow, less how far the view is scrolled, so a
    /// pointer over scrolled-away output is not over the live block.
    #[must_use]
    pub fn live_cell(&self, x: u32, y: u32) -> Option<(u32, u32)> {
        let (col, row) = self.live_point(x, y)?;
        let Some(Block::Grid(live)) = self.session.document().blocks().last() else {
            return None;
        };
        let rows = i64::try_from(live.size().1).ok()?;
        (0..rows)
            .contains(&row)
            .then(|| (col, u32::try_from(row).unwrap_or(0)))
    }

    /// The column and row of the live grid under pixel `(x, y)`, where a row
    /// above the screen is negative: it is a line of the scrollback.
    fn live_point(&self, x: u32, y: u32) -> Option<(u32, i64)> {
        let (cw, ch) = self.renderer.cell();
        let (cw, ch) = (cw.max(1), ch.max(1));
        let doc = self.session.document();
        let Some(Block::Grid(live)) = doc.blocks().last() else {
            return None;
        };
        let (area, content_columns, total) = self.content_metrics();
        let content_x = self.renderer.content_left();
        let content_y = HEADER_ROWS.saturating_mul(ch);
        let px = x.checked_sub(content_x)?;
        let py = y.checked_sub(content_y)?;
        if py >= area {
            return None;
        }
        let screen_top = self.renderer.live_screen_top(doc, content_columns)?;
        let in_flow = i64::from(py) + i64::from(self.scroll.top(total, area));
        let py = in_flow - i64::from(screen_top);
        let col = px / cw;
        (col < u32::try_from(live.size().0).ok()?).then_some((col, py.div_euclid(i64::from(ch))))
    }

    /// Whether a press of the primary button at `(x, y)` selects text. It does
    /// unless the program asked for mouse reports and the live block is where
    /// the press is; holding Shift always selects, as in other terminals.
    fn pointer_selects(&self, x: u32, y: u32, held: Held) -> bool {
        if held.shift {
            return true;
        }
        let reporting = self
            .live_modes()
            .is_some_and(|m| m.tracking != crate::mouse::MouseTracking::Off);
        !(reporting && self.live_cell(x, y).is_some())
    }

    /// Whether a right click at `(x, y)` is the terminal's, to open its context
    /// menu. It is unless the program asked for mouse reports and the live block
    /// is where the click is; holding Shift always opens the menu, as Shift
    /// always selects.
    #[must_use]
    pub fn owns_context_click(&self, x: u32, y: u32, held: Held) -> bool {
        self.pointer_selects(x, y, held)
    }

    /// Whether a middle click at `(x, y)` is the terminal's, to paste the
    /// primary selection on Linux. It is by the same rule as a right click:
    /// unless the program asked for mouse reports and the live block is where
    /// the click is, in which case the program gets it; holding Shift always
    /// takes it back.
    #[must_use]
    pub fn owns_middle_click(&self, x: u32, y: u32, held: Held) -> bool {
        self.pointer_selects(x, y, held)
    }

    /// The columns of the content area, in cells.
    fn content_columns(&self) -> usize {
        let (columns, rows) = window_cells(self.width, self.height, &self.renderer);
        let win = window_for_box(columns, rows, self.box_rows);
        usize::try_from(win.cols.saturating_sub(GUTTER_COLUMNS)).unwrap_or(1)
    }

    /// The selectable lines of the window's content.
    fn flow(&self) -> Vec<select::FlowLine> {
        self.renderer
            .flow(self.session.document(), self.content_columns())
    }

    /// The place in the flow nearest pixel `(x, y)`. With `inside` the pixel
    /// must be in the content area; without it, a pixel outside is moved to
    /// the nearest line, so a drag past an edge still selects.
    fn pos_at(&self, lines: &[select::FlowLine], x: u32, y: u32, inside: bool) -> Option<Pos> {
        let (cx, cy) = if inside {
            self.flow_pixel(x, y)?
        } else {
            self.flow_pixel_clamped(x, y)
        };
        let line = lines
            .iter()
            .position(|l| cy >= l.top && cy < l.top + l.height)
            .or_else(|| {
                if inside {
                    // Below the end of the flow, in the content area: the
                    // last line, so a press under the newest output and a drag
                    // up select it.
                    let last = lines.len().checked_sub(1)?;
                    return (cy >= lines[last].top + lines[last].height).then_some(last);
                }
                // The line nearest the pixel row.
                lines
                    .iter()
                    .enumerate()
                    .min_by_key(|(_, l)| {
                        if cy < l.top {
                            l.top - cy
                        } else {
                            cy.saturating_sub(l.top + l.height - 1)
                        }
                    })
                    .map(|(i, _)| i)
            })?;
        let l = &lines[line];
        let col = self.renderer.char_at(l, cx.saturating_sub(l.left));
        Some(Pos { line, col })
    }

    /// Pixel `(x, y)` of the window as a place in the flow: pixels from the
    /// content area's left, and from the top of the flow with the view's
    /// scroll added. `None` outside the content area.
    fn flow_pixel(&self, x: u32, y: u32) -> Option<(u32, u32)> {
        let (_, ch) = self.renderer.cell();
        let (columns, rows) = window_cells(self.width, self.height, &self.renderer);
        let win = window_for_box(columns, rows, self.box_rows);
        let content_y = HEADER_ROWS.saturating_mul(ch);
        let area_bottom = win.editor_row.saturating_mul(ch);
        if x < self.renderer.content_left() || y < content_y || y >= area_bottom {
            return None;
        }
        Some(self.flow_pixel_clamped(x, y))
    }

    /// As [`flow_pixel`](Self::flow_pixel), with a pixel outside the content
    /// area moved to its edge.
    fn flow_pixel_clamped(&self, x: u32, y: u32) -> (u32, u32) {
        let (_, ch) = self.renderer.cell();
        let content_y = HEADER_ROWS.saturating_mul(ch);
        // The pixel row in the flow: the row in the area, plus how far the view is scrolled.
        let (area, _, total) = self.content_metrics();
        let cy = y
            .saturating_sub(content_y)
            .saturating_add(self.scroll.top(total, area));
        (x.saturating_sub(self.renderer.content_left()), cy)
    }

    fn begin_selection(&mut self, x: u32, y: u32) {
        let lines = self.flow();
        let had = self.selection.take().is_some();
        // A selection the pointer makes is not the keyboard's focused link.
        #[cfg(feature = "links-clipboard")]
        {
            self.links.focus = None;
        }
        match self.pos_at(&lines, x, y, true) {
            Some(p) => {
                self.selection = Some(Selection { anchor: p, head: p });
                self.selecting = true;
                self.selection_changed = true;
            }
            None => self.selection_changed |= had,
        }
    }

    fn extend_selection(&mut self, x: u32, y: u32) {
        let lines = self.flow();
        let Some(p) = self.pos_at(&lines, x, y, false) else {
            return;
        };
        if let Some(sel) = &mut self.selection
            && sel.head != p
        {
            sel.head = p;
            self.selection_changed = true;
        }
    }

    fn end_selection(&mut self, x: u32, y: u32) {
        self.extend_selection(x, y);
        self.selecting = false;
        // A press and release in one place selects nothing.
        if self.selection.is_some_and(|s| s.is_empty()) {
            self.selection = None;
            self.selection_changed = true;
        } else if self.selection.is_some() {
            self.copy_pending = self.copy_on_select;
            self.selection_finished = true;
        }
    }

    /// Choose whether a finished mouse selection is copied at once.
    pub fn set_copy_on_select(&mut self, on: bool) {
        self.copy_on_select = on;
    }

    /// Whether a mouse selection just finished and the setting asks for it to
    /// be copied. The caller then does a copy, which has the same rules as an
    /// explicit one. Only a selection the terminal itself made is ever
    /// reported: a program that asked for mouse reports gets the clicks and no
    /// selection is made.
    pub fn take_copy_on_select(&mut self) -> bool {
        std::mem::take(&mut self.copy_pending)
    }

    /// Whether a mouse selection just finished, whatever the copy setting. On
    /// Linux the window then puts it in the primary selection, through a copy
    /// with the same rules as an explicit one. As with
    /// [`take_copy_on_select`](Self::take_copy_on_select), only a selection the
    /// terminal made with the mouse counts: not select all, and not a click.
    pub fn take_finished_selection(&mut self) -> bool {
        std::mem::take(&mut self.selection_finished)
    }

    /// Whether the selection changed since the last call, so the window draws
    /// again. The pointer calls report only what they sent to the program.
    pub fn take_selection_redraw(&mut self) -> bool {
        std::mem::take(&mut self.selection_changed)
    }

    /// The text of the selection as a copy would carry it, or `None` if
    /// nothing is selected.
    #[must_use]
    pub fn selected_text(&self) -> Option<String> {
        let sel = self.selection?;
        // A link the keyboard focused copies as the text on the screen now, with
        // the grid's own text rules, minus the breaks where the terminal wrapped
        // it over rows (a link has no line break of its own). A focus whose link
        // is gone copies what is selected, like any selection.
        #[cfg(feature = "links-clipboard")]
        if self.links.focus_is_current(&self.link_stops()) {
            return select::copy_selection(&self.flow(), &sel).map(|c| c.text.replace('\n', ""));
        }
        select::copy_selection(&self.flow(), &sel).map(|c| c.text)
    }

    /// Whether a mouse selection is being dragged out now.
    #[must_use]
    pub fn is_selecting(&self) -> bool {
        self.selecting
    }

    /// Whether any text is selected.
    #[must_use]
    pub fn has_selection(&self) -> bool {
        self.selection.is_some_and(|s| !s.is_empty())
    }

    /// Drop the selection. Returns whether there was one.
    pub fn clear_selection(&mut self) -> bool {
        self.selecting = false;
        let had = self.selection.take().is_some();
        self.selection_changed |= had;
        had
    }

    /// Whether input changed the view since the last call, for the window to
    /// draw again after an edit or a scroll.
    pub fn take_view_changed(&mut self) -> bool {
        std::mem::take(&mut self.view_moves) > 0
    }

    /// The text of the grid rows the window shows in its content area, top
    /// down. The same rows the view paints, so what a test or a search reads is
    /// what the user sees.
    #[must_use]
    pub fn visible_text(&self) -> Vec<String> {
        let (area, columns, total) = self.content_metrics();
        self.renderer.view_rows(
            self.session.document(),
            columns,
            self.scroll.top(total, area),
            area,
        )
    }

    /// Where the view is along the output.
    #[must_use]
    pub fn scroll(&self) -> Scroll {
        self.scroll
    }

    /// Whether the view is at the bottom, following new output.
    #[must_use]
    pub fn following(&self) -> bool {
        let (area, _, total) = self.content_metrics();
        self.scroll.at_bottom(total, area)
    }

    /// Whether the view is at the oldest output.
    #[must_use]
    pub fn at_top(&self) -> bool {
        let (area, _, total) = self.content_metrics();
        self.scroll.top(total, area) == 0 && total > area
    }

    /// Scroll the view by `pixels`: up for a positive value, down for a negative
    /// one. Returns whether the view moved, so the window knows to draw again.
    pub fn scroll_pixels(&mut self, pixels: i64) -> bool {
        self.glide.cancel();
        self.move_view(pixels)
    }

    fn move_view(&mut self, pixels: i64) -> bool {
        let (area, _, total) = self.content_metrics();
        let next = self.scroll.up(total, area, pixels);
        let moved = next.top(total, area) != self.scroll.top(total, area);
        self.scroll = next;
        self.view_moves += u32::from(moved);
        moved
    }

    /// Ease the view by `pixels` over the next frames: up for a positive value.
    /// A move toward a stop the view is already at is dropped. Returns whether
    /// there is movement to draw, which the next [`tick`](Self::tick) gives.
    fn glide_pixels(&mut self, pixels: i64) -> bool {
        let (area, _, total) = self.content_metrics();
        let blocked = (pixels > 0 && self.scroll.top(total, area) == 0)
            || (pixels < 0 && self.scroll.at_bottom(total, area));
        if blocked {
            self.glide.cancel();
            return false;
        }
        self.glide.add(pixels);
        self.glide.is_moving()
    }

    /// Turn the input box on or off (the `input_box` setting). Off, keys at
    /// the prompt go to the shell as typed and the cursor sits on the prompt
    /// line. A line already in the box is kept, and the box stays until it is
    /// sent: the change takes effect at the next prompt. Returns whether the
    /// window must draw again.
    pub fn set_input_box(&mut self, on: bool) -> bool {
        let rows = self.box_rows;
        self.input.set_inline(!on);
        self.sync_box();
        rows != self.box_rows
    }

    /// Whether wheel steps ease the view (the default) or jump it.
    pub fn set_smooth_scroll(&mut self, on: bool) {
        self.smooth_scroll = on;
        if !on || self.reduce_motion {
            self.glide.cancel();
        }
    }

    /// Whether the system asks for less motion. While it does, the wheel jumps
    /// whatever `smooth_scroll` says and a blinking cursor stays on. Returns
    /// whether a frame needs drawing.
    pub fn set_reduce_motion(&mut self, on: bool) -> bool {
        if self.reduce_motion == on {
            return false;
        }
        // A blinking cursor caught in its off half comes back on: that needs a frame.
        let redraw = on && !self.cursor_phase && self.cursor_blinks();
        self.reduce_motion = on;
        if on {
            self.glide.cancel();
            self.cursor_phase = true;
        }
        redraw
    }

    /// Whether a wheel's move is still easing the view.
    #[must_use]
    pub fn is_gliding(&self) -> bool {
        self.glide.is_moving()
    }

    /// Scroll the view by `rows` rows of text: up for a positive value.
    pub fn scroll_rows(&mut self, rows: i32) -> bool {
        self.scroll_pixels(i64::from(rows) * i64::from(self.renderer.cell().1))
    }

    /// Scroll the view by a page, up or down.
    pub fn scroll_page(&mut self, up: bool) -> bool {
        self.glide.cancel();
        let (area, _, total) = self.content_metrics();
        let next = self.scroll.page(total, area, self.renderer.cell().1, up);
        let moved = next.top(total, area) != self.scroll.top(total, area);
        self.scroll = next;
        self.view_moves += u32::from(moved);
        moved
    }

    /// Scroll to the oldest output (`true`) or back to the newest.
    pub fn scroll_end(&mut self, top: bool) -> bool {
        self.glide.cancel();
        let (area, _, total) = self.content_metrics();
        let next = if top {
            Scroll::to_top(total, area)
        } else {
            Scroll::Follow
        };
        let moved = next.top(total, area) != self.scroll.top(total, area);
        self.scroll = next;
        self.view_moves += u32::from(moved);
        moved
    }

    /// A button went down at pixel `(x, y)`. If it is over the live grid block
    /// and the program asked for mouse reports, the report is sent. Returns
    /// whether anything was sent.
    ///
    /// # Errors
    ///
    /// Returns the write error.
    pub fn mouse_press(&mut self, x: u32, y: u32, b: Button, held: Held) -> std::io::Result<bool> {
        if self.menu.open.is_some() {
            // The menu owns the press: it picks an entry or closes, and the
            // program hears nothing of it.
            let _ = self.menu_click(x, y);
            return Ok(true);
        }
        self.menu.press_down = false;
        #[cfg(feature = "links-clipboard")]
        {
            if self.links.prompt.is_some() {
                return Ok(false);
            }
            self.links.press_down = false;
        }
        if held.shift {
            // Shift is the terminal's: it selects, as in other terminals, and
            // the program is told nothing of the press. The reporter is not
            // given it either, so it holds no button and no release is sent
            // for it later.
            if b == Button::Left {
                self.begin_selection(x, y);
            }
            return Ok(false);
        }
        if b == Button::Left && self.pointer_selects(x, y, held) {
            self.begin_selection(x, y);
        }
        let Some(cell) = self.live_cell(x, y) else {
            return Ok(false);
        };
        let Some(modes) = self.live_modes() else {
            return Ok(false);
        };
        let report = self.mouse.press(modes, b, held, cell);
        self.send_report(report)
    }

    /// A button went up at pixel `(x, y)`, which may be outside the block.
    ///
    /// # Errors
    ///
    /// Returns the write error.
    pub fn mouse_release(
        &mut self,
        x: u32,
        y: u32,
        b: Button,
        held: Held,
    ) -> std::io::Result<bool> {
        if std::mem::take(&mut self.menu.press_down) {
            // The release of a press the menu took.
            return Ok(false);
        }
        #[cfg(feature = "links-clipboard")]
        if std::mem::take(&mut self.links.press_down) {
            // The release of a press the link prompt took.
            return Ok(false);
        }
        if b == Button::Left && self.selecting {
            self.end_selection(x, y);
            return Ok(false);
        }
        let cell = self.live_cell(x, y);
        let modes = self.live_modes().unwrap_or(crate::mouse::Modes {
            tracking: crate::mouse::MouseTracking::Off,
            sgr: false,
            wheel: false,
        });
        let report = self.mouse.release(modes, b, held, cell);
        self.send_report(report)
    }

    /// The pointer moved to pixel `(x, y)`.
    ///
    /// # Errors
    ///
    /// Returns the write error.
    pub fn mouse_move(&mut self, x: u32, y: u32, held: Held) -> std::io::Result<bool> {
        if self.menu.open.is_some() {
            return Ok(self.menu_hover(x, y));
        }
        #[cfg(feature = "links-clipboard")]
        if self.links.prompt.is_some() {
            return Ok(false);
        }
        if self.selecting {
            self.extend_selection(x, y);
            return Ok(false);
        }
        // A change of mark under the pointer asks for a redraw; a motion the
        // program asked to be told about is still reported.
        let hover = self.typed_mark_at(x, y);
        let hover_changed = hover != self.typed_hover;
        self.typed_hover = hover;
        let (Some(cell), Some(modes)) = (self.live_cell(x, y), self.live_modes()) else {
            return Ok(hover_changed);
        };
        let report = self.mouse.motion(modes, held, cell);
        Ok(self.send_report(report)? || hover_changed)
    }

    /// The wheel turned one step with the pointer at pixel `(x, y)`.
    ///
    /// # Errors
    ///
    /// Returns the write error.
    pub fn mouse_wheel(
        &mut self,
        x: u32,
        y: u32,
        step: Wheel,
        held: Held,
    ) -> std::io::Result<bool> {
        if self.menu.open.is_some() {
            return Ok(self.scroll_menu(if matches!(step, Wheel::Up) { -1 } else { 1 }));
        }
        self.wheel_step(x, y, step, held, false)
    }

    /// The wheel turned one step, as [`mouse_wheel`](Self::mouse_wheel), but a
    /// step that scrolls the output eases the view there over the next frames
    /// (see [`tick`](Self::tick)) unless smooth scrolling is off. A step the
    /// program is told of is sent at once. Returns whether to draw now.
    ///
    /// # Errors
    ///
    /// Returns the write error.
    pub fn mouse_wheel_glide(
        &mut self,
        x: u32,
        y: u32,
        step: Wheel,
        held: Held,
    ) -> std::io::Result<bool> {
        if self.menu.open.is_some() {
            return Ok(self.scroll_menu(if matches!(step, Wheel::Up) { -1 } else { 1 }));
        }
        self.wheel_step(x, y, step, held, self.smooth_scroll && !self.reduce_motion)
    }

    fn wheel_step(
        &mut self,
        x: u32,
        y: u32,
        step: Wheel,
        held: Held,
        glide: bool,
    ) -> std::io::Result<bool> {
        #[cfg(feature = "links-clipboard")]
        if self.links.prompt.is_some() {
            return Ok(self.scroll_prompt(if matches!(step, Wheel::Up) { -3 } else { 3 }, false));
        }
        if let (Some(cell), Some(modes)) = (self.live_cell(x, y), self.live_modes())
            && let Some(report) = Reporter::wheel(modes, step, held, cell)
        {
            return self.send_report(Some(report));
        }
        // The program did not ask for this wheel: it scrolls the output.
        let rows = i32::try_from(WHEEL_ROWS).unwrap_or(3);
        let rows = if matches!(step, Wheel::Up) {
            rows
        } else {
            -rows
        };
        if glide {
            let pixels = i64::from(rows) * i64::from(self.renderer.cell().1);
            Ok(self.glide_pixels(pixels))
        } else {
            Ok(self.scroll_rows(rows))
        }
    }

    /// The wheel or trackpad moved `pixels` with the pointer at pixel `(x, y)`:
    /// up for a positive value. A program that asked for wheel reports gets
    /// them, one step for each cell's height of movement; otherwise the output
    /// scrolls by exactly that many pixels.
    ///
    /// # Errors
    ///
    /// Returns the write error.
    pub fn wheel_pixels(
        &mut self,
        x: u32,
        y: u32,
        pixels: i64,
        held: Held,
    ) -> std::io::Result<bool> {
        if self.menu.open.is_some() {
            return Ok(pixels != 0 && self.scroll_menu(if pixels > 0 { -1 } else { 1 }));
        }
        if pixels == 0 {
            return Ok(false);
        }
        #[cfg(feature = "links-clipboard")]
        if self.links.prompt.is_some() {
            return Ok(self.scroll_prompt(if pixels > 0 { -3 } else { 3 }, false));
        }
        if let (Some(cell), Some(modes)) = (self.live_cell(x, y), self.live_modes()) {
            let step = if pixels > 0 { Wheel::Up } else { Wheel::Down };
            if Reporter::wheel(modes, step, held, cell).is_some() {
                let steps = (pixels.unsigned_abs() / u64::from(self.cell_height().max(1))).max(1);
                let mut sent = false;
                for _ in 0..steps.min(10) {
                    sent |= self.send_report(Reporter::wheel(modes, step, held, cell))?;
                }
                return Ok(sent);
            }
        }
        Ok(self.scroll_pixels(pixels))
    }

    /// The mouse modes the live block has on, as the program set them.
    fn asked_mouse_modes(&self) -> Option<crate::mouse::Modes> {
        match self.session.document().blocks().last() {
            Some(Block::Grid(g)) => Some(g.mouse_modes()),
            _ => None,
        }
    }

    /// The mouse modes in force: those the program asked for, while the process
    /// group that asked is still the one in front of the terminal. When the
    /// group has changed (the program was suspended or replaced, say by a shell)
    /// or the system cannot say, the program gets no reports.
    fn live_modes(&self) -> Option<crate::mouse::Modes> {
        let modes = self.asked_mouse_modes()?;
        Some(if self.reporting_allowed(self.reporting.mouse.group) {
            modes
        } else {
            crate::mouse::Modes {
                tracking: crate::mouse::MouseTracking::Off,
                sgr: false,
                wheel: false,
            }
        })
    }

    /// Whether the program that switched a reporting mode on (`grant`) is
    /// still the foreground group of its terminal (`tcgetpgrp`). Vacuously true
    /// when the mode is off or where there is no foreground group to ask.
    fn reporting_allowed(&self, grant: Grant) -> bool {
        if !cfg!(unix) {
            return true;
        }
        match grant {
            Grant::Unasked => true,
            Grant::Group(g) => self.session.foreground_group() == Some(g),
            Grant::Unknown => false,
        }
    }

    /// Whether the program has switched on bracketed paste and may still have it.
    fn bracketed_in_force(&self) -> bool {
        self.session.key_modes().bracketed_paste
            && self.reporting_allowed(self.reporting.paste.group)
    }

    /// Note a change in the reporting modes the program has on, and with each
    /// the foreground group at that moment: the one that asked for it.
    fn track_reporting(&mut self) {
        let paste = self.session.key_modes().bracketed_paste.then_some(());
        let mouse = self
            .asked_mouse_modes()
            .filter(|m| m.tracking != crate::mouse::MouseTracking::Off || m.wheel);
        let front = || match self.session.foreground_group() {
            Some(g) => Grant::Group(g),
            None => Grant::Unknown,
        };
        let (paste_group, mouse_group) = (front(), front());
        self.reporting.paste.note(paste, || paste_group);
        self.reporting.mouse.note(mouse, || mouse_group);
    }

    fn send_report(&mut self, report: Option<Vec<u8>>) -> std::io::Result<bool> {
        let Some(bytes) = report else {
            return Ok(false);
        };
        let sent = self.send(&bytes);
        self.note_input(&sent);
        sent.map(|()| true)
    }

    /// Which toast a press at pixel `(x, y)` would dismiss, without dismissing
    /// it, as its index in [`toasts`](Self::toasts). With no notice that input
    /// was not sent, that is its index in the notifier's.
    #[must_use]
    pub fn click_would_hit(&self, x: u32, y: u32) -> Option<usize> {
        let (columns, rows) = window_cells(self.width, self.height, &self.renderer);
        let win = window_for_box(columns, rows, self.box_rows);
        self.renderer.toast_at(&win, &self.toasts(), x, y)
    }

    /// Remove the toasts whose time is up. Returns whether any was removed, so
    /// the window knows to draw again.
    pub fn tick(&mut self) -> bool {
        let before = self.notifier.shown().len();
        let now = self.session.now_ms();
        self.notifier.tick(now);
        let mut changed = self.notifier.shown().len() != before;
        let eased = self.glide.step(now);
        if eased != 0 && !self.move_view(eased) {
            // At a stop: the rest of the move has nowhere to go.
            self.glide.cancel();
        } else {
            changed |= eased != 0;
        }
        let seal_before = self.seal_notice.is_some();
        self.refresh_seal();
        changed |= self.seal_notice.is_some() != seal_before;
        if self
            .input_notice
            .is_some_and(|n| now.saturating_sub(n.last_ms) >= INPUT_NOTICE_MS)
        {
            self.input_notice = None;
            changed = true;
        }
        if self
            .action_notice
            .as_ref()
            .is_some_and(|n| now.saturating_sub(n.shown_ms) >= INPUT_NOTICE_MS)
        {
            self.action_notice = None;
            changed = true;
        }
        let phase = self.blink_on(now);
        if phase != self.cursor_phase {
            self.cursor_phase = phase;
            changed |= self.cursor_blinks();
        }
        changed
    }

    /// Whether the live grid has a cursor that blinks in a focused window.
    fn cursor_blinks(&self) -> bool {
        self.desk.focused
            && !self.reduce_motion
            && !self.exited
            && self
                .session
                .document()
                .blocks()
                .iter()
                .rev()
                .find_map(|b| match b {
                    crate::document::Block::Grid(g) => Some(g.cursor()),
                    crate::document::Block::Rich(_) => None,
                })
                .is_some_and(|c| c.visible && c.blink)
    }

    /// The on half of the blink cycle at `now`.
    fn blink_on(&self, now: u64) -> bool {
        cursor_on(now, self.cursor_epoch_ms, self.reduce_motion)
    }

    /// The notifier, for reading what is shown and counted.
    #[must_use]
    pub fn notifier(&self) -> &Notifier {
        &self.notifier
    }

    /// The session, for reading the document.
    #[must_use]
    pub fn session(&self) -> &Session {
        &self.session
    }

    /// The window is now `width` by `height` pixels.
    ///
    /// # Errors
    ///
    /// Returns why the program could not be told.
    pub fn resize(&mut self, width: u32, height: u32) -> Result<(), SpawnError> {
        let (columns, rows) = window_cells(width, height, &self.renderer);
        let (block_columns, block_rows) = block_cells_for(columns, rows, self.box_rows);
        self.session.resize(block_columns, block_rows)?;
        // The lines the selection is in are laid out again.
        self.clear_selection();
        self.width = width;
        self.height = height;
        #[cfg(feature = "links-clipboard")]
        self.links.fit.take();
        self.menu.fit.take();
        self.refresh_find();
        Ok(())
    }

    /// The render scale in use now.
    #[must_use]
    pub fn scale(&self) -> u32 {
        self.scale
    }

    /// Draw at `scale` from now on, in the same look and fonts: the cells change
    /// size, so the program is told its new window size.
    ///
    /// # Errors
    ///
    /// Returns why the renderer could not be made or the program could not be told.
    pub fn set_scale(&mut self, scale: u32) -> Result<(), SpawnError> {
        self.glide.cancel();
        // A view held somewhere in the output keeps its place by its share of
        // the flow, since the flow's height changes with the cell size and the
        // wrap.
        let (area, _, total) = self.content_metrics();
        let held = match self.scroll {
            Scroll::Pinned(_) => Some(u64::from(self.scroll.top(total, area))),
            Scroll::Follow => None,
        };
        let mut renderer =
            Renderer::with_fonts(scale, self.renderer.theme().clone(), self.renderer.fonts())
                .map_err(SpawnError)?;
        renderer.set_gutter_full(self.renderer.gutter_full());
        self.renderer = renderer;
        self.scale = scale;
        #[cfg(feature = "links-clipboard")]
        self.links.fit.take();
        self.resize(self.width, self.height)?;
        if let Some(top) = held {
            let (area, _, now) = self.content_metrics();
            let moved = top * u64::from(now) / u64::from(total.max(1));
            let moved = u32::try_from(moved).unwrap_or(u32::MAX);
            self.scroll = if moved >= now.saturating_sub(area) {
                Scroll::Follow
            } else {
                Scroll::Pinned(moved)
            };
        }
        Ok(())
    }

    /// The zoom level of this window's text: 1 at the display's own scale, one
    /// more for each step zoomed in (see [`actions::zoom_level`]).
    #[must_use]
    pub fn zoom_level(&self) -> u32 {
        actions::zoom_level(self.scale, self.base_scale)
    }

    /// Zoom to `level` steps from the display's own scale, as a zoom the user
    /// makes does: Zoom Reset still goes back to the display's scale. Does
    /// nothing for a pinned scale. Returns whether the scale changed.
    ///
    /// # Errors
    ///
    /// Returns why the renderer could not be made or the program could not be told.
    pub fn set_zoom_level(&mut self, level: u32) -> Result<bool, SpawnError> {
        let scale = actions::scale_for_zoom(level, self.base_scale);
        if self.scale_pinned || scale == self.scale {
            return Ok(false);
        }
        self.set_scale(scale).map(|()| true)
    }

    /// Keep the scale as given: a display's scale no longer changes it. For a
    /// scale the user fixed with an option.
    pub fn pin_scale(&mut self) {
        self.scale_pinned = true;
    }

    /// The window moved to a display whose scale factor is `factor` (or its
    /// factor changed). The render scale follows it, to the nearest whole
    /// number, so text stays sharp at the display's own pixels, and a zoom the
    /// user made stays the same number of steps from the display's scale. Does
    /// nothing for a pinned scale. Returns whether the scale changed.
    ///
    /// # Errors
    ///
    /// Returns why the renderer could not be made or the program could not be told.
    pub fn set_display_scale(&mut self, factor: f64) -> Result<bool, SpawnError> {
        if self.scale_pinned {
            return Ok(false);
        }
        let base = display_scale(factor);
        let zoom = i64::from(self.scale) - i64::from(self.base_scale);
        let next = (i64::from(base) + zoom)
            .clamp(i64::from(actions::MIN_SCALE), i64::from(actions::MAX_SCALE));
        let next = u32::try_from(next).unwrap_or(base);
        if base != self.base_scale {
            // The floor the overlays are drawn above moved with the display.
            #[cfg(feature = "links-clipboard")]
            self.links.fit.take();
            self.menu.fit.take();
        }
        self.base_scale = base;
        if next == self.scale {
            return Ok(false);
        }
        self.set_scale(next).map(|()| true)
    }

    /// Do `action` for the user. A paste reads `clipboard` and goes through the
    /// paste rules: it is sent bracketed if the program asked for that, and text with
    /// a line break or a control that is not bracketed, which the terminal cannot
    /// yet ask the user about, is pasted as a single line, and text that carries
    /// a frame introducer is not pasted at all.
    #[cfg(feature = "links-clipboard")]
    pub fn perform(&mut self, action: Action, clipboard: &dyn Clipboard) -> Outcome {
        // Whatever is done, an open context menu has had its say.
        self.menu.open = None;
        #[cfg(feature = "links-clipboard")]
        if self.links.prompt.is_some()
            && !matches!(action, Action::Quit | Action::Close | Action::Copy)
        {
            // The prompt owns the input: a menu item or a shortcut for paste,
            // find, select all or zoom does nothing until it is answered. The
            // window can still be closed, and a copy sends nothing anywhere.
            return Outcome::Nothing;
        }
        if !matches!(
            action,
            Action::NextLink | Action::PreviousLink | Action::Copy
        ) {
            self.clear_link_focus();
        }
        match action {
            Action::Quit | Action::Close => Outcome::Exit,
            Action::NewWindow
            | Action::NewTab
            | Action::NextTab
            | Action::PreviousTab
            | Action::SplitRight
            | Action::SplitDown
            | Action::NextPane
            | Action::PreviousPane
            | Action::Settings => Outcome::Nothing,
            Action::NextLink | Action::PreviousLink => {
                self.focus_link(action == Action::NextLink);
                Outcome::Redraw
            }
            Action::OpenLink => self.ask_about_menu_link(crate::linkprompt::Purpose::Open),
            Action::CopyLinkAddress => self.ask_about_menu_link(crate::linkprompt::Purpose::Copy),
            Action::Find => {
                self.find_open();
                Outcome::Redraw
            }
            Action::FindNext => {
                self.find_next();
                Outcome::Redraw
            }
            Action::FindPrevious => {
                self.find_previous();
                Outcome::Redraw
            }
            Action::Paste if self.find.is_some() => {
                // Into the bar, as one line.
                if let Some(text) = clipboard.text() {
                    let line = text.lines().next().unwrap_or_default().to_owned();
                    self.find_text(&line);
                }
                Outcome::Redraw
            }
            Action::Copy => match self.selected_text() {
                Some(text) if clipboard.set_text(&text) => Outcome::Nothing,
                Some(_) => Outcome::Refused,
                None => Outcome::Nothing,
            },
            Action::SelectAll => {
                self.selection = select::select_all(&self.flow());
                self.selecting = false;
                if self.selection.is_some() {
                    Outcome::Redraw
                } else {
                    Outcome::Nothing
                }
            }
            Action::Paste => {
                let Some(text) = clipboard.text() else {
                    return Outcome::Nothing;
                };
                // While the box edits, a paste lands in it for review and
                // nothing runs until Enter.
                let facts = self.facts();
                match self.input.paste(facts, &text) {
                    Line::Redraw => {
                        let _ = self.apply_line(Line::Redraw);
                        return Outcome::Redraw;
                    }
                    Line::Refused => return Outcome::Refused,
                    _ => {}
                }
                let bracketed = self.bracketed_in_force();
                let pasted = match paste::judge(&text, bracketed) {
                    Decision::Send(p) => p,
                    Decision::Hold(h) => h.single_line,
                    Decision::Reject(_) => return Outcome::Refused,
                };
                if pasted.text.is_empty() {
                    return Outcome::Nothing;
                }
                // A refused write is noted for the user by `text`.
                let _ = self.paste_chosen(&pasted);
                Outcome::Redraw
            }
            Action::ZoomIn | Action::ZoomOut | Action::ZoomReset => {
                match actions::zoomed(action, self.scale, self.base_scale) {
                    Some(scale) if self.set_scale(scale).is_ok() => Outcome::Redraw,
                    _ => Outcome::Nothing,
                }
            }
        }
    }

    /// A key was pressed.
    ///
    /// # Errors
    ///
    /// Returns the write error.
    pub fn key(&mut self, key: Key, mods: Mods) -> std::io::Result<()> {
        if self.menu.open.is_some() {
            // The menu owns the keys: nothing reaches the program until it is
            // answered.
            self.menu_key(key);
            return Ok(());
        }
        #[cfg(feature = "links-clipboard")]
        if self.links.prompt.is_some() {
            // The prompt owns the keys: Enter opens, Escape closes, and nothing
            // reaches the program until it is answered.
            match key {
                Key::Enter | Key::KeypadEnter => self.answer_link(true).map(|_| ()),
                Key::Escape => self.answer_link(false).map(|_| ()),
                Key::Up => {
                    self.scroll_prompt(-1, false);
                    Ok(())
                }
                Key::Down => {
                    self.scroll_prompt(1, false);
                    Ok(())
                }
                Key::PageUp => {
                    self.scroll_prompt(-1, true);
                    Ok(())
                }
                Key::PageDown => {
                    self.scroll_prompt(1, true);
                    Ok(())
                }
                _ => Ok(()),
            }?;
            return Ok(());
        }
        #[cfg(feature = "links-clipboard")]
        if self.links.focus.is_some() {
            // The focus belongs to the screen it was made on: if the link is gone
            // or moved, or another input has taken over, it is let go and the
            // key does its usual work.
            let live = self.find.is_none() && self.links.focus_is_current(&self.link_stops());
            match (live, self.links.focus.clone(), key) {
                (true, Some(stop), Key::Enter | Key::KeypadEnter) if !mods.ctrl && !mods.alt => {
                    self.clear_link_focus();
                    self.links.prompt = Some(crate::linkprompt::Prompt::for_hit(&stop.hit));
                    self.links.fit.take();
                    self.links.scroll = 0;
                    self.view_moves = self.view_moves.wrapping_add(1);
                    return Ok(());
                }
                (true, _, Key::Escape) => {
                    self.clear_link_focus();
                    return Ok(());
                }
                _ => self.clear_link_focus(),
            }
        }
        if self.scroll_key(key, mods) {
            return Ok(());
        }
        if self.find.is_some() {
            self.find_key(key, mods);
            return Ok(());
        }
        let facts = self.facts();
        if self.input.held().is_some() && self.input.mode(facts) == Mode::Editing {
            let plain = !mods.ctrl && !mods.alt;
            let outcome = match key {
                Key::Enter | Key::KeypadEnter if plain => Some(self.input.send_held_as_commands()),
                Key::Char('j' | 'J') if plain => Some(self.input.send_held_joined()),
                _ => None,
            };
            if let Some(outcome) = outcome {
                return self.apply_line(outcome);
            }
        }
        let outcome = self.input.key(facts, key, mods);
        self.apply_line(outcome)
    }

    /// What the tty and the grid say now, for the input line.
    fn facts(&mut self) -> Facts {
        let ended = self.exited || self.session.has_exited();
        self.refresh_seal();
        self.sync_recall();
        let facts = self.facts_with(ended);
        self.input.observe(facts);
        facts
    }

    /// Give the box what Up recalls: on a layer with sealing keys, the lines
    /// recorded for its sealed commands; without keys, the box's own history.
    /// A layer without keys records nothing more.
    fn sync_recall(&mut self) {
        let want = self.sealed_keys.then(|| self.typed.made());
        if !self.sealed_keys {
            self.typed.stop();
        }
        if want != self.recalling {
            self.recalling = want;
            self.input.set_recall(want.map(|_| self.typed.recall()));
        }
    }

    /// What the box typed for each sealed command, oldest first.
    #[must_use]
    pub fn typed_records(&self) -> Vec<crate::typed::Record> {
        self.typed.records().iter().cloned().collect()
    }

    /// The grid line a line the box sends now starts on: the shell's cursor
    /// row, just after its prompt. Read before the shell has run anything, so
    /// no output of the command can have moved it. Only the start is known for
    /// certain: how the line wraps from there is up to the shell's line editor,
    /// which may draw a character in its own way (a zero-width joiner as
    /// `<200d>`, say), so the terminal does not guess the last row.
    fn typed_line_start(&self) -> Option<crate::grid::Line> {
        let Some(Block::Grid(live)) = self.session.document().blocks().last() else {
            return None;
        };
        live.line_above_cursor(0)
    }

    /// The text of the live grid row a record's typed line starts on, while the
    /// row is still there and the history has not been rewritten since.
    #[must_use]
    pub fn typed_row_text(&self, record: &crate::typed::Record) -> Option<String> {
        let Some(Block::Grid(live)) = self.session.document().blocks().last() else {
            return None;
        };
        let row = live.row_of(record.line?)?;
        live.flow_row_text(row)
    }

    /// The column past the last drawn cell of the row a record's typed line
    /// starts on, while that row is still there.
    fn typed_row_end(&self, record: &crate::typed::Record) -> Option<usize> {
        let Some(Block::Grid(live)) = self.session.document().blocks().last() else {
            return None;
        };
        live.flow_row_end(live.row_of(record.line?)?)
    }

    /// The typed-line marks in view, top down: the pixel row each is drawn on
    /// and its record. Only on a layer that has its sealing keys: a layer
    /// without them shows none, even for lines recorded before it lost them.
    #[must_use]
    pub fn typed_marks(&self) -> Vec<(u32, usize)> {
        if !self.sealed_keys {
            return Vec::new();
        }
        let doc = self.session.document();
        let Some(Block::Grid(live)) = doc.blocks().last() else {
            return Vec::new();
        };
        let ch = i64::from(self.renderer.cell().1.max(1));
        let (area, content_columns, total) = self.content_metrics();
        let Some(screen_top) = self.renderer.live_screen_top(doc, content_columns) else {
            return Vec::new();
        };
        let content_y = i64::from(HEADER_ROWS) * ch;
        let scroll_top = i64::from(self.scroll.top(total, area));
        let history = i64::try_from(live.history_rows()).unwrap_or(i64::MAX);
        let bottom = content_y + i64::from(area);
        let mut marks = Vec::new();
        for (index, record) in self.typed.records().iter().enumerate() {
            let Some(row) = record.line.and_then(|l| live.row_of(l)) else {
                continue;
            };
            let row = i64::try_from(row).unwrap_or(i64::MAX);
            let top = content_y + i64::from(screen_top) + (row - history) * ch - scroll_top;
            if top >= content_y
                && top + ch <= bottom
                && let Ok(top) = u32::try_from(top)
            {
                marks.push((top, index));
            }
        }
        marks
    }

    /// The record whose mark is under pixel `(x, y)`, if there is one.
    fn typed_mark_at(&self, x: u32, y: u32) -> Option<usize> {
        self.typed_marks()
            .into_iter()
            .find(|(top, _)| self.renderer.on_typed_mark(*top, (x, y)))
            .map(|(_, index)| index)
    }

    /// The record whose mark shows what it means, while the pointer is over it.
    #[must_use]
    pub fn typed_hover(&self) -> Option<usize> {
        self.typed_hover
    }

    fn facts_with(&self, ended: bool) -> Facts {
        let tty = self.session.tty_state();
        let alt = matches!(self.session.document().blocks().last(), Some(Block::Grid(g)) if g.alt_active());
        Facts {
            shell_in_front: tty.shell_in_front,
            icanon: tty.icanon,
            echo: tty.echo,
            alt_screen: alt,
            keys: self.session.key_modes(),
            ended,
            sealed_prompt: if self.sealed_keys {
                self.boundaries.at_prompt()
            } else {
                None
            },
            sealed_between_commands: self.sealed_keys && self.boundaries.between_commands(),
        }
    }

    /// Do what the input line decided: write to the program, or draw the box
    /// again (which may change how many rows it takes).
    fn apply_line(&mut self, outcome: Line) -> std::io::Result<()> {
        match outcome {
            Line::Write(bytes) => {
                self.follow();
                self.cursor_epoch_ms = self.session.now_ms();
                let for_shell = self.input.wrote_for_shell();
                let whole = self.input.take_whole();
                let sent = self.forward_user_input(&bytes, for_shell, whole);
                self.sync_box();
                sent
            }
            Line::Redraw | Line::Hold => {
                self.follow();
                self.cursor_epoch_ms = self.session.now_ms();
                self.sync_box();
                self.view_moves = self.view_moves.wrapping_add(1);
                Ok(())
            }
            Line::None | Line::Refused | Line::NotMine => Ok(()),
        }
    }

    /// Remember the name of the program in front, when it is not the shell. The
    /// name is for the status row only, so it is cut to a plain word: a program
    /// cannot put text of its choosing in the terminal's own chrome.
    fn refresh_front(&mut self) {
        let tty = self.session.tty_state();
        self.refresh_child(&tty);
        let Some(group) = tty.group.filter(|_| tty.shell_in_front == Some(false)) else {
            self.front_name = None;
            return;
        };
        if self.front_name.as_ref().is_some_and(|(g, _)| *g == group) {
            return;
        }
        // A pipeline's group leader may have ended already, so the last process
        // listed in the group is the one named.
        let out = std::process::Command::new("ps")
            .args(["-ax", "-o", "pgid=,comm="])
            .output()
            .ok()
            .and_then(|o| String::from_utf8(o.stdout).ok())
            .unwrap_or_default();
        let comm = out
            .lines()
            .rev()
            .find_map(|l| {
                let (g, c) = l.trim_start().split_once(char::is_whitespace)?;
                (g.parse::<i32>().ok()? == group).then_some(c.trim())
            })
            .unwrap_or("");
        self.front_name = Some((group, plain_name(comm)));
    }

    /// Read the name of the terminal's own child while it is in front of the
    /// terminal and keys go to it raw, when it started as a shell: it may have
    /// executed the program that now has them.
    fn refresh_child(&mut self, tty: &crate::pty::TtyState) {
        let Some(pid) = tty
            .group
            .filter(|_| tty.shell_in_front == Some(true) && is_shell_name(&self.started_as))
        else {
            self.child_name.reset();
            return;
        };
        let now = std::time::Instant::now();
        if !self.child_name.due(now) || self.input.mode(self.facts_with(self.exited)) != Mode::Raw {
            return;
        }
        let comm = std::process::Command::new("ps")
            .args(["-o", "comm=", "-p", &pid.to_string()])
            .output()
            .ok()
            .and_then(|o| String::from_utf8(o.stdout).ok())
            .unwrap_or_default();
        self.child_name.read(now, plain_name(comm.trim()));
    }

    /// The one-row status the input box shows in place of its text, if any:
    /// where the keys go.
    #[must_use]
    pub fn input_status(&self) -> Option<String> {
        self.input_view().status
    }

    /// What the input box shows now.
    fn input_view(&self) -> InputView {
        let facts = self.facts_with(self.exited);
        let mode = self.input.mode(facts);
        let name = self
            .front_name
            .as_ref()
            .map(|(_, n)| n.as_str())
            .filter(|n| !n.is_empty())
            .unwrap_or("the program");
        // The process the terminal started is in front of the terminal when
        // it is the shell, but also when a program was started directly (as
        // `--snapshot -- sleep 60` does): then it is that program the keys go
        // to, and it is named.
        let started = self
            .child_name
            .name
            .as_deref()
            .filter(|n| !n.is_empty())
            .unwrap_or(self.started_as.as_str());
        let shell_reads = facts.shell_in_front == Some(true) && is_shell_name(started);
        let name = if facts.shell_in_front == Some(true) && !started.is_empty() {
            started
        } else {
            name
        };
        let status = match mode {
            Mode::Editing => None,
            Mode::Ended => Some("The program has ended".to_owned()),
            Mode::Hidden => Some(format!("Keys go to {name} · input not shown")),
            Mode::HandedOff => Some("Editing in the shell: Enter runs the line".to_owned()),
            Mode::Raw if shell_reads => Some("Keys go to the shell".to_owned()),
            Mode::Raw => Some(format!("Keys go to {name}")),
        };
        let text = self.input.text();
        let lines: Vec<String> = text.split('\n').map(str::to_owned).collect();
        let caret = {
            let before: String = text.chars().take(self.input.caret()).collect();
            let line = before.matches('\n').count();
            let col = before.rsplit('\n').next().map_or(0, |l| l.chars().count());
            Some((line, col))
        };
        let hint = (mode == Mode::Editing)
            .then(|| self.input.held())
            .flatten()
            .map(|h| {
                let n = h.lines().count();
                format!("Send as {n} commands: Enter. Join as one line: J. Cancel: Esc")
            });
        InputView {
            lines,
            caret,
            focused: self.desk.focused,
            status,
            hint,
            preedit: (mode == Mode::Editing)
                .then(|| self.preedit_view())
                .flatten(),
        }
    }

    /// The composing text as the renderer draws it.
    fn preedit_view(&self) -> Option<PreeditView> {
        self.preedit.as_ref().map(|p| PreeditView {
            text: p.text.clone(),
            cursor: p.cursor,
        })
    }

    /// Where the program's cursor is in the window, in pixels: its cell's top left, and the
    /// right edge of the content area. `None` when the live grid is not on screen, or its
    /// cursor row is scrolled out of the content area.
    fn live_cursor_pixel(&self) -> Option<(u32, u32, u32)> {
        let (cw, ch) = self.renderer.cell();
        let doc = self.session.document();
        let Some(Block::Grid(live)) = doc.blocks().last() else {
            return None;
        };
        let (area, content_columns, total) = self.content_metrics();
        let screen_top = self.renderer.live_screen_top(doc, content_columns)?;
        let view = live.cursor();
        let (columns, rows) = live.size();
        if columns == 0 || view.row >= rows {
            return None;
        }
        let col = u32::try_from(view.column.min(columns - 1)).ok()?;
        let in_flow = i64::from(screen_top) + i64::try_from(view.row).ok()? * i64::from(ch);
        let top = u32::try_from(in_flow - i64::from(self.scroll.top(total, area))).ok()?;
        if top.saturating_add(ch) > area {
            return None;
        }
        let content_x = self.renderer.content_left();
        let right =
            content_x.saturating_add(u32::try_from(content_columns).ok()?.saturating_mul(cw));
        Some((
            content_x.saturating_add(col.saturating_mul(cw)),
            HEADER_ROWS.saturating_mul(ch).saturating_add(top),
            right,
        ))
    }

    /// The text in the input box.
    #[must_use]
    pub fn input_text(&self) -> String {
        self.input.text()
    }

    /// Where keys go now: the box, or the program.
    pub fn input_mode(&mut self) -> Mode {
        let facts = self.facts();
        self.input.mode(facts)
    }

    /// The one place the window writes what the user typed to the program: the
    /// box's line and its Enter, an Enter while handed off, a raw Enter while
    /// the shell is in front, each line of "send as commands", and a paste
    /// sent to the program. Nothing else writes a carriage return for the user.
    ///
    /// Each Enter in the write first runs the sealing checks the layer must
    /// pass at every forwarded Enter (a shell that executed another program
    /// loses its keys here). An Enter `for_shell`, which ends a line the shell
    /// runs, is counted, and the box waits for the shell's next frame.
    ///
    /// On a sealed layer a write with more than one Enter for the shell
    /// (send as commands, a paste with line breaks) goes one line at a time:
    /// the first now, each next one when the shell is back at a sealed prompt,
    /// checked again just before it is written. A new write while lines are
    /// still queued puts them back into the box.
    fn forward_user_input(
        &mut self,
        bytes: &[u8],
        for_shell: bool,
        whole: bool,
    ) -> std::io::Result<()> {
        if !self.queued.is_empty() {
            self.put_back_queued();
        }
        if for_shell && self.sealed_keys {
            let mut parts = crate::input_line::split_at_enters(bytes);
            if parts.len() > 1 {
                let first = parts.remove(0);
                self.queued.extend(parts);
                self.queued_whole = whole;
                return self.write_user_input(&first, for_shell, whole);
            }
        }
        self.write_user_input(bytes, for_shell, whole)
    }

    /// Write `bytes` the user typed: the checks first if it holds an Enter,
    /// then the write, then the count.
    fn write_user_input(
        &mut self,
        bytes: &[u8],
        for_shell: bool,
        whole: bool,
    ) -> std::io::Result<()> {
        let enters = crate::input_line::enters_in(bytes);
        if enters > 0 {
            self.session.recheck_seal();
            self.refresh_seal();
        }
        let sent = self.send(bytes);
        if sent.is_ok() && for_shell && enters > 0 {
            self.forwarded_enters = self.forwarded_enters.saturating_add(u64::from(enters));
            self.boundaries.line_sent();
        }
        if sent.is_ok() && for_shell {
            // Only a write of one line, the box's own text, is a line typed in
            // the box; anything else on the shell's line means no record.
            let line =
                (whole && enters == 1).then(|| crate::input_line::unsent_text(&[bytes.to_vec()]));
            let at = line.as_ref().and_then(|_| self.typed_line_start());
            self.typed.wrote_at(line, at);
        }
        self.note_input(&sent);
        sent
    }

    /// How many Enters the window has forwarded for the user that end a line
    /// the shell runs: one per line the box sent, per Enter for a line the
    /// shell holds or has typeahead for, per raw Enter while the shell is in
    /// front, and per line of "send as commands".
    #[must_use]
    pub fn forwarded_enters(&self) -> u64 {
        self.forwarded_enters
    }

    /// Give the editor as many rows as its text has lines, up to the most the
    /// box shows, and tell the program its window changed if that moved.
    /// With the input box off and empty there is no box: it takes no rows.
    fn sync_box(&mut self) {
        let lines = if self.input.text().is_empty() {
            1
        } else {
            self.input.text().split('\n').count()
        };
        let rows = if self.input.is_inline() {
            0
        } else {
            1 + u32::try_from(lines.clamp(1, INPUT_MAX_LINES)).unwrap_or(1)
        };
        if rows != self.box_rows {
            self.box_rows = rows;
            let _ = self.resize(self.width, self.height);
        }
    }

    /// Text was pasted or typed as a whole (an input method's result).
    ///
    /// # Errors
    ///
    /// Returns the write error.
    pub fn text(&mut self, text: &str) -> std::io::Result<()> {
        if self.menu.open.is_some() {
            return Ok(());
        }
        #[cfg(feature = "links-clipboard")]
        if self.links.prompt.is_some() {
            return Ok(());
        }
        if self.find.is_some() {
            self.find_text(text);
            return Ok(());
        }
        if text.is_empty() {
            return Ok(());
        }
        let facts = self.facts();
        let outcome = self.input.text_input(facts, text);
        self.apply_line(outcome)
    }

    /// Whether a key scrolls the output instead of going to the program: Page Up
    /// and Page Down (with Shift or alone) and Shift or Control with Home and
    /// End, while the program is on the main screen. A program on the alternate
    /// screen keeps every key, because it draws its own pages.
    fn scroll_key(&mut self, key: Key, mods: Mods) -> bool {
        if matches!(self.session.document().blocks().last(), Some(Block::Grid(g)) if g.alt_active())
            || mods.alt
        {
            return false;
        }
        let plain_or_shift = !mods.ctrl;
        match key {
            Key::PageUp if plain_or_shift => {
                self.scroll_page(true);
            }
            Key::PageDown if plain_or_shift => {
                self.scroll_page(false);
            }
            Key::Home if mods.shift || mods.ctrl => {
                self.scroll_end(true);
            }
            Key::End if mods.shift || mods.ctrl => {
                self.scroll_end(false);
            }
            _ => return false,
        }
        true
    }

    /// Return to the newest output, as typing does.
    fn follow(&mut self) {
        self.glide.cancel();
        if self.scroll != Scroll::Follow {
            self.scroll = Scroll::Follow;
            self.view_moves += 1;
        }
    }

    /// The input method is composing `text`, with the caret or selection at
    /// `cursor` (byte offsets into `text`). Empty text ends the composition. The
    /// text is kept for drawing and is not sent to the program.
    pub fn set_preedit(&mut self, text: &str, cursor: Option<(usize, usize)>) {
        let kept: String = text
            .chars()
            .filter(|c| !c.is_control())
            .take(PREEDIT_MAX_CHARS)
            .collect();
        if kept.is_empty() {
            self.preedit = None;
            return;
        }
        let cursor =
            cursor.filter(|&(a, b)| a <= b && kept.is_char_boundary(a) && kept.is_char_boundary(b));
        self.preedit = Some(Preedit { text: kept, cursor });
    }

    /// The text being composed and its caret or selection, if a composition is
    /// in progress.
    #[must_use]
    pub fn preedit(&self) -> Option<(&str, Option<(usize, usize)>)> {
        self.preedit.as_ref().map(|p| (p.text.as_str(), p.cursor))
    }

    /// Drop any composition without sending it (focus lost, the input method
    /// turned off, or the user cancelled).
    pub fn clear_preedit(&mut self) {
        self.preedit = None;
    }

    /// Composition finished with `text`: the preedit ends and the text goes to
    /// the program once. Control characters are dropped, so a committed string
    /// can never carry an escape sequence to the program.
    ///
    /// # Errors
    ///
    /// Returns the write error.
    pub fn commit(&mut self, text: &str) -> std::io::Result<()> {
        self.preedit = None;
        let clean: String = text.chars().filter(|c| !c.is_control()).collect();
        if clean.is_empty() {
            return Ok(());
        }
        self.text(&clean)
    }

    /// Where the input method's candidate window goes, in pixels: `(x, y, width,
    /// height)`, as wide as the text being composed. It is where the composing text is
    /// drawn: at the caret of the input box while the box takes the keys, else at the
    /// program's cursor.
    #[must_use]
    pub fn ime_area(&self) -> (u32, u32, u32, u32) {
        let (cell_w, cell_h) = self.renderer.cell();
        let (columns, rows) = window_cells(self.width, self.height, &self.renderer);
        let win = window_for_box(columns, rows, self.box_rows);
        let used = self
            .preedit
            .as_ref()
            .map_or(0, |p| Renderer::preedit_columns(&p.text));
        let editing = self.input.mode(self.facts_with(self.exited)) == Mode::Editing;
        if let (false, Some((x, y, _))) = (editing, self.live_cursor_pixel()) {
            return (x, y, used.max(1).saturating_mul(cell_w), cell_h);
        }
        let view = self.input_view();
        let (line, col) = view.caret_cell().unwrap_or((0, 0));
        let first = view.visible_first_line((self.box_rows.saturating_sub(1) as usize).max(1));
        let line = u32::try_from(line.saturating_sub(first)).unwrap_or(0);
        (
            self.renderer
                .content_left()
                .saturating_add(col.saturating_add(3).saturating_mul(cell_w)),
            win.editor_row.saturating_add(line).saturating_mul(cell_h),
            used.max(1).saturating_mul(cell_w),
            cell_h,
        )
    }

    /// The user pasted `text`. The text is sanitised first (see [`paste::judge`]).
    /// If the program has turned bracketed paste on (DECSET 2004) the text is sent
    /// between `ESC [ 200 ~` and `ESC [ 201 ~`, as one unit, whatever its length
    /// and line breaks. If not, a paste with a line break or another control is
    /// not sent but returned as [`PasteOutcome::Held`], for the window to show
    /// and for [`paste_chosen`](Self::paste_chosen) to send once the user picks.
    ///
    /// # Errors
    ///
    /// Returns the write error; the user is shown the not-sent notice.
    #[cfg(feature = "links-clipboard")]
    pub fn paste(&mut self, text: &str) -> std::io::Result<PasteOutcome> {
        let facts = self.facts();
        if self.input.paste(facts, text) == Line::Redraw {
            self.apply_line(Line::Redraw)?;
            return Ok(PasteOutcome::Sent);
        }
        let bracketed = self.bracketed_in_force();
        match paste::judge(text, bracketed) {
            Decision::Reject(why) => Ok(PasteOutcome::Rejected(why)),
            Decision::Hold(hold) => Ok(PasteOutcome::Held(hold)),
            Decision::Send(pasted) => self.paste_chosen(&pasted).map(|()| PasteOutcome::Sent),
        }
    }

    /// Send a paste that is already judged: the text of a [`Pasted`] the user
    /// chose from a held paste, or one [`paste`](Self::paste) found safe. It is
    /// bracketed if the program has asked for that.
    ///
    /// # Errors
    ///
    /// Returns the write error; the user is shown the not-sent notice.
    #[cfg(feature = "links-clipboard")]
    pub fn paste_chosen(&mut self, pasted: &Pasted) -> std::io::Result<()> {
        let mut bytes = Vec::with_capacity(pasted.text.len() + 12);
        let bracketed = self.bracketed_in_force();
        if bracketed {
            bytes.extend_from_slice(b"\x1b[200~");
        }
        bytes.extend_from_slice(pasted.text.as_bytes());
        if bracketed {
            bytes.extend_from_slice(b"\x1b[201~");
        }
        // A paste the program does not take bracketed runs a line at each line
        // break, so it goes the way every Enter does.
        let for_shell = self.session.tty_state().shell_in_front == Some(true);
        self.forward_user_input(&bytes, for_shell, false)
    }

    /// Write to the program, unless it has ended. Whether a write to a PTY whose
    /// program is gone fails depends on the operating system (it does at once on
    /// macOS and can succeed into a buffer on Linux), so the app asks the session
    /// whether the program has ended and does not leave the answer to the write.
    fn send(&mut self, bytes: &[u8]) -> std::io::Result<()> {
        if self.session.has_exited() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "the program has ended",
            ));
        }
        self.session.send(bytes)
    }

    /// Ask the session again whether the layer has sealing keys. A layer that
    /// had them and has lost them gets the terminal's notice saying why. Once
    /// the program has ended the layer is closed, and its notice goes with it.
    fn refresh_seal(&mut self) {
        let had = self.sealed_keys;
        self.sealed_keys = self.session.has_sealed_keys();
        if had != self.sealed_keys {
            // The gutter holds marks only on a layer with its keys: it is
            // drawn full width for them and narrow without them.
            self.renderer.set_gutter_full(self.sealed_keys);
            let _ = self.resize(self.width, self.height);
        }
        if self.exited || self.session.has_exited() {
            self.seal_notice = None;
            return;
        }
        if had && !self.sealed_keys {
            let why = self
                .session
                .seal_off_reason()
                .unwrap_or_else(|| "the layer lost its keys".to_owned());
            self.seal_notice = Some(SealNotice {
                text: format!("Sealing ended: {why}"),
                shown_ms: self.session.now_ms(),
            });
        }
    }

    /// Show what the user's files said that the terminal could not use, in
    /// place of what was shown before: an empty list clears it. The notices
    /// stay in the notification area, ahead of every toast, until the next
    /// call. A program cannot dismiss or push them out, and a click does not
    /// hide them. At most [`MAX_CONFIG_NOTICES`] are kept.
    /// Returns whether what is drawn changed, so the window knows to draw again.
    pub fn set_config_notices(&mut self, mut notices: Vec<String>) -> bool {
        notices.truncate(MAX_CONFIG_NOTICES);
        let changed = self.config_notices != notices;
        self.config_notices = notices;
        changed && self.draws_config_notices
    }

    /// The notices about files that were ignored, in the order drawn.
    #[must_use]
    pub fn config_notices(&self) -> &[String] {
        &self.config_notices
    }

    /// Whether this pane draws the notices about ignored files. A window
    /// draws them once: a tab of several panes gives them to one pane and
    /// keeps them out of the others, which still draw their own toasts. The
    /// notices are kept either way, so the pane draws them again when it is
    /// the one. Returns whether what is drawn changed.
    pub fn set_draws_config_notices(&mut self, draws: bool) -> bool {
        let changed = self.draws_config_notices != draws;
        self.draws_config_notices = draws;
        changed && !self.config_notices.is_empty()
    }

    /// The notices about ignored files that this pane draws: all of them, or
    /// none when another pane of the tab draws them.
    fn drawn_config_notices(&self) -> &[String] {
        if self.draws_config_notices {
            &self.config_notices
        } else {
            &[]
        }
    }

    /// The terminal's notice that the shell layer has no sealing keys, if it
    /// is shown. For tests and the window.
    #[must_use]
    pub fn seal_notice(&self) -> Option<&str> {
        self.seal_notice.as_ref().map(|n| n.text.as_str())
    }

    /// Keep what the user must be told when typed input was not sent: a refusal
    /// is counted and shown as a toast, and is never silent.
    fn note_input(&mut self, sent: &std::io::Result<()>) {
        let Err(e) = sent else { return };
        let reason = if e.kind() == std::io::ErrorKind::WouldBlock {
            Refusal::NotReading
        } else {
            Refusal::Gone
        };
        let now = self.session.now_ms();
        let refused = self.input_notice.map_or(0, |n| n.refused).saturating_add(1);
        self.input_notice = Some(InputNotice {
            reason,
            refused,
            last_ms: now,
        });
    }

    /// Tell the user, with the terminal's own notice, that something they asked
    /// the window to do did not happen and why. It is drawn as a toast in the
    /// notification area, never in the trust margin, and goes when it is
    /// pressed or after [`INPUT_NOTICE_MS`]. A newer notice replaces it.
    pub fn show_notice(&mut self, text: &str) {
        self.action_notice = Some(ActionNotice {
            text: text.to_owned(),
            shown_ms: self.session.now_ms(),
        });
    }

    /// Whether the user has been told, and not yet dismissed or let expire, that
    /// typed input was not sent. For tests and the window.
    #[must_use]
    pub fn input_refused(&self) -> bool {
        self.input_notice.is_some()
    }

    /// Take what the program has written. Returns the bytes handled.
    pub fn pump(&mut self) -> usize {
        self.pump_taking(None)
    }

    /// Wait up to `wait` for the program's next output, then take it as
    /// [`pump`](Self::pump) does. The wait ends as soon as output arrives.
    pub fn pump_wait(&mut self, wait: std::time::Duration) -> usize {
        self.pump_taking(Some(wait))
    }

    /// What the live grid's history is before output arrives, when the view is
    /// held somewhere in it: output can drop its oldest rows, which would slide
    /// the held place if it were left as a pixel offset.
    fn history_before_output(&self) -> Option<HistoryBefore> {
        if !matches!(self.scroll, Scroll::Pinned(_)) {
            return None;
        }
        let doc = self.session.document();
        let Some(Block::Grid(live)) = doc.blocks().last() else {
            return None;
        };
        let rows = live.history_rows();
        if rows == 0 {
            return None;
        }
        let (_, columns, _) = self.content_metrics();
        let screen_top = self.renderer.live_screen_top(doc, columns)?;
        let ch = self.renderer.cell().1;
        Some(HistoryBefore {
            blocks: doc.blocks().len(),
            top: screen_top.saturating_sub(u32::try_from(rows).unwrap_or(u32::MAX) * ch),
            prints: live.history_prints(),
        })
    }

    /// Move a held view up by the rows of the live grid's history that output
    /// dropped, so it keeps showing the same text; once those are gone it holds
    /// at the oldest output left.
    fn hold_view_through_eviction(&mut self, before: Option<HistoryBefore>) {
        let Some(before) = before else {
            return;
        };
        let doc = self.session.document();
        let Some(Block::Grid(live)) = doc.blocks().last() else {
            return;
        };
        if doc.blocks().len() != before.blocks {
            return;
        }
        let gone = Scroll::rows_evicted(&before.prints, &live.history_prints());
        if gone == 0 {
            return;
        }
        let pixels = u32::try_from(gone)
            .unwrap_or(u32::MAX)
            .saturating_mul(self.renderer.cell().1);
        self.scroll = self.scroll.after_eviction(before.top, pixels);
    }

    fn pump_taking(&mut self, wait: Option<std::time::Duration>) -> usize {
        self.refresh_front();
        let facts = self.facts_with(self.exited);
        self.input.observe(facts);
        let history = self.history_before_output();
        let bytes = match wait {
            Some(wait) => self.session.pump_wait(wait),
            None => self.session.pump(),
        };
        // The session stops after each sealed frame: route what came up to it,
        // then go on with the rest of the read.
        loop {
            let events = self.session.take_events();
            if !events.is_empty() {
                self.route(&events);
                // A sealed command start ends a line the shell was holding.
                let facts = self.facts();
                self.input.observe(facts);
            }
            if !self.session.resume() {
                break;
            }
        }
        if bytes > 0 {
            self.hold_view_through_eviction(history);
            self.track_reporting();
            self.cursor_epoch_ms = self.session.now_ms();
            self.refresh_find();
        }
        self.send_queued();
        self.tick();
        bytes
    }

    /// Send the next queued line once the shell is back at a sealed prompt and
    /// its line editor reads, after the checks every forwarded Enter must pass
    /// (they also ran when the prompt arrived). If the layer has lost its
    /// keys, or the shell's line now holds something else, the lines left go
    /// back into the box unsent.
    fn send_queued(&mut self) {
        if self.queued.is_empty() {
            return;
        }
        let facts = self.facts();
        if !self.sealed_keys || self.input.line_is_held() {
            self.put_back_queued();
            return;
        }
        if facts.sealed_prompt != Some(true) || self.input.mode(facts) != Mode::Editing {
            return;
        }
        self.session.recheck_seal();
        self.refresh_seal();
        if !self.sealed_keys {
            self.put_back_queued();
            return;
        }
        self.send_next_queued();
    }

    /// Write the next queued line. If the write fails (the program has ended
    /// or is not reading), that line and the rest go back into the box unsent.
    fn send_next_queued(&mut self) {
        let Some(next) = self.queued.pop_front() else {
            return;
        };
        if self
            .write_user_input(&next, true, self.queued_whole)
            .is_err()
        {
            self.queued.push_front(next);
            self.put_back_queued();
        }
    }

    fn put_back_queued(&mut self) {
        self.queued_whole = false;
        let parts: Vec<Vec<u8>> = self.queued.drain(..).collect();
        self.input.put_back(&crate::input_line::unsent_text(&parts));
        self.sync_box();
    }

    /// The window title to show if the program changed it since the last call:
    /// its title with the terminal's name, or the name alone after an empty or
    /// reset title. For the window chrome only; it is never drawn in the page.
    pub fn take_window_title(&mut self) -> Option<String> {
        self.session
            .take_title()
            .map(|t| crate::title::window_title(Some(&t)))
    }

    /// What the window should tell the system about the bell since the last
    /// call. The bell is always taken, so it cannot pile up.
    pub fn attention_step(&mut self) -> crate::attention::Step {
        let rang = self.session.take_bell();
        let now = self.session.now_ms();
        self.attention.step(rang, now, self.desk.focused)
    }

    /// Whether the program has exited.
    pub fn has_exited(&mut self) -> bool {
        self.exited = self.session.has_exited();
        self.exited
    }

    /// The window's contents: exactly `width` by `height` pixels.
    #[must_use]
    pub fn view(&self) -> Frame {
        let (columns, rows) = window_cells(self.width, self.height, &self.renderer);
        let editing_box = self.input.mode(self.facts_with(self.exited)) == Mode::Editing;
        let cursor = (!self.exited).then(|| crate::raster::CursorState {
            // While the box is the place to type, the grid's cursor is drawn
            // unfocused: there is one typeable place at a time.
            focused: self.desk.focused && !editing_box,
            blink_on: self.blink_on(self.session.now_ms()),
        });
        #[allow(
            unused_mut,
            reason = "the link prompt is drawn only with links-clipboard"
        )]
        let mut frame = self.renderer.render_window_input(
            self.session.document(),
            &window_for_box(columns, rows, self.box_rows),
            &self.toasts(),
            self.selection.as_ref(),
            self.scroll,
            (cursor, self.find_overlay().as_ref()),
            Some(&self.input_view()),
        );
        // The gutter is the terminal's: the marks go on after everything else.
        // With the box off, the prompt mark says the shell itself reads the
        // keys typed on the cursor's row.
        if self.input.is_inline()
            && !self.exited
            && InputLine::shell_reads_keys(self.facts_with(self.exited))
            && let Some((_, y, _)) = self.live_cursor_pixel()
        {
            self.renderer.paint_prompt_mark(&mut frame, y);
        }
        let marks = self.typed_marks();
        for (top, _) in &marks {
            self.renderer.paint_typed_mark(&mut frame, *top);
        }
        if let Some((top, index)) = marks.iter().find(|(_, i)| Some(*i) == self.typed_hover) {
            // One cell past the row's last drawn cell, counted in cells, so
            // wide characters are counted as wide as they are drawn.
            let after = self
                .typed
                .records()
                .get(*index)
                .and_then(|r| self.typed_row_end(r))
                .map_or(0, |end| u32::try_from(end + 1).unwrap_or(u32::MAX));
            self.renderer.paint_typed_tip(&mut frame, *top, after);
        }
        if let (false, Some(preedit)) = (editing_box, self.preedit_view())
            && !self.exited
            && let Some((x, y, right)) = self.live_cursor_pixel()
        {
            self.renderer
                .paint_preedit(&mut frame, (x, y), right, &preedit, self.desk.focused);
        }
        let drawn = (frame.width, frame.height);
        let mut frame = frame.viewport(self.width, self.height, self.renderer.theme().background);
        // The window is rarely a whole number of cells: the margin runs on to its edges.
        self.renderer.extend_margin(&mut frame, drawn);
        #[cfg(feature = "links-clipboard")]
        if let Some(prompt) = &self.links.prompt {
            // Last, over everything: a program's output cannot cover it.
            self.with_prompt_renderer(prompt, |r| {
                r.paint_link_prompt(&mut frame, prompt, self.links.scroll);
            });
        }
        if let Some(menu) = &self.menu.open {
            // Also last, over everything: a program's output cannot cover it.
            with_fit(
                &self.renderer,
                self.scale,
                self.base_scale,
                &self.menu.fit,
                |r| {
                    r.context_menu_box(self.width, self.height, menu)
                        .fits(self.width, self.height)
                },
                |r| r.paint_context_menu(&mut frame, menu),
            );
        }
        frame
    }
}

/// Whether the grid shows a record's line where the box sent it, now that a
/// sealed command has started for it: the logical line that starts on the
/// record's row must show the whole of it. When a line typed ahead ran first,
/// the shell drew that line there instead.
fn record_shown(session: &Session, record: &crate::typed::Record) -> bool {
    let Some(Block::Grid(live)) = session.document().blocks().last() else {
        return false;
    };
    record
        .line
        .and_then(|l| live.row_of(l))
        .and_then(|row| live.logical_line_from(row))
        .is_some_and(|shown| crate::typed::row_shows(&shown, &record.typed))
}

#[cfg(all(test, unix))]
mod tests {
    #[test]
    fn the_child_name_is_read_soon_then_ever_less_often() {
        let t0 = std::time::Instant::now();
        let mut c = super::ChildName::default();
        assert!(c.due(t0), "never read: read now");
        let mut gaps = Vec::new();
        let mut now = t0;
        for _ in 0..8 {
            c.read(now, "sh".to_owned());
            let next = c.next.unwrap_or(now);
            gaps.push(next - now);
            assert!(!c.due(now), "not again at once");
            now = next;
            assert!(c.due(now));
        }
        assert_eq!(gaps[0], std::time::Duration::from_millis(100));
        assert!(gaps.windows(2).all(|w| w[1] >= w[0]));
        assert_eq!(gaps[7], std::time::Duration::from_secs(5), "capped");
    }

    #[test]
    fn only_a_shell_is_called_the_shell() {
        for shell in ["sh", "bash", "zsh", "fish", "-zsh", "-bash"] {
            assert!(super::is_shell_name(shell), "{shell}");
        }
        for other in ["sleep", "vim", "less", "shellcheck", ""] {
            assert!(!super::is_shell_name(other), "{other}");
        }
        assert_eq!(super::plain_name("/usr/bin/vim"), "vim");
        assert_eq!(super::plain_name("/bin/a b\x1b[31m!c"), "ab31mc");
    }

    use super::App;
    use crate::layer::Passthrough;

    #[test]
    fn a_queued_line_whose_write_fails_goes_back_to_the_box_with_the_rest() {
        // Once the program has ended every write is refused. Its tty closing
        // ends the output stream, which is what the wait waits for.
        let mut app = App::start(
            Box::new(Passthrough),
            "/bin/sh",
            &["-c", "exit 0"],
            1,
            800,
            600,
        )
        .unwrap_or_else(|e| unreachable!("sh starts: {e}"));
        let end = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while !app.session.has_exited() {
            let left = end.saturating_duration_since(std::time::Instant::now());
            assert!(!left.is_zero(), "the program ended");
            app.pump_wait(left);
        }
        app.queued
            .extend([b"echo two\r".to_vec(), b"echo three\r".to_vec()]);
        app.send_next_queued();
        assert!(app.queued.is_empty(), "nothing is left queued");
        assert_eq!(
            app.input.text(),
            "echo two\necho three",
            "the line whose write failed and the one after it are back in the box"
        );
        assert_eq!(app.forwarded_enters(), 0, "no Enter was counted");
    }
}
