use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use gpui::{App, Context, Entity, EventEmitter, Task};
use music::features::PlaylistOrder;
use music::{
    Album, AlbumCatalogue, AlbumDetail, ArtistRef, Contributor, Playlist, PlaylistDetail,
    ReleaseType, SavedArtist, Track,
};
use tokio::task::AbortHandle;

use crate::catalog::{CatalogSource, album_release_ended};
use crate::{
    Io, Library, LibraryEvent, Network, Outcome, Session, SessionEvent, SessionState, Shelf,
    Sonora, Toasts, join, mosaic,
};

/// How long a released album waits before asking again while its provider still holds tracks
/// back.
const RELEASE_RETRY: Duration = Duration::from_secs(30);
/// How many times a released album is fetched again before the page settles for what it has.
const RELEASE_TRIES: u32 = 10;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Collection {
    Album,
    Playlist,
}

enum Loaded {
    Album(Arc<AlbumDetail>),
    Playlist(Arc<PlaylistDetail>),
}

/// What a playlist page found to open with before asking the provider page by page.
enum Opening {
    /// The page kept after the last whole read, read again behind it.
    Kept(PlaylistDetail),
    /// A whole read made while the pointer rested on a link to the playlist.
    Read(PlaylistDetail),
    /// Nothing, so the provider is asked as usual.
    Unread,
}

/// Whether the tracks on a page can be dragged into a new order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reorder {
    /// Not a playlist the listener edits, or one not fully loaded yet, so there is no order of
    /// theirs to change.
    Off,
    /// The listener's own playlist, on a provider that keeps no order Sonora can change. A
    /// move is turned away with a message rather than kept on this device alone.
    Unsupported,
    /// The listener's playlist whose provider orders it by its own rules, as a Navidrome smart
    /// playlist sorts by its rules. A move is turned away with a message naming the rules.
    Ruled,
    /// The rows can be moved, and the provider keeps the new order.
    On,
}

impl Reorder {
    /// What a playlist page allows, from the playlist, whether its provider keeps a new order and
    /// whether every page of it is loaded, since a move is counted against the whole playlist.
    pub fn of(playlist: Option<&Playlist>, ordered: bool, whole: bool) -> Self {
        let Some(playlist) = playlist else {
            return Self::Off;
        };
        if !playlist.owned && !playlist.collaborative {
            return Self::Off;
        }
        if playlist.read_only {
            return Self::Ruled;
        }
        match (ordered, whole) {
            (false, _) => Self::Unsupported,
            (true, true) => Self::On,
            (true, false) => Self::Off,
        }
    }
}

/// The rows a playlist page leaves out while their removal waits for its toast to go, each
/// with the place it had among the rows still shown when it left.
#[derive(Default)]
struct Withheld(Vec<(usize, Track)>);

impl Withheld {
    /// Appends `rows` to `shown`, keeping back the ones whose track `hidden` names.
    fn keep_back(
        &mut self,
        shown: &mut Vec<Track>,
        rows: impl IntoIterator<Item = Track>,
        hidden: &HashSet<String>,
    ) {
        for row in rows {
            match row.id.as_deref().is_some_and(|id| hidden.contains(id)) {
                true => self.0.push((shown.len(), row)),
                false => shown.push(row),
            }
        }
    }

    /// Puts the kept-back rows of `tracks` into `shown` where they were. Every row goes back,
    /// the last one kept back first so each place counts the rows it was counted with, and the
    /// rows of other tracks are then kept back again from the whole list. A place past the end
    /// of `shown`, left by rows that went since, lands at the end.
    fn restore(&mut self, shown: &mut Vec<Track>, tracks: &HashSet<String>) {
        let mut still = HashSet::new();
        for (place, row) in self.0.drain(..).rev() {
            if let Some(id) = row.id.as_deref().filter(|id| !tracks.contains(*id)) {
                still.insert(id.to_owned());
            }
            shown.insert(place.min(shown.len()), row);
        }
        let rows = std::mem::take(shown);
        self.keep_back(shown, rows, &still);
    }

    /// Lets go of the rows of `tracks`, which the provider has dropped.
    fn forget(&mut self, tracks: &HashSet<String>) {
        self.0
            .retain(|(_, row)| !row.id.as_deref().is_some_and(|id| tracks.contains(id)));
    }
}

pub struct Header {
    pub kind: Collection,
    /// What kind of release an album is, `None` for a playlist.
    pub release: Option<ReleaseType>,
    pub title: String,
    pub artist: Option<String>,
    pub artist_refs: Vec<ArtistRef>,
    pub owner: Option<Contributor>,
    pub release_date: Option<String>,
    /// The instant the album's countdown ends, in Unix seconds.
    pub release_at: Option<i64>,
    /// The owner's name when the provider gives no id to link it to.
    pub owner_name: Option<String>,
    /// Zero when the provider does not report a count.
    pub track_count: u32,
    pub cover: Option<String>,
}

/// Signals that a local album no longer has a page after the library changes
/// or that it never existed because the opened file is not in the library.
pub enum DetailEvent {
    AlbumGone(String),
}

pub struct Detail {
    id: Option<String>,
    header: Option<Header>,
    kind: Option<Collection>,
    album: Option<Album>,
    playlist: Option<Playlist>,
    tracks: Vec<Track>,
    /// Rows of the playlist left out of `tracks` while an Undo can still bring them back.
    withheld: Withheld,
    continuation: Option<String>,
    also_like: Vec<Album>,
    more_by: bool,
    similar: Vec<SavedArtist>,
    loading: bool,
    loading_more: bool,
    loaded: bool,
    filling: bool,
    error: Option<String>,
    session: Entity<Session>,
    library: Entity<Library>,
    io: Io,
    task: Option<Task<()>>,
    request: Option<AbortHandle>,
    fill: Option<Task<()>>,
    filling_request: Option<AbortHandle>,
    mosaic: Option<Task<()>>,
    /// The quiet reload of an album whose countdown just ended.
    release: Option<Task<()>>,
    /// How many quiet reloads the released album has had.
    release_tries: u32,
    /// Whether a load of the playlist was put off while its new order waits to be written, so it
    /// runs once the order is written.
    reload_after_order: bool,
    /// Whether the rows are the kept copy, or the rows from before a change, while the whole
    /// playlist is read again behind them. They play, and edits wait for the fresh rows.
    stale: bool,
}

impl EventEmitter<DetailEvent> for Detail {}

impl Detail {
    pub fn new(
        session: Entity<Session>,
        library: Entity<Library>,
        io: Io,
        cx: &mut Context<Self>,
    ) -> Self {
        cx.subscribe(&session, |this, _, event, cx| match event {
            SessionEvent::SignedOut => {
                if !this.id.as_deref().is_some_and(music::is_local_id) {
                    this.clear();
                    cx.notify();
                }
            }
            SessionEvent::SignedIn => {
                if let (Some(kind), Some(id)) = (
                    this.kind,
                    this.id.clone().filter(|id| !music::is_local_id(id)),
                ) {
                    this.clear();
                    match kind {
                        Collection::Album => this.open_album(&id, cx),
                        Collection::Playlist => this.open_playlist(&id, cx),
                    }
                }
            }
            SessionEvent::Reconnected | SessionEvent::WentOffline => {}
            SessionEvent::LocalChanged => {
                if let (Some(kind), Some(id)) = (
                    this.kind,
                    this.id.clone().filter(|id| music::is_local_id(id)),
                ) {
                    this.clear();
                    match kind {
                        Collection::Album => this.open_album(&id, cx),
                        Collection::Playlist => this.open_playlist(&id, cx),
                    }
                }
            }
        })
        .detach();

        // A page that opened while the account was still signing back in waits for it. Once the
        // session settles anywhere but signed in, there is nothing coming to wait for.
        cx.observe(&session, |this, session, cx| {
            let restoring = matches!(session.read(cx).state(), SessionState::Restoring);
            if this.loading && this.task.is_none() && !restoring {
                this.loading = false;
                cx.notify();
            }
        })
        .detach();

        cx.subscribe(&library, |this, library, event, cx| match event {
            LibraryEvent::PlaylistGone(id) if this.id.as_deref() == Some(id.as_str()) => {
                this.clear();
                cx.notify();
            }
            LibraryEvent::TrackAdded { playlist } | LibraryEvent::PlaylistChanged(playlist)
                if this.id.as_deref() == Some(playlist.as_str()) =>
            {
                // a load now would show the order the provider kept over the moves still on
                // their way, so it waits for them
                match library.read(cx).reordering(playlist) {
                    true => this.reload_after_order = true,
                    false => this.load(Collection::Playlist, playlist.clone(), false, cx),
                }
            }
            LibraryEvent::PlaylistReordered(playlist)
                if this.id.as_deref() == Some(playlist.as_str())
                    && this.reload_after_order
                    && !library.read(cx).reordering(playlist) =>
            {
                this.load(Collection::Playlist, playlist.clone(), false, cx);
            }
            LibraryEvent::ReorderFailed(playlist)
                if this.id.as_deref() == Some(playlist.as_str()) =>
            {
                this.load(Collection::Playlist, playlist.clone(), false, cx);
            }
            LibraryEvent::TracksHeld { playlist, tracks }
                if this.id.as_deref() == Some(playlist.as_str()) =>
            {
                let held: HashSet<String> = tracks.iter().cloned().collect();
                let rows = std::mem::take(&mut this.tracks);
                this.withheld.keep_back(&mut this.tracks, rows, &held);
                cx.notify();
            }
            LibraryEvent::TracksRestored { playlist, tracks }
                if this.id.as_deref() == Some(playlist.as_str()) =>
            {
                let restored: HashSet<String> = tracks.iter().cloned().collect();
                this.withheld.restore(&mut this.tracks, &restored);
                this.keep_page(cx);
                cx.notify();
            }
            LibraryEvent::TracksDropped { playlist, tracks }
                if this.id.as_deref() == Some(playlist.as_str()) =>
            {
                let dropped: HashSet<String> = tracks.iter().cloned().collect();
                this.withheld.forget(&dropped);
                this.tracks
                    .retain(|shown| !shown.id.as_deref().is_some_and(|id| dropped.contains(id)));
                this.keep_page(cx);
                cx.notify();
            }
            LibraryEvent::TracksHidden(ids) => {
                let before = this.tracks.len();
                this.tracks
                    .retain(|track| !track.id.as_ref().is_some_and(|id| ids.contains(id)));
                if this.tracks.len() != before {
                    cx.notify();
                }
            }
            _ => {}
        })
        .detach();

        cx.observe(&library, |this, library, cx| {
            let Some(id) = this.id.clone() else {
                return;
            };
            let Some(mut playlist) = library.read(cx).playlist(&id).cloned() else {
                return;
            };
            if playlist.cover.is_none() {
                playlist.cover = this.playlist.as_ref().and_then(|shown| shown.cover.clone());
            }
            // Deezer's library listing names no owner, so the one the page loaded stays.
            if playlist.owner.is_empty()
                && let Some(shown) = this.playlist.as_ref()
            {
                playlist.owner.clone_from(&shown.owner);
            }
            if this.playlist.as_ref() == Some(&playlist) {
                return;
            }
            this.header = Some(playlist_header(&playlist));
            this.playlist = Some(playlist);
            cx.notify();
        })
        .detach();

        Self {
            id: None,
            header: None,
            kind: None,
            album: None,
            playlist: None,
            tracks: Vec::new(),
            withheld: Withheld::default(),
            continuation: None,
            also_like: Vec::new(),
            more_by: false,
            similar: Vec::new(),
            loading: false,
            loading_more: false,
            loaded: false,
            filling: false,
            error: None,
            session,
            library,
            io,
            task: None,
            request: None,
            fill: None,
            filling_request: None,
            mosaic: None,
            reload_after_order: false,
            release: None,
            release_tries: 0,
            stale: false,
        }
    }

    pub fn id(&self) -> Option<&str> {
        self.id.as_deref()
    }

    /// Whether the page is an album or a playlist, known from the moment it opens, before its
    /// header arrives.
    pub fn kind(&self) -> Option<Collection> {
        self.kind
    }

    pub fn header(&self) -> Option<&Header> {
        self.header.as_ref()
    }

    pub fn album(&self) -> Option<&Album> {
        self.album.as_ref()
    }

    pub fn playlist(&self) -> Option<&Playlist> {
        self.playlist.as_ref()
    }

    pub fn tracks(&self) -> &[Track] {
        &self.tracks
    }

    /// What the provider lists as related to the page's album, with more from the same
    /// artist first and similar artists' releases topping the rail up, filled in behind
    /// the tracks.
    pub fn also_like(&self) -> &[Album] {
        &self.also_like
    }

    /// True when every release in `also_like` shares an artist with the page's album, so
    /// the rail holds more by that artist rather than suggestions.
    pub fn more_by(&self) -> bool {
        self.more_by
    }

    /// The artists the provider lists as similar to the page's artist, filling its own rail.
    pub fn similar(&self) -> &[SavedArtist] {
        &self.similar
    }

    /// Whether the recommendations are still on their way, after the tracks have already
    /// put the page up.
    pub fn is_filling(&self) -> bool {
        self.filling
    }

    pub fn is_loading(&self) -> bool {
        self.loading
    }

    /// Appends provider pages in sequence while keeping the first page immediately usable.
    fn load_more(&mut self, cx: &mut Context<Self>) {
        if self.loading_more {
            return;
        }
        let Some(continuation) = self.continuation.clone() else {
            return;
        };
        let Some(id) = self.id.as_deref() else {
            return;
        };
        let Some(catalog) = self.session.read(cx).catalog(id) else {
            return;
        };

        self.loading_more = true;
        cx.notify();

        let request = self
            .io
            .spawn(async move { catalog.playlist_continuation(&continuation).await });
        self.request = Some(request.abort_handle());
        self.task = Some(cx.spawn(async move |this, cx| {
            let loaded = join(request).await;
            this.update(cx, |this, cx| {
                this.loading_more = false;
                this.request = None;
                match loaded {
                    Ok((tracks, continuation)) => {
                        this.take_rows(tracks, cx);
                        this.continuation = continuation;
                        if let Some(playlist) = this.playlist.as_mut()
                            && playlist.track_count < this.tracks.len() as u32
                        {
                            playlist.track_count = this.tracks.len() as u32;
                            this.header = Some(playlist_header(playlist));
                        }
                        if this.continuation.is_none() {
                            this.keep_page(cx);
                        }
                        this.load_more(cx);
                    }
                    Err(error) => log::warn!("detail: cannot load more playlist tracks: {error:#}"),
                }
                cx.notify();
            })
            .ok();
        }));
    }

    /// Whether the page's rows can be moved into a new order.
    pub fn reorder(&self, cx: &App) -> Reorder {
        let Some(id) = self.id.as_deref() else {
            return Reorder::Off;
        };
        if self.kind != Some(Collection::Playlist) {
            return Reorder::Off;
        }
        let ordered = self
            .session
            .read(cx)
            .features_of(Shelf::of(id))
            .has::<dyn PlaylistOrder>();
        let offline = Network::lost(cx) && !music::is_local_id(id);
        let whole = self.loaded
            && !self.loading
            && !self.loading_more
            && self.continuation.is_none()
            && !self.stale
            && !offline;
        Reorder::of(self.playlist.as_ref(), ordered, whole)
    }

    /// Whether every row of the open playlist is already on the page, fresh.
    fn playlist_tracks_complete(&self) -> bool {
        self.kind == Some(Collection::Playlist)
            && self.loaded
            && !self.loading
            && !self.loading_more
            && self.continuation.is_none()
            && self.error.is_none()
            && !self.stale
    }

    /// Moves the playlist's row `from` to `to`, counted after the move, at once on the page,
    /// and answers whether it moved. The library writes the new order once the listener pauses,
    /// so several moves go to the provider as one change, and the page loads again if the
    /// provider refuses it. A page with a row that has no id cannot name what it shows, so it
    /// moves nothing.
    pub fn move_track(&mut self, from: usize, to: usize, cx: &mut Context<Self>) -> bool {
        if to >= self.tracks.len() {
            return false;
        }
        let gap = match to > from {
            true => to + 1,
            false => to,
        };
        self.move_tracks(&[from], gap, cx).is_some()
    }

    /// Moves the playlist's rows `rows` together into `gap`, the place before row `gap` counted
    /// before the move, and answers where the first of them landed. The rows keep their order
    /// among themselves, and the library writes the new order as one change, as a single move
    /// does.
    pub fn move_tracks(
        &mut self,
        rows: &[usize],
        gap: usize,
        cx: &mut Context<Self>,
    ) -> Option<usize> {
        if self.reorder(cx) != Reorder::On {
            return None;
        }
        if rows.iter().any(|&row| row >= self.tracks.len()) {
            return None;
        }
        let playlist_id = self.id.clone()?;
        let seen = self
            .tracks
            .iter()
            .map(|track| track.id.clone())
            .collect::<Option<Vec<String>>>()?;
        let mut wanted = seen.clone();
        let at = music::order::move_items(&mut wanted, rows, gap)?;
        self.library.update(cx, |library, cx| {
            library.reorder_playlist(playlist_id, seen, wanted, cx);
        });
        let landed = music::order::move_items(&mut self.tracks, rows, gap);
        debug_assert_eq!(landed, Some(at));
        self.keep_page(cx);
        cx.notify();
        Some(at)
    }

    pub fn remove_from_playlist(&mut self, track_id: String, cx: &mut Context<Self>) {
        self.remove_tracks_from_playlist(vec![track_id], cx);
    }

    /// Takes every copy of the named tracks out of the playlist on the page. The library is
    /// told about each row the page shows of them, so its count and Undo cover every copy.
    pub fn remove_tracks_from_playlist(&mut self, track_ids: Vec<String>, cx: &mut Context<Self>) {
        let Some(playlist_id) = self.id.clone() else {
            log::warn!("detail: cannot remove a track without a playlist");
            return;
        };
        if self
            .playlist
            .as_ref()
            .is_some_and(|playlist| playlist.read_only)
        {
            Toasts::show(Outcome::Info, "toast-playlist-ruled", cx);
            return;
        }
        let named: HashSet<&str> = track_ids.iter().map(String::as_str).collect();
        let mut rows: Vec<String> = self
            .tracks
            .iter()
            .filter_map(|track| track.id.clone())
            .filter(|id| named.contains(id.as_str()))
            .collect();
        let mut counted: HashSet<String> = rows.iter().cloned().collect();
        let unseen: Vec<String> = track_ids
            .iter()
            .filter(|id| counted.insert((*id).clone()))
            .cloned()
            .collect();
        rows.extend(unseen);
        self.library.update(cx, |library, cx| {
            library.remove_tracks_from_playlist(playlist_id, rows, cx);
        });
    }

    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    /// Loads what the page already shows again, which is how a screen retries after a failure.
    pub fn reload(&mut self, cx: &mut Context<Self>) {
        let (Some(kind), Some(id)) = (self.kind, self.id.clone()) else {
            return;
        };
        match kind {
            Collection::Album => self.open_album(&id, cx),
            Collection::Playlist => self.open_playlist(&id, cx),
        }
    }

    /// Drops the page and fetches it again from the provider, past the catalog cache, so it
    /// shows its loading state until the new header and rows land.
    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        let (Some(kind), Some(id)) = (self.kind, self.id.clone()) else {
            return;
        };
        self.clear();
        self.id = Some(id.clone());
        self.kind = Some(kind);
        self.load(kind, id, true, cx);
    }

    pub fn open_album(&mut self, id: &str, cx: &mut Context<Self>) {
        let library = self.library.read(cx);
        let known = library.album(id).cloned();
        let header = known.as_ref().map(album_header);
        if self.open(Collection::Album, id, header, cx) && !self.loaded {
            self.album = known;
        }
    }

    pub fn open_playlist(&mut self, id: &str, cx: &mut Context<Self>) {
        let mut known = self.library.read(cx).playlist(id).cloned();
        let header = known.as_ref().map(playlist_header);
        if !self.open(Collection::Playlist, id, header, cx) {
            return;
        }
        if self.loaded
            && let Some(known) = known.as_mut()
        {
            if known.cover.is_none() {
                known.cover = self
                    .playlist
                    .as_ref()
                    .and_then(|playlist| playlist.cover.clone());
            }
            self.header = Some(playlist_header(known));
        }
        self.playlist = known.or_else(|| self.playlist.take());
    }

    /// Fetches the album again once its countdown has ended. The header and rows stay on screen
    /// and the released copy replaces them when it lands, so the page never shows its loading
    /// state. Nothing happens while the countdown still runs.
    pub fn reload_released_album(&mut self, cx: &mut Context<Self>) {
        let Some(header) = self
            .header
            .as_mut()
            .filter(|header| album_release_ended(header.release_at))
        else {
            return;
        };
        header.release_at = None;
        self.release_tries = 0;
        self.reload_released(Duration::ZERO, cx);
        cx.notify();
    }

    /// Asks the provider for the released album after `wait`, and again every
    /// [`RELEASE_RETRY`] while some of its tracks still cannot play, up to [`RELEASE_TRIES`]
    /// times. A provider often unlocks the tracks a little after the announced instant.
    fn reload_released(&mut self, wait: Duration, cx: &mut Context<Self>) {
        let (Some(Collection::Album), Some(id)) = (self.kind, self.id.clone()) else {
            return;
        };
        let Some(catalog) = self.session.read(cx).catalog(&id) else {
            return;
        };
        let io = self.io.clone();
        self.release = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(wait).await;
            let request = io.spawn({
                let id = id.clone();
                async move {
                    catalog.invalidate_album(&id).await;
                    catalog.album(&id).await
                }
            });
            let loaded = join(request).await;

            this.update(cx, |this, cx| {
                if this.kind != Some(Collection::Album) || this.id.as_deref() != Some(&id) {
                    return;
                }
                match loaded {
                    Ok(detail) => this.adopt(Loaded::Album(detail), cx),
                    Err(error) => log::warn!("detail: cannot reload a released album: {error:#}"),
                }
                this.release_tries += 1;
                let held = this.tracks.iter().any(|track| !track.playable);
                if held && this.release_tries < RELEASE_TRIES {
                    this.reload_released(RELEASE_RETRY, cx);
                }
                cx.notify();
            })
            .ok();
        }));
    }

    fn open(
        &mut self,
        kind: Collection,
        id: &str,
        known: Option<Header>,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.shows(kind, id) {
            self.reload_released_album(cx);
            return false;
        }

        self.clear();
        self.id = Some(id.to_owned());
        self.kind = Some(kind);
        self.header = known;
        // a kept or cached copy holds the order from before moves still on their way
        self.reload_after_order = self.library.read(cx).reordering(id);

        // With no network, or none allowed, a downloaded page opens from its kept copy.
        let offline = Network::lost(cx) && !music::is_local_id(id);
        let catalog = self.session.read(cx).catalog(id).filter(|_| !offline);
        let Some(catalog) = catalog else {
            if let Some(kept) = kept(kind, id, cx) {
                self.adopt(kept, cx);
            } else if music::is_local_id(id) {
                // No local library exists at all, so the page can never come.
                self.clear();
                cx.emit(DetailEvent::AlbumGone(id.to_owned()));
                cx.notify();
                return true;
            }
            // Signing back in reopens the page, so until then it reads as loading.
            let restoring = matches!(self.session.read(cx).state(), SessionState::Restoring);
            self.loading = restoring && !offline && self.tracks.is_empty();
            cx.notify();
            return true;
        };
        let cached = match kind {
            Collection::Album => catalog.peek_album(id).map(Loaded::Album),
            Collection::Playlist => catalog.peek_playlist(id).map(Loaded::Playlist),
        };
        if let Some(cached) = cached {
            self.adopt(cached, cx);
            cx.notify();
            return true;
        }

        self.load(kind, id.to_owned(), false, cx);
        true
    }

    /// Fetches the page from the catalog. A `fresh` load drops the cached page first, and an
    /// album's rails with it, so the provider is asked again.
    fn load(&mut self, kind: Collection, id: String, fresh: bool, cx: &mut Context<Self>) {
        let Some(catalog) = self.session.read(cx).catalog(&id) else {
            cx.notify();
            return;
        };
        self.reload_after_order = self.library.read(cx).reordering(&id);
        self.error = None;
        self.stale = false;
        match kind {
            Collection::Playlist if !self.tracks.is_empty() => self.renew(id, catalog, cx),
            Collection::Playlist if !fresh => self.open_kept(id, catalog, cx),
            _ => self.fetch(kind, id, fresh, catalog, cx),
        }
    }

    /// Opens a playlist from the page kept after its last whole read and reads it again behind
    /// that. With no kept page it waits for a read made ahead of the press when one is on its
    /// way, and otherwise asks the provider as usual.
    fn open_kept(&mut self, id: String, catalog: Arc<CatalogSource>, cx: &mut Context<Self>) {
        self.loading = true;
        cx.notify();
        let read = self.io.spawn({
            let (catalog, id) = (catalog.clone(), id.clone());
            async move {
                if let Some(kept) = catalog.kept_playlist(&id).await {
                    return Ok(Opening::Kept(kept));
                }
                match catalog.reading_ahead(&id) {
                    true => catalog.renew_playlist(&id).await.map(Opening::Read),
                    false => Ok(Opening::Unread),
                }
            }
        });
        self.request = Some(read.abort_handle());
        self.task = Some(cx.spawn(async move |this, cx| {
            let opened = join(read).await.unwrap_or(Opening::Unread);
            this.update(cx, |this, cx| {
                if this.id.as_deref() != Some(&id) {
                    return;
                }
                this.request = None;
                match opened {
                    Opening::Kept(kept) => {
                        this.loading = false;
                        this.adopt(Loaded::Playlist(Arc::new(kept)), cx);
                        this.renew(id, catalog, cx);
                    }
                    Opening::Read(whole) => {
                        this.loading = false;
                        this.adopt(Loaded::Playlist(Arc::new(whole)), cx);
                        cx.notify();
                    }
                    Opening::Unread => this.fetch(Collection::Playlist, id, false, catalog, cx),
                }
            })
            .ok();
        }));
    }

    /// Reads the whole playlist behind the rows the page shows, which stay playable, and puts
    /// it in their place once every row is in. A read made while the pointer rested on a link to
    /// the playlist stands in for it. A failure leaves the rows as they are.
    fn renew(&mut self, id: String, catalog: Arc<CatalogSource>, cx: &mut Context<Self>) {
        self.loading = false;
        self.stale = true;
        cx.notify();
        let request = self
            .io
            .spawn(async move { catalog.renew_playlist(&id).await });
        self.request = Some(request.abort_handle());
        self.task = Some(cx.spawn(async move |this, cx| {
            let loaded = join(request).await;
            this.update(cx, |this, cx| {
                this.request = None;
                match crate::settled(loaded, cx) {
                    Ok(detail) => {
                        this.stale = false;
                        this.adopt(Loaded::Playlist(Arc::new(detail)), cx);
                    }
                    Err(reason) => log::warn!("detail: cannot load the playlist again: {reason}"),
                }
                cx.notify();
            })
            .ok();
        }));
    }

    /// Keeps the playlist for the next time it opens once the page holds every row of it,
    /// fresh, which is after it listed the playlist to the end or changed it.
    fn keep_page(&self, cx: &App) {
        let (Some(id), Some(playlist)) = (self.id.as_deref(), self.playlist.clone()) else {
            return;
        };
        if !self.playlist_tracks_complete() {
            return;
        }
        let Some(catalog) = self.session.read(cx).catalog(id) else {
            return;
        };
        let tracks = self.tracks.clone();
        drop(
            self.io
                .spawn(async move { catalog.keep_playlist(playlist, tracks).await }),
        );
    }

    /// Asks the provider for the page, showing the loading state until it lands. A playlist
    /// shows its first rows as the provider sends them.
    fn fetch(
        &mut self,
        kind: Collection,
        id: String,
        fresh: bool,
        catalog: Arc<CatalogSource>,
        cx: &mut Context<Self>,
    ) {
        self.loading = true;
        cx.notify();

        let local = music::is_local_id(&id)
            .then(|| self.session.read(cx).local_client())
            .flatten();
        let request = self.io.spawn({
            let id = id.clone();
            async move {
                match kind {
                    Collection::Album => {
                        if let Some(client) = local
                            && !client
                                .all_albums()
                                .await?
                                .iter()
                                .any(|album| album.id == id)
                        {
                            return Ok(None);
                        }
                        if fresh {
                            catalog.invalidate_album(&id).await;
                            catalog.invalidate_album_catalogue(&id).await;
                        }
                        catalog.album(&id).await.map(Loaded::Album).map(Some)
                    }
                    Collection::Playlist => {
                        if fresh {
                            catalog.invalidate_playlist(&id).await;
                        }
                        catalog.playlist(&id).await.map(Loaded::Playlist).map(Some)
                    }
                }
            }
        });
        self.request = Some(request.abort_handle());

        self.task = Some(cx.spawn(async move |this, cx| {
            let loaded = join(request).await;

            this.update(cx, |this, cx| {
                this.loading = false;
                this.request = None;
                match crate::settled(loaded, cx) {
                    Ok(Some(detail)) => {
                        this.adopt(detail, cx);
                        this.keep_page(cx);
                    }
                    Ok(None) => {
                        this.clear();
                        cx.emit(DetailEvent::AlbumGone(id));
                    }
                    Err(reason) => match kept(kind, &id, cx) {
                        Some(kept) => this.adopt(kept, cx),
                        None => this.error = Some(reason),
                    },
                }
                cx.notify();
            })
            .ok();
        }));
    }

    /// Reuses a library cover or disk mosaic when the provider's playlist has no usable cover.
    /// Each cover is checked on its own, so a mosaic deleted from disk gives way to the next.
    fn playlist_cover(&self, playlist: &Playlist, cx: &Context<Self>) -> Option<String> {
        let cache = mosaic::cache();
        let known = self.library.read(cx).playlist(&playlist.id);
        [
            playlist.cover.as_ref(),
            known.and_then(|known| known.cover.as_ref()),
        ]
        .into_iter()
        .flatten()
        .find(|cover| cache.available(cover))
        .cloned()
        .or_else(|| cache.cached(&playlist.id, playlist.track_count))
    }

    fn paint_mosaic(&mut self, playlist: &Playlist, tracks: &[Track], cx: &mut Context<Self>) {
        let covers = music::distinct_covers(tracks, mosaic::TILES);
        if covers.len() < mosaic::TILES {
            return;
        }

        let id = playlist.id.clone();
        let stamp = playlist.track_count;
        let io = self.io.clone();
        let http = cx.http_client();
        self.mosaic = Some(cx.spawn(async move |this, cx| {
            let built =
                join(io.spawn(async move { mosaic::build(http, &id, stamp, covers).await })).await;

            this.update(cx, |this, cx| match built {
                Ok(cover) => {
                    if let Some(header) = this.header.as_mut() {
                        header.cover = Some(cover.clone());
                    }
                    if let Some(playlist) = this.playlist.as_mut() {
                        playlist.cover = Some(cover);
                    }
                    cx.notify();
                }
                Err(error) => log::warn!("detail: cannot build a mosaic: {error:#}"),
            })
            .ok();
        }));
    }

    fn shows(&self, kind: Collection, id: &str) -> bool {
        let same = self.kind == Some(kind) && self.id.as_deref() == Some(id);
        same && (self.loading || self.loaded)
    }

    fn adopt(&mut self, loaded: Loaded, cx: &mut Context<Self>) {
        match loaded {
            Loaded::Album(detail) => {
                let mut header = album_header(&detail.album);
                header.release_at = detail.release_at;
                self.header = Some(header);
                self.album = Some(detail.album.clone());
                self.tracks = detail
                    .tracks
                    .iter()
                    .filter(|track| {
                        !track
                            .id
                            .as_deref()
                            .is_some_and(|id| self.library.read(cx).local_track_hidden(id))
                    })
                    .cloned()
                    .collect();
                self.continuation = None;
                self.fill(cx);
            }
            Loaded::Playlist(detail) => {
                let mut playlist = detail.playlist.clone();
                playlist.cover = self.playlist_cover(&playlist, cx);
                if playlist.cover.is_none() {
                    self.paint_mosaic(&playlist, &detail.tracks, cx);
                }
                self.header = Some(playlist_header(&playlist));
                self.playlist = Some(playlist);
                self.tracks.clear();
                self.withheld = Withheld::default();
                self.take_rows(detail.tracks.iter().cloned(), cx);
                self.continuation = detail.continuation.clone();
            }
        }
        self.loaded = true;
        self.load_more(cx);
    }

    /// Appends rows the provider listed for the playlist on the page, leaving out the ones
    /// whose removal waits for its toast to go.
    fn take_rows(&mut self, rows: impl IntoIterator<Item = Track>, cx: &App) {
        let hidden = match self.id.as_deref() {
            Some(id) => self.library.read(cx).withheld(id),
            None => HashSet::new(),
        };
        self.withheld.keep_back(&mut self.tracks, rows, &hidden);
    }

    fn clear(&mut self) {
        self.task = None;
        self.fill = None;
        if let Some(request) = self.request.take() {
            request.abort();
        }
        if let Some(request) = self.filling_request.take() {
            request.abort();
        }
        self.mosaic = None;
        self.release = None;
        self.release_tries = 0;
        self.stale = false;
        self.id = None;
        self.header = None;
        self.kind = None;
        self.album = None;
        self.playlist = None;
        self.tracks.clear();
        self.withheld = Withheld::default();
        self.continuation = None;
        self.also_like.clear();
        self.more_by = false;
        self.similar.clear();
        self.loading = false;
        self.loading_more = false;
        self.loaded = false;
        self.filling = false;
        self.error = None;
    }

    /// Asks the provider for the rest of an album page once its tracks are up: related
    /// releases, with more from the same artist and similar artists beside them. A provider
    /// that answers
    /// everything in `album` has nothing to add here and the page stays as it is.
    fn fill(&mut self, cx: &mut Context<Self>) {
        let Some(id) = self.id.clone() else {
            return;
        };
        let artist = self.album.as_ref().and_then(|album| {
            album
                .artist_refs
                .iter()
                .find_map(|artist| artist.id.clone())
        });
        let Some(catalog) = self.session.read(cx).catalog(&id) else {
            return;
        };
        if let Some(catalogue) = catalog.peek_album_catalogue(&id) {
            self.absorb(&catalogue);
            return;
        }

        self.filling = true;
        let request = self.io.spawn({
            let id = id.clone();
            async move { catalog.album_catalogue(&id, artist.as_deref()).await }
        });
        self.filling_request = Some(request.abort_handle());
        self.fill = Some(cx.spawn(async move |this, cx| {
            let filled = join(request).await;

            this.update(cx, |this, cx| {
                if this.id.as_deref() != Some(id.as_str()) {
                    return;
                }

                this.filling = false;
                this.filling_request = None;
                match filled {
                    Ok(catalogue) => this.absorb(&catalogue),
                    Err(error) => log::warn!("detail: cannot fill the page: {error:#}"),
                }
                cx.notify();
            })
            .ok();
        }));
    }

    /// Puts the catalogue over the tracks. Every list replaces what the page held, and
    /// an empty one leaves that part of the page alone.
    fn absorb(&mut self, catalogue: &AlbumCatalogue) {
        if catalogue.is_empty() {
            return;
        }
        if !catalogue.also_like.is_empty() {
            self.also_like = catalogue.also_like.clone();
            self.more_by = self
                .album
                .as_ref()
                .is_some_and(|page| self.also_like.iter().all(|album| album.shares_artist(page)));
        }
        if !catalogue.similar.is_empty() {
            self.similar = catalogue.similar.clone();
        }
    }
}

fn album_header(album: &Album) -> Header {
    Header {
        kind: Collection::Album,
        release: Some(album.release_type),
        title: album.name.clone(),
        artist: Some(album.artists.clone()),
        artist_refs: album.artist_refs.clone(),
        owner: None,
        release_date: match album.release_date.is_empty() {
            true => (album.year > 0).then(|| album.year.to_string()),
            false => Some(album.release_date.clone()),
        },
        release_at: None,
        owner_name: None,
        track_count: album.track_count,
        cover: album.cover_large.clone(),
    }
}

fn playlist_header(playlist: &Playlist) -> Header {
    let owner = match playlist.owner_id.is_empty() {
        true => None,
        false => Some(Contributor {
            id: playlist.owner_id.clone(),
            name: playlist.owner.clone(),
            avatar: None,
        }),
    };
    let owner_name = match owner.is_some() {
        true => None,
        false => Some(playlist.owner.clone()).filter(|name| !name.is_empty()),
    };

    Header {
        kind: Collection::Playlist,
        release: None,
        title: playlist.name.clone(),
        artist: None,
        artist_refs: Vec::new(),
        owner,
        release_date: None,
        release_at: None,
        owner_name,
        track_count: playlist.track_count,
        cover: playlist.cover.clone(),
    }
}

/// The downloaded copy of an album or playlist, which stands in for its page while the provider
/// is out of reach.
fn kept(kind: Collection, id: &str, cx: &App) -> Option<Loaded> {
    let downloads = cx.try_global::<Sonora>()?.downloads.read(cx);
    match kind {
        Collection::Album => downloads
            .album_detail(id)
            .map(|detail| Loaded::Album(Arc::new(detail))),
        Collection::Playlist => downloads
            .playlist_detail(id)
            .map(|detail| Loaded::Playlist(Arc::new(detail))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn playlist(owned: bool) -> Playlist {
        Playlist {
            id: "p".into(),
            name: "Mix".into(),
            owner: String::new(),
            owner_id: String::new(),
            owned,
            collaborative: false,
            blend: false,
            public: false,
            cover: None,
            cover_origin: music::CoverOrigin::Unknown,
            track_count: 3,
            modified_at: None,
            read_only: false,
        }
    }

    #[test]
    fn an_owned_playlist_moves_where_the_provider_keeps_order() {
        let owned = playlist(true);
        assert_eq!(Reorder::of(Some(&owned), true, true), Reorder::On);
    }

    #[test]
    fn a_provider_without_playlist_writes_shows_the_read_only_state() {
        let owned = playlist(true);
        assert_eq!(Reorder::of(Some(&owned), false, true), Reorder::Unsupported);
        assert_eq!(
            Reorder::of(Some(&owned), false, false),
            Reorder::Unsupported
        );
    }

    #[test]
    fn a_followed_or_half_loaded_playlist_does_not_move() {
        let followed = playlist(false);
        assert_eq!(Reorder::of(Some(&followed), true, true), Reorder::Off);
        let owned = playlist(true);
        assert_eq!(Reorder::of(Some(&owned), true, false), Reorder::Off);
        assert_eq!(Reorder::of(None, true, true), Reorder::Off);

        let mut shared = playlist(false);
        shared.collaborative = true;
        assert_eq!(Reorder::of(Some(&shared), true, true), Reorder::On);
    }

    #[test]
    fn an_undone_removal_puts_rows_back_in_their_places() {
        let row = |name: &str| Track {
            id: Some(name.to_owned()),
            ..Default::default()
        };
        let names = |rows: &[Track]| -> Vec<String> {
            rows.iter()
                .filter_map(|row| row.id.as_deref().map(str::to_owned))
                .collect()
        };
        let set = |ids: &[&str]| ids.iter().map(|&id| id.to_owned()).collect();
        let mut withheld = Withheld::default();
        let mut shown = Vec::new();
        let listed = ["a", "b", "c", "d", "e", "c"].map(row);
        withheld.keep_back(&mut shown, listed, &set(&["c"]));
        assert_eq!(names(&shown), ["a", "b", "d", "e"]);

        // a second removal while the toast is up, counted from the rows left by the first
        let rows = std::mem::take(&mut shown);
        withheld.keep_back(&mut shown, rows, &set(&["a", "e"]));
        assert_eq!(names(&shown), ["b", "d"]);

        // re-adding the first removed track alone puts it back among the rows still shown
        withheld.restore(&mut shown, &set(&["c"]));
        assert_eq!(names(&shown), ["b", "c", "d", "c"]);

        withheld.restore(&mut shown, &set(&["a", "e"]));
        assert_eq!(names(&shown), ["a", "b", "c", "d", "e", "c"]);
    }
}
