use gpui::prelude::*;
use gpui::{AnyElement, App, Context, Entity, Pixels, Render, StyleRefinement, Window, div, px};
use state::{AppSettings, Playback, Queue, SideTab, Sonora};
use ui::{ActiveTheme as _, MIN_CONTENT, Panel, Room, Side};

use crate::chrome::{Aside, Comments, Members};

const MIN_WIDTH: Pixels = px(240.);
const MAX_WIDTH: Pixels = px(560.);

fn fills_content(width: Pixels) -> bool {
    !Room::of(width).fits(Room::Wide)
}

/// The right sidebar: the queue and the lyrics, which can be shown individually or side-by-side
/// in dual preview mode, and the members of the session or Jam.
pub(crate) struct SidebarRight {
    queue_aside: Entity<Aside>,
    lyrics_aside: Entity<Aside>,
    members: Entity<Members>,
    comments: Entity<Comments>,
    settings: Entity<AppSettings>,
    width: Pixels,
    open: bool,
    order: Vec<SideTab>,
    resize: super::SidebarResize,
}

impl SidebarRight {
    pub(crate) fn new(
        queue: Entity<Queue>,
        playback: Entity<Playback>,
        cx: &mut Context<Self>,
    ) -> Self {
        let settings = Sonora::global(cx).settings.clone();
        let width = px(settings.read(cx).sidebar_right_width()).clamp(MIN_WIDTH, MAX_WIDTH);
        let open = settings.read(cx).sidebar_right_open();
        let primary = settings.read(cx).sidebar_right_tab();
        let secondary = settings.read(cx).sidebar_right_secondary();
        let dual = settings.read(cx).dual_preview();

        let queue_aside =
            cx.new(|cx| Aside::new(queue.clone(), playback.clone(), SideTab::Queue, cx));
        let lyrics_aside = cx.new(|cx| Aside::new(queue, playback, SideTab::Lyrics, cx));
        let members = cx.new(Members::new);
        let comments = cx.new(Comments::new);

        let mut order = Vec::new();
        if open {
            if matches!(primary, SideTab::Members | SideTab::Comments) {
                order.push(primary);
            } else if dual {
                if let Some(sec) = secondary
                    && sec != primary
                    && !matches!(sec, SideTab::Members | SideTab::Comments)
                {
                    order.push(sec);
                }
                order.push(primary);
            } else {
                order.push(primary);
            }
        }

        cx.observe(&settings, |this, settings, cx| {
            if !settings.read(cx).lyrics_enabled() {
                let had_lyrics = this.order.contains(&SideTab::Lyrics);
                this.order.retain(|&tab| tab != SideTab::Lyrics);
                if this.order.is_empty() && this.open {
                    this.order.push(SideTab::Queue);
                }
                if had_lyrics {
                    this.remember(cx);
                    cx.notify();
                }
            }
        })
        .detach();

        Self {
            queue_aside,
            lyrics_aside,
            members,
            comments,
            settings,
            width,
            open,
            order,
            resize: Default::default(),
        }
    }

    pub(crate) fn is_open(&self) -> bool {
        self.open && !self.order.is_empty()
    }

    pub(crate) fn slides(&self) -> usize {
        self.resize.slides
    }

    /// Takes the width the workspace shows this frame, so the sidebar keeps drawing until a
    /// slide or drag is over.
    pub(crate) fn present(&mut self, shown: Pixels, target: Pixels, cx: &mut Context<Self>) {
        if self.resize.present(shown, target, self.min_breadth()) {
            cx.notify();
        }
    }

    fn min_breadth(&self) -> Pixels {
        if self.order.len() > 1 {
            MIN_WIDTH * 2.
        } else {
            MIN_WIDTH
        }
    }

    fn rest_breadth(&self) -> Pixels {
        if self.order.len() > 1 {
            self.width * 2.
        } else {
            self.width
        }
    }

    /// How wide the sidebar is when it shows, whether or not it shows now.
    pub(crate) fn breadth(&self) -> Pixels {
        self.resize.panel.unwrap_or_else(|| self.rest_breadth())
    }

    pub(crate) fn available(window: &Window) -> bool {
        !fills_content(window.viewport_size().width)
    }

    pub(crate) fn covers_content(&self, _window: &Window) -> bool {
        false
    }

    pub(crate) fn occupied_width(&self, window: &Window) -> Pixels {
        match Self::available(window) {
            false => Pixels::ZERO,
            true => self.reserved_width(),
        }
    }

    /// The width the left sidebar has to leave free for this one. It counts an open sidebar
    /// even while the window is too narrow to show it, so the left sidebar collapses first and
    /// stays collapsed when this one hides in turn.
    pub(crate) fn reserved_width(&self) -> Pixels {
        match self.is_open() {
            false => Pixels::ZERO,
            true => self.resize.drag.unwrap_or_else(|| self.rest_breadth()),
        }
    }

    /// Ends an edge drag. One let go of at zero closes the sidebar and keeps its saved width,
    /// and any other width is saved.
    pub(crate) fn settle(&mut self, cx: &mut Context<Self>) {
        let Some(width) = self.resize.drag.take() else {
            return;
        };
        if width == Pixels::ZERO {
            self.close(cx);
        } else {
            self.width = if self.order.len() > 1 {
                width / 2.
            } else {
                width
            }
            .clamp(MIN_WIDTH, MAX_WIDTH);
            self.persist(cx);
            cx.notify();
        }
        cx.refresh_windows();
    }

    pub(crate) fn toggle(&mut self, cx: &mut Context<Self>) {
        self.resize.slides += 1;
        if self.open && !self.order.is_empty() {
            self.close(cx);
        } else {
            let primary = self.settings.read(cx).sidebar_right_tab();
            self.show(primary, cx);
        }
    }

    pub(crate) fn show(&mut self, tab: SideTab, cx: &mut Context<Self>) {
        if tab == SideTab::Lyrics && !self.settings.read(cx).lyrics_enabled() {
            return;
        }

        if matches!(tab, SideTab::Members | SideTab::Comments) {
            if self.open && self.order.contains(&tab) {
                self.close(cx);
                return;
            }
            if !self.open {
                self.resize.slides += 1;
            }
            self.order = vec![tab];
            self.open = true;
            self.remember(cx);
            self.attend(cx);
            cx.notify();
            return;
        }

        let dual = self.settings.read(cx).dual_preview();

        if !dual {
            if self.open && self.order.contains(&tab) {
                self.close(cx);
                return;
            }
            if !self.open {
                self.resize.slides += 1;
            }
            self.order = vec![tab];
            self.open = true;
            match tab {
                SideTab::Queue => self.queue_aside.update(cx, |aside, cx| aside.show(tab, cx)),
                SideTab::Lyrics => self
                    .lyrics_aside
                    .update(cx, |aside, cx| aside.show(tab, cx)),
                _ => {}
            }
            self.remember(cx);
            self.attend(cx);
            cx.notify();
            return;
        }

        // Dual preview enabled:
        // If tab is already open: toggle it off!
        if self.open && self.order.contains(&tab) {
            self.order.retain(|&t| t != tab);
            if self.order.is_empty() {
                self.close(cx);
                return;
            }
            self.remember(cx);
            self.attend(cx);
            cx.notify();
            return;
        }

        // Tab is NOT open yet:
        // Remove Members/Comments if switching to queue/lyrics
        self.order
            .retain(|&t| !matches!(t, SideTab::Members | SideTab::Comments));

        if self.order.is_empty() || !self.open {
            if !self.open {
                self.resize.slides += 1;
            }
            self.order = vec![tab];
            self.open = true;
        } else {
            // Already have a panel open!
            // First panel stays on the right, new panel appears on the left (index 0):
            self.order.insert(0, tab);
            if self.order.len() > 2 {
                self.order.truncate(2);
            }
        }

        match tab {
            SideTab::Queue => self.queue_aside.update(cx, |aside, cx| aside.show(tab, cx)),
            SideTab::Lyrics => self
                .lyrics_aside
                .update(cx, |aside, cx| aside.show(tab, cx)),
            _ => {}
        }
        self.remember(cx);
        cx.notify();
    }

    /// Shows `tab`, and leaves the sidebar open when it already shows it, where `show` would
    /// close it.
    pub(crate) fn reveal(&mut self, tab: SideTab, cx: &mut Context<Self>) {
        if self.open && self.order.contains(&tab) {
            return;
        }
        self.show(tab, cx);
    }

    pub(crate) fn close(&mut self, cx: &mut Context<Self>) {
        self.queue_aside.update(cx, |aside, cx| aside.dismiss(cx));
        self.lyrics_aside.update(cx, |aside, cx| aside.dismiss(cx));
        if self.open {
            self.resize.slides += 1;
        }
        self.open = false;
        self.order.clear();
        self.remember(cx);
        cx.notify();
    }

    fn remember(&self, cx: &mut Context<Self>) {
        let open = self.open && !self.order.is_empty();
        let (primary, secondary) = match self.order.as_slice() {
            [sec, prim, ..] => (*prim, Some(*sec)),
            [prim] => (*prim, None),
            [] => (self.settings.read(cx).sidebar_right_tab(), None),
        };
        self.settings.update(cx, |settings, cx| {
            settings.set_sidebar_right_open(open, cx);
            settings.set_sidebar_right_tab(primary, cx);
            settings.set_sidebar_right_secondary(secondary, cx);
        });
    }

    fn persist(&self, cx: &mut Context<Self>) {
        let width = self.width / px(1.);
        self.settings.update(cx, |settings, cx| {
            settings.set_sidebar_right_width(width, cx)
        });
    }

    fn attend(&self, cx: &mut App) {
        let shown = self.open && self.order.contains(&SideTab::Comments);
        Sonora::global(cx)
            .comments
            .clone()
            .update(cx, |comments, cx| comments.want(shown, cx));
    }

    fn render_tab(&self, tab: SideTab) -> AnyElement {
        match tab {
            SideTab::Members => self.members.clone().into_any_element(),
            SideTab::Comments => self.comments.clone().into_any_element(),
            SideTab::Queue => self
                .queue_aside
                .clone()
                .cached(StyleRefinement::default().size_full())
                .into_any_element(),
            SideTab::Lyrics => self
                .lyrics_aside
                .clone()
                .cached(StyleRefinement::default().size_full())
                .island()
                .into_any_element(),
        }
    }
}

impl Render for SidebarRight {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if !(self.is_open() && Self::available(window)) && self.resize.shown == Pixels::ZERO {
            return div().into_any_element();
        }

        let theme = *cx.theme();
        let foot = super::foot_radius(window, cx);
        let dual = self.order.len() > 1;
        let min_w = self.min_breadth();
        let max_w = if dual { MAX_WIDTH * 2. } else { MAX_WIDTH };
        let keep = if dual { px(320.) } else { MIN_CONTENT };

        Panel::new("sidebar-right", Side::Right, self.breadth())
            .limits(Pixels::ZERO, max_w)
            .reach(super::cap(min_w, max_w, keep, window))
            .grip_above(super::Chrome::bottom(cx))
            .clears_neighbour_scrollbar()
            .on_resize(cx.listener(move |this, width: &Pixels, _, cx| {
                this.resize
                    .drag_to(*width, this.rest_breadth(), Pixels::ZERO, min_w);
                cx.notify();
            }))
            .when(!theme.transparent, |this| this.bg(theme.sidebar))
            .rounded_br(foot)
            .border_color(gpui::transparent_black())
            .child(match self.order.as_slice() {
                [left, right, ..] => {
                    let left_view = self.render_tab(*left);
                    let right_view = self.render_tab(*right);
                    div()
                        .flex()
                        .flex_row()
                        .size_full()
                        .child(div().flex_1().h_full().min_w_0().child(left_view))
                        .child(div().w_px().h_full().bg(theme.border))
                        .child(div().flex_1().h_full().min_w_0().child(right_view))
                        .into_any_element()
                }
                [single] => self.render_tab(*single),
                [] => div().into_any_element(),
            })
            .into_any_element()
    }
}
