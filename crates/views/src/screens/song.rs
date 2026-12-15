use gpui::accesskit::Role;
use gpui::prelude::*;
use gpui::{
    AnyElement, App, ClickEvent, Context, Entity, FontWeight, Pixels, Point, Render, SharedString,
    WeakEntity, Window, div, px,
};
use i18n::t;
use input::ToggleComments;
use music::features::ArtistBios;
use music::{Credit, CreditSection, Fan, Track};
use router::{Destination, Link as _};
use state::{Peek, Playback, Shelf, SongDetail, Sonora, Spot};
use ui::{
    ActiveTheme as _, Avatar, Button, Fact, Glowing as _, InfoCard, Initials, InlineLink,
    InlineLinks, Popup, SMALL_INSET, Scrollbar, Scroller, Skeleton, TabBar, Tails as _, Text,
    clock, tabular,
};

use crate::chrome::jam;
use crate::shared::about::{AboutArtist, about_modal};
use crate::shared::ahead::rest;
use crate::shared::cells;
use crate::shared::cover_viewer::CoverViewer;
use crate::shared::hero::{
    HeroMetaStrip, HeroPlayButton, PageHero, copyright_notice, release_date_label,
};
use crate::shared::likers::liked_by;
use crate::shared::menus::ItemMenu;
use crate::shared::pins::Pinned as _;
use crate::shared::text::short;
use crate::shared::trouble;

const PANEL: Pixels = px(300.);
const TITLE_SKELETON: Pixels = px(240.);
const META_SKELETON: Pixels = px(180.);
const ACTION_SKELETON: Pixels = px(96.);
const FACT_SKELETON: Pixels = px(120.);
/// How wide a fan's place on the board is, in the small text it is set in, so one to five line up.
const PLACE: f32 = 1.2;
/// How strongly the Fans card's fill tints the page behind it, as `InfoCard` paints it, which the
/// faces of the likers' line are ringed in.
const CARD_TINT: f32 = 0.45;
/// How many lines of a song's description show until all of it is asked for.
const DESCRIPTION_LINES: usize = 4;
/// How long a description runs, in characters, before it wraps past those lines on a usual panel
/// and folds even without line breaks.
const DESCRIPTION_CHARS: usize = 320;
/// How many facts a song may have in all and still keep them in one card. More split into a
/// card about the song and one of its genres and details beside the credits, while fewer in two
/// cards would leave a short card stretched beside the credits and a near empty one under them.
const FEW_FACTS: usize = 6;

/// One row of a fact card: its id for screen readers, its name and its value.
type FactRow = (&'static str, SharedString, SharedString);

pub(crate) struct SongView {
    detail: Entity<SongDetail>,
    playback: Entity<Playback>,
    scrollbar: Entity<Scrollbar>,
    about_bar: Entity<Scrollbar>,
    about_open: bool,
    track_menu: ItemMenu,
    context_menu: Option<Point<Pixels>>,
    cover_viewer: Entity<CoverViewer>,
    last_id: Option<String>,
    /// Whether the Fans card shows who played the song the most in its first days rather than
    /// of all time.
    first_fans: bool,
    /// Whether a long description shows whole rather than folded to its first lines.
    description_open: bool,
    me: WeakEntity<Self>,
}

impl SongView {
    fn language_label(code: &str) -> SharedString {
        match code {
            "ar" => t!("language-ar"),
            "de" => t!("language-de"),
            "en" => t!("language-en"),
            "es" => t!("language-es"),
            "fr" => t!("language-fr"),
            "hi" => t!("language-hi"),
            "it" => t!("language-it"),
            "ja" => t!("language-ja"),
            "ko" => t!("language-ko"),
            "pt" => t!("language-pt"),
            "ru" => t!("language-ru"),
            "tr" => t!("language-tr"),
            "uk" => t!("language-uk"),
            "zh" => t!("language-zh"),
            "zxx" => t!("language-zxx"),
            _ => SharedString::from(code.to_owned()),
        }
    }

    pub(crate) fn new(
        detail: Entity<SongDetail>,
        playback: Entity<Playback>,
        cx: &mut Context<Self>,
    ) -> Self {
        cx.observe(&detail, |this, _, cx| {
            this.scrollbar
                .read(cx)
                .scroll()
                .set_offset(gpui::Point::default());
            this.about_open = false;
            cx.notify();
        })
        .detach();
        cx.observe(&playback, |_, _, cx| cx.notify()).detach();
        let library = Sonora::global(cx).library.clone();
        cx.observe(&library, |_, _, cx| cx.notify()).detach();
        let reposts = Sonora::global(cx).reposts.clone();
        cx.observe(&reposts, |_, _, cx| cx.notify()).detach();
        // the comments button lights while the panel shows this song's comments
        let comments = Sonora::global(cx).comments.clone();
        cx.observe(&comments, |_, _, cx| cx.notify()).detach();
        let chrome = crate::chrome::Chrome::entity(cx);
        cx.observe(&chrome, |_, _, cx| cx.notify()).detach();
        let me = cx.entity_id();
        let playlist_scrollbar = cx.new(|_| Scrollbar::inset().watching(me));
        let cover_viewer = cx.new(CoverViewer::new);
        // The hero cover hides while the viewer shows it, until the cover lands back on it.
        cx.observe(&cover_viewer, |_, _, cx| cx.notify()).detach();

        Self {
            detail,
            playback,
            scrollbar: cx.new(|_| Scrollbar::new(gpui::ScrollHandle::new()).watching(me)),
            about_bar: cx.new(|_| Scrollbar::new(gpui::ScrollHandle::new()).watching(me)),
            about_open: false,
            track_menu: ItemMenu::new(playlist_scrollbar, cx),
            context_menu: None,
            cover_viewer,
            last_id: None,
            first_fans: false,
            description_open: false,
            me: cx.weak_entity(),
        }
    }

    /// The cover the hero shows for `track`: its album's large cover, or for a local track its
    /// own embedded art first.
    fn cover(&self, track: &Track, cx: &App) -> Option<String> {
        let album_cover = self
            .detail
            .read(cx)
            .album()
            .and_then(|album| album.album.cover_large.clone());
        // A local track's own embedded art is already full size and can differ from its album's,
        // which is only the first track's art, so it wins over the album's.
        let local = track.id.as_deref().is_some_and(music::is_local_id)
            || track
                .cover
                .as_ref()
                .is_some_and(|url| url.starts_with("file://"));
        match local {
            true => track.cover.as_deref().map(str::to_owned).or(album_cover),
            false => album_cover.or_else(|| track.cover.as_deref().map(str::to_owned)),
        }
    }

    /// Opens the song's `large` cover in the viewer.
    fn open_cover_viewer(
        &mut self,
        owner: Option<String>,
        title: SharedString,
        large: String,
        cx: &mut Context<Self>,
    ) {
        self.cover_viewer.update(cx, |viewer, cx| {
            viewer.open(owner, title, large, false, cx);
        });
    }

    /// The song's hero. `panel` is whether the window has room for the right sidebar, which the
    /// comments open in.
    fn hero(&self, track: &Track, panel: bool, cx: &Context<Self>) -> AnyElement {
        let theme = *cx.theme();
        let cover = self.cover(track, cx);
        let album = self.detail.read(cx).album().map(|detail| &detail.album);
        let release = album
            .map(|album| release_date_label(&album.release_date))
            .filter(|release| !release.is_empty());

        let mut meta = HeroMetaStrip::new().item(cells::artist_links(
            "song-artists",
            &track.artist_refs,
            track.artists.clone(),
            theme.muted_foreground,
        ));
        if let Some(album) = self.album_link(track, cx) {
            meta = meta.item(album);
        }
        if let Some(release) = release {
            meta = meta.text(release);
        }
        meta = meta.text(clock(track.duration));

        let actions = div()
            .flex()
            .items_center()
            .gap_3()
            .child(HeroPlayButton::new(
                "play-song",
                vec![track.clone()],
                self.playback.clone(),
            ))
            .children(self.like_button(track, cx))
            .children(self.repost_button(track, cx))
            .children(self.comments_button(track, panel, cx))
            .children(Self::reveal_button(track));

        let pin = track.pin().map(|pin| pin.cover(cover.clone()));
        let view = self.me.clone();
        let view_cover = cover.clone().map(|cover| {
            let view = self.me.clone();
            let owner = track.id.clone();
            let title = SharedString::from(track.name.clone());
            move |_: &ClickEvent, _: &mut Window, cx: &mut App| {
                view.update(cx, |this, cx| {
                    this.open_cover_viewer(owner.clone(), title.clone(), cover.clone(), cx);
                })
                .ok();
            }
        });

        PageHero::new("song-hero", track.name.clone())
            .pin(pin)
            .cover(cover)
            .cover_away(self.cover_viewer.read(cx).is_open())
            .when_some(view_cover, |hero, on_cover| hero.on_cover_click(on_cover))
            .eyebrow(t!("song-eyebrow"))
            .meta(meta)
            .actions(actions)
            .explicit(track.explicit)
            .drag_start(move |event, window, cx| {
                window.prevent_default();
                view.update(cx, |this, cx| {
                    this.track_menu.reset(cx);
                    this.context_menu = Some(event.position);
                    cx.notify();
                })
                .ok();
            })
            .into_any_element()
    }

    /// The song's album on the hero's meta line, linked to its page when the provider names one.
    /// `None` for a song on no album.
    fn album_link(&self, track: &Track, cx: &Context<Self>) -> Option<InlineLinks> {
        let name = self
            .detail
            .read(cx)
            .album()
            .map(|detail| detail.album.name.clone())
            .unwrap_or_else(|| track.album.to_string());
        if name.trim().is_empty() {
            return None;
        }
        let link = InlineLink::new(name.clone(), track.album_id.clone().map(Into::into));
        Some(
            InlineLinks::new("song-album", [link], name, cx.theme().muted_foreground)
                .on_click(|id, cx| router::navigate(Destination::Album(id), cx))
                .on_rest(|id, resting, cx| {
                    rest(Peek::Album(id.to_string()), Spot::Link, resting, cx)
                }),
        )
    }

    /// The button that shows a local song's file in the system's file manager. `None` for a song
    /// that is not a file on disk.
    fn reveal_button(track: &Track) -> Option<Button> {
        let path = track
            .id
            .as_deref()
            .and_then(music::path_from_track_id)?
            .to_path_buf();
        Some(
            Button::new("song-reveal")
                .outline()
                .icon("icons/folder-open.svg")
                .label(t!("song-show-in-folder"))
                .on_click(move |_, _, cx| cx.reveal_path(&path)),
        )
    }

    fn menu(&self, cx: &mut Context<Self>) -> Option<Popup> {
        let position = self.context_menu?;
        let track = self.detail.read(cx).track().cloned()?;

        Some(
            Popup::new(position, self.track_menu.for_track(&track, cx)).on_close(cx.listener(
                |this, _, _, cx| {
                    this.context_menu = None;
                    cx.notify();
                },
            )),
        )
    }

    /// The heart that likes the song, filled while the listener does, with how many listeners
    /// did where the provider counts them.
    fn like_button(&self, track: &Track, cx: &Context<Self>) -> Option<Button> {
        let theme = *cx.theme();
        let id = track.id.clone()?;
        let library = Sonora::global(cx).library.clone();
        let (saved, busy) = {
            let library = library.read(cx);
            (library.saved(&id), library.pending(&id))
        };
        let likes = self
            .detail
            .read(cx)
            .tally()
            .and_then(|tally| tally.likes(&id, cx));
        let target = track.clone();
        let heart = Button::new("song-toggle-library")
            .outline()
            .icon(match saved {
                true => "icons/heart-filled.svg",
                false => "icons/heart.svg",
            })
            .when_some(likes, |heart, likes| {
                heart
                    .label(short(likes))
                    .name(t!("comments-likes", count = likes))
            })
            .tooltip(match saved {
                true => "menu-remove-from-library",
                false => "menu-add-to-library",
            })
            .disabled(busy)
            .on_click(move |_, _, cx| {
                library.update(cx, |library, cx| library.toggle(target.clone(), cx));
            });
        Some(match saved {
            true => heart.tint(theme.primary),
            false => heart,
        })
    }

    /// The button that reposts the song to the listener's followers, lit while they have, with
    /// how many listeners did. It shows where the provider counts reposts or takes one.
    fn repost_button(&self, track: &Track, cx: &Context<Self>) -> Option<Button> {
        let theme = *cx.theme();
        let id = track.id.clone()?;
        let reposts = Sonora::global(cx).reposts.clone();
        let (open, reposted) = {
            let reposts = reposts.read(cx);
            (reposts.can_repost(&id, cx), reposts.reposted(&id))
        };
        let count = self
            .detail
            .read(cx)
            .tally()
            .and_then(|tally| tally.reposts(&id, cx));
        if !open && count.is_none() {
            return None;
        }
        let button = Button::new("song-repost")
            .outline()
            .icon("icons/repost.svg")
            .when_some(count, |button, count| {
                button
                    .label(short(count))
                    .name(t!("comments-reposts", count = count))
            })
            .tooltip(match reposted {
                true => "comments-unrepost",
                false => "comments-repost",
            })
            .disabled(!open)
            .on_click(move |_, _, cx| {
                reposts.update(cx, |reposts, cx| reposts.toggle(&id, cx));
            });
        Some(match reposted {
            true => button.tint(theme.primary),
            false => button,
        })
    }

    /// The button that opens the song's comments in the right sidebar, pressed while they show
    /// there, with how many there are. It shows where the provider keeps comments on the song,
    /// and opens them only while the window has room for the sidebar, as `panel` says.
    fn comments_button(&self, track: &Track, panel: bool, cx: &Context<Self>) -> Option<Button> {
        let id = track.id.clone()?;
        let thread = Sonora::global(cx).comments.clone();
        let shown = {
            let thread = thread.read(cx);
            if !thread.supports(&id, cx) {
                return None;
            }
            thread.wanted() && thread.track() == Some(id.as_str())
        };
        let count = self
            .detail
            .read(cx)
            .tally()
            .and_then(|tally| tally.comments());
        let song = track.clone();
        let button = Button::new("song-comments")
            .outline()
            .icon("icons/message-circle.svg")
            .when_some(count, |button, count| {
                button
                    .label(short(count))
                    .name(t!("comments-count", count = count))
            })
            .tooltip("comments-title")
            .selected(shown)
            .expanded(shown)
            .disabled(!panel)
            .on_click(move |_, window, cx| {
                let (wanted, shown) = {
                    let thread = thread.read(cx);
                    (thread.wanted(), thread.track() == song.id.as_deref())
                };
                if !(wanted && shown) {
                    thread.update(cx, |thread, cx| thread.choose(song.clone(), cx));
                }
                // the sidebar opens on them, or closes when it shows them already
                if !wanted || shown {
                    window.dispatch_action(Box::new(ToggleComments), cx);
                }
            });
        Some(button)
    }

    /// The rows of the song's two fact cards: what is known about it, and what kind of song it
    /// is. A song with few facts gets all of them in the first, leaving the second empty.
    fn fact_rows(&self, track: &Track, cx: &Context<Self>) -> (Vec<FactRow>, Vec<FactRow>) {
        let facts = self.facts(track, cx);
        let details = Self::details(track);
        match facts.len() + details.len() <= FEW_FACTS {
            true => (facts.into_iter().chain(details).collect(), Vec::new()),
            false => (facts, details),
        }
    }

    /// A card of `rows`, striped in turn, or `None` with no rows to show.
    fn fact_card(
        title: SharedString,
        spoken: &'static str,
        rows: Vec<FactRow>,
    ) -> Option<InfoCard> {
        if rows.is_empty() {
            return None;
        }
        Some(
            InfoCard::new(title).spoken(spoken).stretch().child(
                div()
                    .flex()
                    .flex_col()
                    .children(
                        rows.into_iter()
                            .enumerate()
                            .map(|(index, (id, name, value))| {
                                Fact::new(name, value).spoken(id).striped(index % 2 == 1)
                            }),
                    ),
            ),
        )
    }

    /// What is known about the song, a row for each fact its provider gave.
    fn facts(&self, track: &Track, cx: &Context<Self>) -> Vec<FactRow> {
        let detail = self.detail.read(cx);
        let album = detail.album();
        let album_name = album
            .map(|detail| detail.album.name.clone())
            .unwrap_or_else(|| track.album.clone());
        let release = album
            .map(|detail| release_date_label(&detail.album.release_date))
            .filter(|release| !release.is_empty());
        // the album's label, else one the song names as its own
        let label = album
            .and_then(|detail| detail.album.label_name())
            .or_else(|| detail.label())
            .map(|label| SharedString::from(label.to_owned()));
        let number = match (track.disc_number, track.track_number) {
            (_, 0) => None,
            (disc, number) if disc > 1 => Some(t!("song-disc-track", disc = disc, track = number)),
            (_, number) => Some(t!("song-track", track = number)),
        };
        let album_artist = (!track.album_artist.is_empty() && track.album_artist != track.artists)
            .then(|| SharedString::from(track.album_artist.clone()));
        let mut facts: Vec<FactRow> = [
            (
                "song-fact-album",
                t!("song-album"),
                (!album_name.trim().is_empty()).then(|| SharedString::from(album_name)),
            ),
            ("song-fact-released", t!("song-released"), release),
            (
                "song-fact-streams",
                t!("song-streams"),
                detail.playcount().map(cells::count),
            ),
            ("song-fact-position", t!("song-position"), number),
            ("song-fact-label", t!("song-label"), label),
            (
                "song-fact-popularity",
                t!("song-popularity"),
                (track.popularity > 0)
                    .then(|| t!("song-popularity-value", value = track.popularity)),
            ),
            (
                "song-fact-album-artist",
                t!("song-album-artist"),
                album_artist,
            ),
            (
                "song-fact-isrc",
                t!("tags-isrc"),
                track.meta.isrc.clone().map(SharedString::from),
            ),
        ]
        .into_iter()
        .filter_map(|(id, name, value)| Some((id, name, value?)))
        .collect();

        if let Some(id) = &track.id
            && music::is_local_id(id)
            && let Some(path) = music::path_from_track_id(id)
        {
            facts.push((
                "song-fact-path",
                t!("song-file-path"),
                SharedString::from(path.to_string_lossy().to_string()),
            ));
            let lrc = path.with_extension("lrc");
            let lrc_val = if lrc.exists() {
                SharedString::from(lrc.to_string_lossy().to_string())
            } else {
                t!("common-none")
            };
            facts.push(("song-fact-lyrics-file", t!("song-lyrics-file"), lrc_val));
        }
        facts
    }

    /// What the uploader wrote about the song, folded to its first lines while it runs long,
    /// until the listener asks for all of it. `None` for a song with no description.
    fn description(&self, cx: &Context<Self>) -> Option<AnyElement> {
        let detail = self.detail.read(cx);
        let text = detail.description()?.trim();
        if text.is_empty() {
            return None;
        }
        let long =
            text.lines().count() > DESCRIPTION_LINES || text.chars().count() > DESCRIPTION_CHARS;
        let open = self.description_open || !long;
        let shown = match open {
            true => SharedString::from(text.to_owned()),
            false => SharedString::from(
                text.lines()
                    .take(DESCRIPTION_LINES)
                    .collect::<Vec<_>>()
                    .join("\n"),
            ),
        };
        let expanded = self.description_open;
        let muted = cx.theme().muted_foreground;

        Some(
            InfoCard::new(t!("song-description"))
                .spoken("song-description-card")
                .child(
                    div()
                        .id("song-description-text")
                        .role(Role::Paragraph)
                        .aria_label(SharedString::from(text.to_owned()))
                        .min_w_0()
                        .text_color(muted)
                        .when(!open, |this| {
                            this.line_clamp(DESCRIPTION_LINES).text_ellipsis()
                        })
                        .child(shown),
                )
                .when(long, |card| {
                    card.child(
                        div().flex().child(
                            Button::new("song-description-more")
                                .label(match expanded {
                                    true => t!("common-show-less"),
                                    false => t!("common-show-all"),
                                })
                                .trailing(match expanded {
                                    true => "icons/chevron-up.svg",
                                    false => "icons/chevron-down.svg",
                                })
                                .small()
                                .ghost()
                                .ml(-SMALL_INSET)
                                .aria_expanded(expanded)
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.description_open = !this.description_open;
                                    cx.notify();
                                })),
                        ),
                    )
                })
                .into_any_element(),
        )
    }

    fn credits(&self, track: &Track, cx: &Context<Self>) -> AnyElement {
        let theme = *cx.theme();
        let mut rows = credit_rows(self.detail.read(cx).credits());
        // A provider that names its people without ids, as Apple Music and YouTube do, still
        // links the track's own artists to their pages.
        for row in rows.iter_mut().filter(|row| row.id.is_none()) {
            row.id = track
                .artist_refs
                .iter()
                .find(|artist| artist.name.eq_ignore_ascii_case(&row.name))
                .and_then(|artist| artist.id.clone());
        }
        // The track's own artists lead the performers, also when the provider lists only
        // writers, sources or session players.
        let role = match rows.is_empty() {
            true => t!("song-performed-by"),
            false => role_label("Main artist").into(),
        };
        let missing: Vec<CreditRow> = track
            .artist_refs
            .iter()
            .filter(|artist| {
                !rows.iter().any(|row| {
                    row.section == CreditSection::Performance
                        && match (&row.id, &artist.id) {
                            (Some(row), Some(artist)) => row == artist,
                            _ => row.name.eq_ignore_ascii_case(&artist.name),
                        }
                })
            })
            .map(|artist| CreditRow {
                section: CreditSection::Performance,
                name: artist.name.clone(),
                roles: role.clone(),
                id: artist.id.clone(),
            })
            .collect();
        rows.splice(0..0, missing);
        // A provider that only names performers keeps the plain list it always had.
        let sectioned = rows
            .iter()
            .any(|row| row.section != CreditSection::Performance);
        let portraits = self.detail.read(cx).portraits().clone();
        let mut children = Vec::with_capacity(rows.len() + 4);
        let mut previous = None;
        for (index, credit) in rows.into_iter().enumerate() {
            if sectioned && previous != Some(credit.section) {
                let label = i18n::lookup(section_key(credit.section), None);
                children.push(
                    div()
                        .id(("song-credit-section", credit.section as usize))
                        .role(Role::Heading)
                        .aria_level(3)
                        .aria_label(label.clone())
                        .when(previous.is_some(), |this| this.pt_2())
                        .child(ui::eyebrow(label, cx))
                        .into_any_element(),
                );
            }
            previous = Some(credit.section);
            let portrait = credit
                .id
                .as_ref()
                .and_then(|id| portraits.get(id.as_str()))
                .cloned();
            let avatar = match portrait {
                Some(portrait) => Avatar::new(Some(portrait))
                    .size(theme.metrics.thumb)
                    .into_any_element(),
                None => Initials::new(credit.name.clone(), theme.metrics.thumb).into_any_element(),
            };
            let name = SharedString::from(credit.name);
            let role = credit.roles;
            // A linked row speaks as one link, so its lines stay anonymous, while an
            // unlinked row has no node of its own and exposes each line instead.
            let linked = credit.id.is_some();
            let line = |id: (&'static str, usize), text: SharedString| match linked {
                true => div().id(id).child(ui::ClippedText::new("text", text)),
                false => div()
                    .id(id)
                    .role(Role::Label)
                    .aria_value(text.clone())
                    .child(ui::ClippedText::new("text", text)),
            };
            let row = div()
                .flex()
                .items_center()
                .min_w_0()
                .gap_3()
                .px(theme.metrics.pad)
                .py(theme.metrics.pad / 2.)
                .rounded(theme.radius)
                .child(avatar)
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .flex_1()
                        .min_w_0()
                        .gap_0p5()
                        .child(
                            line(("song-credit-name", index), name.clone())
                                .min_w_0()
                                .truncate()
                                .tails()
                                .font_weight(FontWeight::MEDIUM),
                        )
                        .when(!role.is_empty(), |this| {
                            this.child(
                                line(("song-credit-role", index), role.clone())
                                    .min_w_0()
                                    .text_size(theme.text(Text::Small))
                                    .text_color(theme.muted_foreground),
                            )
                        }),
                );

            children.push(match credit.id {
                Some(id) => {
                    let peek = Peek::Artist(id.clone());
                    row.id(("song-credit", index))
                        // The link role comes from `Link`. The name is the credit's
                        // and its role follows as the description.
                        .aria_label(name)
                        .aria_description(role)
                        .cursor_pointer()
                        .rounded(theme.radius)
                        .link(Destination::Artist(id.into()))
                        .glowed(theme.secondary_hover)
                        .on_hover(move |resting, _, cx| {
                            rest(peek.clone(), Spot::Link, *resting, cx)
                        })
                        .into_any_element()
                }
                None => row.into_any_element(),
            });
        }
        InfoCard::new(t!("song-credits"))
            .spoken("song-credits-card")
            .child(div().flex().flex_col().gap_3().children(children))
            .into_any_element()
    }

    /// Who played the song the most, of all time or in its first days as the tabs pick, and who
    /// around the listener liked it. Only a provider that ranks fans or tells who liked a song
    /// fills it, so the card is left out for the rest.
    fn fans(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let theme = *cx.theme();
        let detail = self.detail.read(cx);
        let shelf = Shelf::of(detail.id()?);
        let fans = detail.fans().cloned();
        let likers = detail.likers().to_vec();
        if fans.is_none() && likers.is_empty() {
            return None;
        }

        let (top, first) = fans
            .as_ref()
            .map(|fans| (!fans.top.is_empty(), !fans.first.is_empty()))
            .unwrap_or_default();
        let showing_first = first && (self.first_fans || !top);
        let tab = |id: &'static str, label: SharedString, choice: bool| {
            Button::new(id)
                .small()
                .ghost()
                .label(label)
                .selected(showing_first == choice)
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.first_fans = choice;
                    cx.notify();
                }))
        };
        let tabs = (top && first).then(|| {
            TabBar::new("song-fans-boards")
                .name(t!("song-fans-boards"))
                .flex_none()
                .items([
                    tab("song-fans-top", t!("song-fans-top"), false),
                    tab("song-fans-first", t!("song-fans-first"), true),
                ])
        });
        let board = fans.as_ref().map(|fans| match showing_first {
            true => (
                &fans.first,
                t!("song-fans-first-caption", days = fans.first_days),
            ),
            false => (&fans.top, t!("song-fans-top-caption")),
        });
        let ring = theme.background.blend(theme.secondary.opacity(CARD_TINT));

        Some(
            InfoCard::new(t!("song-fans"))
                .spoken("song-fans-card")
                .stretch()
                .when_some(board, |card, (fans, caption)| {
                    card.child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .gap_3()
                                    .min_w_0()
                                    .child(
                                        Label::new(caption)
                                            .spoken("song-fans-caption")
                                            .min_w_0()
                                            .truncate()
                                            .px(theme.metrics.pad)
                                            .text_size(theme.text(Text::Small))
                                            .text_color(theme.muted_foreground),
                                    )
                                    .children(tabs),
                            )
                            .children(
                                fans.iter()
                                    .enumerate()
                                    .map(|(place, fan)| Self::fan(place, fan, shelf, cx)),
                            ),
                    )
                })
                .children(liked_by("song-likers", &likers, shelf, ring, cx))
                .into_any_element(),
        )
    }

    /// One row of the Fans card: the fan's place on the board, face and name, and how many times
    /// they played the song. It opens their page.
    fn fan(place: usize, fan: &Fan, shelf: Shelf, cx: &App) -> AnyElement {
        let theme = *cx.theme();
        let name = SharedString::from(fan.who.name.clone());
        let shown = short(fan.plays);
        let plays = t!("song-fan-plays", count = fan.plays, shown = shown.as_ref());
        div()
            .id(("song-fan", place))
            .aria_label(name.clone())
            .aria_description(plays.clone())
            .flex()
            .items_center()
            .min_w_0()
            .gap_3()
            .px(theme.metrics.pad)
            .py(theme.metrics.pad / 2.)
            .rounded(theme.radius)
            .child(
                div()
                    .flex_none()
                    .w(theme.text(Text::Small) * PLACE)
                    .text_size(theme.text(Text::Small))
                    .text_color(theme.muted_foreground)
                    .font_features(tabular())
                    .child(SharedString::from((place + 1).to_string())),
            )
            .child(jam::adder_face(&fan.who, theme.metrics.thumb))
            .child(
                div()
                    .flex()
                    .flex_1()
                    .items_center()
                    .gap_1()
                    .min_w_0()
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .font_weight(FontWeight::MEDIUM)
                            .child(name),
                    )
                    .when(fan.verified, |this| {
                        this.child(
                            gpui::svg()
                                .flex_none()
                                .size(theme.text(Text::Small))
                                .path(icons::path("icons/circle-check.svg"))
                                .text_color(theme.primary),
                        )
                    }),
            )
            .child(
                div()
                    .flex_none()
                    .text_size(theme.text(Text::Small))
                    .text_color(theme.muted_foreground)
                    .font_features(tabular())
                    .child(plays),
            )
            .cursor_pointer()
            .link(cells::account(fan.who.id.clone(), shelf, cx))
            .glowed(theme.secondary_hover)
            .into_any_element()
    }

    /// What kind of song it is: a row for each detail its provider gave, and always whether it
    /// is explicit.
    fn details(track: &Track) -> Vec<FactRow> {
        let listed =
            |values: &[String]| (!values.is_empty()).then(|| SharedString::from(values.join(", ")));
        let meta = &track.meta;
        let languages = (!meta.languages.is_empty()).then(|| {
            SharedString::from(
                meta.languages
                    .iter()
                    .map(|language| Self::language_label(language))
                    .collect::<Vec<_>>()
                    .join(", "),
            )
        });
        [
            ("song-fact-genres", t!("song-genres"), listed(&track.genres)),
            (
                "song-fact-tempo",
                t!("song-tempo"),
                meta.bpm
                    .map(|bpm| t!("unit-bpm", value = f64::from(bpm.round()))),
            ),
            ("song-fact-tags", t!("song-tags"), listed(&meta.tags)),
            ("song-fact-moods", t!("song-moods"), listed(&meta.moods)),
            ("song-fact-language", t!("song-language"), languages),
            (
                "song-fact-content",
                t!("song-content"),
                Some(match track.explicit {
                    true => t!("song-explicit"),
                    false => t!("song-clean"),
                }),
            ),
        ]
        .into_iter()
        .filter_map(|(id, name, value)| Some((id, name, value?)))
        .collect()
    }

    fn loading(&self, cx: &Context<Self>) -> AnyElement {
        let theme = *cx.theme();
        let line = || Skeleton::new().w_full().h(theme.metrics.pad);
        let panel = || {
            div()
                .flex()
                .flex_col()
                .gap_3()
                .min_w(PANEL)
                .flex_1()
                .p(theme.metrics.pad)
                .rounded(theme.radius)
                .border_1()
                .border_color(theme.border)
                .child(Skeleton::new().w(FACT_SKELETON).h(theme.metrics.pad))
                .children((0..5).map(|_| line()))
        };

        div()
            .flex()
            .flex_col()
            .gap_5()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_5()
                    .child(Skeleton::new().size(theme.metrics.cover))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_3()
                            .flex_1()
                            .min_w_0()
                            .child(Skeleton::new().w(FACT_SKELETON).h(theme.metrics.pad))
                            .child(Skeleton::new().w(TITLE_SKELETON).h(theme.metrics.control))
                            .child(Skeleton::new().w(META_SKELETON).h(theme.metrics.pad))
                            .child(Skeleton::new().w(ACTION_SKELETON).h(theme.metrics.control)),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_stretch()
                    .gap_5()
                    .child(panel())
                    .child(panel()),
            )
            .into_any_element()
    }

    /// The About the artist card, left out when the song's provider keeps no biographies.
    fn artist_profile(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let detail = self.detail.read(cx);
        let shelf = Shelf::of(detail.id()?);
        if !Sonora::global(cx)
            .session
            .read(cx)
            .features_of(shelf)
            .has::<ArtistBios>()
        {
            return None;
        }
        let artist = detail.artist()?;

        Some(
            AboutArtist::new("song-artist-profile", artist.name.clone())
                .cover(artist.cover_large.clone())
                .biography(artist.biography.clone())
                .on_open(cx.listener(|this, _, _, cx| {
                    this.about_open = true;
                    cx.notify();
                }))
                .into_any_element(),
        )
    }

    /// Closes the About the artist dialog when it is open, and says whether it was.
    pub(crate) fn escape(&mut self, cx: &mut Context<Self>) -> bool {
        if !self.about_open {
            return false;
        }
        self.about_open = false;
        cx.notify();
        true
    }

    fn about_dialog(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if !self.about_open {
            return None;
        }

        let detail = self.detail.read(cx);
        let artist = detail.artist()?;
        let artist_id = detail.track()?.artist_refs.first()?.id.clone();

        Some(
            about_modal(
                artist.name.clone().into(),
                artist.biography.clone(),
                artist_id.map(Into::into),
                &self.about_bar,
                cx,
            )
            .action(
                Button::new("song-about-close")
                    .label(t!("common-dismiss"))
                    .primary()
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.about_open = false;
                        cx.notify();
                    })),
            )
            .on_dismiss(cx.listener(|this, _, _, cx| {
                this.about_open = false;
                cx.notify();
            }))
            .into_any_element(),
        )
    }
}

impl SongView {
    /// The page a song shows instead of its hero when it cannot be read: the No connection
    /// state as soon as the network is gone, and the failure of its own load otherwise.
    /// Opening the same song again is the retry.
    fn failure(&self, cx: &Context<Self>) -> Option<AnyElement> {
        let id = self.detail.read(cx).id()?.to_owned();
        let reason = match trouble::unreachable(&id, cx) {
            true => None,
            false => Some(self.detail.read(cx).error()?.to_owned()),
        };
        let detail = self.detail.clone();

        Some(
            trouble::lost(
                "song-lost",
                t!("trouble-not-loaded"),
                reason.as_deref(),
                move |_, _, cx| {
                    let id = id.clone();
                    detail.update(cx, |detail, cx| detail.open(&id, cx));
                },
                cx,
            )
            .size_full()
            .into_any_element(),
        )
    }
}

impl Render for SongView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let shown = self
            .detail
            .read(cx)
            .track()
            .map(|track| (track.id.clone(), self.cover(track, cx)));
        let (owner, cover) = shown.unwrap_or_default();
        self.cover_viewer.update(cx, |viewer, cx| {
            viewer.close_if_stale(owner.as_deref(), cover.as_deref(), window, cx)
        });
        if let Some(failure) = self.failure(cx) {
            return div()
                .id("song-failure")
                .role(Role::Alert)
                .relative()
                .size_full()
                .child(failure)
                .into_any_element();
        }

        let id = self.detail.read(cx).id().map(str::to_owned);
        if self.last_id != id {
            self.last_id = id;
            self.first_fans = false;
            self.description_open = false;
        }
        let theme = *cx.theme();
        let (track, loading) = {
            let detail = self.detail.read(cx);
            (detail.track().cloned(), detail.is_loading())
        };
        let panel = crate::chrome::SidebarRight::available(window);

        div()
            .relative()
            .size_full()
            .child(
                Scroller::new("song-page", &self.scrollbar)
                    .hold()
                    .bottom_inset(crate::chrome::Chrome::track_bottom(cx))
                    .top_inset(crate::chrome::Chrome::sheet_corners(cx).top_right)
                    .map(|page| {
                        crate::chrome::Chrome::sides(theme.metrics.inset, window, cx).pad(page)
                    })
                    .py(theme.metrics.inset)
                    .when(loading && track.is_none(), |this| {
                        this.child(self.loading(cx))
                    })
                    .when_some(track, |this, track| {
                        let (facts, details) = self.fact_rows(&track, cx);
                        this.child(self.hero(&track, panel, cx))
                            .child(
                                div()
                                    .flex()
                                    .flex_wrap()
                                    // Credits run as long as the provider lists people, so each
                                    // column keeps its own height rather than stretching the
                                    // facts to match.
                                    .items_start()
                                    .gap_5()
                                    .child(
                                        div()
                                            .min_w(PANEL)
                                            .flex_1()
                                            .flex()
                                            .flex_col()
                                            .gap_5()
                                            .children(Self::fact_card(
                                                t!("song-about"),
                                                "song-about-card",
                                                facts,
                                            ))
                                            .children(Self::fact_card(
                                                t!("song-details"),
                                                "song-details-card",
                                                details,
                                            )),
                                    )
                                    .child(
                                        div().min_w(PANEL).flex_1().child(self.credits(&track, cx)),
                                    )
                                    .children(
                                        self.fans(cx)
                                            .map(|fans| div().min_w(PANEL).flex_1().child(fans)),
                                    ),
                            )
                            .when_some(self.description(cx), |this, card| {
                                this.child(div().pt_5().child(card))
                            })
                            .when_some(self.artist_profile(cx), |this, profile| {
                                this.child(div().pt_5().child(profile))
                            })
                            .when_some(
                                self.detail.read(cx).album().and_then(|album| {
                                    album
                                        .album
                                        .copyright_lines()
                                        .first()
                                        .map(|&line| line.to_owned())
                                }),
                                |this, copyright| {
                                    this.child(
                                        ui::spoken("song-copyright", copyright_notice(&copyright))
                                            .pt_5()
                                            .min_w_0()
                                            .text_size(theme.text(Text::Tiny))
                                            .text_color(theme.muted_foreground),
                                    )
                                },
                            )
                    }),
            )
            .children(self.menu(cx))
            .children(self.about_dialog(cx))
            .child(self.cover_viewer.clone())
            .into_any_element()
    }
}

/// One person in the credits card, with every role they hold in one section.
struct CreditRow {
    section: CreditSection,
    name: String,
    /// The translated roles, joined for display.
    roles: SharedString,
    id: Option<String>,
}

/// Joins the credits a provider lists once per role into one row per person and section,
/// sections in display order and people in the order the provider first names them.
fn credit_rows(credits: &[Credit]) -> Vec<CreditRow> {
    let mut people: Vec<(CreditSection, &str, Option<&String>, Vec<&str>)> = Vec::new();
    for credit in credits {
        let section = credit.section();
        let role = credit.role.as_str();
        match people
            .iter_mut()
            // Two people of one name stay apart when the provider tells them apart by id.
            .find(|(at, name, id, _)| {
                *at == section
                    && name.eq_ignore_ascii_case(&credit.name)
                    && match (*id, credit.id.as_ref()) {
                        (Some(known), Some(new)) => known == new,
                        _ => true,
                    }
            }) {
            Some((_, _, id, roles)) => {
                *id = id.or(credit.id.as_ref());
                if !role.is_empty() && !roles.contains(&role) {
                    roles.push(role);
                }
            }
            None => people.push((
                section,
                &credit.name,
                credit.id.as_ref(),
                (!role.is_empty()).then_some(role).into_iter().collect(),
            )),
        }
    }
    people.sort_by_key(|(section, ..)| *section);
    people
        .into_iter()
        .map(|(section, name, id, roles)| CreditRow {
            section,
            name: name.to_owned(),
            // Two spellings of one role, such as `Mixer` and `Mixing engineer`, show once.
            roles: roles
                .into_iter()
                .map(role_label)
                .fold(Vec::new(), |mut shown, label| {
                    if !shown.contains(&label) {
                        shown.push(label);
                    }
                    shown
                })
                .join(", ")
                .into(),
            id: id.cloned(),
        })
        .collect()
}

/// The heading of a credits section.
fn section_key(section: CreditSection) -> &'static str {
    match section {
        CreditSection::Performance => "song-credits-performance",
        CreditSection::Writing => "song-credits-writing",
        CreditSection::Production => "song-credits-production",
        CreditSection::Source => "song-credits-sources",
    }
}

/// A role in the user's language when Oto knows it, and as the provider wrote it otherwise,
/// which for Apple Music is already the storefront's language.
fn role_label(role: &str) -> String {
    let key = match role.to_ascii_lowercase().as_str() {
        "main artist" | "primary artist" => "song-role-main-artist",
        "featured artist" => "song-role-featured-artist",
        "performer" => "song-role-performer",
        "remixer" => "song-role-remixer",
        "actor" => "song-role-actor",
        "conductor" => "song-role-conductor",
        "orchestra" => "song-role-orchestra",
        "composer" => "song-role-composer",
        "lyricist" => "song-role-lyricist",
        "writer" | "songwriter" => "song-role-writer",
        "arranger" => "song-role-arranger",
        "producer" => "song-role-producer",
        "co-producer" | "co producer" => "song-role-co-producer",
        "mixer" | "mixing engineer" => "song-role-mixing-engineer",
        "mastering engineer" => "song-role-mastering-engineer",
        "recording engineer" => "song-role-recording-engineer",
        "engineer" => "song-role-engineer",
        "publisher" | "music publisher" => "song-role-publisher",
        "assistant engineer" => "song-role-assistant-engineer",
        "executive producer" => "song-role-executive-producer",
        "vocalist" | "vocals" | "lead vocalist" => "song-role-vocalist",
        "background vocalist" | "background vocals" => "song-role-background-vocalist",
        "programmer" | "programming" => "song-role-programmer",
        "soloist" => "song-role-soloist",
        "choir" | "chorus" => "song-role-choir",
        "chorus master" => "song-role-chorus-master",
        "concert master" | "concertmaster" => "song-role-concertmaster",
        _ => return role.to_owned(),
    };
    i18n::lookup(key, None).to_string()
}
