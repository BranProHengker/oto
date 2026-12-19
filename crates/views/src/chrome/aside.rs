use std::cell::Cell;
use std::hash::{DefaultHasher, Hash as _, Hasher as _};
use std::rc::Rc;
use std::{
    collections::{HashMap, HashSet},
    ops::Range,
    path::PathBuf,
};

use gpui::prelude::*;

use gpui::accesskit::{Role, Toggled};
use gpui::{
    Animation, AnimationExt as _, AnyElement, App, Bounds, ClickEvent, Context, Div, DragMoveEvent,
    Entity, ExternalPaths, FocusHandle, FontWeight, Modifiers, MouseButton, MouseDownEvent,
    MouseUpEvent, Pixels, Point, Render, ScrollHandle, ScrollStrategy, SharedString, Size,
    SpringConfig, SpringState, Task, UniformListScrollHandle, Window, canvas, div, ease_in_out, px,
    relative, size, svg, uniform_list,
};
use i18n::t;
use music::features::Radio;
use music::{
    CodeLine, CodeOrigin, CodeToken, Contributor, LyricsAttribution, LyricsHit, RadioSeed, Shape,
    TokenRole, Track, Voice,
};
use router::{Destination, LibraryTab, Link as _};
use state::{
    AppSettings, ListenMode, Lyrics, LyricsPreset, LyricsState, Network, Playback, PlaybackState,
    Queue, QueuePosition, QueueSections as Sections, QueueSlot as Slot, QueueView,
    RomanizationScripts, RomanizationStyle, Shelf, SideTab, Sonora, Whence,
};
use ui::{
    ActiveTheme as _, Avatar, Button, Card, ClippedText, Deselect, Dismiss, DraggedPin, Edge,
    Glowing as _, Initials, Menu, MenuItem, Motion, Motioned as _, PREFETCH_REACH, Perch, Pin,
    PinKind, Pinnable as _, Popup, Scrollbar, Scroller, Spot, Springs, Tails as _, Text, Vacancy,
    drop_gap, drop_marker, ease_out_cubic, ease_out_expo, eyebrow, faint, mix, picked_gap_sits,
    prefetch, snapped, vacant,
};
use unicode_bidi::{BidiClass, Direction};

use crate::chrome::player_bar::PlayerBar;
use crate::chrome::{Chrome, section_label};
use crate::shared::menus::ItemMenu;
use crate::shared::pins::Pinned as _;
use crate::shared::{effects, quiet};

const QUEUE: &str = "queue";
/// How many text heights across the picture of whoever queued a song is.
const ADDER_FACE: f32 = 1.4;
const BULLET: SharedString = SharedString::new_static("·");
const FADE: f32 = 96.;
const REST: f32 = FADE * 0.75;
/// Blank rows after the last queued song, on top of the ones that clear the player bar.
const TAIL_ROWS: usize = 1;
const BLUR: f32 = 0.13;
const BACKGROUND_SINGING_BLUR: Pixels = px(0.75);
const VEIL: f32 = 0.3;
const HAZE: f32 = 0.45;
const VERSE_FADE: f32 = 1.25;
const PAST: f32 = 0.4;
const AHEAD: f32 = 0.6;
const REVEAL: f32 = 0.6;
const ACTIVE_VERSE_GROWTH: Pixels = px(2.);
const FULLSCREEN_VERSE_GROWTH: Pixels = px(3.);
/// Space between phrases, relative to the resting verse size.
const VERSE_GAP: f32 = 0.6;
/// Vertical room around each phrase, relative to its resting text size.
const VERSE_PADDING: f32 = 0.15;
/// Side room around each phrase, relative to its resting text size. It is wider than
/// `VERSE_PADDING` because the line height and the space above capitals already pad the text
/// vertically, so the two read as equal.
const VERSE_SIDE_PADDING: f32 = 0.45;
/// How much larger than the lane text unsynced lyrics are set, while staying below a synced verse.
const PLAIN_LYRICS_GROWTH: f32 = 1.15;
// The largest window fullscreen lyrics keep their own size in. A larger one grows them by its
// share of this one, so a verse keeps its size relative to the window.
const LYRICS_FRAME: Size<Pixels> = size(px(1152.), px(648.));
// the most a large window grows fullscreen lyrics by
const LYRICS_FRAME_MOST: f32 = 2.;
const PINNED_SHARE: f32 = 0.25;
const PIN: f32 = 0.3;
// how far a row falls behind, in verse sizes
const LAG: f32 = 24.;
// never past this share
const LAG_SHARE: f32 = 0.28;
// movement the last row skips
const LAG_TRAIL: f32 = 0.9;
// The first row's physical spring. Rows farther along the viewport keep the same damping ratio but
// use a lower natural frequency, producing the cascading iMessage-like settle.
const LAG_STAGGER: f32 = 0.35;
const LAG_LEAST: Pixels = px(0.05);
const LAG_STALL: f32 = 0.064;
/// Below this a blur is not worth a layer of its own. The smallest `HAZE_STEP` falls under it,
/// since a quarter of a pixel cannot be seen and every distinct blur costs a whole layer.
pub(super) const HAZE_LEAST: Pixels = px(0.3);
/// The step a row's blur is rounded to. Neighbouring rows that land on the same step share one
/// offscreen layer in the renderer, where each distinct blur costs a layer of its own.
const HAZE_STEP: Pixels = px(0.25);
/// How far past the top and bottom of the lyrics view, as a share of its height, settled rows
/// are still laid out. Rows further out are spacers, and the margin keeps a row at an edge from
/// flipping between the two, which shapes its text again, as the sheet scrolls.
const SPARE_MARGIN: f32 = 0.25;
// How far a verse sinks while it is held.
const PRESSED: f32 = 0.955;
// What a sheet settling on the best answer comes in through: it blurs and fades
// on the way, once, on a curve that is the same going in as coming out.
const RESOLVE_BLUR: f32 = 0.2;
const RESOLVE_FADE: f32 = 0.5;
const SETTLE: std::time::Duration = std::time::Duration::from_secs(4);
/// How long the sheet may go undrawn before the song counts as having moved on without it. A
/// sheet that comes back later than this, to a verse more than one row from the one it left,
/// is put there at once rather than scrolled across everything it missed.
const AWAY: std::time::Duration = std::time::Duration::from_secs(1);
/// How far the place a put verse belongs may drift, in pixels, before the sheet is put again.
const PUT_REST: f32 = 0.5;
/// How many frames in a row the panel asks for to measure a list its last frame left without
/// bounds, so one laid out with no room never draws every frame waiting for some.
const REMEASURE: u8 = 4;
/// How long before the song ends a plain sheet scrolling along with it reaches its end.
const PLAIN_TAIL: std::time::Duration = std::time::Duration::from_secs(10);
/// How far a scrolling plain sheet may move between frames, in pixels, and still count as its
/// own step rather than the reader's scroll.
const PLAIN_REST: f32 = 0.5;
/// The longest step, in pixels, a plain sheet following the song takes at once. A longer one,
/// after a seek or a return to the song, glides there.
const PLAIN_STEP: f32 = 2.;
const INSTRUMENTAL_BREAK: std::time::Duration = std::time::Duration::from_secs(5);
const SWEEP_LEAST: std::time::Duration = std::time::Duration::from_millis(180);
// karaoke sweep ceiling
const KARAOKE_HZ: u32 = 45;
const KARAOKE_FRAME: std::time::Duration =
    std::time::Duration::from_nanos(1_000_000_000 / KARAOKE_HZ as u64);
const SWEEP_STRETCH: f32 = 1.4;
const SWEPT: f32 = 0.98;
const LANDING: f32 = 0.2;
// Monospace face & scale when code-style lyrics mode is enabled.
const CODE_FONT: &str = "JetBrains Mono";
const CODE_SCALE: f32 = 0.86;
// what a lane row actually takes, plus the gaps between lanes
const LANE_GAP_REM: f32 = 0.25;
const LANE_SLACK: f32 = 0.25;

/// A place in the sheet the pointer can be over: a verse, or the melody break
/// above it. They share a line index, so they need telling apart.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Warm {
    Verse(usize),
    Break(usize),
}

/// How near the pointer a spot is, and how far it has been pressed.
#[derive(Clone, Copy, Default)]
struct Touch {
    warmth: f32,
    depth: f32,
    waking: bool,
    settling: bool,
}

#[derive(Clone, Copy)]
struct Sung {
    karaoke: bool,
    lane: Pixels,
    scripts: Option<RomanizationScripts>,
    theme: ui::Theme,
    karaoke_tint: gpui::Hsla,
    lift: f32,
    from: gpui::Point<f32>,
    /// Whether the lyrics mostly read right to left, which puts the lead voice on the right.
    mirrored: bool,
    preset: state::LyricsPreset,
    code_animation: state::CodeAnimation,
}

/// How one verse is drawn outside the sheet, for a still picture of the lyrics such as the
/// settings preview. The sizes are the sheet's own, before an active verse grows.
#[derive(Clone, Copy)]
pub(crate) struct VerseLook {
    pub(crate) active: bool,
    /// The verse's text size and its romanized lane's.
    pub(crate) size: Pixels,
    pub(crate) lane: Pixels,
    pub(crate) karaoke: bool,
    pub(crate) scripts: Option<RomanizationScripts>,
    pub(crate) style: state::RomanizationStyle,
    /// How far out of focus the verse sits, from 0 for sharp to 1 at the sheet's edge.
    pub(crate) haze: f32,
    pub(crate) preset: state::LyricsPreset,
    pub(crate) code_animation: state::CodeAnimation,
}

#[derive(Clone, Copy)]
struct RowLook {
    playing: bool,
    drop_line: Option<Edge>,
    /// Whether the row is a song someone queued by hand, which names who did when it is known.
    queued: bool,
    /// Whether the row is on another device's queue, which this app shows but cannot change.
    remote: bool,
    /// Whether the row is part of the picked selection, which a drag moves together.
    picked: bool,
}

/// The queue rows picked in the panel, by the occurrence identity of each song, so a pick stays
/// with its song while the queue moves under it.
#[derive(Clone, Default)]
struct Picked {
    uids: HashSet<String>,
    /// The row a shift click walks from.
    anchor: Option<String>,
}

impl Picked {
    fn clear(&mut self) {
        self.uids.clear();
        self.anchor = None;
    }

    fn is_empty(&self) -> bool {
        self.uids.is_empty()
    }

    fn holds(&self, uid: &str) -> bool {
        self.uids.contains(uid)
    }

    /// Picks `uid` as a click does: alone, toggled into the set with the secondary modifier, or
    /// as a walk from the anchor to it with shift, over the rows `order` lists. Unpicking the
    /// anchor hands it to the nearest picked row after it, or before it, as the table does.
    fn pick(&mut self, uid: &str, order: &[String], extend: bool, toggle: bool) {
        if toggle {
            if self.uids.insert(uid.to_owned()) {
                self.anchor = Some(uid.to_owned());
            } else {
                self.uids.remove(uid);
                if self.anchor.as_deref() == Some(uid) {
                    self.anchor = self.nearest(uid, order);
                }
            }
            return;
        }
        if extend && let Some(anchor) = self.anchor.as_ref() {
            let from = order.iter().position(|held| held == anchor);
            let to = order.iter().position(|held| held == uid);
            if let (Some(from), Some(to)) = (from, to) {
                let (low, high) = (from.min(to), from.max(to));
                self.uids = order[low..=high].iter().cloned().collect();
                return;
            }
        }
        self.uids.clear();
        self.uids.insert(uid.to_owned());
        self.anchor = Some(uid.to_owned());
    }

    /// The picked row closest to `uid` in `order`, looking after it first.
    fn nearest(&self, uid: &str, order: &[String]) -> Option<String> {
        let at = order.iter().position(|held| held == uid)?;
        let (before, after) = order.split_at(at);
        after
            .iter()
            .chain(before.iter().rev())
            .find(|held| self.holds(held))
            .cloned()
    }

    /// Drops picks `listed` no longer answers for, and the anchor with its row.
    fn retain(&mut self, listed: impl Fn(&str) -> bool) {
        self.uids.retain(|uid| listed(uid));
        if self
            .anchor
            .as_deref()
            .is_some_and(|anchor| !self.uids.contains(anchor))
        {
            self.anchor = None;
        }
    }
}

/// What a drop onto the queue carried: drag within the app, or files from another program.
enum Dragged<'a> {
    Pin(&'a DraggedPin),
    Paths(&'a [PathBuf]),
}

/// The credit under a sheet, resolved once for the answer it names and the language it was read
/// in, since the sheet redraws every frame while a song plays.
struct Credit {
    source: &'static str,
    writers: Vec<String>,
    attribution: Option<LyricsAttribution>,
    language: i18n::Language,
    from: SharedString,
    link: Option<SharedString>,
    submitter: Option<(SharedString, SharedString)>,
    by: Option<SharedString>,
}

impl Credit {
    fn new(hit: &LyricsHit, language: i18n::Language) -> Self {
        let (from, by) = credit_lines(hit.source, &hit.writers);
        let link = hit
            .attribution
            .as_ref()
            .map(|attribution| SharedString::from(attribution.page.clone()));
        let submitter = hit
            .attribution
            .as_ref()
            .and_then(|attribution| attribution.submitter.as_ref())
            .map(|submitter| {
                (
                    t!("lyrics-submitter", name = submitter.name.as_str()),
                    SharedString::from(submitter.page.clone()),
                )
            });
        Self {
            source: hit.source,
            writers: hit.writers.clone(),
            attribution: hit.attribution.clone(),
            language,
            from,
            link,
            submitter,
            by,
        }
    }
}

/// What the height of a settled lyrics row depends on besides its own words. A row off screen is
/// drawn as a spacer of the height it was last laid out at, and only while none of this has
/// changed since then.
#[derive(Clone, Copy, PartialEq)]
struct SheetLayout {
    viewport: Size<Pixels>,
    width: Pixels,
    verse: Pixels,
    lane: Pixels,
    scripts: Option<RomanizationScripts>,
    rem: Pixels,
    scale: f32,
    font: u64,
}

#[derive(Clone)]
struct ContextMenuState {
    track: Track,
    revision: u64,
    position: Point<Pixels>,
}

pub(crate) struct Aside {
    queue: Entity<Queue>,
    playback: Entity<Playback>,
    lyrics: Entity<Lyrics>,
    settings: Entity<AppSettings>,
    tab: SideTab,
    verse_bar: Entity<Scrollbar>,
    followed: Option<usize>,
    nudges: u64,
    pinned: bool,
    nudged: Option<std::time::Instant>,
    verse_of: Option<String>,
    verse_take: u64,
    verse_code_take: u64,
    placing: bool,
    /// The verse the sheet was last put on without a glide, and the offset it was put at. While
    /// that verse is still the one followed, the sheet is put again whenever layout moves the
    /// place it belongs, since the rows only reach their final sizes a few frames after the
    /// sheet first shows.
    put: Option<(usize, Pixels)>,
    /// When the verses were last followed, which tells a sheet that was off screen for a while.
    drawn: std::time::Instant,
    /// How far the reader scrolled a plain sheet away from where the song puts it, which it
    /// keeps while it goes on scrolling at the song's pace.
    plain_shift: Pixels,
    /// Where a plain sheet scrolling with the song stood last frame, so a move between frames
    /// tells the reader's scroll apart from the sheet's own.
    plain_at: Option<Pixels>,
    context_menu: Option<ContextMenuState>,
    lyrics_menu: Option<Point<Pixels>>,
    track_menu: ItemMenu,
    drop_gap: Option<usize>,
    /// The queue rows picked in the panel, which a drag moves together.
    picked: Picked,
    /// The history rows picked in the panel, which a drag copies into the queue together. Only
    /// one of the two sections holds picks at a time.
    past_picked: Picked,
    /// Whether the press now bubbling up started on a row, so the panel keeps the picks.
    row_pressed: bool,
    /// Holds the focus once a row is picked, so Escape reaches the panel.
    focus: FocusHandle,
    /// The queue row being dragged, kept so a release outside the panel can remove it.
    dragged_queue: Option<(Spot, DraggedPin)>,
    scroll: UniformListScrollHandle,
    scrollbar: Entity<Scrollbar>,
    past_len: usize,
    /// The id of the steered device's track the list was last pinned for, or `None` over this
    /// app's own queue. A change pins the now-playing row again.
    queue_track: Option<String>,
    anchor: bool,
    titled: bool,
    aiming: bool,
    rested: Option<Pixels>,
    since: std::time::Instant,
    over: Option<Warm>,
    hovered: Option<Warm>,
    fading: Option<Warm>,
    linger: Option<Task<()>>,
    previous_active_line: Option<usize>,
    departing_line: Option<usize>,
    departed: std::time::Instant,
    arrived: std::time::Instant,
    arrival: u64,
    departure: u64,
    lyrics_wrap_width: Option<Pixels>,
    lyrics_wrap_size: Option<Pixels>,
    lyrics_wraps: HashMap<usize, Wrapped>,
    lane_rooms: HashMap<usize, Pixels>,
    seen: Pixels,
    flying: bool,
    flew: bool,
    slid: std::time::Instant,
    drifts: HashMap<usize, SpringState>,
    pinning: Option<usize>,
    held: Option<Warm>,
    rising: Option<Warm>,
    sank: std::time::Instant,
    sinking: Option<Task<()>>,
    swept_frame: std::time::Instant,
    sweeping: Option<Task<()>>,
    showed: bool,
    resolving: bool,
    credit: Option<Credit>,
    /// Set once the sheet has been laid out, and taken by the next render, so rows are only stood
    /// in for while the bounds the scroll handle holds are the last frame's.
    laid: Rc<Cell<bool>>,
    /// What the render could not measure, which the layout of its frame asks another frame for.
    remeasure: Rc<Remeasure>,
    /// Whether the panel is drawn anywhere. A hidden one leaves the position, playback and the
    /// lyrics alone, and draws once as it shows again to catch up with them.
    shown: bool,
    sheet_layout: Option<SheetLayout>,
    /// Whether the sheet put up last has not been laid out yet, so the bounds the scroll handle
    /// holds are still the previous sheet's. Its rows are hazed in full until it has been.
    unlaid: bool,
    /// Which rows this frame drew with nothing about them in motion, by row.
    settled: Vec<bool>,
    /// The same for the frame before, which the scroll handle's bounds describe.
    was_settled: Vec<bool>,
    /// The last instrumental break drawn playing, for seeing its dots out when left early.
    interlude_stand: Option<super::interlude::Stand>,
    /// When the currently playing instrumental break first appeared on screen.
    interlude_since: Option<(usize, std::time::Instant)>,
    /// A break left early while the sheet watched, still animating its dots out.
    interlude_cut: Option<(super::interlude::Stand, std::time::Instant)>,
}

/// What a render of the panel found it could not measure yet, which the layout of the same frame
/// answers by asking for one more, a few times in a row at most.
#[derive(Default)]
struct Remeasure {
    /// Set by a render that found a list without bounds, and taken by the layout after it.
    wanted: Cell<bool>,
    /// How many frames in a row were asked for, cleared by a render that measured everything.
    asked: Cell<u8>,
}

impl Aside {
    pub(crate) fn new(
        queue: Entity<Queue>,
        playback: Entity<Playback>,
        tab: SideTab,
        cx: &mut Context<Self>,
    ) -> Self {
        cx.observe(&queue, |this, queue, cx| {
            let revision = queue.read(cx).revision();
            if this
                .context_menu
                .as_ref()
                .is_some_and(|menu| menu.revision != revision)
            {
                this.track_menu.reset(cx);
                this.context_menu = None;
            }
            this.redraw(cx);
        })
        .detach();
        cx.observe(&playback, |this, _, cx| this.redraw(cx))
            .detach();
        // only the lyrics follow the position as it moves (including dual preview)
        let ticks = playback.read(cx).ticks().clone();
        cx.observe(&ticks, |this, _, cx| {
            if this.tab == SideTab::Lyrics || this.settings.read(cx).dual_preview() {
                this.redraw(cx);
            }
        })
        .detach();
        let chrome = Chrome::entity(cx);
        cx.observe(&chrome, |this, _, cx| this.redraw(cx)).detach();

        let me = cx.entity_id();
        let scroll = UniformListScrollHandle::new();
        let scrollbar =
            cx.new(|_| Scrollbar::new(scroll.0.borrow().base_handle.clone()).watching(me));
        let playlist_scrollbar = cx.new(|_| Scrollbar::inset().watching(me));
        let library = Sonora::global(cx).library.clone();
        cx.observe(&library, |this, _, cx| {
            if this.context_menu.is_some() {
                this.redraw(cx);
            }
        })
        .detach();
        let lyrics = Sonora::global(cx).lyrics.clone();
        cx.observe(&lyrics, |this, _, cx| this.redraw(cx)).detach();
        let settings = Sonora::global(cx).settings.clone();
        cx.observe(&settings, |this, _, cx| this.redraw(cx))
            .detach();
        let verse_bar = cx.new(|_| {
            Scrollbar::new(ScrollHandle::new())
                .spring(Springs::LYRICS_SCROLL)
                .watching(me)
        });

        Self {
            queue,
            playback,
            lyrics,
            settings,
            tab,
            verse_bar,
            followed: None,
            nudges: 0,
            pinned: true,
            nudged: None,
            verse_of: None,
            verse_take: 0,
            verse_code_take: 0,
            placing: false,
            put: None,
            drawn: std::time::Instant::now(),
            plain_shift: Pixels::ZERO,
            plain_at: None,
            context_menu: None,
            track_menu: ItemMenu::new(playlist_scrollbar, cx),
            drop_gap: None,
            picked: Picked::default(),
            past_picked: Picked::default(),
            row_pressed: false,
            focus: cx.focus_handle(),
            dragged_queue: None,
            scroll,
            scrollbar,
            past_len: 0,
            queue_track: None,
            anchor: true,
            titled: true,
            aiming: false,
            rested: None,
            since: std::time::Instant::now(),
            over: None,
            hovered: None,
            fading: None,
            linger: None,
            previous_active_line: None,
            departing_line: None,
            departed: std::time::Instant::now(),
            arrived: std::time::Instant::now(),
            arrival: 0,
            departure: 0,
            lyrics_wrap_width: None,
            lyrics_wrap_size: None,
            lyrics_wraps: HashMap::new(),
            lane_rooms: HashMap::new(),
            seen: px(0.),
            flying: false,
            flew: true,
            slid: std::time::Instant::now(),
            drifts: HashMap::new(),
            pinning: None,
            held: None,
            rising: None,
            sank: std::time::Instant::now(),
            sinking: None,
            swept_frame: std::time::Instant::now(),
            sweeping: None,
            showed: false,
            resolving: false,
            credit: None,
            lyrics_menu: None,
            laid: Rc::new(Cell::new(false)),
            remeasure: Rc::default(),
            shown: true,
            sheet_layout: None,
            unlaid: false,
            settled: Vec::new(),
            was_settled: Vec::new(),
            interlude_stand: None,
            interlude_since: None,
            interlude_cut: None,
        }
    }

    pub(crate) fn strip(&mut self) {
        self.titled = false;
    }

    /// Says whether the panel is drawn anywhere. A hidden one stops redrawing as the position,
    /// playback and the lyrics move, and draws as it shows again to catch up with them.
    pub(crate) fn set_shown(&mut self, shown: bool, cx: &mut Context<Self>) {
        if self.shown == shown {
            return;
        }
        self.shown = shown;
        if shown {
            self.remeasure.asked.set(0);
            cx.notify();
        }
    }

    /// Draws the panel again for something it shows, but only while it is drawn anywhere.
    fn redraw(&mut self, cx: &mut Context<Self>) {
        if self.shown {
            cx.notify();
        }
    }

    /// Whether a track menu is open over the panel, which keeps the fullscreen chrome awake.
    pub(crate) fn menu_open(&self) -> bool {
        self.context_menu.is_some()
    }

    /// Whether the pointer is parked on the panel's scrollbar. Fullscreen
    /// reads this to keep its chrome awake while the reader holds it.
    pub(crate) fn scrollbar_active(&self, cx: &App) -> bool {
        match self.tab {
            SideTab::Lyrics => self.verse_bar.read(cx).hovered(),
            // the members and comments are never drawn here, but by `Members` and `Comments`
            SideTab::Members | SideTab::Comments => false,
            SideTab::Queue => self.scrollbar.read(cx).hovered(),
        }
    }

    pub(crate) fn show(&mut self, tab: SideTab, cx: &mut Context<Self>) {
        if self.tab != tab {
            self.tab = tab;
            self.forget_verse();
            self.anchor_verse();
        }
        self.anchor = true;
        cx.notify();
    }

    pub(crate) fn dismiss(&mut self, cx: &mut Context<Self>) {
        self.track_menu.reset(cx);
        self.context_menu = None;
        cx.notify();
    }

    /// How far a verse has sunk under the pointer, or risen back after being let
    /// go of.
    fn sink_progress(&self, window: &mut Window) -> f32 {
        let span = Motion::Quick.span().as_secs_f32().max(f32::EPSILON);
        let progress = (self.sank.elapsed().as_secs_f32() / span).clamp(0., 1.);
        if progress < 1. {
            window.request_animation_frame();
        }
        ease_in_out(progress)
    }

    fn touch(&self, spot: Warm, sharpen: f32, sink: f32) -> Touch {
        let waking = self.hovered == Some(spot);
        let settling = self.fading == Some(spot);
        Touch {
            warmth: match (waking, settling) {
                (true, _) => 1.,
                (_, true) => 1. - sharpen,
                _ => 0.,
            },
            depth: match (self.held == Some(spot), self.rising == Some(spot)) {
                (true, _) => sink,
                (_, true) => 1. - sink,
                _ => 0.,
            },
            waking,
            settling,
        }
    }

    /// Whether the pointer has anything to do with a spot, over it, warming it, holding it or letting
    /// it go. Such a row keeps its listeners, so it hears the pointer leave.
    fn handled(&self, spot: Warm) -> bool {
        [self.over, self.hovered, self.fading, self.held, self.rising].contains(&Some(spot))
    }

    fn press_verse(&mut self, spot: Warm, down: bool, cx: &mut Context<Self>) {
        match down {
            true => {
                if self.held == Some(spot) {
                    return;
                }
                self.held = Some(spot);
                self.rising = None;
                self.sinking = None;
                self.sank = std::time::Instant::now();
            }
            false => {
                if self.held != Some(spot) {
                    return;
                }
                self.held = None;
                self.rising = Some(spot);
                self.sank = std::time::Instant::now();
                self.sinking = Some(cx.spawn(async move |this, cx| {
                    cx.background_executor().timer(Motion::Quick.span()).await;
                    this.update(cx, |this, cx| {
                        if this.rising != Some(spot) {
                            return;
                        }
                        this.rising = None;
                        cx.notify();
                    })
                    .ok();
                }));
            }
        }
        cx.notify();
    }

    /// Lets go of whichever verse or break is held. Any left release in the window does it, so
    /// the sheet listens once for every row rather than each row listening for its own.
    fn release_verse(&mut self, cx: &mut Context<Self>) {
        if let Some(spot) = self.held {
            self.press_verse(spot, false, cx);
        }
    }

    /// Asks for the next frame of something that moves on its own, the karaoke sweep or a plain
    /// sheet scrolling with the song.
    fn keep_moving(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if window.is_window_active() {
            window.request_animation_frame();
            return;
        }
        if self.sweeping.is_some() {
            return;
        }
        let saved = self.settings.read(cx).saver().interval();
        let interval = saved.unwrap_or(KARAOKE_FRAME);
        let wait = interval.saturating_sub(self.swept_frame.elapsed());
        self.sweeping = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(wait).await;
            this.update(cx, |this, cx| {
                this.swept_frame = std::time::Instant::now();
                this.sweeping = None;
                cx.notify();
            })
            .ok();
        }));
    }

    fn sharpen_progress(&self, window: &mut Window) -> f32 {
        let span = ui::dim_span().as_secs_f32().max(f32::EPSILON);
        let progress = (self.since.elapsed().as_secs_f32() / span).clamp(0., 1.);
        if progress < 1. {
            window.request_animation_frame();
        }
        ease_in_out(progress)
    }

    fn forget_verse(&mut self) {
        self.flying = false;
        self.put = None;
        self.pinning = None;
        self.previous_active_line = None;
        self.departing_line = None;
        self.placing = true;
        self.unlaid = true;
        self.laid.set(false);
        self.forget_measurements();
    }

    fn forget_measurements(&mut self) {
        self.lyrics_wraps.clear();
        self.lane_rooms.clear();
        self.drifts.clear();
        self.sheet_layout = None;
        self.settled.clear();
        self.was_settled.clear();
    }

    // the panel took the wheel
    fn flown(&mut self, goal: Pixels, from: Pixels) {
        self.flying = true;
        self.flew = goal <= from;
    }

    // only automatic scrolls
    fn lagged(
        &mut self,
        scroll: &ScrollHandle,
        presentation: Pixels,
        verse: Pixels,
        nudges: u64,
    ) -> Drag {
        let now = std::time::Instant::now();
        let beat = now.duration_since(self.slid).as_secs_f32().min(LAG_STALL);
        self.slid = now;

        // follow the seen position
        let offset = scroll.offset().y + presentation;
        let step = offset - self.seen;
        self.seen = offset;
        if nudges != self.nudges {
            self.flying = false;
        }

        Drag {
            step: match self.flying {
                true => step,
                false => px(0.),
            },
            beat,
            downward: self.flew,
            most: (verse * LAG).min(scroll.bounds().size.height * LAG_SHARE),
        }
    }

    /// Steps the physical spring that makes a row lag behind the sheet, fed the inverse scroll
    /// delta and keeping its velocity so a retarget does not restart it. Returns how far the row
    /// is drawn from its place while it still moves, and `None` once it rests, so the caller asks
    /// for one more frame per render however many rows are moving.
    fn dragged(&mut self, row: usize, along: f32, drag: Drag) -> Option<Pixels> {
        let held = self.drifts.get(&row).copied();
        if held.is_none() && drag.step == px(0.) {
            return None;
        }
        let mut state = held.unwrap_or_default();
        state.position = (px(state.position) - drag.step * (LAG_TRAIL * along))
            .clamp(-drag.most, drag.most)
            .as_f32();
        let spring = lag_spring(along);
        state = spring.step(state, 0., drag.beat);
        if spring.is_settled(state, 0., LAG_LEAST.as_f32()) {
            self.drifts.remove(&row);
            return None;
        }
        self.drifts.insert(row, state);
        Some(px(state.position))
    }

    /// Lights the spot under the pointer at once, and lets the one the pointer left fade out.
    fn set_hovered(&mut self, spot: Warm, over: bool, cx: &mut Context<Self>) {
        if !over {
            if self.over == Some(spot) {
                self.over = None;
            }
            if self.hovered == Some(spot) {
                self.hovered = None;
                self.settle(spot, cx);
            }
            return;
        }

        self.over = Some(spot);
        if self.hovered == Some(spot) {
            return;
        }
        if self.fading == Some(spot) {
            self.fading = None;
        }
        // The spot the pointer came from may hear it leave only after this one hears it
        // arrive, so its fade starts here.
        if let Some(left) = self.hovered.replace(spot) {
            self.settle(left, cx);
        }
        cx.notify();
    }

    /// Starts the fade of a spot the pointer has left, and forgets the spot once it is over.
    fn settle(&mut self, spot: Warm, cx: &mut Context<Self>) {
        self.fading = Some(spot);
        self.since = std::time::Instant::now();
        self.linger = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(ui::dim_span()).await;
            this.update(cx, |this, cx| {
                if this.fading != Some(spot) {
                    return;
                }
                this.fading = None;
                cx.notify();
            })
            .ok();
        }));
        cx.notify();
    }

    /// The upcoming occurrence ids in the order the queue lists them.
    fn upcoming_uids(&self, cx: &App) -> Vec<String> {
        self.queue
            .read(cx)
            .upcoming_uids()
            .map(str::to_owned)
            .collect()
    }

    /// The picked rows as upcoming indices, in play order. An occurrence can sit in the history
    /// and in the queue at once (a replay), so the queue's own order answers which upcoming row
    /// a picked song is, never the first place the whole queue holds it. The queue is walked
    /// once, so a wide selection costs no more than the queue is long.
    fn picked_rows(&self, cx: &App) -> Vec<usize> {
        self.queue
            .read(cx)
            .upcoming_uids()
            .enumerate()
            .filter(|(_, uid)| self.picked.holds(uid))
            .map(|(index, _)| index)
            .collect()
    }

    /// The pins of the picked songs in queue order, which a drag of the selection carries out of
    /// the queue. Stations and songs without an id stay behind, though a move within the queue
    /// takes every picked row.
    fn picked_pins(&self, cx: &App) -> Rc<[Pin]> {
        let queue = self.queue.read(cx);
        song_pins(&self.picked, queue.upcoming().zip(queue.upcoming_uids()))
    }

    /// The pins of the picked history songs in play order, which a drag copies into the queue.
    fn past_picked_pins(&self, cx: &App) -> Rc<[Pin]> {
        let queue = self.queue.read(cx);
        song_pins(&self.past_picked, queue.past().zip(queue.past_uids()))
    }

    /// The picked rows a drag pressed on upcoming row `held` moves together, when that row is
    /// one of several picked. A drag from a row outside the selection moves that row alone.
    fn picked_move(&self, held: Spot, cx: &App) -> Option<Vec<usize>> {
        let rows = self.picked_rows(cx);
        (rows.len() > 1 && rows.contains(&held.index)).then_some(rows)
    }

    /// Picks the queue row `uid` as a click with `modifiers` does, over the rows the queue lists.
    fn pick(&mut self, uid: &str, extend: bool, toggle: bool, cx: &mut Context<Self>) {
        let order = self.upcoming_uids(cx);
        self.past_picked.clear();
        self.picked.pick(uid, &order, extend, toggle);
        cx.notify();
    }

    /// Picks the history row `uid` as a click does, over the rows the history lists.
    fn pick_past(&mut self, uid: &str, extend: bool, toggle: bool, cx: &mut Context<Self>) {
        let order: Vec<String> = self.queue.read(cx).past_uids().map(str::to_owned).collect();
        self.picked.clear();
        self.past_picked.pick(uid, &order, extend, toggle);
        cx.notify();
    }

    fn has_picks(&self) -> bool {
        !self.picked.is_empty() || !self.past_picked.is_empty()
    }

    fn clear_picks(&mut self) {
        self.picked.clear();
        self.past_picked.clear();
    }

    /// Drops picks for songs the queue no longer lists, or every pick over another device's
    /// queue, which this app does not edit. A song that plays again can sit in the history and
    /// the queue at once, so only the upcoming entries keep a pick, and the upcoming ids are
    /// gathered once rather than searched for each pick.
    fn settle_picked(&mut self, editable: bool, cx: &App) {
        if !editable {
            self.clear_picks();
            return;
        }
        let queue = self.queue.read(cx);
        let listed: HashSet<&str> = queue.upcoming_uids().collect();
        self.picked.retain(|uid| listed.contains(uid));
        let played: HashSet<&str> = queue.past_uids().collect();
        self.past_picked.retain(|uid| played.contains(uid));
    }

    /// Clears every pick on Escape, which the workspace sends as `Deselect` or `Dismiss`, or lets
    /// the key go on when nothing is picked. While a drag of the picks runs, the key does nothing.
    fn deselect(&mut self, cx: &mut Context<Self>) {
        if !self.has_picks() {
            cx.propagate();
            return;
        }
        // A drag carries the picks it started with, so they stay until it ends.
        if cx.has_active_drag() {
            return;
        }
        self.clear_picks();
        cx.notify();
    }

    /// Clears every pick after a press that landed on no row.
    fn drop_picks(&mut self, cx: &mut Context<Self>) {
        if std::mem::take(&mut self.row_pressed) || !self.has_picks() {
            return;
        }
        self.clear_picks();
        cx.notify();
    }

    fn set_gap(
        &mut self,
        bounds: Bounds<Pixels>,
        position: Point<Pixels>,
        row: usize,
        dragged: Option<&DraggedPin>,
        cx: &mut Context<Self>,
    ) {
        let Some(gap) = drop_gap(bounds, position, row) else {
            return;
        };
        let gap = match dragged.and_then(|dragged| dragged.spot(QUEUE)) {
            Some(held) => {
                // The gaps a drag's rows already sit in are where the drop would change
                // nothing, so they are not offered.
                let sits = match self.picked_move(held, cx) {
                    Some(rows) => picked_gap_sits(&rows, gap),
                    None => gap == held.index || gap == held.index + 1,
                };
                (!sits).then_some(gap)
            }
            None => Some(gap),
        };
        if self.drop_gap != gap {
            self.drop_gap = gap;
            cx.notify();
        }
    }

    fn enqueue(&mut self, pins: &[Pin], gap: Option<usize>, cx: &mut Context<Self>) {
        self.playback
            .update(cx, |playback, cx| playback.enqueue_pins(pins, gap, cx));
    }

    fn enqueue_paths(&mut self, paths: &[PathBuf], gap: Option<usize>, cx: &mut Context<Self>) {
        self.playback.update(cx, |playback, cx| {
            playback.enqueue_paths(paths.to_vec(), gap, cx)
        });
    }

    /// Applies a drop anywhere on the queue at the gap the marker shows, since the marker reaches
    /// past a row into the header and spacing around it. A track moved within the queue stays put
    /// when no gap is marked, and a track dragged in from elsewhere then goes to the end. Files
    /// from another program go in at the marked gap, or at the end when none is marked.
    fn land(&mut self, dropped: Dragged<'_>, cx: &mut Context<Self>) {
        let gap = self.drop_gap.take();
        match dropped {
            Dragged::Pin(dragged) => match (dragged.spot(QUEUE), gap) {
                (Some(held), Some(gap)) => {
                    let rows = self.picked_move(held, cx);
                    self.queue.update(cx, |queue, cx| {
                        if queue.revision() != held.revision {
                            return;
                        }
                        match rows {
                            Some(rows) => queue.move_upcoming_to_gap_many(&rows, gap, cx),
                            None => queue.move_upcoming_to_gap(held.index, gap, cx),
                        }
                    });
                }
                (Some(_), None) => {}
                (None, gap) => self.enqueue(&dragged.pins(), gap, cx),
            },
            Dragged::Paths(paths) => self.enqueue_paths(paths, gap, cx),
        }
        cx.notify();
    }

    fn dismiss_menu(&mut self, cx: &mut Context<Self>) {
        self.track_menu.reset(cx);
        self.context_menu = None;
        self.lyrics_menu = None;
        cx.notify();
    }

    /// Removes the dragged row only if it was released past the panel, away from any place that
    /// takes it, and still names the same occurrence in Sonora's queue.
    fn remove_dragged(&mut self, cx: &mut Context<Self>) {
        let Some((spot, dragged)) = self.dragged_queue.take() else {
            return;
        };
        if !cx.has_active_drag() || !dragged.discards() {
            return;
        }
        let queue = self.queue.read(cx);
        if queue.revision() != spot.revision {
            return;
        }
        let Some(uid) = queue
            .uid(QueuePosition::Upcoming(spot.index))
            .map(str::to_owned)
        else {
            return;
        };
        self.playback
            .update(cx, |playback, cx| playback.remove_queued(&uid, cx));
    }

    fn open_lyrics_menu(&mut self, position: Point<Pixels>, cx: &mut Context<Self>) {
        self.context_menu = None;
        self.lyrics_menu = Some(position);
        cx.notify();
    }

    fn dismiss_lyrics_menu(&mut self, cx: &mut Context<Self>) {
        self.lyrics_menu = None;
        cx.notify();
    }

    fn row(
        track: Track,
        index: usize,
        position: QueuePosition,
        queue_revision: u64,
        (look, group): (RowLook, &Rc<[Pin]>),
        (place, total): (usize, usize),
        cx: &Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let RowLook {
            playing,
            drop_line,
            queued,
            remote,
            picked,
        } = look;
        let theme = *cx.theme();
        let queue_index = position.upcoming().filter(|_| !remote);
        let uid = Sonora::global(cx)
            .queue
            .read(cx)
            .uid(position)
            .map(str::to_owned);
        let play_uid = uid.clone();
        let press_uid = uid.clone();
        let current = position == QueuePosition::Current;
        let removable = !remote && !current;
        let title = match position {
            QueuePosition::Past(_) => theme.muted_foreground,
            QueuePosition::Current => theme.primary,
            QueuePosition::Upcoming(_) => theme.foreground,
        };
        let station = ListenMode::of(Some(&track)).live();
        let pin = track.pin();
        let menu_track = track.clone();
        // A queue entry keeps its uid while it moves, so its nodes stay put for screen readers.
        let key = match (uid.as_deref(), position) {
            (Some(uid), QueuePosition::Past(_)) => format!("past-{uid}"),
            (Some(uid), QueuePosition::Current) => format!("now-{uid}"),
            (Some(uid), QueuePosition::Upcoming(_)) => format!("next-{uid}"),
            (None, _) => index.to_string(),
        };
        let added = track
            .meta
            .added_by
            .as_deref()
            .filter(|added| queued && !added.name.is_empty() && added.name != added.id);
        let about = match added {
            Some(added) => SharedString::from(format!(
                "{}, {}",
                track.artists,
                t!("queue-added-by", name = added.name.as_str())
            )),
            None => SharedString::from(track.artists.clone()),
        };

        let card = Card::new(
            SharedString::from(format!("queue-track-{key}")),
            SharedString::from(track.name.clone()),
        )
        .aria_description(about)
        .cover(track.cover.as_deref().map(str::to_owned))
        // A row with nothing under its title, as a radio station's is, keeps it centred
        .when(!track.artists.is_empty() || added.is_some(), |card| {
            card.bare_meta(
                div()
                    .flex()
                    .items_center()
                    .gap_1()
                    .min_w_0()
                    .child(
                        crate::shared::cells::artist_links(
                            SharedString::from(format!("queue-track-artist-{key}")),
                            &track.artist_refs,
                            track.artists.clone(),
                            theme.muted_foreground,
                        )
                        .text_size(theme.text(Text::Small))
                        .truncate(),
                    )
                    .when_some(added, |this, added| this.child(adder(added, &theme))),
            )
        })
        .tint(title)
        .chosen(picked)
        .when(track.explicit, Card::explicit)
        .when(station, |card| card.fallback("icons/radio.svg").stops())
        .when(!remote || current, |card| {
            card.play(
                playing,
                cx.listener(move |this, _, _, cx| {
                    this.playback
                        .update(cx, |playback, cx| match (remote, play_uid.as_deref()) {
                            (true, _) => playback.toggle_play(cx),
                            (false, Some(uid)) => playback.play_queue(uid, cx),
                            _ => {}
                        });
                }),
            )
        })
        .menu(cx.listener(move |this, event: &MouseDownEvent, _, cx| {
            this.track_menu.reset(cx);
            this.context_menu = Some(ContextMenuState {
                track: menu_track.clone(),
                revision: queue_revision,
                position: event.position,
            });
            cx.notify();
        }))
        .when(!remote && !current, |card| {
            card.press(cx.listener(move |this, event: &ClickEvent, window, cx| {
                let (modifiers, clicks) = match event {
                    ClickEvent::Mouse(click) => (click.down.modifiers, click.down.click_count),
                    // A keyboard or screen reader activation plays at once, as a double
                    // click would.
                    _ => (Modifiers::default(), 2),
                };
                // One click on a row of this app's own queue picks it, and only a second click,
                // or the play button, plays it. A click with Shift or Ctrl always picks, so fast
                // toggling never plays the row.
                let picking = clicks < 2 || modifiers.shift || modifiers.secondary(cx);
                if picking && let Some(uid) = press_uid.as_deref() {
                    window.focus(&this.focus, cx);
                    let (extend, toggle) =
                        (modifiers.shift, modifiers.secondary(cx) && !modifiers.shift);
                    match queue_index {
                        Some(_) => this.pick(uid, extend, toggle, cx),
                        None => this.pick_past(uid, extend, toggle, cx),
                    }
                    return;
                }
                if let Some(uid) = press_uid.as_deref() {
                    this.playback
                        .update(cx, |playback, cx| playback.play_queue(uid, cx));
                }
            }))
        })
        .when(removable, |card| {
            card.collapsed_action(
                Button::new(SharedString::from(format!("remove-queued-track-{key}")))
                    .ghost()
                    .small()
                    .mr_1()
                    .icon("icons/x.svg")
                    .tooltip("menu-remove-from-queue")
                    .tint(theme.muted_foreground)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        this.queue.update(cx, |queue, cx| {
                            if let Some(position) =
                                uid.as_deref().and_then(|uid| queue.position(uid))
                            {
                                queue.remove(position, cx);
                            }
                        });
                    })),
            )
        })
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(|this, _, _, _| this.row_pressed = true),
        )
        .when_some(queue_index, |this, target| {
            this.on_drag_move(
                cx.listener(move |this, event: &DragMoveEvent<DraggedPin>, _, cx| {
                    let dragged = event.drag(cx).clone();
                    this.set_gap(
                        event.bounds,
                        event.event.position,
                        target,
                        Some(&dragged),
                        cx,
                    );
                }),
            )
            .on_drag_move(cx.listener(
                move |this, event: &DragMoveEvent<ExternalPaths>, _, cx| {
                    this.set_gap(event.bounds, event.event.position, target, None, cx);
                },
            ))
        })
        .when_some(pin, |this, pin| match queue_index {
            Some(index) => {
                let group = match picked {
                    true => group.clone(),
                    false => Rc::from([]),
                };
                this.pin_from_selection(
                    pin,
                    Spot::new(QUEUE, index).revision(queue_revision),
                    group,
                )
            }
            None if picked => this.pin_selection(pin, group.clone()),
            None => this.pin(pin),
        });

        div()
            .id(SharedString::from(format!("queue-track-container-{key}")))
            .role(Role::ListItem)
            .aria_position_in_set(place)
            .aria_size_of_set(total)
            .relative()
            .min_w_0()
            .child(card)
            .when_some(drop_line, |this, edge| this.child(drop_marker(edge, cx)))
    }

    fn menu(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        let ContextMenuState {
            track, position, ..
        } = self.context_menu.clone()?;

        Some(
            Popup::new(position, self.track_menu.for_track(&track, cx))
                .on_close(cx.listener(|this, _, _, cx| this.dismiss_menu(cx))),
        )
    }

    fn lyrics_popup(&self, window: &Window, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        let position = self.lyrics_menu?;
        let lyrics = self.lyrics.read(cx);
        let hits = lyrics.hits();
        let chosen = lyrics.chosen();

        let theme = *cx.theme();
        let mut menu = Menu::new("lyrics-provider-picker");
        let header = eyebrow(t!("lyrics-providers-header"), cx).px_3().py_1();
        menu = menu.header(header);

        let lyrics_entity = self.lyrics.clone();
        let mut seen_providers = std::collections::HashSet::new();

        for (index, hit) in hits.iter().enumerate() {
            seen_providers.insert(hit.source.to_string());
            let is_current = index == chosen;
            let status = match (hit.lyrics.worded(), hit.lyrics.synced(), is_current) {
                (true, _, true) => t!("lyrics-provider-karaoke-in-use"),
                (true, _, false) => t!("lyrics-provider-karaoke"),
                (_, true, true) => t!("lyrics-provider-line-synced-in-use"),
                (_, true, false) => t!("lyrics-provider-line-synced"),
                (_, false, true) => t!("lyrics-provider-plain-text-in-use"),
                (_, false, false) => t!("lyrics-provider-plain-text"),
            };

            let dot = div().size(px(6.)).rounded_full().bg(theme.primary);

            let trailing = div()
                .text_size(theme.text(Text::Small))
                .text_color(theme.muted_foreground)
                .child(status);

            let lyrics_entity = lyrics_entity.clone();
            let item = MenuItem::new(format!("lyrics-provider-{index}"), hit.source)
                .leading(dot)
                .trailing(trailing)
                .checked(is_current)
                .on_click(move |_, _, cx| {
                    lyrics_entity.update(cx, |lyrics, cx| {
                        lyrics.choose(index, cx);
                    });
                });
            menu = menu.item(item);
        }

        let mut listed = seen_providers;
        for provider in lyrics.priority().iter().chain(lyrics.enabled_providers()) {
            if listed.insert(provider.clone()) {
                let dot = div().size(px(6.)).rounded_full().bg(theme.danger);

                let trailing = div()
                    .text_size(theme.text(Text::Small))
                    .text_color(theme.muted_foreground)
                    .child(t!("lyrics-provider-not-found"));

                let item = MenuItem::new(format!("lyrics-miss-{provider}"), provider.clone())
                    .leading(dot)
                    .trailing(trailing)
                    .disabled();
                menu = menu.item(item);
            }
        }

        if lyrics.current().is_some() {
            let sep = MenuItem::separator("lyrics-save-separator");
            menu = menu.item(sep);

            let aside_entity = cx.entity().clone();
            let save_item = MenuItem::new("lyrics-save-beside-song", t!("lyrics-save-beside-song"))
                .icon("icons/download.svg")
                .on_click(move |_, _, cx| {
                    aside_entity.update(cx, |aside, cx| {
                        aside.save_current_lyrics_beside_song(cx);
                    });
                });
            menu = menu.item(save_item);
        }

        let mut popup = Popup::new(position, menu);
        if position.y > window.viewport_size().height / 2. {
            popup = popup.above();
        }

        Some(popup.on_close(cx.listener(|this, _, _, cx| this.dismiss_lyrics_menu(cx))))
    }

    fn save_current_lyrics_beside_song(&self, cx: &mut App) {
        let (hit, track) = {
            let lyrics = self.lyrics.read(cx);
            let playback = self.playback.read(cx);
            (lyrics.current().cloned(), playback.track().cloned())
        };

        let Some(hit) = hit else {
            return;
        };
        let Some(track) = track else {
            return;
        };
        let track_id = track.id.as_deref();

        let format = self.settings.read(cx).lyrics_save_format();
        let (content, ext) = music::format_lyrics(&hit.lyrics, hit.source, format);

        let target = if let Some(local_path) = track_id.and_then(music::path_from_track_id) {
            local_path.with_extension(ext)
        } else {
            let filename = format!("{} - {}.{}", track.artists, track.name, ext);
            let safe_filename =
                filename.replace(['/', '\\', ':', '*', '?', '"', '<', '>', '|'], "_");
            let dest_dir = self
                .settings
                .read(cx)
                .local_folders()
                .first()
                .map(std::path::PathBuf::from)
                .filter(|p| p.is_dir())
                .or_else(dirs::audio_dir)
                .or_else(dirs::download_dir)
                .unwrap_or_else(|| std::path::PathBuf::from("."));
            dest_dir.join(&safe_filename)
        };

        match std::fs::write(&target, &content) {
            Ok(_) => {
                // Remove stale sibling sidecars (e.g. an older .ttml, .krc, or differently cased .LRC)
                // so LocalLyrics reads the newly saved file immediately instead of the old one.
                for other_ext in ["ttml", "TTML", "lrc", "LRC", "krc", "KRC"] {
                    let sibling = target.with_extension(other_ext);
                    if sibling != target
                        && sibling.is_file()
                        && let Err(err) = std::fs::remove_file(&sibling)
                    {
                        log::warn!(
                            "lyrics: cannot remove old sidecar {}: {err}",
                            sibling.display()
                        );
                    }
                }
                let filename = target
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .to_string();
                state::Toasts::post(
                    state::Toast::new(state::Outcome::Done, "toast-lyrics-saved").name(filename),
                    cx,
                );
                self.lyrics.update(cx, |lyrics, cx| {
                    lyrics.reload_local(cx);
                });
            }
            Err(err) => {
                log::warn!("lyrics: cannot save {}: {err}", target.display());
                state::Toasts::post(
                    state::Toast::new(state::Outcome::Failed, "toast-lyrics-save-failed"),
                    cx,
                );
            }
        }
    }

    fn lyrics_floating_bar(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        if self.tab != SideTab::Lyrics {
            return None;
        }
        let lyrics = self.lyrics.read(cx);
        let source_name = lyrics
            .current()
            .map(|h| h.source)
            .or_else(|| self.credit.as_ref().map(|c| c.source))?;
        let theme = *cx.theme();
        let code_lyrics = self.settings.read(cx).code_lyrics();
        let offline_mode = Network::offline(cx);
        let status_spec = if code_lyrics {
            let (label, color) = if lyrics.code_generating() {
                (t!("lyrics-code-origin-generating"), theme.status_warning)
            } else if lyrics.code_rate_limited() {
                (t!("lyrics-code-origin-cooldown"), theme.status_warning)
            } else if lyrics
                .code_sheet()
                .is_some_and(|sheet| sheet.origin == CodeOrigin::Ai)
            {
                (t!("lyrics-code-origin-ai"), theme.primary)
            } else {
                (t!("lyrics-code-origin-offline"), theme.muted_foreground)
            };
            Some(("icons/code.svg", label, color))
        } else if offline_mode {
            Some((
                "icons/wifi-off.svg",
                t!("lyrics-code-origin-offline"),
                theme.muted_foreground,
            ))
        } else {
            None
        };
        let status_badge = status_spec.map(|(icon, label, color)| {
            div()
                .flex()
                .items_center()
                .gap_1()
                .px_2()
                .py(px(1.))
                .rounded_full()
                .text_size(theme.text(Text::Small))
                .font_weight(FontWeight::MEDIUM)
                .text_color(color)
                .child(
                    svg()
                        .path(icons::path(icon))
                        .size(theme.text(Text::Small))
                        .flex_none()
                        .text_color(color),
                )
                .child(label)
        });

        let switch_btn = Button::new("lyrics-floating-switch")
            .ghost()
            .small()
            .icon("icons/arrow-up-down.svg")
            .label(source_name)
            .on_click(cx.listener(|this, _, window, cx| {
                let position = window.mouse_position();
                this.open_lyrics_menu(position, cx);
            }));

        let is_active = self.lyrics_menu.is_some();
        let idle_opacity = match (is_active, self.titled) {
            (true, _) => 1.0,
            (false, false) => 0.25,
            (false, true) => 0.5,
        };

        Some(
            div()
                .id("lyrics-floating-pill")
                .absolute()
                .top_3()
                .right_4()
                .flex()
                .items_center()
                .px_1()
                .py(px(2.))
                .rounded_full()
                .bg(theme.popover.opacity(0.85))
                .border_1()
                .border_color(theme.border.opacity(0.6))
                .shadow_md()
                .opacity(idle_opacity)
                .hover(|s| s.opacity(1.0).bg(theme.popover))
                .children(status_badge)
                .child(switch_btn),
        )
    }

    /// The panel's title and, over this app's own queue, the controls that change it. They go
    /// while another device has playback, since its queue is shown read only.
    fn header(
        &self,
        sections: &Sections,
        remote: bool,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = *cx.theme();

        div()
            .flex()
            .flex_none()
            .items_center()
            .justify_between()
            .gap_2()
            .h(snapped(theme.metrics.header, window))
            .px_2()
            .when(self.titled, |this| {
                this.border_b_1().border_color(theme.border).child(eyebrow(
                    match self.tab {
                        SideTab::Queue => t!("queue-title"),
                        SideTab::Lyrics => t!("lyrics-title"),
                        SideTab::Members => t!("members-title"),
                        SideTab::Comments => t!("comments-title"),
                    },
                    cx,
                ))
            })
            .when(!self.titled, |this| {
                this.justify_end().pr(theme.metrics.control + px(8.))
            })
            .when(self.tab == SideTab::Queue && !remote, |this| {
                this.child(
                    div()
                        .flex()
                        .items_center()
                        .gap_1()
                        // Only where a station exists to keep the queue going, and never under
                        // an internet radio station, which has no end for it to follow.
                        .when(
                            Sonora::global(cx)
                                .session
                                .read(cx)
                                .features_of(Shelf::Streaming)
                                .has::<dyn Radio>()
                                && !self.playback.read(cx).listen_mode().live(),
                            |this| {
                                this.child(
                                    Button::new("toggle-radio")
                                        .ghost()
                                        .small()
                                        .icon("icons/radio.svg")
                                        .tooltip("queue-radio")
                                        .aria_toggled(Toggled::from(
                                            self.playback.read(cx).suggesting(),
                                        ))
                                        .tint(match self.playback.read(cx).radio() {
                                            true => theme.primary,
                                            false => theme.muted_foreground,
                                        })
                                        .disabled(!self.playback.read(cx).suggestions_allowed())
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.playback.update(cx, |playback, cx| {
                                                playback.toggle_radio(cx)
                                            });
                                        })),
                                )
                            },
                        )
                        .child(
                            Button::new("reset-queue")
                                .ghost()
                                .small()
                                .label(t!("queue-reset"))
                                .tint(theme.muted_foreground)
                                .disabled(!self.queue.read(cx).reordered())
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.queue.update(cx, |queue, cx| queue.reset(cx));
                                })),
                        )
                        .child(
                            Button::new("clear-queue")
                                .ghost()
                                .small()
                                .label(t!("queue-clear"))
                                .tint(theme.muted_foreground)
                                .disabled(sections.upcoming == 0)
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.queue.update(cx, |queue, cx| queue.clear_upcoming(cx));
                                })),
                        ),
                )
            })
    }

    fn follow(&self, cx: &mut Context<Self>) -> Option<Div> {
        if self.tab != SideTab::Lyrics || self.pinned {
            return None;
        }

        Some(
            self.raised(
                ui::perched(
                    Button::new("resume-pin")
                        .secondary()
                        .icon("icons/undo-2.svg")
                        .tooltip("lyrics-follow")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.anchor_verse();
                            cx.notify();
                        })),
                    cx,
                ),
                cx,
            ),
        )
    }

    /// The trip back to the now-playing row, or to the top while nothing is playing, once the
    /// queue has drifted far enough from it to want one.
    fn recall(&self, sections: &Sections, window: &Window, cx: &mut Context<Self>) -> Option<Div> {
        if self.tab != SideTab::Queue {
            return None;
        }
        let goal = self.resting_offset(sections, window, cx)?;
        let tooltip = match sections.current {
            true => "queue-return-playing",
            false => "nav-return-top",
        };
        let perch = ui::return_to("queue-return-top", &self.scrollbar, goal, tooltip, cx)?;

        Some(self.raised(perch, cx))
    }

    /// The floating follow and return buttons of a fullscreen aside, which leaves them out of
    /// its own render. The fullscreen player draws them over the panel itself, so they stay
    /// above the visualizer it lays over the panel's text.
    pub(crate) fn perches(&self, window: &Window, cx: &mut Context<Self>) -> Vec<Div> {
        let sections = self.playback.read(cx).shown_queue(cx).sections;
        self.follow(cx)
            .into_iter()
            .chain(self.recall(&sections, window, cx))
            .collect()
    }

    /// Keeps floating controls above the workspace player bar and the strip over it, or above
    /// the fullscreen transport.
    fn raised(&self, perch: Div, cx: &App) -> Div {
        match self.titled {
            true => match self.bottom(cx) > Pixels::ZERO {
                true => perch.bottom(self.bottom(cx) + cx.theme().metrics.pad * 1.5),
                false => perch,
            },
            false => perch.bottom_16(),
        }
    }

    /// Only workspace asides sit behind the player bar; fullscreen keeps its own clearance.
    fn bottom(&self, cx: &App) -> Pixels {
        match self.titled {
            true => Chrome::bottom(cx),
            false => Pixels::ZERO,
        }
    }

    /// The part of the sheet's `view` above the player bar, which is where the sung line is
    /// pinned, so a translucent bar the sheet runs under does not lower the verses. It goes by
    /// where the bar stands rather than by `Chrome::bottom`, since `view` is last frame's layout
    /// and the two would disagree for a frame after the bar turns translucent.
    fn shown(&self, mut view: Bounds<Pixels>, window: &Window, cx: &App) -> Bounds<Pixels> {
        if !self.titled {
            return view;
        }
        let foot = window.viewport_size().height - PlayerBar::height(window, cx);
        view.size.height = (view.bottom().min(foot) - view.top()).max(Pixels::ZERO);
        view
    }

    fn verses(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = *cx.theme();
        let playback = self.playback.read(cx);
        let (position, singing) = match playback.steered(cx) {
            Some(remote) => (remote.state.live_position(), remote.state.playing),
            None => (
                playback.live_position(),
                matches!(playback.state(), PlaybackState::Playing),
            ),
        };
        let lyrics = self.lyrics.read(cx);
        let state = lyrics.state().clone();
        let shown = lyrics.current().is_some();
        let mirrored = lyrics
            .current()
            .is_some_and(|hit| reads_right_to_left(&hit.lyrics));
        let lines = match (&state, lyrics.current().map(|hit| &hit.lyrics)) {
            (LyricsState::Ready, Some(music::Lyrics::Synced { lines })) => Some(lines.clone()),
            _ => None,
        };
        if let Some(hit) = lyrics.current() {
            let language = i18n::language();
            let fresh = self.credit.as_ref().is_some_and(|credit| {
                credit.source == hit.source
                    && credit.writers == hit.writers
                    && credit.attribution == hit.attribution
                    && credit.language == language
            });
            if !fresh {
                self.credit = Some(Credit::new(hit, language));
            }
        }
        let following = (self.verse_of.as_deref() != lyrics.following())
            .then(|| lyrics.following().map(str::to_owned));
        let take = lyrics.revision();
        let code_take = lyrics.code_revision();
        let code_sheet = self
            .settings
            .read(cx)
            .code_lyrics()
            .then(|| lyrics.code_sheet().cloned())
            .flatten();
        let code_lines = code_sheet.as_ref().map(|sheet| sheet.lines.clone());
        let (karaoke_lyrics, romanization_scripts, lyrics_preset, code_animation) = {
            let settings = self.settings.read(cx);
            (
                settings.karaoke_lyrics(),
                settings
                    .romanized_lyrics()
                    .then(|| settings.romanization_scripts()),
                settings.lyrics_preset(),
                settings.code_lyrics_animation(),
            )
        };
        let karaoke_effects = karaoke_lyrics && effects();
        let frame_scale = match self.titled {
            true => 1.,
            false => lyrics_frame_scale(window.viewport_size()),
        };
        let scale = match self.titled {
            true => self.settings.read(cx).panel_lyrics_scale(),
            false => self.settings.read(cx).fullscreen_lyrics_scale(),
        } * frame_scale;
        let (verse, lane_size) = verse_sizes(self.titled, scale, &theme);
        let line_height = active_verse_size(verse) * ui::LEADING;
        let romanization_style = self.settings.read(cx).romanization_style();
        let has_ruby = romanization_style == RomanizationStyle::Ruby
            && lines.as_ref().is_some_and(|lines| {
                lines.iter().any(|line| {
                    selected_romanization_tokens(&line.romanized, romanization_scripts).is_some()
                })
            });
        let phrase_gap = match has_ruby {
            true => verse_gap(verse) * 1.5,
            false => verse_gap(verse),
        };
        let sung = Sung {
            karaoke: karaoke_effects,
            lane: lane_size,
            scripts: romanization_scripts,
            theme,
            karaoke_tint: theme.foreground,
            lift: 1.,
            from: gpui::point(0., 0.5),
            mirrored,
            preset: lyrics_preset,
            code_animation,
        };

        if let Some(following) = following {
            self.verse_of = following;
            self.verse_take = take;
            self.verse_code_take = code_take;
            self.forget_verse();
            self.anchor_verse();
            let scroll = self.verse_bar.read(cx).scroll().clone();
            scroll.set_offset(gpui::point(scroll.offset().x, px(0.)));
            self.verse_bar
                .update(cx, |bar, _| bar.remember_offset(scroll.offset().y));
        } else if self.verse_take != take {
            self.verse_take = take;
            self.verse_code_take = code_take;
            // Nothing was on screen before, so there is no change to play: the
            // sheet is simply put up.
            self.resolving = self.showed;
            self.forget_verse();
            self.anchor_verse();
        } else if self.verse_code_take != code_take {
            self.verse_code_take = code_take;
            self.put = None;
            self.placing = self.pinned;
            self.forget_measurements();
        }
        self.showed = shown;

        let empty = |key: &'static str, cx: &mut Context<Self>| {
            let text = i18n::lookup(key, None);
            vacant(text.clone(), cx)
                .id(key)
                .role(Role::Label)
                .aria_value(text)
                .flex_1()
                .into_any_element()
        };

        // aim before reading
        if let Some(lines) = &lines {
            let live = match code_sheet.is_some() {
                true => code_active_lyrics_row(lines, position),
                false => active_lyrics_row(lines, position),
            };
            let focus = match self.pinning {
                Some(row) if Some(row) != live => Some(row),
                _ => {
                    self.pinning = None;
                    live
                }
            };
            self.pin_verse(focus, window, cx);
        }
        let plain = state == LyricsState::Ready
            && matches!(
                self.lyrics.read(cx).current().map(|hit| &hit.lyrics),
                Some(music::Lyrics::Plain { .. })
            );
        match plain && self.settings.read(cx).scroll_plain_lyrics() {
            true => self.scroll_plain(position, singing, window, cx),
            false if lines.is_none() => {
                self.anchor_verse();
                self.nudges = self.verse_bar.read(cx).nudges();
            }
            false => {}
        }

        let verse_pad = verse * VERSE_SIDE_PADDING;
        let sheet_padding = theme.metrics.pad * 0.75;
        let wrap_size = active_verse_size(verse);
        let scroll = self.verse_bar.read(cx).scroll().clone();
        let (nudges, presentation) = {
            let bar = self.verse_bar.read(cx);
            (bar.nudges(), bar.presentation().y)
        };
        let animations = ui::motion::animates(cx);
        if !animations {
            self.drifts.clear();
        }
        let drag = match (lines.is_some(), animations) {
            (true, true) => self.lagged(&scroll, presentation, verse, nudges),
            _ => Drag::default(),
        };
        let row_width = scroll.bounds().size.width - sheet_padding * 2.;
        // Both voices and wrapped phrases share the same inset from either panel edge.
        let wrap_width = (row_width - verse_pad * 2.).max(Pixels::ZERO);
        let rewrapped =
            self.lyrics_wrap_width != Some(wrap_width) || self.lyrics_wrap_size != Some(wrap_size);
        if rewrapped {
            self.lyrics_wrap_width = Some(wrap_width);
            self.lyrics_wrap_size = Some(wrap_size);
            self.forget_measurements();
            // A sheet following the sung line puts that line back in its place once the rows
            // have their new heights. A sheet the listener scrolled is held by its top instead.
            if self.pinned {
                self.aiming = true;
                self.placing = true;
            }
            window.request_animation_frame();
        }

        let layout = SheetLayout {
            viewport: window.viewport_size(),
            width: scroll.bounds().size.width,
            verse,
            lane: lane_size,
            scripts: romanization_scripts,
            rem: window.rem_size(),
            scale: window.scale_factor(),
            font: font_key(self.settings.read(cx).font()),
        };
        let laid = self.laid.replace(false);
        let measured = laid && self.sheet_layout == Some(layout);
        self.unlaid &= !laid;
        let unlaid = self.unlaid;
        if unlaid {
            window.request_animation_frame();
        }
        self.sheet_layout = Some(layout);
        std::mem::swap(&mut self.settled, &mut self.was_settled);
        self.settled.clear();

        let mut drifting = false;
        let mut body: Vec<gpui::AnyElement> = match (&lines, &state) {
            (Some(lines), _) => {
                let active_line = sung_line(lines, position);
                if singing
                    && karaoke_effects
                    && lines.iter().enumerate().any(|(index, line)| {
                        line.worded()
                            && primary_karaoke_visible(line, Some(index) == active_line, position)
                    })
                {
                    self.keep_moving(window, cx);
                }
                if self.previous_active_line != active_line {
                    if self.previous_active_line.is_some() {
                        self.departing_line = self.previous_active_line;
                        self.departure = self.departure.wrapping_add(1);
                        self.departed = std::time::Instant::now();
                    }
                    if active_line.is_some() {
                        self.arrival = self.arrival.wrapping_add(1);
                        self.arrived = std::time::Instant::now();
                    }
                    self.previous_active_line = active_line;
                }
                if self.departing_line.is_some() && self.departed.elapsed() >= Motion::Base.span() {
                    self.departing_line = None;
                }
                let instrumental_line = active_instrumental(lines, position);
                let lyrics_preset = self.settings.read(cx).lyrics_preset();
                let hazing = match lyrics_preset {
                    LyricsPreset::Plain => false,
                    _ => effects() && self.settings.read(cx).blur_lyrics() && self.pinned,
                };
                let blur = verse * BLUR;
                let sharpen = self.sharpen_progress(window);
                // with motion turned down a press is simply on or off
                let sink = match animations {
                    true => self.sink_progress(window),
                    false => 1.,
                };
                // rows are kept and hazed down to the sheet's own foot, under a translucent bar too,
                // while the sung line is pinned within the part above it
                let full = scroll.bounds().size.height;
                let view = self.shown(scroll.bounds(), window, cx);
                if hazing && scroll.bounds_for_item(0).is_none() {
                    self.remeasure.wanted.set(true);
                }
                let mut rendered = Vec::with_capacity(match code_sheet.is_some() {
                    true => code_lyric_row_count(lines) + 2,
                    false => lyric_row_count(lines) + 1,
                });

                if let Some(sheet) = &code_sheet {
                    let first_start = lines
                        .first()
                        .map_or(std::time::Duration::ZERO, |first| first.start);
                    let intro_active = lines.first().is_some_and(|first| position < first.start);
                    let intro_progress = if !intro_active {
                        1.0
                    } else if first_start > std::time::Duration::ZERO {
                        progress_between(std::time::Duration::ZERO, first_start, position)
                    } else {
                        1.0
                    };
                    if intro_active && singing {
                        self.keep_moving(window, cx);
                    }
                    let along = viewport_along(&scroll, 0, view, drag.downward);
                    let drift = self.dragged(0, along, drag);
                    drifting |= drift.is_some();
                    let translation = presentation + drift.unwrap_or_default();
                    self.settled.push(!intro_active);
                    let pack = div()
                        .id("code-starter-pack")
                        .role(Role::Button)
                        .cursor_pointer()
                        .w_full()
                        .px(verse_pad)
                        .py(verse * VERSE_PADDING)
                        .font_family(CODE_FONT)
                        .text_size(match intro_active {
                            true => active_verse_size(verse) * CODE_SCALE,
                            false => verse * CODE_SCALE,
                        })
                        .line_height(line_height)
                        .font_weight(match intro_active {
                            true => FontWeight::SEMIBOLD,
                            false => FontWeight::NORMAL,
                        })
                        .flex()
                        .flex_col()
                        .gap_1()
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.seek_verse(0, std::time::Duration::ZERO, cx);
                        }))
                        .children(code_starter_pack_lines(
                            &sheet.header,
                            intro_active,
                            singing,
                            intro_progress,
                            &sung,
                        ));
                    rendered.push(adrift(pack, translation, false, window));
                }

                if code_sheet.is_none() {
                    if let Some(stand) = self.interlude_stand.take() {
                        if instrumental_line == Some(stand.line) {
                            self.interlude_stand = Some(stand);
                        } else if stand.left_early(position, singing) {
                            self.interlude_cut = Some((stand, std::time::Instant::now()));
                        }
                    }
                    if let Some(active) = instrumental_line {
                        if self
                            .interlude_cut
                            .as_ref()
                            .is_some_and(|(stand, _)| stand.line == active)
                        {
                            self.interlude_cut = None;
                        }
                        if self
                            .interlude_since
                            .is_none_or(|(line_idx, _)| line_idx != active)
                        {
                            self.interlude_since = Some((active, std::time::Instant::now()));
                        }
                    } else {
                        self.interlude_since = None;
                    }
                } else {
                    self.interlude_stand = None;
                    self.interlude_since = None;
                    self.interlude_cut = None;
                }

                for (index, line) in lines.iter().enumerate() {
                    let seek = line.start;
                    let gap = instrumental_gap_before(lines, index);
                    let instrumental_start = line.start.saturating_sub(gap);
                    let has_instrumental = gap >= INSTRUMENTAL_BREAK;
                    let instrumental_progress = if has_instrumental {
                        progress_between(instrumental_start, line.start, position)
                    } else {
                        0.
                    };
                    let instrumental_has_passed = position >= line.start;

                    let verse_touch = self.touch(Warm::Verse(index), sharpen, sink);
                    let notes_touch = self.touch(Warm::Break(index), sharpen, sink);
                    let warmth = verse_touch.warmth;
                    let depth = verse_touch.depth;
                    // whatever the pointer rests on comes back into focus
                    let clearing = |touch: Touch, depth: f32| match (touch.waking, touch.settling) {
                        (true, _) => 0.,
                        (false, true) => depth * sharpen,
                        (false, false) => depth,
                    };
                    let haze = |depth: f32| clearing(verse_touch, depth);
                    if has_instrumental && !(code_sheet.is_some() && index == 0) {
                        let break_active = instrumental_line == Some(index);
                        let interlude = if code_sheet.is_none() {
                            if break_active {
                                let shown = self
                                    .interlude_since
                                    .filter(|(line_idx, _)| *line_idx == index)
                                    .map(|(_, at)| at.elapsed())
                                    .unwrap_or_default();
                                let span = instrumental_start..line.start;
                                let item = super::interlude::Interlude {
                                    span: span.clone(),
                                    position,
                                    shown,
                                    moving: animations,
                                    cut: None,
                                };
                                self.interlude_stand = Some(super::interlude::Stand {
                                    line: index,
                                    span,
                                    position,
                                    shown,
                                    drawn: std::time::Instant::now(),
                                });
                                (!item.over()).then_some(item)
                            } else if let Some((stand, at)) = &self.interlude_cut
                                && stand.line == index
                            {
                                let item = stand.cut(at.elapsed());
                                if !item.over() {
                                    Some(item)
                                } else {
                                    self.interlude_cut = None;
                                    None
                                }
                            } else {
                                None
                            }
                        } else {
                            None
                        };
                        if code_sheet.is_some() || interlude.is_some() {
                            let notes_row = rendered.len();
                            self.settled.push(false);
                            if animations
                                && ((singing && break_active)
                                    || interlude.as_ref().is_some_and(|item| {
                                        item.cut.is_some()
                                            || item.shown < super::interlude::Interlude::ENTRANCE
                                    }))
                            {
                                window.request_animation_frame();
                            }
                            let notes_along =
                                viewport_along(&scroll, notes_row, view, drag.downward);
                            let notes_drift = self.dragged(notes_row, notes_along, drag);
                            drifting |= notes_drift.is_some();
                            let notes_translation = presentation + notes_drift.unwrap_or_default();
                            let softness = match (hazing && !break_active, unlaid) {
                                (true, true) => clearing(notes_touch, 1.),
                                (true, false) => clearing(
                                    notes_touch,
                                    viewport_haze(
                                        &scroll,
                                        notes_row,
                                        view,
                                        blur,
                                        notes_translation,
                                    ),
                                ),
                                (false, _) => 0.,
                            };
                            let mut shut = Pixels::ZERO;
                            let glyphs = match (&code_sheet, interlude) {
                                (Some(sheet), _) => code_token_row(
                                    &sheet.interlude,
                                    break_active,
                                    instrumental_has_passed,
                                    singing && break_active,
                                    instrumental_progress,
                                    Voice::Lead,
                                    &sung,
                                )
                                .font_family(CODE_FONT)
                                .text_size(verse * CODE_SCALE)
                                .px(verse_pad)
                                .pl(verse_pad + verse * 1.1)
                                .py(verse * VERSE_PADDING)
                                .rounded(theme.radius)
                                .when(notes_touch.warmth > 0., |this| {
                                    this.bg(theme.table_hover.opacity(notes_touch.warmth))
                                }),
                                (None, Some(interlude)) => {
                                    let open = interlude.open();
                                    let whole =
                                        line_height + verse * VERSE_PADDING * 2. + phrase_gap;
                                    let room = (whole - phrase_gap) * open;
                                    shut = phrase_gap * (1. - open);
                                    interlude
                                        .dots(
                                            verse,
                                            room,
                                            sung.mirrored,
                                            sung.karaoke,
                                            window,
                                            &theme,
                                        )
                                        .px(verse_pad)
                                        .rounded(theme.radius)
                                        .when(notes_touch.warmth > 0., |this| {
                                            this.bg(theme.table_hover.opacity(notes_touch.warmth))
                                        })
                                }
                                (None, None) => unreachable!(),
                            };
                            let notes = div()
                                .id(("instrumental", index))
                                .role(Role::Button)
                                .aria_label(t!("lyrics-instrumental-break"))
                                .when(break_active, |this| this.aria_selected(true))
                                .when(shut > Pixels::ZERO, |this| this.mb(-shut))
                                .w_full()
                                .flex()
                                .cursor_pointer()
                                .child(glyphs)
                                .when(notes_touch.depth > 0., |this| {
                                    this.layer_scale(1. - (1. - PRESSED) * notes_touch.depth)
                                })
                                .on_hover(cx.listener(move |this, over: &bool, _, cx| {
                                    this.set_hovered(Warm::Break(index), *over, cx)
                                }))
                                .on_mouse_down(
                                    gpui::MouseButton::Left,
                                    cx.listener(move |this, _, _, cx| {
                                        this.press_verse(Warm::Break(index), true, cx)
                                    }),
                                )
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.seek_verse(notes_row, instrumental_start, cx);
                                }))
                                .when(softness > 0., |this| this.opacity(1. - VEIL * softness))
                                .map(|this| match stepped(blur * softness) {
                                    soft if soft > HAZE_LEAST => this.blur(soft),
                                    _ => this,
                                });
                            rendered.push(adrift(notes, notes_translation, false, window));
                        }
                    }

                    let row = rendered.len();
                    let along = viewport_along(&scroll, row, view, drag.downward);
                    let drift = self.dragged(row, along, drag);
                    drifting |= drift.is_some();
                    let translation = presentation + drift.unwrap_or_default();
                    let active = Some(index) == active_line;
                    let departing = Some(index) == self.departing_line;
                    let karaoke = karaoke_effects
                        && line.worded()
                        && primary_karaoke_visible(line, active, position);
                    let primary_karaoke = karaoke && line.words.is_some();
                    if let std::collections::hash_map::Entry::Vacant(slot) =
                        self.lyrics_wraps.entry(index)
                    {
                        let parts = lyrics_parts(&line.text, line.words.as_deref());
                        if let Some(wrapped) =
                            lyrics_wrap_rows(&parts, wrap_size, wrap_width, window)
                        {
                            slot.insert(wrapped);
                        }
                    }
                    // A settled row far off screen is only a spacer of the height it had last frame,
                    // which is the height it would have now.
                    let settled =
                        !active && !departing && !karaoke && !self.handled(Warm::Verse(index));
                    let spared = (measured && settled && self.was_settled.get(row) == Some(&true))
                        .then(|| viewport_place(&scroll, row, view, translation))
                        .flatten()
                        .filter(|place| {
                            place.top + place.height < -full * SPARE_MARGIN
                                || place.top > full * (1. + SPARE_MARGIN)
                        });
                    self.settled.push(settled);
                    if let Some(place) = spared {
                        rendered.push(
                            div()
                                .flex_none()
                                .w_full()
                                .h(place.height)
                                .into_any_element(),
                        );
                        continue;
                    }
                    let line_has_ended = active_line.is_some_and(|active| index < active)
                        || line_has_passed(line, position);
                    let is_active = Some(index) == active_line;
                    let is_upcoming = active_line.is_some_and(|active| index == active + 1);
                    let is_past =
                        active_line.is_some_and(|active| index < active) || line_has_ended;
                    let worded = karaoke_effects && line.worded() && line.words.is_some();
                    let (past_opacity, upcoming_opacity, default_opacity) = match lyrics_preset {
                        LyricsPreset::Plain => (0.30, 0.50, 0.40),
                        _ => (0.24, 0.50, 0.38),
                    };
                    let shade = |singing: bool| match (singing, is_past, is_upcoming) {
                        (true, _, _) if worded => quiet(&theme).opacity(0.58),
                        (true, _, _) => theme.foreground,
                        (false, true, _) => quiet(&theme).opacity(past_opacity),
                        (false, false, true) => quiet(&theme).opacity(upcoming_opacity),
                        (false, false, false) => quiet(&theme).opacity(default_opacity),
                    };
                    let tint = shade(is_active);

                    let dimming = (animations && departing).then_some(self.departure);
                    let growing =
                        animations && is_active && self.arrived.elapsed() < Motion::Base.span();
                    let shrinking = dimming.is_some();
                    let active_size = match lyrics_preset {
                        LyricsPreset::Plain => verse,
                        LyricsPreset::Legacy => verse * 1.04,
                        _ => verse * 1.06,
                    };
                    let target_line_size = match (is_active, is_upcoming, is_past) {
                        (true, _, _) => active_size,
                        (_, true, _) => match lyrics_preset {
                            LyricsPreset::Plain => verse,
                            _ => verse * 0.98,
                        },
                        (_, _, true) => match lyrics_preset {
                            LyricsPreset::Plain => verse,
                            _ => verse * 0.93,
                        },
                        _ => match lyrics_preset {
                            LyricsPreset::Plain => verse,
                            _ => verse * 0.95,
                        },
                    };
                    let small = target_line_size / active_size;
                    let big = active_size / target_line_size;
                    // both ways land on 1
                    let lift = match (growing, shrinking) {
                        (true, _) => small + (1. - small) * ramp(self.arrived, window),
                        (_, true) => big - (big - 1.) * ramp(self.departed, window),
                        _ => 1.,
                    };
                    let paint = match (growing, shrinking) {
                        (true, _) => mix(shade(false), tint, ramp(self.arrived, window)),
                        (_, true) => mix(shade(true), tint, ramp(self.departed, window)),
                        _ => tint,
                    };
                    let karaoke_highlight = theme.foreground;
                    let sung = Sung {
                        karaoke_tint: mix(
                            karaoke_highlight,
                            tint,
                            primary_karaoke_fade(line, is_active, position),
                        ),
                        lift,
                        from: match hugs_end(line.voice, sung.mirrored) {
                            true => gpui::point(1., 0.5),
                            false => gpui::point(0., 0.5),
                        },
                        ..sung
                    };

                    let next_start = lines.get(index + 1).map(|next| next.start);
                    let code_line = code_lines.as_ref().and_then(|all| all.get(index));
                    if code_line.is_some() && is_active && singing {
                        self.keep_moving(window, cx);
                    }
                    let wrapped = self.lyrics_wraps.get(&index);
                    let is_ruby = code_line.is_none()
                        && romanization_style == RomanizationStyle::Ruby
                        && selected_romanization_tokens(&line.romanized, romanization_scripts)
                            .is_some();
                    let ruby_tokens = is_ruby
                        .then(|| {
                            selected_romanization_tokens(&line.romanized, romanization_scripts)
                        })
                        .flatten();

                    let primary = match (
                        code_line,
                        ruby_tokens,
                        primary_karaoke,
                        line.words.as_ref(),
                        wrapped,
                    ) {
                        (Some(code_line), _, _, _, _) => code_lyrics_lane(
                            code_line,
                            line,
                            next_start,
                            is_active,
                            line_has_ended,
                            singing,
                            position,
                            line.voice,
                            &sung,
                        )
                        .into_any_element(),
                        (None, Some(tokens), karaoke, _, _) => ruby_lyrics_lane(
                            tokens,
                            &line.text,
                            line.start,
                            line.words.as_deref(),
                            position,
                            karaoke,
                            line.voice,
                            &sung,
                            lane_size,
                            active,
                        )
                        .into_any_element(),
                        (None, None, true, Some(words), Some(plan)) => karaoke_lane(
                            plan, line.start, words, position, verse, line.voice, &sung,
                        )
                        .into_any_element(),
                        (None, None, _, _, Some(plan)) => {
                            fixed_lyrics_lane(&plan.text, line.voice, &sung).into_any_element()
                        }
                        _ => div()
                            .child(SharedString::from(line.text.clone()))
                            .into_any_element(),
                    };
                    let fade = match (line.secondary.is_empty(), active, departing) {
                        (true, _, _) => None,
                        (_, true, _) => Some(("lane-in", self.arrival, growing)),
                        (_, _, true) => Some(("lane-out", self.departure, animations)),
                        _ => None,
                    };
                    let room = fade.map(|_| match self.lane_rooms.get(&index) {
                        Some(room) => *room,
                        None => {
                            let room = lanes_room(
                                &line.secondary,
                                romanization_scripts,
                                lane_size,
                                line_height,
                                wrap_width,
                                window,
                            );
                            self.lane_rooms.insert(index, room);
                            room
                        }
                    });
                    // gpui wraps a lane by assuming each glyph sits right of the one before
                    // it, which right-to-left text breaks, so such a lane is measured here
                    let lane_plans = match fade.is_some() {
                        true => line
                            .secondary
                            .iter()
                            .map(|lane| {
                                has_right_to_left(&lane.text)
                                    .then(|| {
                                        let parts = lyrics_parts(&lane.text, lane.words.as_deref());
                                        lyrics_wrap_rows(&parts, lane_size, wrap_width, window)
                                    })
                                    .flatten()
                            })
                            .collect::<Vec<_>>(),
                        false => Vec::new(),
                    };
                    let is_code_mode = code_line.is_some();
                    let uses_romanized = code_sheet
                        .as_ref()
                        .is_some_and(|sheet| sheet.uses_romanized);
                    let lanes = fade.zip(room).map(|((tag, take, animated), room)| {
                        let arriving = tag == "lane-in";
                        let group = div().flex().flex_col().gap_1().children(
                            line.secondary.iter().zip(&lane_plans).map(|(lane, plan)| {
                                let sung_by_end = line
                                    .sung_end()
                                    .is_some_and(|end| secondary_lane_started(lane, end));
                                match is_code_mode {
                                    true => code_secondary_lane(
                                        lane,
                                        active,
                                        line_has_ended,
                                        position,
                                        line.voice,
                                        &sung,
                                        uses_romanized,
                                    ),
                                    false => secondary_lyrics_lane(
                                        lane,
                                        plan.as_ref(),
                                        line_has_ended,
                                        position,
                                        dimming.filter(|_| sung_by_end),
                                        line.voice,
                                        &sung,
                                    ),
                                }
                            }),
                        );
                        match animated {
                            true => group
                                .overflow_hidden()
                                .with_animation(
                                    (tag, take as usize),
                                    Animation::new(Motion::Base.span()).with_easing(ease_in_out),
                                    move |this, t| {
                                        let shown = match arriving {
                                            true => t,
                                            false => 1. - t,
                                        };
                                        this.opacity(shown).max_h(room * shown)
                                    },
                                )
                                .into_any_element(),
                            false => group.into_any_element(),
                        }
                    });
                    // The hover tint sits on the content rather than the row, so a one-row verse
                    // ends it where the words do. A wrapped verse spans the row instead of
                    // ending at its longest row.
                    let spans_row = wrapped.is_some_and(|plan| plan.text.len() > 1);
                    let content = div()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .min_w_0()
                        .px(verse_pad)
                        .when(
                            code_line.is_some()
                                && !line.voice.duet()
                                && !hugs_end(line.voice, sung.mirrored),
                            |this| this.pl(verse_pad + verse * 1.1),
                        )
                        .when(spans_row, |this| this.w_full())
                        .py(verse * VERSE_PADDING)
                        .rounded(theme.radius)
                        .when(warmth > 0., |this| {
                            this.bg(theme.table_hover.opacity(warmth))
                        })
                        .when(line.voice.duet(), |this| this.items_center().text_center())
                        .when(
                            !line.voice.duet() && hugs_end(line.voice, sung.mirrored),
                            |this| this.items_end().text_right(),
                        )
                        .child(primary)
                        .when(ruby_tokens.is_none(), |this| {
                            this.when_some(
                                selected_romanization(&line.romanized, romanization_scripts),
                                |this, romaji| {
                                    let sub = match code_sheet
                                        .as_ref()
                                        .is_some_and(|sheet| sheet.uses_romanized)
                                    {
                                        true if line.text.trim() != romaji.trim() => {
                                            Some(line.text.clone())
                                        }
                                        true => None,
                                        false => Some(romaji),
                                    };
                                    this.when_some(sub, |this, text| {
                                        this.child(romanized_lyrics_lane(text, lane_size, &theme))
                                    })
                                },
                            )
                        })
                        .children(lanes)
                        .when(depth > 0., |this| {
                            this.layer_scale(1. - (1. - PRESSED) * depth)
                        });

                    let cascading = animations
                        && is_upcoming
                        && self.arrived.elapsed() < Motion::Base.span()
                        && lyrics_preset.is_word_rising();
                    let cascade_shift = match cascading {
                        true => {
                            let t = (ramp(self.arrived, window) * 1.2 - 0.1).clamp(0.0, 1.0);
                            px((1.0 - t) * 3.0)
                        }
                        false => px(0.0),
                    };

                    let softness = match (hazing && Some(index) != active_line, unlaid) {
                        (true, true) => haze(1.),
                        (true, false) => haze(viewport_haze(&scroll, row, view, blur, translation)),
                        (false, _) => 0.,
                    };
                    let row_blur = match background_line_singing(line, is_active, position) {
                        true => BACKGROUND_SINGING_BLUR,
                        false => match (is_upcoming, is_past) {
                            (true, _) => px(5.0),
                            (_, true) => px(12.0),
                            _ => px(12.0),
                        },
                    };
                    let traded = index
                        .checked_sub(1)
                        .is_some_and(|previous| lines[previous].voice != line.voice);
                    // the romanization and the backing vocals under a line are read after it
                    let lanes_spoken = selected_romanization(&line.romanized, romanization_scripts)
                        .into_iter()
                        .chain(line.secondary.iter().map(|lane| lane.text.clone()))
                        .filter(|text| !text.is_empty())
                        .collect::<Vec<_>>()
                        .join("\n");
                    let verse_line = div()
                        .id(("verse", index))
                        .role(Role::Button)
                        .aria_label(SharedString::from(line.text.clone()))
                        .when(!lanes_spoken.is_empty(), |this| {
                            this.aria_description(SharedString::from(lanes_spoken))
                        })
                        .when(is_active, |this| this.aria_selected(true))
                        .aria_position_in_set(index + 1)
                        .aria_size_of_set(lines.len())
                        .w_full()
                        .flex()
                        .when(line.voice.duet(), |this| this.justify_center())
                        .when(
                            !line.voice.duet() && hugs_end(line.voice, sung.mirrored),
                            |this| this.justify_end(),
                        )
                        .when(traded, |this| this.mt(phrase_gap * 0.5))
                        .cursor_pointer()
                        .on_mouse_down(
                            gpui::MouseButton::Left,
                            cx.listener(move |this, _, _, cx| {
                                this.press_verse(Warm::Verse(index), true, cx)
                            }),
                        )
                        .text_size(target_line_size)
                        .line_height(line_height)
                        .text_color(tint)
                        .font_weight(match (is_active, is_past) {
                            (true, _) => FontWeight::BOLD,
                            (_, true) => FontWeight::NORMAL,
                            _ => FontWeight::SEMIBOLD,
                        })
                        .on_hover(cx.listener(move |this, over: &bool, _, cx| {
                            this.set_hovered(Warm::Verse(index), *over, cx)
                        }))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.seek_verse(row, seek, cx);
                        }))
                        .child(content);

                    let row_size = if code_line.is_some() {
                        target_line_size * CODE_SCALE
                    } else {
                        target_line_size
                    };
                    let row_active_size = if code_line.is_some() {
                        active_size * CODE_SCALE
                    } else {
                        active_size
                    };
                    let verse_line = verse_line
                        .when(code_line.is_some(), |this| this.font_family(CODE_FONT))
                        .when(softness > 0., |this| this.opacity(1. - VEIL * softness))
                        .map(|this| match stepped(row_blur * softness) {
                            soft if soft > HAZE_LEAST => this.blur(soft),
                            _ => this,
                        });
                    let verse_line = match (growing, shrinking, is_active) {
                        (_, true, false) => verse_line.text_size(row_size).text_color(paint),
                        (true, _, _) | (_, _, true) => {
                            verse_line.text_size(row_active_size).text_color(paint)
                        }
                        _ => verse_line.text_size(row_size),
                    };
                    let verse_line = verse_line.when(cascade_shift > px(0.0), |this| {
                        this.layer_translate(gpui::point(px(0.), cascade_shift))
                    });
                    rendered.push(adrift(verse_line, translation, traded, window));
                }

                if let Some(sheet) = &code_sheet {
                    let footer_row = rendered.len();
                    let along = viewport_along(&scroll, footer_row, view, drag.downward);
                    let drift = self.dragged(footer_row, along, drag);
                    drifting |= drift.is_some();
                    let translation = presentation + drift.unwrap_or_default();
                    self.settled.push(true);
                    let closing = div()
                        .id("code-closing-brace")
                        .w_full()
                        .px(verse_pad)
                        .py(verse * VERSE_PADDING)
                        .font_family(CODE_FONT)
                        .text_size(verse * CODE_SCALE)
                        .line_height(line_height)
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(code_header_line(&sheet.footer, false, &theme));
                    rendered.push(adrift(closing, translation, false, window));
                }

                rendered
            }
            (None, LyricsState::Ready) => {
                match self.lyrics.read(cx).current().map(|hit| &hit.lyrics) {
                    Some(music::Lyrics::Plain { text, romanized }) => {
                        let romanized = selected_romanization(romanized, romanization_scripts);
                        let raw_lines: Vec<&str> = text.lines().collect();
                        let romanized_lines = romanized
                            .as_deref()
                            .map_or_else(Vec::new, |text| text.lines().collect::<Vec<_>>());
                        let plain_size = (lane_size * PLAIN_LYRICS_GROWTH).round();
                        if let Some(sheet) = &code_sheet {
                            vec![
                                div()
                                    .id("plain-lyrics")
                                    .role(Role::Paragraph)
                                    .aria_label(SharedString::from(text.clone()))
                                    .w_full()
                                    .px(verse_pad)
                                    .flex()
                                    .flex_col()
                                    .gap_2()
                                    .font_family(CODE_FONT)
                                    .text_size(plain_size * CODE_SCALE)
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(theme.foreground)
                                    .when(sung.mirrored, |this| this.text_right())
                                    .children(
                                        sheet
                                            .header
                                            .iter()
                                            .map(|line| code_header_line(line, true, &theme)),
                                    )
                                    .children(sheet.lines.iter().enumerate().map(
                                        |(index, line)| {
                                            let spoken = code_passive_line(line, &theme)
                                                .when(!sung.mirrored, |this| {
                                                    this.pl(plain_size * 1.1)
                                                });
                                            let sub = match sheet.uses_romanized {
                                                true => raw_lines
                                                    .get(index)
                                                    .zip(romanized_lines.get(index))
                                                    .filter(|(raw, rom)| {
                                                        !raw.trim().is_empty()
                                                            && raw.trim() != rom.trim()
                                                    })
                                                    .map(|(raw, _)| (*raw).to_owned()),
                                                false => romanized_lines
                                                    .get(index)
                                                    .filter(|r| !r.is_empty())
                                                    .map(|r| (*r).to_owned()),
                                            };
                                            div().flex().flex_col().child(spoken).when_some(
                                                sub,
                                                |this, text| {
                                                    this.child(
                                                        romanized_lyrics_lane(
                                                            text, lane_size, &theme,
                                                        )
                                                        .when(!sung.mirrored, |this| {
                                                            this.pl(plain_size * 1.1)
                                                        })
                                                        .font_weight(FontWeight::NORMAL),
                                                    )
                                                },
                                            )
                                        },
                                    ))
                                    .child(code_header_line(&sheet.footer, false, &theme))
                                    .into_any_element(),
                            ]
                        } else {
                            // gpui wraps text by assuming each glyph sits right of the one before it,
                            // which right-to-left text breaks, so such lyrics are wrapped here
                            let rows = has_right_to_left(text).then(|| {
                                text.lines()
                                    .map(|line| {
                                        lyrics_wrap_rows(
                                            &lyrics_parts(line, None),
                                            plain_size,
                                            wrap_width,
                                            window,
                                        )
                                        .filter(|plan| !plan.text.is_empty())
                                        .map_or_else(
                                            || vec![SharedString::from(line.to_owned())],
                                            |plan| plan.text,
                                        )
                                    })
                                    .collect::<Vec<_>>()
                            });
                            vec![
                                div()
                                    .id("plain-lyrics")
                                    .role(Role::Paragraph)
                                    .aria_label(SharedString::from(text.clone()))
                                    .w_full()
                                    .px(verse_pad)
                                    .flex()
                                    .flex_col()
                                    .gap_1()
                                    .text_size(plain_size)
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(theme.foreground)
                                    .when(sung.mirrored, |this| this.text_right())
                                    .map(|this| match (&rows, romanized.is_some()) {
                                        (None, false) => {
                                            this.child(SharedString::from(text.clone()))
                                        }
                                        _ => this.children(text.lines().enumerate().map(
                                            |(index, line)| {
                                                let spoken = match &rows {
                                                    Some(rows) => fixed_lyrics_lane(
                                                        &rows[index],
                                                        Voice::Lead,
                                                        &sung,
                                                    ),
                                                    None => div()
                                                        .child(SharedString::from(line.to_owned())),
                                                };
                                                div().flex().flex_col().child(spoken).when_some(
                                                    romanized_lines
                                                        .get(index)
                                                        .filter(|line| !line.is_empty()),
                                                    |this, line| {
                                                        this.child(
                                                            romanized_lyrics_lane(
                                                                (*line).to_owned(),
                                                                lane_size,
                                                                &theme,
                                                            )
                                                            .font_weight(FontWeight::NORMAL),
                                                        )
                                                    },
                                                )
                                            },
                                        )),
                                    })
                                    .into_any_element(),
                            ]
                        }
                    }
                    _ => vec![wordless("lyrics-missing", "icons/mic-off.svg")],
                }
            }
            (None, LyricsState::Idle) => vec![empty("lyrics-idle", cx)],
            (None, LyricsState::Loading) => vec![empty("lyrics-loading", cx)],
            (None, LyricsState::Instrumental) => {
                vec![wordless("lyrics-instrumental", "icons/audio-lines.svg")]
            }
            (None, LyricsState::Missing) => {
                vec![wordless("lyrics-missing", "icons/mic-off.svg")]
            }
            (None, LyricsState::Failed(reason)) => {
                match Network::lost(cx) || music::trouble::offline(reason) {
                    true => vec![wordless("trouble-offline", "icons/wifi-off.svg")],
                    false => vec![empty("lyrics-failed", cx)],
                }
            }
        };

        if state == LyricsState::Ready
            && shown
            && let Some(Credit {
                from,
                link,
                submitter,
                by,
                ..
            }) = &self.credit
        {
            let (from, link, submitter, by) =
                (from.clone(), link.clone(), submitter.clone(), by.clone());
            let credit = body.len();
            let along = viewport_along(&scroll, credit, scroll.bounds(), drag.downward);
            let drift = self.dragged(credit, along, drag);
            drifting |= drift.is_some();
            let translation = match lines.is_some() {
                true => presentation + drift.unwrap_or_default(),
                false => px(0.),
            };
            let switch_btn = Button::new("lyrics-switch-provider")
                .secondary()
                .small()
                .icon("icons/arrow-up-down.svg")
                .label(t!("lyrics-switch"))
                .on_click(cx.listener(|this, _, window, cx| {
                    let position = window.mouse_position();
                    this.open_lyrics_menu(position, cx);
                }));

            let source_view = match link {
                Some(url) => credit_link("lyrics-credit-link", from, url).into_any_element(),
                None => ui::spoken("lyrics-credit-source", from).into_any_element(),
            };
            let source_row = div()
                .flex()
                .items_center()
                .gap_2()
                .child(source_view)
                .child(switch_btn);

            let note = div()
                .w_full()
                .px(verse_pad)
                .pt_2()
                .flex()
                .flex_col()
                .text_size(theme.text(Text::Small))
                .text_color(quiet(&theme))
                .child(source_row)
                .children(
                    submitter.map(|(name, url)| credit_link("lyrics-credit-submitter", name, url)),
                )
                .children(by.map(|by| ui::spoken("lyrics-credit-writers", by)));
            body.push(adrift(note, translation, false, window));
        }
        if drifting {
            window.request_animation_frame();
        }

        let (over, under) = match &lines {
            Some(lines) => self.verse_slack(
                match code_sheet.is_some() {
                    true => code_lyric_row_count(lines),
                    false => lyric_row_count(lines),
                },
                window,
                cx,
            ),
            None => (px(REST), px(REST)),
        };

        let sheet = Scroller::new("lyrics", &self.verse_bar)
            .hold_while(!self.pinned)
            .reflowed(rewrapped)
            .bottom_inset(self.bottom(cx))
            .when(lines.is_some(), Scroller::manual_presentation)
            .when(lines.is_some(), |this| {
                this.capture_any_mouse_up(cx.listener(|this, event: &MouseUpEvent, _, cx| {
                    if event.button == gpui::MouseButton::Left {
                        this.release_verse(cx);
                    }
                }))
                .on_mouse_up_out(
                    gpui::MouseButton::Left,
                    cx.listener(|this, _, _, cx| this.release_verse(cx)),
                )
            })
            .flex()
            .flex_col()
            .items_center()
            .when(shown, |this| this.items_start())
            .gap(phrase_gap)
            .flex_1()
            .min_h_0()
            .px(sheet_padding)
            .pt(over)
            .pb(under)
            .when(effects(), |this| {
                let fade = verse * VERSE_FADE;
                this.fade_edges(fade, fade)
            })
            .children(body);

        // A sheet only ever replaces another once, when every source has
        // answered, and that is the one change worth showing.
        match self.resolving && ui::motion::animates(cx) {
            true => sheet
                .with_animation(
                    ("verse-sheet", self.verse_take as usize),
                    Animation::new(Motion::Base.span()).with_easing(ui::ease_in_out_cubic),
                    move |this, t| {
                        this.blur(verse * RESOLVE_BLUR * (1. - t))
                            .opacity(1. - RESOLVE_FADE * (1. - t))
                    },
                )
                .into_any_element(),
            false => sheet.into_any_element(),
        }
    }

    /// An empty element over the whole panel that, once its frame is laid out with room for the
    /// panel, asks for one more frame to measure what the render could not. It asks at most
    /// `REMEASURE` frames in a row, and none for a panel laid out with no room at all.
    fn remeasurer(&self) -> impl IntoElement {
        let remeasure = self.remeasure.clone();
        canvas(
            move |bounds, window, _| {
                let asked = remeasure.asked.get();
                if remeasure.wanted.take() && !bounds.is_empty() && asked < REMEASURE {
                    remeasure.asked.set(asked + 1);
                    window.request_animation_frame();
                }
            },
            |_, _, _, _| {},
        )
        .absolute()
        .size_full()
    }

    /// An empty element that marks the sheet as laid out once the frame it renders in has been.
    fn witness(&self) -> impl IntoElement {
        let laid = self.laid.clone();
        canvas(move |_, _, _| laid.set(true), |_, _, _, _| {})
            .absolute()
            .size_0()
    }

    fn verse_slack(&self, count: usize, window: &Window, cx: &App) -> (Pixels, Pixels) {
        let scroll = self.verse_bar.read(cx).scroll().clone();
        let view = self.shown(scroll.bounds(), window, cx).size.height;
        if view <= px(0.) {
            self.remeasure.wanted.set(true);
            return (px(REST), px(REST));
        }
        let tail = count
            .checked_sub(1)
            .and_then(|last| scroll.bounds_for_item(last))
            .map_or(px(0.), |item| item.size.height);

        (
            snapped((view * PIN).max(px(REST)), window),
            snapped((view * (1. - PIN) - tail).max(px(REST)), window),
        )
    }

    fn anchor_verse(&mut self) {
        self.pinned = true;
        self.aiming = false;
        self.rested = None;
        self.followed = None;
        self.nudged = None;
        self.plain_shift = Pixels::ZERO;
        self.plain_at = None;
    }

    /// Scrolls a plain sheet along with the song, so its end comes into view `PLAIN_TAIL` before
    /// the song ends. A reader who scrolls it moves it off that place, and it goes on at the same
    /// pace from where they left it until the follow button brings it back.
    fn scroll_plain(
        &mut self,
        position: std::time::Duration,
        singing: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (_, total) = self.playback.read(cx).shown_time(cx);
        let (nudges, gliding, scroll) = {
            let bar = self.verse_bar.read(cx);
            (bar.nudges(), bar.gliding(), bar.scroll().clone())
        };
        // A new sheet is laid out only after this frame, so its reach is read again on the next.
        if self.plain_at.is_none() {
            window.request_animation_frame();
        }
        let reach = scroll.max_offset().y;
        if reach <= Pixels::ZERO || total.is_zero() {
            self.nudges = nudges;
            self.plain_at = Some(Pixels::ZERO);
            return;
        }
        let span = total.saturating_sub(PLAIN_TAIL);
        let along = match span.is_zero() {
            true => 1.,
            false => (position.as_secs_f32() / span.as_secs_f32()).min(1.),
        };
        if singing && along < 1. {
            self.keep_moving(window, cx);
        }
        let at = -scroll.offset().y;
        let due = reach * along;
        let stirred = self.nudges != nudges;
        self.nudges = nudges;
        // A wheel glide goes on moving the sheet for a while after the last nudge.
        let moved = !self.pinned
            && (gliding
                || self
                    .plain_at
                    .is_some_and(|was| f32::from(at - was).abs() > PLAIN_REST));
        if stirred || moved {
            self.pinned = false;
            self.plain_shift = at - due;
            self.plain_at = Some(at);
            return;
        }
        let goal = snapped((due + self.plain_shift).clamp(Pixels::ZERO, reach), window);
        let gap = f32::from(goal - at).abs();
        let glide = self.pinned
            && gap > PLAIN_STEP
            && px(gap) < scroll.bounds().size.height
            && !cx.reduce_motion();
        self.verse_bar.update(cx, |bar, _| match glide {
            true => bar.aim(-goal, window),
            false if gap > 0. => bar.place(-goal),
            false => {}
        });
        self.plain_at = Some(goal);
    }

    /// Seeks to a verse and holds the panel on the row it was asked for. The
    /// clock takes a moment to report the new position, and until it does the
    /// verse being sung is still the old one, which is where the panel would
    /// otherwise fly off to.
    fn seek_verse(&mut self, row: usize, position: std::time::Duration, cx: &mut Context<Self>) {
        self.pinning = Some(row);
        self.seek_lyrics(position, cx);
    }

    fn seek_lyrics(&mut self, position: std::time::Duration, cx: &mut Context<Self>) {
        self.anchor_verse();
        self.playback
            .update(cx, |playback, cx| playback.seek(position, cx));
        cx.notify();
    }

    fn pin_verse(&mut self, sung: Option<usize>, window: &mut Window, cx: &mut Context<Self>) {
        let scroll = self.verse_bar.read(cx).scroll().clone();
        let resting = scroll.offset().y;
        let nudges = self.verse_bar.read(cx).nudges();
        // A sheet that was off screen while the song went on, behind the fullscreen player or
        // a closed sidebar, comes back to a verse far from the one it left. It is put there
        // rather than scrolled across everything in between.
        let away = self.drawn.elapsed() >= AWAY;
        self.drawn = std::time::Instant::now();
        let far =
            matches!((self.followed, sung), (Some(left), Some(now)) if left.abs_diff(now) > 1);
        if away && far {
            self.flying = false;
            self.drifts.clear();
            self.placing = true;
        }
        if self.nudges != nudges {
            self.nudges = nudges;
            self.pinned = false;
            self.flying = false;
            self.put = None;
            self.drifts.clear();
            self.nudged = Some(std::time::Instant::now());
        }
        if !self.pinned {
            self.followed = sung;
            // Keep the reader in charge for as long as they keep moving: the timer counts from the
            // last scroll, not from the first one.
            if self.rested != Some(resting) {
                self.rested = Some(resting);
                self.nudged = Some(std::time::Instant::now());
            }
            if self.nudged.is_some_and(|at| at.elapsed() >= SETTLE) {
                self.anchor_verse();
            } else {
                return;
            }
        }
        if sung.is_none() {
            return;
        }
        // The rows a verse sits among change on the very frame it starts being sung, and their
        // bounds only settle once that frame has been laid out. Aim on the next one.
        if self.followed != sung {
            self.followed = sung;
            self.aiming = true;
            window.request_animation_frame();
            return;
        }
        let Some((row, item)) =
            sung.and_then(|index| Some((index, scroll.bounds_for_item(index)?)))
        else {
            return;
        };
        let view = self.shown(scroll.bounds(), window, cx);
        // Preserve the fractional target. Spring scrolls are presented by the compositor, so the
        // text never has to walk the raster grid while the layer is settling.
        let goal = anchored_lyrics_offset(
            view.origin.y,
            item.origin.y,
            view.size.height,
            scroll.max_offset().y,
        );
        if !self.aiming {
            // The verse was put before its rows had their final sizes, so the place it belongs
            // has moved under it. Put it again, without dragging the rows along.
            let moved = self
                .put
                .is_some_and(|(put, at)| put == row && f32::from(goal - at).abs() > PUT_REST);
            if moved {
                self.flying = false;
                self.put = Some((row, goal));
                self.verse_bar.update(cx, |bar, _| bar.place(goal));
            }
            return;
        }
        self.aiming = false;
        self.flown(goal, scroll.offset().y);
        match std::mem::take(&mut self.placing) || cx.reduce_motion() {
            true => {
                self.put = Some((row, goal));
                self.verse_bar.update(cx, |bar, _| bar.place(goal));
            }
            false => {
                self.put = None;
                self.verse_bar.update(cx, |bar, _| bar.aim(goal, window));
            }
        }
    }

    fn pin(&mut self, sections: &Sections, window: &Window, cx: &Context<Self>) {
        let Some(index) = sections.current_index() else {
            self.anchor = false;
            return;
        };

        let viewport = self.scroll.0.borrow().base_handle.bounds().size.height;
        if viewport <= px(0.) {
            self.remeasure.wanted.set(true);
            return;
        }

        let above = Self::rows_above(viewport, window, cx);
        self.scroll
            .scroll_to_item_strict_with_offset(index, ScrollStrategy::Top, above);
        self.anchor = false;
    }

    /// How many rows `pin` keeps above the now-playing one, so it sits a quarter of the way down.
    fn rows_above(viewport: Pixels, window: &Window, cx: &App) -> usize {
        let row = snapped(cx.theme().metrics.list_row, window);
        (viewport * PINNED_SHARE / row).round() as usize
    }

    /// Where the queue rests once `pin` has placed the now-playing row, in scrolled pixels,
    /// clamped the way gpui clamps the deferred scroll. Zero while nothing is playing, so a
    /// recall falls back to the top, and None before the list has been laid out.
    fn resting_offset(&self, sections: &Sections, window: &Window, cx: &App) -> Option<Pixels> {
        let handle = self.scroll.0.borrow().base_handle.clone();
        let viewport = handle.bounds().size.height;
        if viewport <= px(0.) {
            return None;
        }
        let Some(index) = sections.current_index() else {
            return Some(Pixels::ZERO);
        };
        let row = snapped(cx.theme().metrics.list_row, window);
        let above = Self::rows_above(viewport, window, cx);
        let goal = row * index.saturating_sub(above) as f32;
        Some(goal.clamp(Pixels::ZERO, handle.max_offset().y))
    }

    /// The name and page of the collection the current track was queued from. `None` for a track
    /// added on its own or an origin without a name, so the header shows no source.
    fn playing_from(
        &self,
        origin: &state::Origin,
        cx: &App,
    ) -> Option<(SharedString, Destination)> {
        let id = SharedString::from(origin.id.clone());
        let place = match origin.whence {
            Whence::Album => Destination::Album(id),
            Whence::Playlist => Destination::Playlist(id),
            Whence::Artist => Destination::Artist(id),
            Whence::Radio => Destination::Song(id),
            Whence::CollectionRadio(RadioSeed::Album) => Destination::Album(id),
            Whence::CollectionRadio(RadioSeed::Playlist) => Destination::Playlist(id),
            Whence::CollectionRadio(RadioSeed::Artist) => Destination::Artist(id),
            Whence::Saved | Whence::Local => Destination::Library(LibraryTab::Songs),
        };
        let name = match origin.whence {
            Whence::Saved => match Sonora::global(cx).library.read(cx).shape(Shelf::Streaming) {
                Shape::Saved => t!("library-liked-songs"),
                Shape::Catalog(_) => t!("nav-songs"),
            },
            Whence::Local => t!("nav-local"),
            Whence::Radio | Whence::CollectionRadio(_) => {
                t!("queue-from-radio", name = origin.name.as_deref()?)
            }
            Whence::Album | Whence::Playlist | Whence::Artist => origin.name.clone()?,
        };

        Some((name, place))
    }

    fn rows(
        &self,
        listing: QueueView,
        sections: Sections,
        cx: &mut Context<Self>,
    ) -> gpui::UniformList {
        let remote = !listing.editable();
        let from = listing
            .origin(cx)
            .and_then(|origin| self.playing_from(&origin, cx));
        let drop_gap = self.drop_gap;
        let upcoming = sections.upcoming;
        let audible = listing.playing;
        // The picked rows the rows draw as picked, and the pins a drag of them carries.
        let selection = self.picked.clone();
        let past_selection = self.past_picked.clone();
        let group = self.picked_pins(cx);
        let past_group = self.past_picked_pins(cx);
        // A uniform list only draws rows inside its padding, so the space under a see-through
        // player bar is made of blank rows, which keeps the songs scrolling under it drawn.
        let under = (self.bottom(cx) / cx.theme().metrics.list_row).ceil() as usize;

        uniform_list(
            "queue-rows",
            sections.len() + under + TAIL_ROWS,
            cx.processor(move |_, range: Range<usize>, window, cx| {
                let reach = (range.len() as f32 * PREFETCH_REACH).ceil() as usize;
                let near = (range.start.saturating_sub(reach)..range.start)
                    .chain(range.end..(range.end + reach).min(sections.len()));
                let revision = listing.revision(cx);
                let row = |index, cx: &mut Context<Self>| match sections.slot(index) {
                    None => div().into_any_element(),
                    Some(Slot::Header(key)) => {
                        let label = section_label(key, cx);
                        match (key, from.clone()) {
                            ("queue-now-playing", Some((name, place))) => label
                                .w_full()
                                .min_w_0()
                                .overflow_hidden()
                                .gap_1()
                                .child(
                                    div()
                                        .flex_none()
                                        .text_size(cx.theme().text(Text::Small))
                                        .text_color(cx.theme().muted_foreground)
                                        .child(BULLET),
                                )
                                .child(faint(cx).child(ui::spoken("queue-from", t!("queue-from"))))
                                .child(source_link(name, place, cx))
                                .into_any_element(),
                            _ => label.into_any_element(),
                        }
                    }
                    Some(Slot::Track(position)) => {
                        let Some(track) = listing.track(position, cx) else {
                            return div().into_any_element();
                        };
                        let drop_line = match (position.upcoming(), drop_gap) {
                            (Some(queued), Some(gap)) if gap == queued => Some(Edge::Above),
                            (Some(queued), Some(gap))
                                if gap == upcoming && queued + 1 == upcoming =>
                            {
                                Some(Edge::Below)
                            }
                            _ => None,
                        };
                        let look = RowLook {
                            playing: audible && position == QueuePosition::Current,
                            drop_line,
                            queued: sections.kind(position) == Some(state::QueueKind::Queued),
                            remote,
                            picked: listing.uid(position, cx).is_some_and(|uid| match position {
                                QueuePosition::Upcoming(_) => selection.holds(&uid),
                                QueuePosition::Past(_) => past_selection.holds(&uid),
                                QueuePosition::Current => false,
                            }),
                        };
                        let place = track_place(&sections, position);
                        Self::row(
                            track,
                            index,
                            position,
                            revision,
                            (
                                look,
                                match position {
                                    QueuePosition::Past(_) => &past_group,
                                    _ => &group,
                                },
                            ),
                            place,
                            cx,
                        )
                        .into_any_element()
                    }
                };
                let rows = range.map(|index| row(index, cx)).collect();
                for index in near {
                    prefetch(row(index, cx), window, cx);
                }
                rows
            }),
        )
    }
}

impl Render for Aside {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.remeasure.wanted.set(false);
        self.scrollbar.read(cx).sync();
        let listing = self.playback.read(cx).shown_queue(cx);
        let sections = listing.sections.clone();
        let remote = !listing.editable();
        let empty = sections.is_empty();
        self.settle_picked(!remote, cx);
        if !cx.has_active_drag() {
            self.drop_gap = None;
            self.dragged_queue = None;
        }

        if sections.past > self.past_len {
            self.anchor = true;
        }
        self.past_len = sections.past;
        let queue_track = listing
            .track(QueuePosition::Current, cx)
            .and_then(|track| track.id);
        if self.queue_track != queue_track {
            self.queue_track = queue_track;
            self.anchor = true;
        }
        if self.anchor && self.tab == SideTab::Queue {
            self.pin(&sections, window, cx);
        }

        let aside = div()
            .id("aside")
            .role(Role::Complementary)
            .aria_label(match self.tab {
                SideTab::Queue => t!("queue-title"),
                SideTab::Lyrics => t!("lyrics-title"),
                SideTab::Members => t!("members-title"),
                SideTab::Comments => t!("comments-title"),
            })
            .flex()
            .flex_col()
            .size_full()
            .min_h_0()
            .min_w_0()
            .track_focus(&self.focus)
            .on_action(cx.listener(|this, _: &Deselect, _, cx| this.deselect(cx)))
            .on_action(cx.listener(|this, _: &Dismiss, _, cx| this.deselect(cx)))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| this.drop_picks(cx)),
            )
            .on_mouse_down_out(cx.listener(|this, event: &MouseDownEvent, _, cx| {
                if event.button == MouseButton::Left && this.context_menu.is_none() {
                    this.drop_picks(cx);
                }
            }))
            .on_drag_move(
                cx.listener(move |this, event: &DragMoveEvent<DraggedPin>, _, cx| {
                    if this.drop_gap.take().is_some() {
                        cx.notify();
                    }
                    let dragged = event.drag(cx);
                    let inside = event.bounds.contains(&event.event.position);
                    let held = dragged.spot(QUEUE).filter(|spot| {
                        !remote
                            && this.tab == SideTab::Queue
                            && this.queue.read(cx).revision() == spot.revision
                    });
                    // A selection moves within the queue but never leaves it on a drop outside.
                    let group = held.is_some_and(|held| this.picked_move(held, cx).is_some());
                    let spot = held.filter(|_| !group);
                    this.dragged_queue = spot.map(|spot| (spot, dragged.clone()));
                    dragged.mark_discard(spot.is_some() && !inside);
                    if dragged.spot(QUEUE).is_some() {
                        dragged.mark_moving(group && inside && this.tab == SideTab::Queue);
                    }
                }),
            )
            .when(self.tab == SideTab::Queue && !remote, |this| {
                this.on_mouse_up_out(
                    gpui::MouseButton::Left,
                    cx.listener(|this, _, _, cx| this.remove_dragged(cx)),
                )
            })
            .on_drag_move(
                cx.listener(|this, _: &DragMoveEvent<ExternalPaths>, _, cx| {
                    if this.drop_gap.take().is_some() {
                        cx.notify();
                    }
                }),
            )
            .when(self.titled || self.tab == SideTab::Queue, |this| {
                this.child(self.header(&sections, remote, window, cx))
            })
            .child(
                div()
                    .id("queue-drop")
                    .relative()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_h_0()
                    .when(self.tab == SideTab::Queue && !remote, |this| {
                        this.on_drop(cx.listener(|this, dragged: &DraggedPin, _, cx| {
                            this.land(Dragged::Pin(dragged), cx)
                        }))
                        .on_drop(cx.listener(
                            |this, dragged: &ExternalPaths, _, cx| {
                                this.land(Dragged::Paths(dragged.paths()), cx)
                            },
                        ))
                    })
                    .when(self.tab == SideTab::Lyrics, |this| {
                        this.child(self.verses(window, cx)).child(self.witness())
                    })
                    .children(self.lyrics_floating_bar(cx))
                    .when(self.tab == SideTab::Queue && empty, |this| {
                        this.child(
                            vacant(t!("queue-empty"), cx)
                                .id("queue-empty")
                                .role(Role::Label)
                                .aria_value(t!("queue-empty"))
                                .flex_1(),
                        )
                    })
                    .when(self.tab == SideTab::Queue && !empty, |this| {
                        this.child(
                            div().flex_1().min_h_0().child(
                                Scroller::listing("queue-rows", &self.scrollbar)
                                    .bottom_inset(self.bottom(cx))
                                    .when(effects(), |this| {
                                        let under = match self.titled {
                                            true => Pixels::ZERO,
                                            false => px(FADE * 0.5),
                                        };
                                        this.fade_edges(px(FADE * 0.5), under)
                                    })
                                    .child(
                                        self.rows(listing, sections.clone(), cx)
                                            .px_2()
                                            .pt(px(FADE * 0.5))
                                            .track_scroll(&self.scroll)
                                            .size_full(),
                                    ),
                            ),
                        )
                    })
                    .when(self.titled, |this| {
                        this.children(self.follow(cx))
                            .children(self.recall(&sections, window, cx))
                    }),
            )
            .children(self.menu(cx))
            .children(self.lyrics_popup(window, cx));
        if !self.remeasure.wanted.get() {
            self.remeasure.asked.set(0);
        }
        aside.child(self.remeasurer())
    }
}

/// The part of a queue row that names who queued the song: a bullet, their round picture or
/// initials, and "Added by NAME".
fn adder(added: &Contributor, theme: &ui::Theme) -> Div {
    let face = theme.text(Text::Small) * ADDER_FACE;
    div()
        .flex()
        .flex_none()
        .items_center()
        .gap_1()
        .child(BULLET)
        .child(match &added.avatar {
            Some(image) => Avatar::new(Some(image.clone()))
                .size(face)
                .into_any_element(),
            None => Initials::new(added.name.clone(), face).into_any_element(),
        })
        .child(t!("queue-added-by", name = added.name.as_str()))
}

/// Where the song at `position` stands among every song the queue lists, counted from one and
/// leaving out the section headings, and how many songs that is.
fn track_place(sections: &Sections, position: QueuePosition) -> (usize, usize) {
    let current = usize::from(sections.current);
    let before = match position {
        QueuePosition::Past(at) => at,
        QueuePosition::Current => sections.past,
        QueuePosition::Upcoming(at) => sections.past + current + at,
    };
    (before + 1, sections.past + current + sections.upcoming)
}

fn song_pins<'a>(picked: &Picked, tracks: impl Iterator<Item = (&'a Track, &'a str)>) -> Rc<[Pin]> {
    if picked.uids.len() < 2 {
        return Rc::from([]);
    }
    tracks
        .filter(|(_, uid)| picked.holds(uid))
        .filter_map(|(track, _)| track.pin())
        .filter(|pin| pin.kind == PinKind::Song)
        .collect()
}

fn source_link(name: SharedString, to: Destination, cx: &App) -> impl IntoElement {
    let theme = *cx.theme();

    div()
        .id("queue-source")
        .role(Role::Link)
        .aria_label(name.clone())
        .min_w_0()
        .flex_shrink(1.)
        .truncate()
        .tails()
        .text_size(theme.text(Text::Small))
        .text_color(theme.muted_foreground)
        .font_weight(FontWeight::SEMIBOLD)
        .cursor_pointer()
        .hover(|style| style.underline())
        .link(to)
        .child(ClippedText::new("name", name).perch(Perch::Above))
        .glowed_text(theme.muted_foreground, theme.foreground)
}

/// Rows that `lyrics_wrap_rows` already broke, one line each. They never wrap again, because at
/// some window sizes gpui finds a row that measured as fitting a hair too wide and would push its
/// last word onto a line of its own.
fn fixed_lyrics_lane(rows: &[SharedString], voice: Voice, sung: &Sung) -> Div {
    div()
        .flex()
        .flex_col()
        .children(rows.iter().map(move |row| {
            lifted(
                div()
                    .w_full()
                    .whitespace_nowrap()
                    .when(hugs_end(voice, sung.mirrored), |this| this.text_right())
                    .child(row.clone()),
                sung,
            )
        }))
}

/// One verse drawn the way the sheet draws it at rest, with its karaoke sweep at `position` and
/// its romanized lane, but without the sheet's pointer handling, drift or growth animations.
pub(crate) fn verse(
    line: &music::LyricsLine,
    look: VerseLook,
    position: std::time::Duration,
    theme: &ui::Theme,
) -> Div {
    let karaoke = look.karaoke && effects();
    let ended = line_has_passed(line, position);
    let worded = karaoke && line.worded() && line.words.is_some();
    let (past_opacity, _upcoming_opacity, default_opacity) = match look.preset {
        LyricsPreset::Plain => (0.30, 0.50, 0.40),
        _ => (0.24, 0.50, 0.38),
    };
    let tint = match (look.active, ended) {
        (true, _) if worded => quiet(theme).opacity(0.58),
        (true, _) => theme.foreground,
        (false, true) => quiet(theme).opacity(past_opacity),
        (false, false) => quiet(theme).opacity(default_opacity),
    };
    let mirrored = right_to_left(&line.text);
    let sung = Sung {
        karaoke,
        lane: look.lane,
        scripts: look.scripts,
        theme: *theme,
        karaoke_tint: mix(
            theme.foreground,
            tint,
            primary_karaoke_fade(line, look.active, position),
        ),
        lift: 1.,
        from: match hugs_end(line.voice, mirrored) {
            true => gpui::point(1., 0.5),
            false => gpui::point(0., 0.5),
        },
        mirrored,
        preset: look.preset,
        code_animation: look.code_animation,
    };
    let is_ruby = look.style == state::RomanizationStyle::Ruby
        && selected_romanization_tokens(&line.romanized, look.scripts).is_some();
    let ruby_tokens = is_ruby
        .then(|| selected_romanization_tokens(&line.romanized, look.scripts))
        .flatten();

    let primary = match (
        ruby_tokens,
        worded && primary_karaoke_visible(line, look.active, position),
        line.words.as_deref(),
    ) {
        (Some(tokens), _, _) => ruby_lyrics_lane(
            tokens,
            &line.text,
            line.start,
            line.words.as_deref(),
            position,
            karaoke,
            line.voice,
            &sung,
            look.lane,
            look.active,
        ),
        (_, true, Some(words)) => karaoke_lane(
            &loose_plan(&line.text, words),
            line.start,
            words,
            position,
            look.size,
            line.voice,
            &sung,
        ),
        _ => lifted(
            div()
                .w_full()
                .when(line.voice.duet(), |this| this.text_center())
                .when(
                    !line.voice.duet() && hugs_end(line.voice, mirrored),
                    |this| this.text_right(),
                )
                .child(SharedString::from(line.text.clone())),
            &sung,
        ),
    };
    let active_size = match look.preset {
        LyricsPreset::Plain => look.size,
        LyricsPreset::Legacy => look.size * 1.04,
        _ => look.size * 1.06,
    };
    let haze = match effects() {
        true => look.haze,
        false => 0.,
    };
    let py = match is_ruby {
        true => px(4.),
        false => look.size * VERSE_PADDING,
    };

    div()
        .w_full()
        .px(look.size * VERSE_SIDE_PADDING)
        .py(py)
        .text_size(match look.active {
            true => active_size,
            false => look.size,
        })
        .line_height(active_size * ui::LEADING)
        .text_color(tint)
        .font_weight(match look.active {
            true => FontWeight::BOLD,
            false => FontWeight::SEMIBOLD,
        })
        .when(line.voice.duet(), |this| this.text_center())
        .when(
            !line.voice.duet() && hugs_end(line.voice, mirrored),
            |this| this.text_right(),
        )
        .child(
            div()
                .flex()
                .flex_col()
                .gap_1()
                .when(line.voice.duet(), |this| this.items_center().text_center())
                .when(
                    !line.voice.duet() && hugs_end(line.voice, mirrored),
                    |this| this.items_end().text_right(),
                )
                .child(primary)
                .when(ruby_tokens.is_none(), |this| {
                    this.when_some(
                        selected_romanization(&line.romanized, look.scripts),
                        |this, text| this.child(romanized_lyrics_lane(text, look.lane, theme)),
                    )
                }),
        )
        .when(haze > 0., |this| this.opacity(1. - VEIL * haze))
        .map(|this| match look.size * BLUR * haze {
            soft if soft > HAZE_LEAST => this.blur(soft),
            _ => this,
        })
}

/// Renders a code-rewritten synced verse for static or animated previews using the exact
/// 3-tier contrast hierarchy as [`Aside`].
pub(crate) fn code_verse(
    code: &CodeLine,
    line: &music::LyricsLine,
    next_start: Option<std::time::Duration>,
    look: VerseLook,
    position: std::time::Duration,
    theme: &ui::Theme,
) -> Div {
    let ended = line_has_passed(line, position);
    let mirrored = right_to_left(&line.text);
    let (past_opacity, _, default_opacity) = match look.preset {
        LyricsPreset::Plain => (0.30, 0.50, 0.40),
        _ => (0.24, 0.50, 0.38),
    };
    let tint = match (look.active, ended) {
        (true, _) => theme.foreground,
        (false, true) => quiet(theme).opacity(past_opacity),
        (false, false) => quiet(theme).opacity(default_opacity),
    };
    let sung = Sung {
        karaoke: look.karaoke && effects(),
        lane: look.lane,
        scripts: look.scripts,
        theme: *theme,
        karaoke_tint: tint,
        lift: 1.,
        from: match hugs_end(line.voice, mirrored) {
            true => gpui::point(1., 0.5),
            false => gpui::point(0., 0.5),
        },
        mirrored,
        preset: look.preset,
        code_animation: look.code_animation,
    };
    let active_size = match look.preset {
        LyricsPreset::Plain => look.size,
        LyricsPreset::Legacy => look.size * 1.04,
        _ => look.size * 1.06,
    } * CODE_SCALE;
    let base_size = look.size * CODE_SCALE;
    let haze = match effects() {
        true => look.haze,
        false => 0.,
    };
    let primary = code_lyrics_lane(
        code,
        line,
        next_start,
        look.active,
        ended,
        true,
        position,
        line.voice,
        &sung,
    );

    div()
        .w_full()
        .px(look.size * VERSE_SIDE_PADDING)
        .when(
            !line.voice.duet() && !hugs_end(line.voice, mirrored),
            |this| this.pl(look.size * (VERSE_SIDE_PADDING + 1.1)),
        )
        .py(look.size * VERSE_PADDING)
        .font_family(CODE_FONT)
        .text_size(match look.active {
            true => active_size,
            false => base_size,
        })
        .line_height(active_size * ui::LEADING)
        .text_color(tint)
        .font_weight(match look.active {
            true => FontWeight::BOLD,
            false => FontWeight::SEMIBOLD,
        })
        .when(line.voice.duet(), |this| this.text_center())
        .when(
            !line.voice.duet() && hugs_end(line.voice, mirrored),
            |this| this.text_right(),
        )
        .child(
            div()
                .flex()
                .flex_col()
                .gap_1()
                .when(line.voice.duet(), |this| this.items_center().text_center())
                .when(
                    !line.voice.duet() && hugs_end(line.voice, mirrored),
                    |this| this.items_end().text_right(),
                )
                .child(primary)
                .when_some(
                    selected_romanization(&line.romanized, look.scripts),
                    |this, text| this.child(romanized_lyrics_lane(text, look.lane, theme)),
                ),
        )
        .when(haze > 0., |this| this.opacity(1. - VEIL * haze))
        .map(|this| match look.size * BLUR * haze {
            soft if soft > HAZE_LEAST => this.blur(soft),
            _ => this,
        })
}

fn timed_progress(
    start: std::time::Duration,
    fallback_end: std::time::Duration,
    words: Option<&[music::LyricsWord]>,
    position: std::time::Duration,
) -> f32 {
    if let Some(words) = words
        && !words.is_empty()
    {
        let mut weighted_done = 0.0f32;
        let mut total_weight = 0.0f32;
        for word in 0..words.len() {
            let (w_start, w_end) = karaoke_window(start, words, word);
            let weight = words[word].text.trim().chars().count().max(1) as f32;
            total_weight += weight;
            weighted_done += weight * progress_between(w_start, w_end, position);
        }
        if total_weight > 0.0 {
            return (weighted_done / total_weight).clamp(0.0, 1.0);
        }
    }
    progress_between(start, fallback_end, position)
}

fn code_line_progress(
    line: &music::LyricsLine,
    next_start: Option<std::time::Duration>,
    position: std::time::Duration,
) -> f32 {
    let fallback_end = line
        .sung_end()
        .or(next_start)
        .filter(|end| *end > line.start)
        .unwrap_or(line.start + std::time::Duration::from_secs(3));
    timed_progress(line.start, fallback_end, line.words.as_deref(), position)
}

fn code_secondary_lane(
    lane: &music::LyricsLane,
    line_active: bool,
    line_ended: bool,
    position: std::time::Duration,
    voice: Voice,
    sung: &Sung,
    uses_romanized: bool,
) -> gpui::AnyElement {
    let source = uses_romanized
        .then(|| selected_romanization(&lane.romanized, sung.scripts))
        .flatten()
        .unwrap_or_else(|| lane.text.clone());
    let inner = source
        .trim()
        .trim_start_matches('(')
        .trim_end_matches(')')
        .trim();
    let comment = format!("// {inner}");
    let code = CodeLine {
        text: comment.clone(),
        tokens: vec![CodeToken {
            role: TokenRole::Comment,
            text: comment,
        }],
    };
    let ended = line_ended || lane.sung_end().is_some_and(|end| position >= end);
    let started = secondary_lane_started(lane, position);
    let singing = line_active && started && !ended;
    let lane_active = line_active && started;
    let fallback_end = lane
        .sung_end()
        .filter(|end| *end > lane.start)
        .unwrap_or(lane.start + std::time::Duration::from_secs(2));
    let progress = if lane_active {
        timed_progress(lane.start, fallback_end, lane.words.as_deref(), position)
    } else if ended {
        1.0
    } else {
        0.0
    };
    let still = Sung { lift: 1., ..*sung };
    let row = code_token_row(&code, lane_active, ended, singing, progress, voice, &still);
    div()
        .w_full()
        .font_family(CODE_FONT)
        .text_size(sung.lane)
        .child(row)
        .into_any_element()
}

#[allow(clippy::too_many_arguments)]
fn code_lyrics_lane(
    code: &CodeLine,
    line: &music::LyricsLine,
    next_start: Option<std::time::Duration>,
    active: bool,
    ended: bool,
    singing: bool,
    position: std::time::Duration,
    voice: Voice,
    sung: &Sung,
) -> Div {
    let progress = if active {
        code_line_progress(line, next_start, position)
    } else if ended {
        1.0
    } else {
        0.0
    };

    let row = code_token_row(code, active, ended, singing, progress, voice, sung);
    lifted(row, sung)
}

pub(crate) fn code_header_line(code: &CodeLine, active: bool, theme: &ui::Theme) -> Div {
    let sung = Sung {
        karaoke: false,
        lane: Pixels::ZERO,
        scripts: None,
        theme: *theme,
        karaoke_tint: theme.foreground,
        lift: 1.,
        from: gpui::point(0., 0.5),
        mirrored: false,
        preset: LyricsPreset::Plain,
        code_animation: state::CodeAnimation::Typing,
    };
    code_token_row(code, active, !active, false, 1.0, Voice::Lead, &sung)
}

fn code_starter_pack_lines(
    header: &[CodeLine],
    intro_active: bool,
    singing: bool,
    intro_progress: f32,
    sung: &Sung,
) -> Vec<Div> {
    if !intro_active {
        return header
            .iter()
            .map(|line| code_token_row(line, false, true, false, 1.0, Voice::Lead, sung))
            .collect();
    }

    let weights: Vec<f32> = header
        .iter()
        .map(|line| line.text.chars().count().max(1) as f32)
        .collect();
    let total: f32 = weights.iter().sum::<f32>().max(1.0);
    let mut active_line_idx = header.len().saturating_sub(1);
    let mut acc = 0.0f32;
    for (i, w) in weights.iter().enumerate() {
        acc += w;
        if intro_progress < acc / total {
            active_line_idx = i;
            break;
        }
    }

    let mut before = 0.0f32;
    header
        .iter()
        .enumerate()
        .map(|(i, line)| {
            let start = before / total;
            before += weights[i];
            let end = before / total;
            let span = (end - start).max(0.001);
            let line_progress = ((intro_progress - start) / span).clamp(0.0, 1.0);
            let line_singing = singing && i == active_line_idx;
            code_token_row(
                line,
                true,
                false,
                line_singing,
                line_progress,
                Voice::Lead,
                sung,
            )
        })
        .collect()
}

fn code_passive_line(code: &CodeLine, theme: &ui::Theme) -> Div {
    let sung = Sung {
        karaoke: false,
        lane: Pixels::ZERO,
        scripts: None,
        theme: *theme,
        karaoke_tint: theme.foreground,
        lift: 1.,
        from: gpui::point(0., 0.5),
        mirrored: false,
        preset: LyricsPreset::Plain,
        code_animation: state::CodeAnimation::Typing,
    };
    code_token_row(code, true, false, false, 1.0, Voice::Lead, &sung)
}

fn code_caret(theme: &ui::Theme, at_start: bool) -> gpui::AnyElement {
    div()
        .absolute()
        .map(|this| match at_start {
            true => this.left(px(-1.)),
            false => this.right(px(-1.)),
        })
        .top(px(2.))
        .bottom(px(2.))
        .w(px(2.))
        .rounded(px(1.))
        .bg(theme.primary)
        .into_any_element()
}

fn code_token_row(
    code: &CodeLine,
    active: bool,
    ended: bool,
    singing: bool,
    progress: f32,
    voice: Voice,
    sung: &Sung,
) -> Div {
    let theme = &sung.theme;
    let total_chars = code.text.chars().count();
    let revealed = if active {
        ((total_chars as f32) * progress).round() as usize
    } else if ended {
        total_chars
    } else {
        0
    };
    let base_alpha = if active {
        1.0
    } else if ended {
        0.34
    } else {
        0.46
    };

    let mut children: Vec<gpui::AnyElement> = Vec::new();
    let mut seen_chars = 0usize;
    let mut cursor_drawn = false;

    let mut expanded: Vec<(TokenRole, &str)> = Vec::with_capacity(code.tokens.len());
    for token in &code.tokens {
        if matches!(token.role, TokenRole::StringLiteral | TokenRole::Comment)
            && token.text.contains(' ')
            && !token.text.trim().is_empty()
        {
            for part in token.text.split_inclusive(' ') {
                if !part.is_empty() {
                    expanded.push((token.role, part));
                }
            }
        } else {
            expanded.push((token.role, token.text.as_str()));
        }
    }

    let use_preset =
        active && sung.code_animation == state::CodeAnimation::Preset && total_chars > 0;

    for (role, text) in expanded {
        let len = text.chars().count();
        let role_color = code_role_color(role, theme);
        let role_dim = matches!(
            role,
            TokenRole::Keyword | TokenRole::Type | TokenRole::Symbol
        );
        let is_comment = role == TokenRole::Comment;
        let dim_opacity = if is_comment { 0.45 } else { 0.68 };
        let glow =
            active && singing && sung.preset.has_glow() && effects() && !role_dim && !is_comment;

        if !active || role_dim {
            let color = role_color.opacity(base_alpha);
            let show_caret = active
                && !use_preset
                && singing
                && !cursor_drawn
                && revealed < total_chars
                && len > 0
                && seen_chars <= revealed
                && revealed <= seen_chars + len;
            let caret_edge = show_caret && (revealed == seen_chars || revealed == seen_chars + len);
            let caret_start = revealed == seen_chars;
            let caret_mid = show_caret && !caret_edge;
            if show_caret {
                cursor_drawn = true;
            }
            let head_len = revealed.saturating_sub(seen_chars);
            let head_end = text
                .char_indices()
                .nth(head_len)
                .map_or(text.len(), |(idx, _)| idx);
            let el = div()
                .relative()
                .flex_none()
                .whitespace_nowrap()
                .text_color(color)
                .when(is_comment, |this| this.italic())
                .child(SharedString::from(text.to_owned()))
                .when(caret_edge, |this| {
                    this.child(code_caret(theme, caret_start))
                })
                .when(caret_mid, |this| {
                    this.child(
                        div()
                            .absolute()
                            .left_0()
                            .top_0()
                            .bottom_0()
                            .flex()
                            .flex_row()
                            .items_center()
                            .whitespace_nowrap()
                            .child(
                                div()
                                    .opacity(0.)
                                    .whitespace_nowrap()
                                    .child(SharedString::from(text[..head_end].to_owned())),
                            )
                            .child(code_caret(theme, false)),
                    )
                })
                .into_any_element();
            children.push(el);
            seen_chars += len;
            continue;
        }

        if use_preset {
            let t_start = seen_chars as f32 / total_chars as f32;
            let t_end = ((seen_chars + len) as f32 / total_chars as f32).max(t_start + 0.001);
            let share = ((progress - t_start) / (t_end - t_start)).clamp(0.0, 1.0);
            children.push(code_preset_token(
                text,
                role_color,
                share,
                !is_comment,
                sung,
            ));
            seen_chars += len;
            continue;
        }

        if seen_chars + len <= revealed {
            let caret_end =
                singing && !cursor_drawn && seen_chars + len == revealed && revealed < total_chars;
            if caret_end {
                cursor_drawn = true;
            }
            let span = code_lit_span(
                text,
                role_color,
                glow,
                is_comment,
                caret_end.then(|| code_caret(theme, false)),
            );
            children.push(span);
        } else if seen_chars >= revealed {
            let caret_start = singing && !cursor_drawn;
            if caret_start {
                cursor_drawn = true;
            }
            children.push(
                div()
                    .relative()
                    .flex_none()
                    .whitespace_nowrap()
                    .text_color(role_color.opacity(dim_opacity))
                    .when(is_comment, |this| this.italic())
                    .child(SharedString::from(text.to_owned()))
                    .when(caret_start, |this| this.child(code_caret(theme, true)))
                    .into_any_element(),
            );
        } else {
            // Keep the full token unsplit for layout stability and overlay only the typed
            // characters on top so typing stays discrete char-by-char with zero width jitter.
            let split = revealed - seen_chars;
            let byte_split = text
                .char_indices()
                .nth(split)
                .map_or(text.len(), |(idx, _)| idx);
            let head = &text[..byte_split];
            let caret = (singing && !cursor_drawn).then(|| {
                cursor_drawn = true;
                code_caret(theme, false)
            });
            children.push(
                div()
                    .relative()
                    .flex_none()
                    .whitespace_nowrap()
                    .text_color(role_color.opacity(dim_opacity))
                    .when(is_comment, |this| this.italic())
                    .child(SharedString::from(text.to_owned()))
                    .when(!head.is_empty(), |this| {
                        this.child(
                            div()
                                .absolute()
                                .left_0()
                                .top_0()
                                .bottom_0()
                                .flex()
                                .flex_row()
                                .items_center()
                                .whitespace_nowrap()
                                .child(code_lit_span(head, role_color, glow, is_comment, caret)),
                        )
                    })
                    .into_any_element(),
            );
        }
        seen_chars += len;
    }

    div()
        .w_full()
        .flex()
        .flex_row()
        .flex_wrap()
        .items_center()
        .when(voice.duet(), |this| this.justify_center())
        .when(!voice.duet() && hugs_end(voice, sung.mirrored), |this| {
            this.justify_end()
        })
        .children(children)
}

fn code_lit_span(
    text: &str,
    color: gpui::Hsla,
    glow: bool,
    italic: bool,
    caret: Option<gpui::AnyElement>,
) -> gpui::AnyElement {
    let label = SharedString::from(text.to_owned());
    div()
        .relative()
        .flex_none()
        .whitespace_nowrap()
        .text_color(color)
        .when(italic, |this| this.italic())
        .when(glow, |this| {
            this.child(
                div()
                    .absolute()
                    .inset_0()
                    .text_color(color.opacity(0.55))
                    .blur(px(4.))
                    .child(label.clone()),
            )
        })
        .child(label)
        .when_some(caret, |this, caret| this.child(caret))
        .into_any_element()
}

fn code_preset_token(
    text: &str,
    color: gpui::Hsla,
    share: f32,
    allow_glow: bool,
    sung: &Sung,
) -> gpui::AnyElement {
    let chars: Vec<char> = text.chars().collect();
    let count = chars.len();
    if count <= 1 || (!sung.preset.is_word_rising() && !sung.preset.has_wave_lift()) {
        let opacity = 0.68 + 0.32 * smoothstep(share);
        let glow = allow_glow && sung.preset.has_glow() && effects() && share > 0.0;
        return code_lit_span(text, color.opacity(opacity), glow, !allow_glow, None);
    }

    let n = count as f32;
    let w = 1.0 / n;
    let is_rising = sung.preset.is_word_rising();
    let has_wave = sung.preset.has_wave_lift();
    let wave_radius = 1.8 * w;
    let glow_on = allow_glow && sung.preset.has_glow() && effects();
    let edge_env =
        smoothstep((share / 0.15).min(1.0)) * smoothstep(((1.0 - share) / 0.15).min(1.0));

    let char_els: Vec<gpui::AnyElement> = chars
        .into_iter()
        .enumerate()
        .map(|(k, ch)| {
            let t_start = k as f32 / n;
            let c_k = (k as f32 + 0.5) / n;
            let through = ((share - t_start) / w).clamp(0.0, 1.0);
            let pop = if share > 0.0 && share < 1.0 {
                let d = (share - c_k).abs() / wave_radius;
                if d < 1.0 {
                    edge_env * (d * std::f32::consts::FRAC_PI_2).cos().powi(2)
                } else {
                    0.0
                }
            } else {
                0.0
            };
            let (y_offset, char_scale, opacity) = if is_rising {
                if share <= 0.0 {
                    (2.8, 1.0, 0.68)
                } else if share >= 1.0 {
                    (0.0, 1.0, 1.0)
                } else {
                    (
                        2.8 * (1.0 - smoothstep(through)) - 2.4 * pop,
                        1.0 + 0.06 * pop,
                        0.68 + 0.32 * through,
                    )
                }
            } else if has_wave {
                if share <= 0.0 || share >= 1.0 {
                    (0.0, 1.0, if share >= 1.0 { 1.0 } else { 0.68 })
                } else {
                    (-2.4 * pop, 1.0 + 0.06 * pop, 0.68 + 0.32 * through)
                }
            } else {
                (0.0, 1.0, 0.68 + 0.32 * through)
            };
            let label = SharedString::from(ch.to_string());
            div()
                .relative()
                .flex_none()
                .whitespace_nowrap()
                .when(y_offset.abs() > 0.001, |this| {
                    this.layer_translate(gpui::point(px(0.), px(y_offset)))
                })
                .when(char_scale != 1.0, |this| {
                    this.layer_scale(char_scale)
                        .layer_scale_origin(gpui::point(0.5, 0.8))
                })
                .text_color(color.opacity(opacity))
                .when(!allow_glow, |this| this.italic())
                .when(glow_on && through > 0.0, |this| {
                    this.child(
                        div()
                            .absolute()
                            .inset_0()
                            .text_color(color.opacity(0.55 * through))
                            .blur(px(4.))
                            .child(label.clone()),
                    )
                })
                .child(label)
                .into_any_element()
        })
        .collect();

    div()
        .flex()
        .flex_none()
        .flex_row()
        .items_baseline()
        .children(char_els)
        .into_any_element()
}

fn code_role_color(role: TokenRole, theme: &ui::Theme) -> gpui::Hsla {
    let sky = ui::legible(theme.status_info, theme.background);
    let yellow = ui::legible(theme.status_warning, theme.background);
    let green = ui::legible(theme.status_success, theme.background);
    let coral = ui::legible(theme.status_error, theme.background);
    match role {
        // Tier 1: lyric words stay bright & high-contrast so they always read effortlessly
        TokenRole::Lyric => mix(theme.foreground, sky, 0.24),
        TokenRole::Function => mix(theme.foreground, yellow, 0.48),
        TokenRole::StringLiteral => mix(theme.foreground, mix(yellow, coral, 0.45), 0.56),
        // Tier 2: language scaffolding keeps VS Code hues but stays muted & subordinate
        TokenRole::Keyword => mix(sky, coral, 0.52).opacity(0.55),
        TokenRole::Type => mix(green, sky, 0.48).opacity(0.56),
        TokenRole::Comment => green.opacity(0.54),
        // Tier 3: symbols/operators recede softly
        TokenRole::Symbol => theme.muted_foreground.opacity(0.45),
    }
}

/// The verse and lane sizes the sheet sets at `scale`, in the side panel or in Now playing,
/// leaving out how much a large window grows Now playing's.
pub(crate) fn verse_sizes(panel: bool, scale: f32, theme: &ui::Theme) -> (Pixels, Pixels) {
    let verse = match panel {
        true => theme.text(Text::Large),
        false => theme.text(Text::Title) + FULLSCREEN_VERSE_GROWTH,
    };
    (verse * scale, theme.text(Text::Body) * scale)
}

/// The gap between lyric phrases, scaled with the text in both the sheet and its preview.
pub(crate) fn verse_gap(verse: Pixels) -> Pixels {
    verse * VERSE_GAP
}

// a lane with no measured plan of its own, split on the spot
fn loose_plan(line: &str, words: &[music::LyricsWord]) -> Wrapped {
    let parts = karaoke_parts(line, words);
    let fragments = parts
        .iter()
        .map(|(text, _)| SharedString::from(text.clone()))
        .collect::<Vec<_>>();
    let spoken = parts.iter().map(|(_, word)| *word).collect::<Vec<_>>();
    Wrapped {
        rtl: right_to_left(line),
        spans: Vec::new(),
        evenly: evenly_filled(&fragments, &spoken),
        fragments,
        spoken,
        rows: Vec::new(),
        widths: Vec::new(),
        text: Vec::new(),
    }
}

fn smoothstep(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

fn karaoke_lane(
    plan: &Wrapped,
    line_start: std::time::Duration,
    words: &[music::LyricsWord],
    position: std::time::Duration,
    verse: Pixels,
    voice: Voice,
    sung: &Sung,
) -> Div {
    let edge_fade = verse * REVEAL;
    let Wrapped {
        fragments,
        spoken,
        evenly,
        ..
    } = plan;
    let windows = (0..words.len())
        .map(|word| {
            let (start, end) = karaoke_window(line_start, words, word);
            (start, end, word + 1 >= words.len())
        })
        .collect::<Vec<_>>();
    let sweep = |word: usize| match (windows.get(word), evenly.get(word)) {
        (Some(&(start, end, _)), Some(true)) => progress_between(start, end, position),
        (Some(&(start, end, tail)), _) => swept(start, end, position, tail),
        (None, _) => 0.,
    };
    // a right-to-left line is read from its right edge, so its fill grows from there, and the
    // text inside it hangs from that edge to line up with the text beneath
    let rtl = plan.rtl;
    let glow = |text: SharedString, reveal: Reveal, is_held: bool| {
        (sung.preset.has_glow() && effects() && reveal.shown).then(|| {
            let glow_opacity = if is_held { 0.85 } else { 0.60 };
            div()
                .absolute()
                .map(|this| match rtl {
                    true => this.right_0(),
                    false => this.left_0(),
                })
                .top_0()
                .bottom_0()
                .map(|this| match reveal.width {
                    Some(width) => this.w(width),
                    None => this.w(relative(reveal.share)),
                })
                .overflow_hidden()
                .text_color(sung.karaoke_tint.opacity(glow_opacity))
                .blur(px(5.0))
                .when(reveal.landing > 0., |this| {
                    let fade = edge_fade * (reveal.landing * 1.5).min(1.0);
                    match rtl {
                        true => this.fade_sides(fade, px(0.)),
                        false => this.fade_sides(px(0.), fade),
                    }
                })
                .child(
                    div()
                        .whitespace_nowrap()
                        .when(rtl, |this| this.absolute().top_0().right_0())
                        .child(text),
                )
        })
    };
    let overlay = |text: SharedString, reveal: Reveal, tint: gpui::Hsla| {
        div()
            .absolute()
            .map(|this| match rtl {
                true => this.right_0(),
                false => this.left_0(),
            })
            .top_0()
            .bottom_0()
            .map(|this| match reveal.width {
                Some(width) => this.w(width),
                None => this.w(relative(reveal.share)),
            })
            .overflow_hidden()
            .text_color(tint)
            .when(reveal.landing > 0., |this| {
                let fade = edge_fade * reveal.landing;
                match rtl {
                    true => this.fade_sides(fade, px(0.)),
                    false => this.fade_sides(px(0.), fade),
                }
            })
            .child(
                div()
                    .whitespace_nowrap()
                    .when(rtl, |this| this.absolute().top_0().right_0())
                    .child(text),
            )
    };
    let lit = |text: SharedString, reveal: Reveal, word_idx: usize| {
        let chars: Vec<char> = text.chars().collect();
        let audible_count = chars.iter().filter(|c| !c.is_whitespace()).count();
        let dur = windows
            .get(word_idx)
            .map(|&(s, e, _)| e.saturating_sub(s))
            .unwrap_or_default();
        let is_long = dur >= std::time::Duration::from_millis(350);

        if audible_count > 1 && (sung.preset.is_word_rising() || sung.preset.has_wave_lift()) {
            let n = audible_count as f32;
            let w = 1.0 / n;
            let s = reveal.share;
            let lift_amp = if is_long { 3.2 } else { 2.4 };
            let scale_amp = if is_long { 0.08 } else { 0.05 };
            let is_rising = sung.preset.is_word_rising();
            let has_wave = sung.preset.has_wave_lift();
            let wave_radius = 1.8 * w;

            let mut audible_idx = 0usize;
            let char_elements: Vec<gpui::AnyElement> = chars
                .into_iter()
                .map(|ch| {
                    if ch.is_whitespace() {
                        return div().w(px(5.)).into_any_element();
                    }
                    let k = audible_idx;
                    audible_idx += 1;

                    let t_start = k as f32 / n;
                    let t_end = (k + 1) as f32 / n;
                    let c_k = (k as f32 + 0.5) / n;

                    let pop = if s > 0.0 && s < 1.0 {
                        let d = (s - c_k).abs() / wave_radius;
                        if d < 1.0 {
                            (d * std::f32::consts::FRAC_PI_2).cos().powi(2)
                        } else {
                            0.0
                        }
                    } else {
                        0.0
                    };

                    let through = ((s - t_start) / w).clamp(0.0, 1.0);

                    let (y_offset, char_scale, char_opacity) = if is_rising {
                        if s <= 0.0 {
                            (3.5, 1.0, 0.50)
                        } else if s >= 1.0 {
                            (0.0, 1.0, 1.0)
                        } else {
                            let base_y = 3.5 * (1.0 - smoothstep(through));
                            let y = base_y - lift_amp * pop;
                            let scale = 1.0 + scale_amp * pop;
                            let opacity = 0.50 + 0.50 * through;
                            (y, scale, opacity)
                        }
                    } else if has_wave {
                        if s <= 0.0 {
                            (0.0, 1.0, 0.50)
                        } else if s >= 1.0 {
                            (0.0, 1.0, 1.0)
                        } else {
                            let y = -lift_amp * pop;
                            let scale = 1.0 + scale_amp * pop;
                            let opacity = 0.50 + 0.50 * through;
                            (y, scale, opacity)
                        }
                    } else {
                        (0.0, 1.0, if s > 0.0 { 1.0 } else { 0.50 })
                    };

                    let ch_str = SharedString::from(ch.to_string());

                    let char_div = if s <= t_start {
                        div()
                            .relative()
                            .whitespace_nowrap()
                            .when(y_offset.abs() > 0.001, |this| {
                                this.layer_translate(gpui::point(px(0.), px(y_offset)))
                            })
                            .when(char_scale != 1.0, |this| {
                                this.layer_scale(char_scale)
                                    .layer_scale_origin(gpui::point(0.5, 0.8))
                            })
                            .opacity(char_opacity)
                            .child(ch_str)
                    } else if s >= t_end {
                        div()
                            .relative()
                            .whitespace_nowrap()
                            .when(y_offset.abs() > 0.001, |this| {
                                this.layer_translate(gpui::point(px(0.), px(y_offset)))
                            })
                            .when(char_scale != 1.0, |this| {
                                this.layer_scale(char_scale)
                                    .layer_scale_origin(gpui::point(0.5, 0.8))
                            })
                            .text_color(sung.karaoke_tint)
                            .child(ch_str)
                    } else {
                        let char_share = through;
                        div()
                            .relative()
                            .whitespace_nowrap()
                            .when(y_offset.abs() > 0.001, |this| {
                                this.layer_translate(gpui::point(px(0.), px(y_offset)))
                            })
                            .when(char_scale != 1.0, |this| {
                                this.layer_scale(char_scale)
                                    .layer_scale_origin(gpui::point(0.5, 0.8))
                            })
                            .child(div().opacity(0.50).child(ch_str.clone()))
                            .when(sung.preset.has_glow() && effects(), |this| {
                                let glow_opacity = if is_long { 0.90 } else { 0.65 };
                                this.child(
                                    div()
                                        .absolute()
                                        .left_0()
                                        .top_0()
                                        .bottom_0()
                                        .w(relative(char_share))
                                        .overflow_hidden()
                                        .text_color(sung.karaoke_tint.opacity(glow_opacity))
                                        .blur(px(4.0))
                                        .child(div().whitespace_nowrap().child(ch_str.clone())),
                                )
                            })
                            .child(
                                div()
                                    .absolute()
                                    .left_0()
                                    .top_0()
                                    .bottom_0()
                                    .w(relative(char_share))
                                    .overflow_hidden()
                                    .text_color(sung.karaoke_tint)
                                    .child(div().whitespace_nowrap().child(ch_str)),
                            )
                    };

                    char_div.into_any_element()
                })
                .collect();

            return div()
                .relative()
                .flex_none()
                .whitespace_nowrap()
                .flex()
                .flex_row()
                .items_baseline()
                .children(char_elements);
        }

        let (y_offset, word_scale, word_opacity, is_held) = if sung.preset.is_word_rising() {
            if reveal.share <= 0.0 {
                (5.0, 1.0, 0.50, false)
            } else if reveal.share < 1.0 {
                let through = reveal.share;
                let word_rise = smoothstep(through / 0.85);
                let letter_rise = smoothstep((through * 1.5).min(1.0));
                let rise_target = word_rise + (letter_rise - word_rise) * 0.55;
                let (lift, swell) = if is_long {
                    let hold = smoothstep((dur.as_secs_f32() - 0.25) / 0.25);
                    let swell_target =
                        hold * smoothstep(through / 0.20) * smoothstep((1.0 - through) / 0.12);
                    (swell_target * 4.0, 1.0 + swell_target * 0.10)
                } else {
                    (0.0, 1.0)
                };
                let y = 5.0 * (1.0 - rise_target) - lift;
                (y, swell, 1.0, is_long)
            } else {
                (0.0, 1.0, 1.0, false)
            }
        } else if sung.preset.has_wave_lift() {
            if reveal.share > 0.0 && reveal.share < 1.0 {
                let lift_y = -4.0 * (reveal.share * std::f32::consts::PI).sin();
                let bell_zoom = 1.0 + 0.08 * (reveal.share * std::f32::consts::PI).sin();
                (lift_y, bell_zoom, 1.0, false)
            } else {
                (0.0, 1.0, if reveal.share > 0.0 { 1.0 } else { 0.50 }, false)
            }
        } else {
            (0.0, 1.0, if reveal.share > 0.0 { 1.0 } else { 0.50 }, false)
        };

        div()
            .relative()
            .flex_none()
            .whitespace_nowrap()
            .when(y_offset.abs() > 0.001, |this| {
                this.layer_translate(gpui::point(px(0.), px(y_offset)))
            })
            .when(word_scale != 1.0, |this| {
                this.layer_scale(word_scale)
                    .layer_scale_origin(gpui::point(0.5, 0.5))
            })
            .when(word_opacity < 1.0 && !reveal.shown, |this| {
                this.opacity(word_opacity)
            })
            .child(text.clone())
            .when(reveal.shown, |this| {
                this.when_some(glow(text.clone(), reveal, is_held), |this, g| this.child(g))
                    .child(overlay(text, reveal, sung.karaoke_tint))
            })
    };

    let has_rows = !plan.rows.is_empty();
    if sung.preset == LyricsPreset::Plain && has_rows {
        div()
            .flex()
            .flex_col()
            .text_left()
            .children((0..plan.rows.len()).map(|row| {
                let reveal = revealed(plan, row, &windows, position, edge_fade);
                lifted(
                    div()
                        .flex()
                        .when(voice.duet(), |this| this.justify_center())
                        .when(!voice.duet() && hugs_end(voice, sung.mirrored), |this| {
                            this.justify_end()
                        })
                        .child(
                            div()
                                .relative()
                                .flex_none()
                                .whitespace_nowrap()
                                .child(plan.text[row].clone())
                                .when(reveal.shown, |this| {
                                    this.child(overlay(
                                        plan.text[row].clone(),
                                        reveal,
                                        sung.karaoke_tint,
                                    ))
                                }),
                        ),
                    sung,
                )
            }))
    } else {
        let ranges: Vec<Range<usize>> = if has_rows {
            plan.rows.clone()
        } else {
            std::iter::once(0..fragments.len()).collect()
        };

        div()
            .flex()
            .flex_col()
            .text_left()
            .children(ranges.into_iter().map(|range| {
                lifted(
                    div()
                        .flex()
                        .flex_wrap()
                        .when(rtl, |this| this.flex_row_reverse())
                        .when(voice.duet(), |this| this.justify_center())
                        .when(
                            !voice.duet() && (hugs_end(voice, sung.mirrored) != rtl),
                            |this| this.justify_end(),
                        )
                        .children(range.map(|index| {
                            let word_idx = spoken.get(index).copied().unwrap_or(index);
                            let share = sweep(word_idx);
                            let reveal = Reveal {
                                shown: share > 0.,
                                width: None,
                                share,
                                landing: match share < 1. {
                                    true => ((1. - share) / LANDING).min(1.),
                                    false => 0.,
                                },
                            };
                            lit(fragments[index].clone(), reveal, word_idx)
                        })),
                    sung,
                )
            }))
    }
}

#[derive(Clone, Copy)]
struct Reveal {
    shown: bool,
    width: Option<Pixels>,
    share: f32,
    landing: f32,
}

fn revealed(
    plan: &Wrapped,
    row: usize,
    windows: &[(std::time::Duration, std::time::Duration, bool)],
    position: std::time::Duration,
    fade: Pixels,
) -> Reveal {
    let mut front = px(0.);
    let mut offset = px(0.);
    for index in plan.rows[row].clone() {
        let mine = plan.widths.get(index).copied().unwrap_or(px(0.));
        let word = plan.spoken.get(index).copied().unwrap_or(index);
        let Some(&(start, end, last)) = windows.get(word) else {
            offset += mine;
            continue;
        };

        // a wide character or a phrase timed as one word fills at an even pace;
        // the eased curve only reads as a flourish across Latin letters
        let even = plan.evenly.get(word).copied().unwrap_or(false);
        let share = match even {
            true => progress_between(start, end, position),
            false => swept(start, end, position, last),
        };
        if share > 0. {
            // a word covering several fragments hands each its own slice of the
            // sweep, and the edge follows whichever reaches furthest
            let (before, whole) = plan.spans.get(index).copied().unwrap_or((px(0.), mine));
            let part = match mine > px(0.) {
                true => ((whole * share - before) / mine).clamp(0., 1.),
                false => 0.,
            };
            let reach = offset + mine * part;
            if part > 0. && reach > front {
                front = reach;
            }
        }
        offset += mine;
    }

    // The edge keeps one soft trail the whole way across a row, no wider than
    // the text left to reveal. Letting it harden at every word would drag the
    // visible edge back each time, and a word can end mid-word: providers split
    // "nothing" into "no" and "thing".
    let landing = match fade > px(0.) {
        true => ((offset - front) / fade).min(1.),
        false => 0.,
    };

    Reveal {
        shown: front > px(0.),
        width: Some(front),
        share: 1.,
        landing,
    }
}

fn secondary_lyrics_lane(
    lane: &music::LyricsLane,
    plan: Option<&Wrapped>,
    line_passed: bool,
    position: std::time::Duration,
    dimming: Option<u64>,
    voice: Voice,
    sung: &Sung,
) -> gpui::AnyElement {
    let theme = &sung.theme;
    let passed = line_passed || lane.sung_end().is_some_and(|end| position >= end);
    let shade = |singing: bool| {
        let active =
            singing && position >= lane.start && lane.sung_end().is_none_or(|end| position < end);
        let karaoke =
            secondary_karaoke_visible(lane, singing, position) && sung.karaoke && lane.worded();

        match (active, passed, karaoke) {
            (_, _, true) => quiet(theme),
            (true, _, false) => theme.foreground,
            (false, true, false) => quiet(theme).opacity(PAST),
            (false, false, false) => quiet(theme).opacity(AHEAD),
        }
    };
    // a lane only shows under the line being sung
    let tint = shade(true);
    let size = sung.lane;
    let karaoke_capable = sung.karaoke && lane.worded();
    // a lane holds still while the line above it grows
    let still = Sung { lift: 1., ..*sung };
    let lyrics =
        div()
            .text_size(size)
            .map(|this| match (karaoke_capable, lane.words.as_ref(), plan) {
                (true, Some(words), Some(plan)) => this.child(karaoke_lane(
                    plan, lane.start, words, position, size, voice, &still,
                )),
                (true, Some(words), None) => this.child(karaoke_lane(
                    &loose_plan(&lane.text, words),
                    lane.start,
                    words,
                    position,
                    size,
                    voice,
                    &still,
                )),
                (_, _, Some(plan)) => this.child(fixed_lyrics_lane(&plan.text, voice, &still)),
                _ => this.child(SharedString::from(lane.text.clone())),
            });
    let held = shade(true);
    let lyrics = match dimming {
        Some(departure) => lyrics
            .motion(("lane-dim", departure as usize), Motion::Quick, {
                move |this, t| this.text_color(mix(held, tint, t))
            })
            .into_any_element(),
        None => lyrics.text_color(tint).into_any_element(),
    };
    div()
        .flex()
        .flex_col()
        .when(hugs_end(voice, sung.mirrored), |this| {
            this.items_end().text_right()
        })
        .child(lyrics)
        .when_some(
            selected_romanization(&lane.romanized, sung.scripts),
            |this, text| this.child(romanized_lyrics_lane(text, size, theme)),
        )
        .into_any_element()
}

fn secondary_lane_started(lane: &music::LyricsLane, position: std::time::Duration) -> bool {
    position >= lane.start
}

fn secondary_karaoke_visible(
    lane: &music::LyricsLane,
    line_active: bool,
    position: std::time::Duration,
) -> bool {
    line_active && secondary_lane_started(lane, position)
}

fn selected_romanization(
    romanized: &Option<music::RomanizedText>,
    scripts: Option<RomanizationScripts>,
) -> Option<String> {
    let romanized = romanized.as_ref()?;
    scripts?
        .contains(romanized.writing_system)
        .then(|| romanized.text.clone())
}

fn selected_romanization_tokens(
    romanized: &Option<music::RomanizedText>,
    scripts: Option<RomanizationScripts>,
) -> Option<&[(String, String)]> {
    let romanized = romanized.as_ref()?;
    let scripts = scripts?;
    if !scripts.contains(romanized.writing_system)
        && romanized.writing_system != music::WritingSystem::Other
    {
        return None;
    }
    if romanized.tokens.is_empty() {
        return None;
    }
    Some(&romanized.tokens)
}

fn token_windows(
    line_text: &str,
    line_start: std::time::Duration,
    words: &[music::LyricsWord],
    tokens: &[(String, String)],
) -> Vec<(std::time::Duration, std::time::Duration)> {
    if words.is_empty() {
        return vec![(line_start, line_start); tokens.len()];
    }

    let mut word_spans = Vec::with_capacity(words.len());
    let mut cursor = 0;
    for word in words {
        if word.text.is_empty() {
            continue;
        }
        if let Some(remainder) = line_text.get(cursor..)
            && let Some(rel) = remainder.find(&word.text)
        {
            let start_byte = cursor + rel;
            let end_byte = start_byte + word.text.len();
            word_spans.push((start_byte..end_byte, word.start, word.end));
            cursor = end_byte;
            continue;
        }
        word_spans.push((cursor..cursor, word.start, word.end));
    }

    let mut token_ranges = Vec::with_capacity(tokens.len());
    let mut token_cursor = 0;
    for (text, _) in tokens {
        if text.trim().is_empty() {
            let last_end = token_ranges.last().map(|&(_, e)| e).unwrap_or(line_start);
            token_ranges.push((last_end, last_end));
            continue;
        }
        let (tok_start_byte, tok_end_byte) = if let Some(remainder) = line_text.get(token_cursor..)
        {
            if let Some(rel) = remainder.find(text) {
                let s = token_cursor + rel;
                let e = s + text.len();
                token_cursor = e;
                (s, e)
            } else {
                (token_cursor, token_cursor + text.len())
            }
        } else {
            (token_cursor, token_cursor + text.len())
        };

        let mut t_start = None;
        let mut t_end = None;
        for (w_span, w_start, w_end) in &word_spans {
            if w_span.end > tok_start_byte && w_span.start < tok_end_byte {
                if t_start.is_none() || *w_start < t_start.unwrap() {
                    t_start = Some(*w_start);
                }
                if t_end.is_none() || *w_end > t_end.unwrap() {
                    t_end = Some(*w_end);
                }
            }
        }

        let last_end = token_ranges.last().map(|&(_, e)| e).unwrap_or(line_start);
        let start = t_start.unwrap_or(last_end);
        let end = t_end.unwrap_or(start);
        token_ranges.push((start, end));
    }

    token_ranges
}

#[allow(clippy::too_many_arguments)]
fn ruby_lyrics_lane(
    tokens: &[(String, String)],
    line_text: &str,
    line_start: std::time::Duration,
    words: Option<&[music::LyricsWord]>,
    position: std::time::Duration,
    karaoke: bool,
    voice: Voice,
    sung: &Sung,
    lane_size: Pixels,
    active: bool,
) -> Div {
    let windows = match (active && karaoke, words) {
        (true, Some(words)) if !words.is_empty() => {
            token_windows(line_text, line_start, words, tokens)
        }
        _ => Vec::new(),
    };

    let lane = div()
        .flex()
        .flex_row()
        .flex_wrap()
        .gap_x(px(6.))
        .gap_y(px(4.))
        .items_start()
        .when(voice.duet(), |this| this.justify_center())
        .when(!voice.duet() && !voice.lead(), |this| this.justify_end())
        .children(
            tokens
                .iter()
                .enumerate()
                .filter(|(_, (text, _))| !text.is_empty())
                .map(|(index, (text, ruby))| {
                    if text.chars().all(char::is_whitespace) {
                        return div().w(px(6.)).into_any_element();
                    }

                    let share = if !active {
                        0.0
                    } else if !karaoke || words.is_none() {
                        1.0
                    } else if let Some(&(start, end)) = windows.get(index) {
                        if position < start {
                            0.0
                        } else if position >= end || start >= end {
                            1.0
                        } else {
                            ((position - start).as_secs_f32()
                                / (end - start).as_secs_f32().max(0.001))
                            .clamp(0.0, 1.0)
                        }
                    } else {
                        1.0
                    };

                    let ruby_color = if !active {
                        sung.theme.muted_foreground
                    } else if share >= 1.0 {
                        sung.theme.foreground.opacity(0.85)
                    } else if share > 0.0 {
                        sung.theme.foreground
                    } else {
                        sung.theme.muted_foreground
                    };

                    let chars: Vec<char> = text.chars().collect();
                    let audible_count = chars.iter().filter(|c| !c.is_whitespace()).count();
                    let dur = if let Some(&(start, end)) = windows.get(index) {
                        end.saturating_sub(start)
                    } else {
                        std::time::Duration::ZERO
                    };
                    let is_long = dur >= std::time::Duration::from_millis(350);

                    if active
                        && audible_count > 1
                        && (sung.preset.is_word_rising() || sung.preset.has_wave_lift())
                    {
                        let n = audible_count as f32;
                        let w = 1.0 / n;
                        let s = share;
                        let lift_amp = if is_long { 3.2 } else { 2.4 };
                        let scale_amp = if is_long { 0.08 } else { 0.05 };
                        let is_rising = sung.preset.is_word_rising();
                        let has_wave = sung.preset.has_wave_lift();
                        let wave_radius = 1.8 * w;

                        let mut audible_idx = 0usize;
                        let kanji_children: Vec<gpui::AnyElement> = chars
                            .into_iter()
                            .map(|ch| {
                                if ch.is_whitespace() {
                                    return div().w(px(5.)).into_any_element();
                                }
                                let k = audible_idx;
                                audible_idx += 1;

                                let t_start = k as f32 / n;
                                let t_end = (k + 1) as f32 / n;
                                let c_k = (k as f32 + 0.5) / n;

                                let pop = if s > 0.0 && s < 1.0 {
                                    let d = (s - c_k).abs() / wave_radius;
                                    if d < 1.0 {
                                        (d * std::f32::consts::FRAC_PI_2).cos().powi(2)
                                    } else {
                                        0.0
                                    }
                                } else {
                                    0.0
                                };

                                let through = ((s - t_start) / w).clamp(0.0, 1.0);

                                let (y_offset, char_scale, char_opacity) = if is_rising {
                                    if s <= 0.0 {
                                        (3.5, 1.0, 0.50)
                                    } else if s >= 1.0 {
                                        (0.0, 1.0, 1.0)
                                    } else {
                                        let base_y = 3.5 * (1.0 - smoothstep(through));
                                        let y = base_y - lift_amp * pop;
                                        let scale = 1.0 + scale_amp * pop;
                                        let opacity = 0.50 + 0.50 * through;
                                        (y, scale, opacity)
                                    }
                                } else if has_wave {
                                    if s <= 0.0 {
                                        (0.0, 1.0, 0.50)
                                    } else if s >= 1.0 {
                                        (0.0, 1.0, 1.0)
                                    } else {
                                        let y = -lift_amp * pop;
                                        let scale = 1.0 + scale_amp * pop;
                                        let opacity = 0.50 + 0.50 * through;
                                        (y, scale, opacity)
                                    }
                                } else {
                                    (0.0, 1.0, if s > 0.0 { 1.0 } else { 0.50 })
                                };

                                let ch_str = SharedString::from(ch.to_string());

                                let char_div = if s <= t_start {
                                    div()
                                        .relative()
                                        .whitespace_nowrap()
                                        .line_height(relative(1.0))
                                        .when(y_offset.abs() > 0.001, |this| {
                                            this.layer_translate(gpui::point(px(0.), px(y_offset)))
                                        })
                                        .when(char_scale != 1.0, |this| {
                                            this.layer_scale(char_scale)
                                                .layer_scale_origin(gpui::point(0.5, 0.8))
                                        })
                                        .opacity(char_opacity)
                                        .child(ch_str)
                                } else if s >= t_end {
                                    div()
                                        .relative()
                                        .whitespace_nowrap()
                                        .line_height(relative(1.0))
                                        .when(y_offset.abs() > 0.001, |this| {
                                            this.layer_translate(gpui::point(px(0.), px(y_offset)))
                                        })
                                        .when(char_scale != 1.0, |this| {
                                            this.layer_scale(char_scale)
                                                .layer_scale_origin(gpui::point(0.5, 0.8))
                                        })
                                        .text_color(sung.karaoke_tint)
                                        .child(ch_str)
                                } else {
                                    let char_share = through;
                                    div()
                                        .relative()
                                        .whitespace_nowrap()
                                        .line_height(relative(1.0))
                                        .when(y_offset.abs() > 0.001, |this| {
                                            this.layer_translate(gpui::point(px(0.), px(y_offset)))
                                        })
                                        .when(char_scale != 1.0, |this| {
                                            this.layer_scale(char_scale)
                                                .layer_scale_origin(gpui::point(0.5, 0.8))
                                        })
                                        .child(div().opacity(0.50).child(ch_str.clone()))
                                        .when(sung.preset.has_glow() && effects(), |this| {
                                            let glow_opacity = if is_long { 0.90 } else { 0.65 };
                                            this.child(
                                                div()
                                                    .absolute()
                                                    .left_0()
                                                    .top_0()
                                                    .bottom_0()
                                                    .w(relative(char_share))
                                                    .overflow_hidden()
                                                    .text_color(
                                                        sung.karaoke_tint.opacity(glow_opacity),
                                                    )
                                                    .blur(px(4.0))
                                                    .child(
                                                        div()
                                                            .whitespace_nowrap()
                                                            .line_height(relative(1.0))
                                                            .child(ch_str.clone()),
                                                    ),
                                            )
                                        })
                                        .child(
                                            div()
                                                .absolute()
                                                .left_0()
                                                .top_0()
                                                .bottom_0()
                                                .w(relative(char_share))
                                                .overflow_hidden()
                                                .text_color(sung.karaoke_tint)
                                                .child(
                                                    div()
                                                        .whitespace_nowrap()
                                                        .line_height(relative(1.0))
                                                        .child(ch_str),
                                                ),
                                        )
                                };

                                char_div.into_any_element()
                            })
                            .collect();

                        let kanji = div()
                            .relative()
                            .whitespace_nowrap()
                            .line_height(relative(1.0))
                            .flex()
                            .flex_row()
                            .items_baseline()
                            .children(kanji_children);

                        return div()
                            .flex()
                            .flex_col()
                            .items_center()
                            .child(kanji)
                            .when(!ruby.is_empty(), |this| {
                                this.child(
                                    div()
                                        .mt(px(3.))
                                        .text_size(lane_size)
                                        .line_height(relative(1.0))
                                        .font_weight(FontWeight::NORMAL)
                                        .text_color(ruby_color)
                                        .child(SharedString::from(ruby.clone())),
                                )
                            })
                            .into_any_element();
                    }

                    let (y_offset, word_scale, word_opacity) =
                        if active && sung.preset.is_word_rising() {
                            let dur = if let Some(&(start, end)) = windows.get(index) {
                                end.saturating_sub(start)
                            } else {
                                std::time::Duration::ZERO
                            };
                            let is_long = dur >= std::time::Duration::from_millis(350);
                            if share <= 0.0 {
                                (5.0, 1.0, 0.50)
                            } else if share < 1.0 {
                                let through = share;
                                let word_rise = smoothstep(through / 0.85);
                                let letter_rise = smoothstep((through * 1.5).min(1.0));
                                let rise_target = word_rise + (letter_rise - word_rise) * 0.55;
                                let (lift, swell) = if is_long {
                                    let hold = smoothstep((dur.as_secs_f32() - 0.25) / 0.25);
                                    let swell_target = hold
                                        * smoothstep(through / 0.20)
                                        * smoothstep((1.0 - through) / 0.12);
                                    (swell_target * 4.0, 1.0 + swell_target * 0.10)
                                } else {
                                    (0.0, 1.0)
                                };
                                let y = 5.0 * (1.0 - rise_target) - lift;
                                (y, swell, 1.0)
                            } else {
                                (0.0, 1.0, 1.0)
                            }
                        } else if active && sung.preset.has_wave_lift() {
                            if share > 0.0 && share < 1.0 {
                                let lift_y = -4.0 * (share * std::f32::consts::PI).sin();
                                let bell_zoom = 1.0 + 0.08 * (share * std::f32::consts::PI).sin();
                                (lift_y, bell_zoom, 1.0)
                            } else {
                                (0.0, 1.0, if share > 0.0 { 1.0 } else { 0.50 })
                            }
                        } else {
                            (0.0, 1.0, if active && share <= 0.0 { 0.50 } else { 1.0 })
                        };

                    let kanji_text = SharedString::from(text.clone());
                    let kanji = div()
                        .relative()
                        .whitespace_nowrap()
                        .line_height(relative(1.0))
                        .child(kanji_text.clone())
                        .when(sung.preset.has_glow() && effects() && share > 0., |this| {
                            this.child(
                                div()
                                    .absolute()
                                    .left_0()
                                    .top_0()
                                    .bottom_0()
                                    .w(relative(share))
                                    .overflow_hidden()
                                    .text_color(sung.karaoke_tint.opacity(0.65))
                                    .blur(px(4.0))
                                    .child(
                                        div()
                                            .whitespace_nowrap()
                                            .line_height(relative(1.0))
                                            .child(kanji_text.clone()),
                                    ),
                            )
                        })
                        .when(share > 0., |this| {
                            this.child(
                                div()
                                    .absolute()
                                    .left_0()
                                    .top_0()
                                    .bottom_0()
                                    .w(relative(share))
                                    .overflow_hidden()
                                    .text_color(sung.karaoke_tint)
                                    .child(
                                        div()
                                            .whitespace_nowrap()
                                            .line_height(relative(1.0))
                                            .child(kanji_text),
                                    ),
                            )
                        });

                    div()
                        .flex()
                        .flex_col()
                        .items_center()
                        .when(y_offset.abs() > 0.001, |this| {
                            this.layer_translate(gpui::point(px(0.), px(y_offset)))
                        })
                        .when(word_scale != 1.0, |this| {
                            this.layer_scale(word_scale)
                                .layer_scale_origin(gpui::point(0.5, 0.5))
                        })
                        .when(word_opacity < 1.0 && share <= 0.0, |this| {
                            this.opacity(word_opacity)
                        })
                        .child(kanji)
                        .when(!ruby.is_empty(), |this| {
                            this.child(
                                div()
                                    .mt(px(3.))
                                    .text_size(lane_size)
                                    .line_height(relative(1.0))
                                    .font_weight(FontWeight::NORMAL)
                                    .text_color(ruby_color)
                                    .child(SharedString::from(ruby.clone())),
                            )
                        })
                        .into_any_element()
                }),
        );
    lifted(lane, sung)
}

/// Which source a sheet came from and, when it names them, who wrote the song.
fn credit_lines(source: &str, writers: &[String]) -> (SharedString, Option<SharedString>) {
    let from = match source == music::lyrics::LOCAL {
        true => t!("lyrics-source-local"),
        false => t!("lyrics-source", source = source),
    };
    let by = (!writers.is_empty()).then(|| {
        let writers = writers.join(", ");
        t!("lyrics-writers", writers = writers.as_str())
    });
    (from, by)
}

/// A fingerprint of a font name, so the sheet notices a change of font without keeping a copy.
fn font_key(font: &str) -> u64 {
    let mut hasher = DefaultHasher::new();
    font.hash(&mut hasher);
    hasher.finish()
}

fn romanized_lyrics_lane(text: String, size: Pixels, theme: &ui::Theme) -> Div {
    div()
        .text_size(size)
        .text_color(quiet(theme))
        .child(SharedString::from(text))
}

fn karaoke_window(
    line_start: std::time::Duration,
    words: &[music::LyricsWord],
    index: usize,
) -> (std::time::Duration, std::time::Duration) {
    let word = &words[index];
    let start = match index {
        0 => line_start.min(word.start),
        _ => word.start,
    };
    let sung = word.end.max(start);
    let end = match words.get(index + 1) {
        // a rest after a word ends its sweep there rather than dragging it along
        Some(next) => match sung > start {
            true => next.start.max(start).min(sung),
            false => next.start.max(start),
        },
        None => sung,
    };
    (start, end)
}

#[cfg(test)]
fn karaoke_fragments(line: &str, words: &[music::LyricsWord]) -> Vec<String> {
    karaoke_parts(line, words)
        .into_iter()
        .map(|(text, _)| text)
        .collect()
}

fn karaoke_parts(line: &str, words: &[music::LyricsWord]) -> Vec<(String, usize)> {
    let mut starts = Vec::with_capacity(words.len());
    let mut cursor = 0;
    for word in words {
        if word.text.is_empty() {
            return spaced_words(words);
        }
        let Some(remainder) = line.get(cursor..) else {
            return spaced_words(words);
        };
        let Some(relative) = remainder.find(&word.text) else {
            return spaced_words(words);
        };
        let start = cursor + relative;
        starts.push(start);
        cursor = start + word.text.len();
    }

    starts
        .iter()
        .enumerate()
        .flat_map(|(index, start)| {
            let start = match index {
                0 => 0,
                _ => *start,
            };
            let end = starts.get(index + 1).copied().unwrap_or(line.len());
            plain_lyrics_fragments(&line[start..end])
                .into_iter()
                .map(move |piece| (piece, index))
        })
        .collect()
}

fn spaced_words(words: &[music::LyricsWord]) -> Vec<(String, usize)> {
    words
        .iter()
        .enumerate()
        .flat_map(|(index, word)| {
            let mut text = word.text.clone();
            if words
                .get(index + 1)
                .is_some_and(|next| needs_space(&word.text, &next.text))
            {
                text.push(' ');
            }
            plain_lyrics_fragments(&text)
                .into_iter()
                .map(move |piece| (piece, index))
        })
        .collect()
}

fn needs_space(left: &str, right: &str) -> bool {
    let Some(last) = left.chars().next_back() else {
        return false;
    };
    let Some(first) = right.chars().next() else {
        return false;
    };
    if last.is_whitespace() || first.is_whitespace() {
        return false;
    }
    if wide(last) || wide(first) {
        return false;
    }
    !matches!(last, '(' | '[' | '{' | '\'' | '’' | '-' | '—')
        && !matches!(
            first,
            ')' | ']' | '}' | ',' | '.' | '!' | '?' | ';' | ':' | '%' | '\'' | '’' | '-' | '—'
        )
}

/// How far along a transition started at this moment is, asking for frames while
/// it runs.
fn ramp(at: std::time::Instant, window: &mut Window) -> f32 {
    let span = Motion::Base.span().as_secs_f32().max(f32::EPSILON);
    let progress = (at.elapsed().as_secs_f32() / span).clamp(0., 1.);
    if progress < 1. {
        window.request_animation_frame();
    }
    ease_out_expo(progress)
}

/// Scales one line of text without touching the space between it and the next.
fn lifted(row: Div, sung: &Sung) -> Div {
    match sung.lift == 1. {
        true => row,
        false => row.layer_scale(sung.lift).layer_scale_origin(sung.from),
    }
}

/// How much a window grows fullscreen lyrics past `LYRICS_FRAME`. The tighter of its width and
/// height decides, and a window no larger than the frame, stacked layouts included, keeps 1.
fn lyrics_frame_scale(viewport: Size<Pixels>) -> f32 {
    (viewport.width / LYRICS_FRAME.width)
        .min(viewport.height / LYRICS_FRAME.height)
        .clamp(1., LYRICS_FRAME_MOST)
}

fn active_verse_size(verse: Pixels) -> Pixels {
    verse + ACTIVE_VERSE_GROWTH
}

fn lyrics_parts(line: &str, words: Option<&[music::LyricsWord]>) -> Vec<(String, usize)> {
    match words {
        Some(words) if !words.is_empty() => karaoke_parts(line, words),
        _ => plain_lyrics_fragments(line)
            .into_iter()
            .enumerate()
            .map(|(index, piece)| (piece, index))
            .collect(),
    }
}

fn plain_lyrics_fragments(line: &str) -> Vec<String> {
    let mut fragments = Vec::new();
    let mut start = 0;
    let mut spacing = false;
    let mut before = None;
    let mut previous = None;
    for (index, letter) in line.char_indices() {
        if letter.is_whitespace() {
            spacing = true;
        } else if spacing
            || previous.is_some_and(|previous| {
                parts(previous, letter) || hyphen_break(before, previous, letter)
            })
        {
            fragments.push(line[start..index].to_owned());
            start = index;
            spacing = false;
        }
        before = previous;
        previous = Some(letter);
    }
    if start < line.len() {
        fragments.push(line[start..].to_owned());
    }
    fragments
}

// everything a line needs to lay out and light up, measured once per width
#[derive(Clone)]
struct Wrapped {
    fragments: Vec<SharedString>,
    spoken: Vec<usize>,
    rows: Vec<Range<usize>>,
    widths: Vec<Pixels>,
    spans: Vec<(Pixels, Pixels)>,
    evenly: Vec<bool>,
    text: Vec<SharedString>,
    /// Whether the line reads right to left, which sets the side its karaoke fill starts from.
    rtl: bool,
}

fn lyrics_wrap_rows(
    parts: &[(String, usize)],
    font_size: Pixels,
    width: Pixels,
    window: &mut Window,
) -> Option<Wrapped> {
    if width <= px(0.) {
        return None;
    }

    let mut style = window.text_style();
    style.font_weight = FontWeight::SEMIBOLD;
    let fragments = parts
        .iter()
        .map(|(text, _)| SharedString::from(text.clone()))
        .collect::<Vec<_>>();
    let spoken = parts.iter().map(|(_, word)| *word).collect::<Vec<_>>();
    // one shaped line per verse rather than one per fragment: a line of wide
    // characters is a shaping call each otherwise, and the widths that come back
    // this way also carry the kerning across a boundary
    let whole = SharedString::from(
        parts
            .iter()
            .map(|(text, _)| text.as_str())
            .collect::<String>(),
    );
    let rtl = right_to_left(&whole);
    let widths = match has_right_to_left(&whole) {
        // right-to-left text sits left of what follows it, so positions along the shaped line no
        // longer measure a fragment: each is shaped on its own instead
        true => parts
            .iter()
            .map(|(text, _)| {
                let run = style.to_run(text.len());
                window
                    .text_system()
                    .shape_line(SharedString::from(text.clone()), font_size, &[run], None)
                    .width
            })
            .collect::<Vec<_>>(),
        false => {
            let run = style.to_run(whole.len());
            let shaped = window
                .text_system()
                .shape_line(whole, font_size, &[run], None);
            let glyphs = shaped
                .runs
                .iter()
                .flat_map(|run| &run.glyphs)
                .map(|glyph| (glyph.index, glyph.position.x))
                .collect::<Vec<_>>();
            let x = |index: usize| glyph_start(&glyphs, index, shaped.len, shaped.width);
            let mut widths = Vec::with_capacity(parts.len());
            let mut at = 0;
            let mut left = x(0);
            for (text, _) in parts {
                at += text.len();
                let right = x(at);
                widths.push(right - left);
                left = right;
            }
            widths
        }
    };
    let breaks = fragments
        .iter()
        .enumerate()
        .map(|(index, fragment)| match index.checked_sub(1) {
            Some(previous) => {
                separable(&fragments[previous], fragment)
                    || hyphen_joins(&fragments[previous], fragment)
            }
            None => true,
        })
        .collect::<Vec<_>>();
    let rows = wrap_fragment_widths(&widths, &breaks, width);
    let text = rows
        .iter()
        .map(|row| {
            SharedString::from(parts[row.clone()].iter().fold(
                String::new(),
                |mut whole, (piece, _)| {
                    whole.push_str(piece);
                    whole
                },
            ))
        })
        .collect::<Vec<_>>();

    Some(Wrapped {
        rtl,
        spans: word_spans(&spoken, &widths),
        evenly: evenly_filled(&fragments, &spoken),
        fragments,
        spoken,
        rows,
        widths,
        text,
    })
}

/// A line of the credit that opens `url` when clicked.
fn credit_link(id: &'static str, text: SharedString, url: SharedString) -> AnyElement {
    div()
        .id(id)
        .role(Role::Link)
        .aria_label(text.clone())
        .self_start()
        .cursor_pointer()
        .hover(|style| style.underline())
        .on_click(move |_, _, cx| cx.open_url(&url))
        .child(text)
        .into_any_element()
}

/// Where the glyph that draws the letter at byte `index` of a left-to-right line starts, given
/// each glyph's first byte and left edge in order. A letter drawn inside another's glyph, like the
/// "l" of an "fl" ligature, starts where that glyph does, so the ligature stays one cell. A
/// cluster drawn as several glyphs that share its first byte starts at the first of them.
fn glyph_start(glyphs: &[(usize, Pixels)], index: usize, len: usize, width: Pixels) -> Pixels {
    if index >= len {
        return width;
    }
    let cluster = match glyphs.partition_point(|&(start, _)| start <= index) {
        0 => return glyphs.first().map_or(px(0.), |&(_, x)| x),
        after => glyphs[after - 1].0,
    };
    glyphs[glyphs.partition_point(|&(start, _)| start < cluster)].1
}

// a fragment's own slice of the word it belongs to
fn word_spans(spoken: &[usize], widths: &[Pixels]) -> Vec<(Pixels, Pixels)> {
    let words = spoken.iter().copied().max().map_or(0, |last| last + 1);
    let mut wholes = vec![px(0.); words];
    for (index, word) in spoken.iter().enumerate() {
        wholes[*word] += widths.get(index).copied().unwrap_or(px(0.));
    }
    let mut befores = vec![px(0.); words];
    spoken
        .iter()
        .enumerate()
        .map(|(index, word)| {
            let before = befores[*word];
            befores[*word] += widths.get(index).copied().unwrap_or(px(0.));
            (before, wholes[*word])
        })
        .collect()
}

fn evenly_filled(fragments: &[SharedString], spoken: &[usize]) -> Vec<bool> {
    let words = spoken.iter().copied().max().map_or(0, |last| last + 1);
    let mut pieces = vec![0usize; words];
    let mut broad = vec![false; words];
    for (index, word) in spoken.iter().enumerate() {
        pieces[*word] += 1;
        broad[*word] |= fragments[index].chars().any(wide);
    }
    pieces
        .into_iter()
        .zip(broad)
        .map(|(pieces, broad)| pieces > 1 || broad)
        .collect()
}

fn separable(left: &str, right: &str) -> bool {
    // spacing ends a row
    if right.starts_with(char::is_whitespace) {
        return false;
    }
    if left.ends_with(char::is_whitespace) {
        return true;
    }

    match (left.chars().next_back(), right.chars().next()) {
        (Some(left), Some(right)) => parts(left, right),
        _ => false,
    }
}

/// Whether a row may end between two fragments because `left` ends in a hyphen joining it to
/// `right`. Letter rise keeps such syllables together, so only wrapping asks this.
fn hyphen_joins(left: &str, right: &str) -> bool {
    let mut ending = left.chars().rev();
    match (ending.next(), right.chars().next()) {
        (Some(hyphen), Some(after)) => hyphen_break(ending.next(), hyphen, after),
        _ => false,
    }
}

/// Whether a row may end after `hyphen` when it joins two words, as in `La-la-la` or
/// `twenty-one`. A leading dash or one before a digit stays with what follows.
fn hyphen_break(before: Option<char>, hyphen: char, after: char) -> bool {
    matches!(hyphen, '-' | '\u{2010}')
        && before.is_some_and(char::is_alphanumeric)
        && after.is_alphabetic()
}

fn wide(letter: char) -> bool {
    matches!(letter,
        '\u{2E80}'..='\u{303E}'
        | '\u{3041}'..='\u{33FF}'
        | '\u{3400}'..='\u{4DBF}'
        | '\u{4E00}'..='\u{9FFF}'
        | '\u{A000}'..='\u{A4CF}'
        | '\u{AC00}'..='\u{D7AF}'
        | '\u{F900}'..='\u{FAFF}'
        | '\u{FF00}'..='\u{FF60}'
    )
}

fn parts(left: char, right: char) -> bool {
    if !wide(left) || !wide(right) {
        return false;
    }

    !matches!(
        right,
        '、' | '。'
            | '，'
            | '．'
            | '！'
            | '？'
            | '：'
            | '；'
            | '」'
            | '』'
            | '）'
            | '】'
            | '〉'
            | '》'
            | '〕'
            | '・'
            | 'ー'
            | '…'
            | '々'
            | 'ゝ'
            | 'ゞ'
            | 'っ'
            | 'ッ'
    ) && !matches!(left, '「' | '『' | '（' | '【' | '〈' | '《' | '〔')
}

fn wrap_fragment_widths(widths: &[Pixels], breaks: &[bool], width: Pixels) -> Vec<Range<usize>> {
    let mut rows = Vec::new();
    let mut start = 0;
    let mut used = px(0.);

    for (index, fragment) in widths.iter().copied().enumerate() {
        if index > start
            && used + fragment > width
            && let Some(split) = (start + 1..=index)
                .rev()
                .find(|at| breaks.get(*at).copied().unwrap_or(true))
        {
            rows.push(start..split);
            used = widths[split..index].iter().copied().sum();
            start = split;
        }
        used += fragment;
    }
    if start < widths.len() {
        rows.push(start..widths.len());
    }
    rows
}

fn anchored_lyrics_offset(view: Pixels, item: Pixels, height: Pixels, reach: Pixels) -> Pixels {
    let delta = view - item + height * PIN;
    delta.clamp(-reach, px(0.))
}

fn swept(
    start: std::time::Duration,
    end: std::time::Duration,
    position: std::time::Duration,
    tail: bool,
) -> f32 {
    let span = end.saturating_sub(start);
    let travel = match tail {
        true => span.max(SWEEP_LEAST),
        false => span.mul_f32(SWEEP_STRETCH).max(SWEEP_LEAST),
    };
    let eased = ease_out_cubic(progress_between(start, start + travel, position));
    match eased >= SWEPT {
        true => 1.,
        false => eased,
    }
}

pub(super) fn progress_between(
    start: std::time::Duration,
    end: std::time::Duration,
    position: std::time::Duration,
) -> f32 {
    if position < start {
        return 0.;
    }
    if position >= end {
        return 1.;
    }
    let span = (end - start).as_secs_f32();
    ((position - start).as_secs_f32() / span).clamp(0., 1.)
}

fn instrumental_gap_before(lines: &[music::LyricsLine], index: usize) -> std::time::Duration {
    let start = lines[index].start;
    match index {
        0 => start,
        _ => {
            let previous = &lines[index - 1];
            start.saturating_sub(previous.sung_end().unwrap_or(previous.start))
        }
    }
}

fn active_instrumental(
    lines: &[music::LyricsLine],
    position: std::time::Duration,
) -> Option<usize> {
    let next_line = lines.iter().position(|line| line.start > position)?;
    let gap = instrumental_gap_before(lines, next_line);
    let start = lines[next_line].start.saturating_sub(gap);
    (gap >= INSTRUMENTAL_BREAK && position >= start).then_some(next_line)
}

fn lyric_row_count(lines: &[music::LyricsLine]) -> usize {
    lines.len()
        + (0..lines.len())
            .filter(|index| instrumental_gap_before(lines, *index) >= INSTRUMENTAL_BREAK)
            .count()
}

fn line_row(lines: &[music::LyricsLine], index: usize) -> usize {
    index
        + (0..=index)
            .filter(|line| instrumental_gap_before(lines, *line) >= INSTRUMENTAL_BREAK)
            .count()
}

fn active_lyrics_row(lines: &[music::LyricsLine], position: std::time::Duration) -> Option<usize> {
    if let Some(index) = sung_line(lines, position) {
        return Some(line_row(lines, index));
    }
    let index = active_instrumental(lines, position)?;
    line_row(lines, index).checked_sub(1)
}

fn code_lyric_row_count(lines: &[music::LyricsLine]) -> usize {
    1 + lines.len()
        + (1..lines.len())
            .filter(|index| instrumental_gap_before(lines, *index) >= INSTRUMENTAL_BREAK)
            .count()
}

fn code_line_row(lines: &[music::LyricsLine], index: usize) -> usize {
    1 + index
        + (1..=index)
            .filter(|line| instrumental_gap_before(lines, *line) >= INSTRUMENTAL_BREAK)
            .count()
}

fn code_active_lyrics_row(
    lines: &[music::LyricsLine],
    position: std::time::Duration,
) -> Option<usize> {
    if let Some(index) = sung_line(lines, position) {
        return Some(code_line_row(lines, index));
    }
    if lines.first().is_some_and(|first| position < first.start) {
        return Some(0);
    }
    let index = active_instrumental(lines, position)?;
    code_line_row(lines, index).checked_sub(1)
}

fn sung_line(lines: &[music::LyricsLine], position: std::time::Duration) -> Option<usize> {
    match active_instrumental(lines, position) {
        Some(_) => None,
        None => music::lyrics::active(lines, position),
    }
}

fn lanes_room(
    lanes: &[music::LyricsLane],
    scripts: Option<RomanizationScripts>,
    size: Pixels,
    leading: Pixels,
    width: Pixels,
    window: &mut Window,
) -> Pixels {
    let rows = lanes
        .iter()
        .map(|lane| {
            let spoken = wrapped_rows(&lane.text, size, width, window);
            let romanized = selected_romanization(&lane.romanized, scripts)
                .map_or(0, |text| wrapped_rows(&text, size, width, window));
            spoken + romanized
        })
        .sum::<usize>();

    // a lane inherits the line height of the verse, not its own text size
    let gaps = window.rem_size() * LANE_GAP_REM * lanes.len().saturating_sub(1) as f32;

    leading * (rows as f32 + LANE_SLACK) + gaps
}

fn wrapped_rows(text: &str, size: Pixels, width: Pixels, window: &mut Window) -> usize {
    let parts = lyrics_parts(text, None);
    lyrics_wrap_rows(&parts, size, width, window).map_or(1, |wrapped| wrapped.rows.len().max(1))
}

/// Draws a sheet row `shift` away from where layout put it. A moved row goes in a wrapper, so the
/// sheet's scroll handle keeps measuring where the row rests, which the haze and the follow read.
/// A row at rest goes in bare, since it lays out the same, unless `margined` says it carries an
/// outer margin the wrapper's bounds have to keep.
fn adrift(
    row: impl Styled + IntoElement,
    shift: Pixels,
    margined: bool,
    window: &Window,
) -> gpui::AnyElement {
    if shift == px(0.) && !margined {
        return row.into_any_element();
    }
    let grid = snapped(shift, window);

    div()
        .w_full()
        .flex()
        .flex_col()
        .items_start()
        .child(
            row.top(grid)
                .layer_translate(gpui::point(px(0.), shift - grid)),
        )
        .into_any_element()
}

struct Place {
    top: Pixels,
    height: Pixels,
    travel: f32,
    along: f32,
}

// shift is drawn, not laid out
fn viewport_place(
    scroll: &ScrollHandle,
    row: usize,
    view: Bounds<Pixels>,
    shift: Pixels,
) -> Option<Place> {
    let height = view.size.height;
    let item = scroll.bounds_for_item(row)?;
    if height <= px(0.) {
        return None;
    }
    let top = item.origin.y - view.origin.y + scroll.offset().y + shift;
    let travel = top - height * PIN;
    let reach = height
        * match travel >= px(0.) {
            true => 1. - PIN,
            false => PIN,
        };
    Some(Place {
        top,
        height: item.size.height,
        travel: (travel / reach.max(px(1.))).clamp(-1., 1.),
        along: (top / height).clamp(0., 1.),
    })
}

fn viewport_haze(
    scroll: &ScrollHandle,
    row: usize,
    view: Bounds<Pixels>,
    margin: Pixels,
    drift: Pixels,
) -> f32 {
    // A row not laid out yet is hazed in full, so it comes in hazed rather than sharp for a
    // frame before its haze lands.
    let Some(place) = viewport_place(scroll, row, view, drift) else {
        return 1.;
    };
    // `view` may stop above a translucent bar, and the rows under it still show through
    if place.top + place.height + margin < px(0.)
        || place.top - margin > scroll.bounds().size.height
    {
        return 0.;
    }
    place.travel.abs().powf(HAZE)
}

#[derive(Clone, Copy, Default)]
struct Drag {
    step: Pixels,
    beat: f32,
    downward: bool,
    most: Pixels,
}

fn lag_spring(along: f32) -> SpringConfig {
    let frequency = 1. - LAG_STAGGER * along.clamp(0., 1.);
    let spring = Springs::LYRICS_ROW;
    SpringConfig::new(
        spring.stiffness * frequency * frequency,
        spring.damping * frequency,
        spring.mass,
    )
}

// incoming rows last
fn viewport_along(scroll: &ScrollHandle, row: usize, view: Bounds<Pixels>, downward: bool) -> f32 {
    let Some(place) = viewport_place(scroll, row, view, px(0.)) else {
        return 0.;
    };
    match downward {
        true => place.along,
        false => 1. - place.along,
    }
}

/// A row's blur rounded to the nearest `HAZE_STEP`.
pub(super) fn stepped(blur: Pixels) -> Pixels {
    HAZE_STEP * (blur / HAZE_STEP).round()
}

fn line_has_passed(line: &music::LyricsLine, position: std::time::Duration) -> bool {
    line.sung_end().is_some_and(|end| position >= end)
}

fn primary_karaoke_visible(
    line: &music::LyricsLine,
    line_active: bool,
    position: std::time::Duration,
) -> bool {
    line_active
        || (position >= line.start
            && line
                .sung_end()
                .is_some_and(|end| position < end + Motion::Control.span()))
}

fn primary_karaoke_fade(
    line: &music::LyricsLine,
    line_active: bool,
    position: std::time::Duration,
) -> f32 {
    if line_active {
        return 0.;
    }
    line.sung_end().map_or(0., |end| {
        progress_between(end, end + Motion::Control.span(), position)
    })
}

fn background_line_singing(
    line: &music::LyricsLine,
    line_active: bool,
    position: std::time::Duration,
) -> bool {
    !line_active && position >= line.start && line.sung_end().is_some_and(|end| position < end)
}

fn wordless(key: &'static str, icon: &'static str) -> gpui::AnyElement {
    Vacancy::new(i18n::lookup(key, None))
        .spoken(key)
        .icon(icon)
        .flex_1()
        .into_any_element()
}

/// Whether a line by `voice` sits against the right edge. The lead voice starts on the side its
/// script starts from, and a counter voice answers from the other.
fn hugs_end(voice: Voice, mirrored: bool) -> bool {
    voice.lead() == mirrored
}

/// Whether most lines of `lyrics` read right to left, as Arabic or Hebrew do, so the lyrics sit
/// against the right edge. Lines without a letter that has a direction do not count.
fn reads_right_to_left(lyrics: &music::Lyrics) -> bool {
    let lean = |text: &str| match unicode_bidi::get_base_direction(text) {
        Direction::Rtl => 1,
        Direction::Ltr => -1,
        Direction::Mixed => 0,
    };
    let leaning: i32 = match lyrics {
        music::Lyrics::Plain { text, .. } => text.lines().map(lean).sum(),
        music::Lyrics::Synced { lines } => lines.iter().map(|line| lean(&line.text)).sum(),
    };
    leaning > 0
}

/// Whether `text` starts right to left, going by its first letter that has a direction.
fn right_to_left(text: &str) -> bool {
    unicode_bidi::get_base_direction(text) == Direction::Rtl
}

/// Whether any letter of `text` reads right to left.
fn has_right_to_left(text: &str) -> bool {
    text.chars().any(|letter| {
        matches!(
            unicode_bidi::bidi_class(letter),
            BidiClass::R | BidiClass::AL
        )
    })
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use music::{LyricsLane, LyricsLine, LyricsWord};
    use ui::Springs;

    use super::{
        QueuePosition, Sections, Slot, active_lyrics_row, anchored_lyrics_offset,
        background_line_singing, karaoke_fragments, karaoke_window, lag_spring, line_has_passed,
        line_row, lyric_row_count, plain_lyrics_fragments, primary_karaoke_fade,
        primary_karaoke_visible, secondary_karaoke_visible, wrap_fragment_widths,
    };
    use gpui::px;
    use ui::Motion;

    fn slots(sections: Sections) -> Vec<Slot> {
        (0..sections.len())
            .filter_map(|i| sections.slot(i))
            .collect()
    }

    #[test]
    fn lays_out_every_section() {
        let sections = Sections::new(
            2,
            true,
            [
                state::QueueKind::Context,
                state::QueueKind::Queued,
                state::QueueKind::Context,
                state::QueueKind::Suggested,
            ],
        );

        assert_eq!(sections.current_index(), Some(4));
        assert_eq!(
            slots(sections),
            [
                Slot::Header("queue-history"),
                Slot::Track(QueuePosition::Past(0)),
                Slot::Track(QueuePosition::Past(1)),
                Slot::Header("queue-now-playing"),
                Slot::Track(QueuePosition::Current),
                Slot::Header("queue-up-next"),
                Slot::Track(QueuePosition::Upcoming(0)),
                Slot::Header("queue-next-in-queue"),
                Slot::Track(QueuePosition::Upcoming(1)),
                Slot::Header("queue-up-next"),
                Slot::Track(QueuePosition::Upcoming(2)),
                Slot::Header("queue-similar"),
                Slot::Track(QueuePosition::Upcoming(3)),
            ]
        );
    }

    #[test]
    fn suggests_similar_tracks_without_anything_up_next() {
        let sections = Sections::new(0, true, [state::QueueKind::Suggested]);

        assert_eq!(
            slots(sections),
            [
                Slot::Header("queue-now-playing"),
                Slot::Track(QueuePosition::Current),
                Slot::Header("queue-similar"),
                Slot::Track(QueuePosition::Upcoming(0)),
            ]
        );
    }

    #[test]
    fn drops_headers_for_empty_sections() {
        let sections = Sections::new(0, true, [state::QueueKind::Context]);

        assert_eq!(sections.current_index(), Some(1));
        assert_eq!(
            slots(sections),
            [
                Slot::Header("queue-now-playing"),
                Slot::Track(QueuePosition::Current),
                Slot::Header("queue-up-next"),
                Slot::Track(QueuePosition::Upcoming(0)),
            ]
        );
    }

    #[test]
    fn lays_out_history_without_a_current_track() {
        let sections = Sections::new(1, false, []);

        assert_eq!(sections.current_index(), None);
        assert_eq!(
            slots(sections),
            [
                Slot::Header("queue-history"),
                Slot::Track(QueuePosition::Past(0))
            ]
        );
    }

    #[test]
    fn an_empty_queue_has_no_rows() {
        let sections = Sections::new(0, false, []);

        assert_eq!(sections.len(), 0);
        assert_eq!(sections.current_index(), None);
    }

    #[test]
    fn a_long_instrumental_pause_gets_its_own_lyrics_row() {
        let lines = [
            LyricsLine {
                start: Duration::from_secs(2),
                end: Some(Duration::from_secs(5)),
                text: "first".to_owned(),
                ..Default::default()
            },
            LyricsLine {
                start: Duration::from_secs(12),
                end: Some(Duration::from_secs(15)),
                text: "second".to_owned(),
                ..Default::default()
            },
        ];

        assert_eq!(lyric_row_count(&lines), 3);
        assert_eq!(line_row(&lines, 0), 0);
        assert_eq!(line_row(&lines, 1), 2);
        assert_eq!(active_lyrics_row(&lines, Duration::from_secs(8)), Some(1));
        assert_eq!(active_lyrics_row(&lines, Duration::from_secs(13)), Some(2));
    }

    #[test]
    fn word_timing_exposes_a_pause_hidden_by_the_line_end() {
        let lines = [
            LyricsLine {
                start: Duration::from_secs(2),
                end: Some(Duration::from_secs(12)),
                text: "first".to_owned(),
                words: Some(vec![LyricsWord {
                    start: Duration::from_secs(2),
                    end: Duration::from_secs(5),
                    text: "first".to_owned(),
                }]),
                ..Default::default()
            },
            LyricsLine {
                start: Duration::from_secs(12),
                end: Some(Duration::from_secs(15)),
                text: "second".to_owned(),
                ..Default::default()
            },
        ];

        assert_eq!(lyric_row_count(&lines), 3);
        assert_eq!(active_lyrics_row(&lines, Duration::from_secs(8)), Some(1));
        assert!(line_has_passed(&lines[0], Duration::from_secs(8)));
    }

    #[test]
    fn lyrics_follow_uses_unscrolled_item_bounds() {
        let offset = anchored_lyrics_offset(px(0.), px(200.), px(100.), px(500.));

        assert_eq!(offset, px(-170.));
    }

    #[test]
    fn lyrics_follow_preserves_a_subpixel_target() {
        let offset = anchored_lyrics_offset(px(0.25), px(200.125), px(100.5), px(500.));

        assert!((offset.as_f32() - -169.725).abs() < 0.001);
    }

    #[test]
    fn karaoke_uses_spacing_from_the_complete_line() {
        let text = "I said oooh I'm drowning in the night";
        let words = ["I", "said", "oooh", "I'm", "drowning", "in", "the", "night"]
            .into_iter()
            .enumerate()
            .map(|(index, text)| LyricsWord {
                start: Duration::from_millis(index as u64 * 100),
                end: Duration::from_millis(index as u64 * 100 + 100),
                text: text.to_owned(),
            })
            .collect::<Vec<_>>();

        let fragments = karaoke_fragments(text, &words);

        assert_eq!(fragments.concat(), text);
        assert_eq!(
            fragments,
            [
                "I ",
                "said ",
                "oooh ",
                "I'm ",
                "drowning ",
                "in ",
                "the ",
                "night"
            ]
        );
    }

    #[test]
    fn plain_lyrics_keep_spacing_in_breakable_fragments() {
        let fragments = plain_lyrics_fragments("Ладони полны слёзок, но время");

        assert_eq!(fragments.concat(), "Ладони полны слёзок, но время");
        assert_eq!(fragments, ["Ладони ", "полны ", "слёзок, ", "но ", "время"]);
    }

    #[test]
    fn lyrics_wrap_at_the_active_size_plan() {
        let rows = wrap_fragment_widths(&[px(40.), px(35.), px(30.), px(20.)], &[true; 4], px(80.));

        assert_eq!(rows, [0..2, 2..4]);
    }

    #[test]
    fn lyrics_keep_an_oversized_fragment_on_its_own_row() {
        let rows = wrap_fragment_widths(&[px(120.), px(30.), px(30.)], &[true; 3], px(80.));

        assert_eq!(rows, [0..1, 1..3]);
    }

    #[test]
    fn lyrics_row_springs_stagger_without_changing_their_damping_ratio() {
        let (first_frequency, first_ratio) = lag_spring(0.).canonical();
        let (last_frequency, last_ratio) = lag_spring(1.).canonical();

        assert!(first_frequency > last_frequency);
        assert!((first_ratio - last_ratio).abs() < f32::EPSILON);
        assert!(
            first_ratio < 1.,
            "the lyrics settle should have a subtle overshoot"
        );
    }

    #[test]
    fn lyrics_keep_their_tuned_spring_presets() {
        assert_eq!(Springs::LYRICS_SCROLL.stiffness, 170.);
        assert_eq!(Springs::LYRICS_SCROLL.damping, 23.);
        assert_eq!(Springs::LYRICS_SCROLL.mass, 1.);
        assert_eq!(Springs::LYRICS_ROW.stiffness, 210.);
        assert_eq!(Springs::LYRICS_ROW.damping, 22.);
        assert_eq!(Springs::LYRICS_ROW.mass, 1.);
    }

    #[test]
    fn a_late_first_word_uses_the_whole_lead_in() {
        let words = vec![
            LyricsWord {
                start: Duration::from_millis(1500),
                end: Duration::from_millis(1900),
                text: "first".to_owned(),
            },
            LyricsWord {
                start: Duration::from_millis(2000),
                end: Duration::from_millis(2400),
                text: "second".to_owned(),
            },
        ];

        assert_eq!(
            karaoke_window(Duration::from_millis(1000), &words, 0),
            (Duration::from_millis(1000), Duration::from_millis(1900))
        );
    }

    #[test]
    fn a_finished_background_lane_stays_sung_until_its_line_departs() {
        let lane = LyricsLane {
            start: Duration::from_secs(2),
            end: Some(Duration::from_secs(3)),
            text: "(E)".to_owned(),
            words: Some(vec![LyricsWord {
                start: Duration::from_secs(2),
                end: Duration::from_secs(3),
                text: "(E)".to_owned(),
            }]),
            ..Default::default()
        };

        assert!(!secondary_karaoke_visible(
            &lane,
            true,
            Duration::from_millis(1999)
        ));
        assert!(secondary_karaoke_visible(
            &lane,
            true,
            Duration::from_secs(2)
        ));
        assert!(secondary_karaoke_visible(
            &lane,
            true,
            Duration::from_secs(4)
        ));
        assert!(!secondary_karaoke_visible(
            &lane,
            false,
            Duration::from_secs(4)
        ));
    }

    #[test]
    fn an_overlapped_primary_line_keeps_singing_in_the_background() {
        let line = LyricsLine {
            start: Duration::from_secs(2),
            end: Some(Duration::from_secs(8)),
            text: "Wake me up inside".to_owned(),
            words: Some(vec![LyricsWord {
                start: Duration::from_secs(2),
                end: Duration::from_secs(8),
                text: "Wake me up inside".to_owned(),
            }]),
            ..Default::default()
        };

        assert!(!primary_karaoke_visible(
            &line,
            false,
            Duration::from_millis(1999)
        ));
        assert!(primary_karaoke_visible(
            &line,
            false,
            Duration::from_secs(5)
        ));
        assert!(primary_karaoke_visible(
            &line,
            false,
            Duration::from_secs(8)
        ));
        assert!(!primary_karaoke_visible(
            &line,
            false,
            Duration::from_secs(8) + Motion::Base.span()
        ));
    }

    #[test]
    fn the_active_primary_line_keeps_its_completed_sweep_until_departure() {
        let line = LyricsLine {
            start: Duration::from_secs(2),
            end: Some(Duration::from_secs(5)),
            text: "line".to_owned(),
            words: Some(vec![LyricsWord {
                start: Duration::from_secs(2),
                end: Duration::from_secs(5),
                text: "line".to_owned(),
            }]),
            ..Default::default()
        };

        assert!(primary_karaoke_visible(&line, true, Duration::from_secs(8)));
    }

    #[test]
    fn a_finished_background_line_fades_from_white_to_gray() {
        let line = LyricsLine {
            start: Duration::from_secs(2),
            end: Some(Duration::from_secs(8)),
            text: "Wake me up inside".to_owned(),
            words: Some(vec![LyricsWord {
                start: Duration::from_secs(2),
                end: Duration::from_secs(8),
                text: "Wake me up inside".to_owned(),
            }]),
            ..Default::default()
        };
        let fade = Motion::Control.span();

        assert_eq!(
            primary_karaoke_fade(&line, false, Duration::from_millis(7999)),
            0.
        );
        assert_eq!(
            primary_karaoke_fade(&line, false, Duration::from_secs(8) + fade / 2),
            0.5
        );
        assert_eq!(
            primary_karaoke_fade(&line, false, Duration::from_secs(8) + fade),
            1.
        );
        assert_eq!(
            primary_karaoke_fade(&line, true, Duration::from_secs(8) + fade),
            0.
        );
    }

    #[test]
    fn only_a_currently_singing_background_line_gets_the_reduced_blur() {
        let line = LyricsLine {
            start: Duration::from_secs(2),
            end: Some(Duration::from_secs(8)),
            text: "Wake me up inside".to_owned(),
            words: Some(vec![LyricsWord {
                start: Duration::from_secs(2),
                end: Duration::from_secs(8),
                text: "Wake me up inside".to_owned(),
            }]),
            ..Default::default()
        };

        assert!(!background_line_singing(
            &line,
            false,
            Duration::from_millis(1999)
        ));
        assert!(background_line_singing(
            &line,
            false,
            Duration::from_secs(5)
        ));
        assert!(!background_line_singing(
            &line,
            false,
            Duration::from_secs(8)
        ));
        assert!(!background_line_singing(
            &line,
            true,
            Duration::from_secs(5)
        ));
    }

    #[test]
    fn a_finished_line_stays_past_during_a_gap() {
        let line = LyricsLine {
            start: Duration::from_secs(2),
            end: Some(Duration::from_secs(5)),
            text: "line".to_owned(),
            ..Default::default()
        };

        assert!(line_has_passed(&line, Duration::from_secs(8)));
    }

    #[test]
    fn a_shift_click_walks_from_the_anchor_both_ways() {
        let order: Vec<String> = ["a", "b", "c", "d"]
            .into_iter()
            .map(str::to_owned)
            .collect();
        let mut picked = super::Picked::default();

        picked.pick("b", &order, false, false);
        picked.pick("d", &order, true, false);
        assert_eq!(
            order
                .iter()
                .map(String::as_str)
                .filter(|uid| picked.holds(uid))
                .collect::<Vec<_>>(),
            ["b", "c", "d"]
        );

        picked.pick("a", &order, true, false);
        assert_eq!(
            order
                .iter()
                .map(String::as_str)
                .filter(|uid| picked.holds(uid))
                .collect::<Vec<_>>(),
            ["a", "b"]
        );
    }

    #[test]
    fn a_secondary_click_toggles_one_row() {
        let order: Vec<String> = ["a", "b", "c"].into_iter().map(str::to_owned).collect();
        let mut picked = super::Picked::default();

        picked.pick("a", &order, false, false);
        picked.pick("c", &order, false, true);
        assert_eq!(
            order
                .iter()
                .map(String::as_str)
                .filter(|uid| picked.holds(uid))
                .collect::<Vec<_>>(),
            ["a", "c"]
        );

        picked.pick("a", &order, false, true);
        assert_eq!(
            order
                .iter()
                .map(String::as_str)
                .filter(|uid| picked.holds(uid))
                .collect::<Vec<_>>(),
            ["c"]
        );
    }

    #[test]
    fn unpicking_the_anchor_hands_it_to_a_picked_row() {
        let order: Vec<String> = ["a", "b", "c", "d", "e"]
            .into_iter()
            .map(str::to_owned)
            .collect();
        let mut picked = super::Picked::default();

        picked.pick("a", &order, false, false);
        picked.pick("c", &order, false, true);
        picked.pick("c", &order, false, true);
        picked.retain(|uid| order.iter().any(|held| held == uid));
        picked.pick("e", &order, true, false);
        assert_eq!(
            order
                .iter()
                .map(String::as_str)
                .filter(|uid| picked.holds(uid))
                .collect::<Vec<_>>(),
            ["a", "b", "c", "d", "e"]
        );
    }

    #[test]
    fn a_plain_click_narrows_to_its_row() {
        let order: Vec<String> = ["a", "b", "c"].into_iter().map(str::to_owned).collect();
        let mut picked = super::Picked::default();

        picked.pick("a", &order, false, false);
        picked.pick("c", &order, false, true);
        picked.pick("b", &order, false, false);
        assert_eq!(
            order
                .iter()
                .map(String::as_str)
                .filter(|uid| picked.holds(uid))
                .collect::<Vec<_>>(),
            ["b"]
        );
    }

    #[test]
    fn pruning_drops_what_the_queue_no_longer_lists() {
        let order: Vec<String> = ["a", "b", "c"].into_iter().map(str::to_owned).collect();
        let mut picked = super::Picked::default();
        picked.pick("b", &order, false, false);
        picked.pick("c", &order, false, true);

        picked.retain(|uid| ["a", "b"].contains(&uid));
        assert_eq!(
            order
                .iter()
                .map(String::as_str)
                .filter(|uid| picked.holds(uid))
                .collect::<Vec<_>>(),
            ["b"]
        );

        picked.retain(|uid| uid == "a");
        assert!(!picked.holds("b"));
        assert!(picked.anchor.is_none());
    }
}
