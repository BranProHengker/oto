use std::cell::OnceCell;
use std::collections::{HashMap, HashSet, hash_map};
use std::future::Future;
use std::hash::{BuildHasherDefault, DefaultHasher, Hash, Hasher};
use std::ops::{Deref, DerefMut};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::Context as _;
use gpui::{App, Context, Entity, SharedString, Task};
use music::features::{
    EditableLibrary, Pins, PlaylistCovers, PlaylistFiles, PlaylistOrder, PlaylistVisibility,
    SmartPlaylists, SongArrival,
};
use music::{
    Album, Arrival, Catalog, Feature, ImportedPlaylist, MediaKind, MusicApi, Page, Pages, Playlist,
    PlaylistDetail, SavedArtist, Shape, Track,
};
use tokio::sync::{Semaphore, oneshot};
use tokio::task::AbortHandle;

use crate::session::folder_name;
use crate::snapshot::{Kind, Remembered, Snapshots};
use crate::{
    Io, Network, Outcome, Session, SessionEvent, SessionState, Target, Toast, Toasts, join, mosaic,
};

const FATAL: [LibraryPart; 3] = [
    LibraryPart::Tracks,
    LibraryPart::Playlists,
    LibraryPart::Albums,
];
const FATAL_LOCAL: [LibraryPart; 2] = [LibraryPart::Tracks, LibraryPart::Albums];
/// The minimum number of rows a swap or snapshot write must handle to request a heap trim.
const TRIM_ROWS: usize = 2_000;
/// How often the pins are read again from a provider that does not say when they change.
const PIN_POLL: Duration = Duration::from_secs(60);
/// How long the listener can pause between moves in a playlist before its new order is written.
const REORDER_PAUSE: Duration = Duration::from_millis(1200);
/// How soon a new order waiting on another playlist change tries again.
const REORDER_RETRY: Duration = Duration::from_millis(300);
/// How long a pause in the favorite answers waits before the library announces it, so
/// favoriting many items at once announces once instead of once per item.
const SETTLE_PAUSE: Duration = Duration::from_millis(100);
/// How long a refresh waits on a library load under way before it takes the load for stalled
/// and starts another. A whole library that Apple answers slowly still lands well within it.
const LOAD_PATIENCE: Duration = Duration::from_secs(60);
/// How often a refresh waiting on a load looks whether that load has ended.
const LOAD_CHECK: Duration = Duration::from_millis(250);

/// Lets a few playlists have their contents or mosaic covers read at a time. A library asks for
/// all of its playlists at once. Each read holds every track of its playlist until it is cut down,
/// and unchecked reads would spend the provider's request budget before the liked songs load.
static READS: Semaphore = Semaphore::const_new(4);

/// Which provider a library page, an id or a playlist belongs to. The streaming shelf follows
/// the signed-in provider; the local shelf follows the imported folder.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Shelf {
    Streaming,
    Local,
}

impl Shelf {
    /// The shelf an id belongs to, by its prefix.
    pub fn of(id: &str) -> Self {
        match music::is_local_id(id) {
            true => Self::Local,
            false => Self::Streaming,
        }
    }

    pub fn local(self) -> bool {
        self == Self::Local
    }

    /// What a log line calls the shelf.
    fn name(self) -> &'static str {
        match self {
            Self::Streaming => "streaming",
            Self::Local => "local",
        }
    }

    fn slot(self) -> usize {
        match self {
            Self::Streaming => 0,
            Self::Local => 1,
        }
    }

    /// The parts whose joint failure marks the whole shelf failed, rather than one problem.
    fn fatal(self) -> &'static [LibraryPart] {
        match self {
            Self::Streaming => &FATAL,
            Self::Local => &FATAL_LOCAL,
        }
    }
}

/// Everything the library holds for one shelf. On a `Shape::Saved` shelf the lists in `state`
/// are the favorites; on a `Shape::Catalog` shelf they are the whole catalog and `starred`
/// carries the favorites beside them.
struct Held {
    shape: Shape,
    /// Which end of the provider's song list holds the latest addition, when that list has no
    /// dates. A song added here goes in at that end, so it sits where a reload would put it.
    arrival: Option<Arrival>,
    state: LibraryState,
    awaited: Vec<LibraryPart>,
    /// How many rows each part will have once it has all arrived, for the parts whose
    /// provider said so on the first page. Absent, the rows so far are the count.
    expected: HashMap<LibraryPart, usize>,
    /// The parts whose rows come from the last run's snapshot rather than from this run's
    /// provider. The part's real rows replace them once they have all arrived.
    stale: HashSet<LibraryPart>,
    starred: Starred,
    /// Keeps the latest pending favorite edit per track in request order, with `None` for removal.
    /// A load reapplies these edits and takes over once it can read the confirmed changes.
    edits: Vec<(String, Option<Track>)>,
    /// Whether the favorite songs of a `Shape::Catalog` shelf are still being read.
    starring: bool,
    tasks: Vec<Task<()>>,
    /// When the last load started, so a refresh can tell a load worth waiting for from one
    /// that has stalled.
    started: Option<Instant>,
    /// The refresh asked for while a load was under way, which runs once that load ends.
    again: Option<Task<()>>,
}

impl Held {
    fn empty(shape: Shape) -> Self {
        Self {
            shape,
            arrival: None,
            state: LibraryState::Empty,
            awaited: Vec::new(),
            expected: HashMap::new(),
            stale: HashSet::new(),
            starred: Starred::default(),
            edits: Vec::new(),
            starring: false,
            tasks: Vec::new(),
            started: None,
            again: None,
        }
    }

    /// Whether a load is still reading from the provider and young enough to wait for. One
    /// older than [`LOAD_PATIENCE`] has likely stalled on a dead connection, so a refresh
    /// replaces it instead.
    fn loading(&self) -> bool {
        self.started
            .is_some_and(|started| started.elapsed() < LOAD_PATIENCE)
            && self.tasks.iter().any(|task| !task.is_ready())
    }

    /// Whether a load that may replace the favorite songs is under way, which is when the
    /// changes made to them have to be laid over what it reads.
    fn reading_favorites(&self) -> bool {
        match self.shape {
            Shape::Saved => self.awaited.contains(&LibraryPart::Tracks),
            Shape::Catalog(_) => self.starring,
        }
    }

    /// Lays the recorded favorite changes over the favorite tracks that a load has just
    /// replaced, then forgets them. The shelf shows the change the listener made rather than
    /// the provider's list from before it. Nothing happens while the favorites are not there
    /// to amend, and the changes are dropped all the same, since a load that failed leaves
    /// the cache as the optimistic change already left it. On a list without dates a song
    /// favorited again moves to the newest end, even when the load still lists it where it was.
    fn reapply_edits(&mut self) {
        let undated = self.arrival;
        let arrival = undated.unwrap_or(Arrival::OldestFirst);
        let edits = std::mem::take(&mut self.edits);
        let Some(favorites) = self.favorites_mut() else {
            return;
        };
        for (id, edit) in edits {
            let tracks = &mut *favorites.tracks;
            let held = |track: &Track| track.id.as_deref() == Some(id.as_str());
            match (edit, tracks.iter().position(held), undated) {
                (Some(track), None, _) => arrival.admit(tracks, track),
                (Some(_), Some(at), Some(arrival)) => {
                    let row = tracks.remove(at);
                    arrival.admit(tracks, row);
                }
                (Some(_), Some(_), None) => {}
                (None, _, _) => tracks.retain(|track| !held(track)),
            }
        }
    }

    fn clear(&mut self, shape: Shape) {
        *self = Self::empty(shape);
    }

    fn ready(&self) -> Option<&Ready> {
        match &self.state {
            LibraryState::Ready(ready) => Some(ready),
            _ => None,
        }
    }

    fn ready_mut(&mut self) -> Option<&mut Ready> {
        match &mut self.state {
            LibraryState::Ready(ready) => Some(ready),
            _ => None,
        }
    }

    /// The favorites of each kind, wherever the shape keeps them.
    fn favorites(&self) -> Option<Favorites<'_>> {
        match self.shape {
            Shape::Saved => {
                let ready = self.ready()?;
                Some(Favorites {
                    tracks: &ready.tracks,
                    albums: &ready.albums,
                    artists: &ready.artists,
                })
            }
            Shape::Catalog(_) => Some(Favorites {
                tracks: &self.starred.tracks,
                albums: &self.starred.albums,
                artists: &self.starred.artists,
            }),
        }
    }

    fn favorites_mut(&mut self) -> Option<FavoritesMut<'_>> {
        match self.shape {
            Shape::Saved => {
                let ready = self.ready_mut()?;
                Some(FavoritesMut {
                    tracks: &mut ready.tracks,
                    albums: &mut ready.albums,
                    artists: &mut ready.artists,
                })
            }
            Shape::Catalog(_) => {
                self.starred.dates.take();
                Some(FavoritesMut {
                    tracks: &mut self.starred.tracks,
                    albums: &mut self.starred.albums,
                    artists: &mut self.starred.artists,
                })
            }
        }
    }
}

#[derive(Default)]
struct Starred {
    tracks: Rows<Track>,
    albums: Rows<Album>,
    artists: Rows<SavedArtist>,
    /// When each favorite above was made, read from the rows on first use. Whatever changes the
    /// rows empties it.
    dates: OnceCell<Dates>,
}

impl Starred {
    fn dates(&self) -> &Dates {
        self.dates.get_or_init(|| Dates {
            tracks: dated(
                self.tracks
                    .iter()
                    .map(|track| (track.id.as_deref(), track.added_at)),
            ),
            albums: dated(
                self.albums
                    .iter()
                    .map(|album| (Some(album.id.as_str()), album.added_at)),
            ),
            artists: dated(
                self.artists
                    .iter()
                    .map(|artist| (Some(artist.id.as_str()), artist.added_at)),
            ),
        })
    }
}

/// The day each favorite of a catalog shelf was made, by id and kind, since ids of two kinds
/// may collide on a provider that numbers them.
struct Dates {
    tracks: HashMap<String, i64>,
    albums: HashMap<String, i64>,
    artists: HashMap<String, i64>,
}

impl Dates {
    fn of(&self, part: LibraryPart) -> Option<&HashMap<String, i64>> {
        match part {
            LibraryPart::Tracks => Some(&self.tracks),
            LibraryPart::Albums => Some(&self.albums),
            LibraryPart::Artists => Some(&self.artists),
            LibraryPart::Playlists => None,
        }
    }
}

struct Favorites<'a> {
    tracks: &'a Rows<Track>,
    albums: &'a Rows<Album>,
    artists: &'a Rows<SavedArtist>,
}

struct FavoritesMut<'a> {
    tracks: &'a mut Rows<Track>,
    albums: &'a mut Rows<Album>,
    artists: &'a mut Rows<SavedArtist>,
}

/// The rows of one part on their way to a snapshot, shared with the shelf so the write can
/// happen off the main thread without copying the library.
enum Kept {
    Tracks(Arc<Vec<Track>>),
    Playlists(Arc<Vec<Playlist>>),
    Albums(Arc<Vec<Album>>),
    Artists(Arc<Vec<SavedArtist>>),
}

impl Kept {
    fn listed(ready: &Ready, part: LibraryPart) -> Self {
        match part {
            LibraryPart::Tracks => Self::Tracks(ready.tracks.share()),
            LibraryPart::Playlists => Self::Playlists(ready.playlists.share()),
            LibraryPart::Albums => Self::Albums(ready.albums.share()),
            LibraryPart::Artists => Self::Artists(ready.artists.share()),
        }
    }

    /// The favorites of one part. Playlists have none, so they answer an empty list that the
    /// caller never asks for.
    fn starred(starred: &Starred, part: LibraryPart) -> Self {
        match part {
            LibraryPart::Tracks => Self::Tracks(starred.tracks.share()),
            LibraryPart::Albums => Self::Albums(starred.albums.share()),
            LibraryPart::Artists => Self::Artists(starred.artists.share()),
            LibraryPart::Playlists => Self::Playlists(Arc::default()),
        }
    }
}

enum Landed {
    Tracks(anyhow::Result<Vec<Track>>),
    Playlists(anyhow::Result<Vec<Playlist>>),
    Albums(anyhow::Result<Vec<Album>>),
    Artists(anyhow::Result<Vec<SavedArtist>>),
}

impl Landed {
    /// Whether the provider answered at all. A part that failed keeps whatever the snapshot
    /// put there, so a launch without a network still shows the library it saw last time.
    fn arrived(&self) -> bool {
        match self {
            Self::Tracks(result) => result.is_ok(),
            Self::Playlists(result) => result.is_ok(),
            Self::Albums(result) => result.is_ok(),
            Self::Artists(result) => result.is_ok(),
        }
    }

    fn part(&self) -> LibraryPart {
        match self {
            Self::Tracks(_) => LibraryPart::Tracks,
            Self::Playlists(_) => LibraryPart::Playlists,
            Self::Albums(_) => LibraryPart::Albums,
            Self::Artists(_) => LibraryPart::Artists,
        }
    }

    /// Why the part failed, flattened, when it did.
    fn reason(&self) -> Option<String> {
        let error = match self {
            Self::Tracks(result) => result.as_ref().err()?,
            Self::Playlists(result) => result.as_ref().err()?,
            Self::Albums(result) => result.as_ref().err()?,
            Self::Artists(result) => result.as_ref().err()?,
        };
        Some(format!("{error:#}"))
    }
}

/// What a playlist change puts in: tracks already named, or every track of an album, which
/// the provider is asked for only once the change runs.
#[derive(Clone, Debug)]
pub enum Addition {
    Tracks(Vec<String>),
    Album(String),
}

impl Addition {
    /// Whether there is nothing to add. An album always counts as something, since its
    /// tracks are not known until it is read.
    pub fn is_empty(&self) -> bool {
        matches!(self, Self::Tracks(ids) if ids.is_empty())
    }

    /// The track ids to add, reading an album's tracks from `client` first.
    async fn resolve(self, client: &Arc<dyn MusicApi>) -> anyhow::Result<Vec<String>> {
        match self {
            Self::Tracks(ids) => Ok(ids),
            Self::Album(id) => Ok(client
                .album_tracks(&id)
                .await?
                .into_iter()
                .filter_map(|track| track.id)
                .collect()),
        }
    }
}

/// Where a track moved into a playlist is taken out of once the playlist has it.
#[derive(Clone, Debug)]
pub enum Leaving {
    Liked,
    Playlist(String),
}

/// What a move took its track out of, kept for the Undo. A favorite keeps the whole track,
/// since favoriting it again needs it.
#[derive(Clone)]
enum Left {
    Liked(Box<Track>),
    Playlist(String),
}

/// What the rules editor works on: the provider's smart view of the playlist it opened, or
/// why the read failed. `None` rules mark an ordinary playlist, which adding rules turns into
/// a smart one.
#[derive(Clone, Debug)]
pub struct SmartEditing {
    pub id: String,
    pub outcome: Result<music::SmartPlaylist, String>,
    /// The shelf's account epoch when the read was asked, so a save after a sign-out or an
    /// account switch refuses instead of writing the old account's rules onto the new one.
    epoch: u64,
}

struct PlaylistMutation {
    action: &'static str,
    /// The toast shown once the provider agrees, or `None` when `on_done` reports it itself.
    done: Option<&'static str>,
    name: Option<String>,
    target: Option<Target>,
    /// The playlists whose cached pages the change makes stale. All of them sit on `shelf`.
    invalidated: Vec<String>,
    shelf: Shelf,
}

/// A new order the listener gave a playlist that is not written yet. The page shows it already.
struct PendingOrder {
    /// The order the provider is known to hold, which the write is checked against.
    base: Vec<String>,
    /// The order the listener left the page in.
    wanted: Vec<String>,
}

/// What the edit dialog does to a playlist's cover.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CoverEdit {
    Keep,
    /// Makes the picture at this path the cover.
    Replace(PathBuf),
    /// Puts the provider's own cover back.
    Remove,
}

/// The message that says what is wrong with a picked cover file.
pub fn cover_problem(unusable: music::cover::Unusable) -> &'static str {
    match unusable {
        music::cover::Unusable::Unopenable => "playlist-cover-unopenable",
        music::cover::Unusable::TooLarge => "playlist-cover-too-large",
        music::cover::Unusable::NotAPicture => "playlist-cover-not-a-picture",
    }
}

/// One thing a removal took out of the library, with what an Undo needs to put it back.
#[derive(Clone)]
enum Gone {
    SavedTrack(Track),
    SavedAlbum(Album),
    SavedArtist(SavedArtist),
    LibraryTrack(Track),
    LibraryAlbum(Album),
    Playlist(Playlist),
}

impl Gone {
    fn id(&self) -> Option<&str> {
        match self {
            Self::SavedTrack(track) | Self::LibraryTrack(track) => track.id.as_deref(),
            Self::SavedAlbum(album) | Self::LibraryAlbum(album) => Some(&album.id),
            Self::SavedArtist(artist) => Some(&artist.id),
            Self::Playlist(playlist) => Some(&playlist.id),
        }
    }

    fn title(&self) -> &str {
        match self {
            Self::SavedTrack(track) | Self::LibraryTrack(track) => &track.name,
            Self::SavedAlbum(album) | Self::LibraryAlbum(album) => &album.name,
            Self::SavedArtist(artist) => &artist.name,
            Self::Playlist(playlist) => &playlist.name,
        }
    }

    fn target(&self) -> Option<Target> {
        let id = SharedString::from(self.id()?.to_owned());
        Some(match self {
            Self::SavedTrack(_) | Self::LibraryTrack(_) => Target::Song(id),
            Self::SavedAlbum(_) | Self::LibraryAlbum(_) => Target::Album(id),
            Self::SavedArtist(_) => Target::Artist(id),
            Self::Playlist(_) => Target::Playlist(id),
        })
    }

    /// Which family's toast reports this removal.
    fn family(&self) -> Family {
        match self {
            Self::SavedTrack(_) => Family::SavedTracks,
            Self::SavedAlbum(_) => Family::SavedAlbums,
            Self::SavedArtist(_) => Family::SavedArtists,
            Self::LibraryTrack(_) => Family::LibraryTracks,
            Self::LibraryAlbum(_) => Family::LibraryAlbums,
            Self::Playlist(_) => Family::Playlists,
        }
    }
}

/// A removal and the epoch its shelf was in when it was reported.
#[derive(Clone)]
struct Removed {
    gone: Gone,
    epoch: u64,
}

/// The kinds of removal that share a toast. Removals of one family started in the same turn,
/// or while that family's toast is still up, are reported together with one Undo.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Family {
    SavedTracks,
    SavedAlbums,
    SavedArtists,
    LibraryTracks,
    LibraryAlbums,
    Playlists,
}

impl Family {
    /// The toast reporting `gone`: one thing by name, several by count.
    fn notice(self, gone: &[Removed]) -> Toast {
        if let [removed] = gone {
            let key = match self {
                Self::SavedTracks | Self::SavedAlbums | Self::SavedArtists => {
                    "toast-favorite-removed"
                }
                Self::LibraryTracks | Self::LibraryAlbums | Self::Playlists => {
                    "toast-library-removed-one"
                }
            };
            return Toast::new(Outcome::Done, key)
                .name(removed.gone.title().to_owned())
                .target(removed.gone.target());
        }
        let key = match self {
            Self::SavedTracks => "toast-favorite-songs-removed",
            Self::SavedAlbums => "toast-favorite-albums-removed",
            Self::SavedArtists => "toast-favorite-artists-removed",
            Self::LibraryTracks => "toast-library-songs-removed",
            Self::LibraryAlbums => "toast-library-albums-removed",
            Self::Playlists => "toast-playlists-removed",
        };
        Toast::new(Outcome::Done, key).count(gone.len())
    }
}

/// Removals of one family that one turn of the app started. They are reported together once
/// each has been answered.
struct Sweep {
    family: Family,
    /// Answers still to come, counting the end of the turn as one.
    left: usize,
    gone: Vec<Removed>,
}

/// The toast a family last showed and everything its Undo puts back.
struct Raised {
    toast: usize,
    gone: Vec<Removed>,
}

/// Rows taken out of a playlist that the provider has not dropped yet. Pages leave them out
/// already, and an Undo shows them again without asking the provider anything.
struct HeldRows {
    /// Tells this removal apart from the next one of the same playlist.
    id: usize,
    playlist: String,
    /// One entry for each copy of a removed track the playlist holds.
    rows: Vec<String>,
    /// The playlist's name for the toast, when the library lists it.
    name: Option<String>,
    /// The shelf's account epoch when the rows were removed. A removal from an account or
    /// folder set that has since gone is dropped unwritten.
    epoch: u64,
    stage: Stage,
}

/// How far a held row removal has got.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Stage {
    /// Its toast is up, so its Undo can still take the rows back.
    Shown(usize),
    /// Its toast has gone, and the write waits for the change running before it.
    Waiting,
    /// The provider is being asked to drop the rows.
    Writing,
}

/// Puts one part onto the shelf whole: its rows, then the word that it is complete.
fn place(
    state: &mut LibraryState,
    awaited: &mut Vec<LibraryPart>,
    landed: Landed,
    fatal: &[LibraryPart],
) {
    let part = landed.part();
    extend(state, landed);
    settle(state, awaited, part, fatal);
}

/// Puts one part's rows, or its failure, onto the shelf. A part arriving in pages passes here
/// once per page, so the rows already there stay and the new ones go behind them. A track the
/// provider cannot play is left out, so the songs list and its count hold only what plays.
fn extend(state: &mut LibraryState, landed: Landed) {
    if !matches!(state, LibraryState::Ready(_)) {
        *state = LibraryState::Ready(Ready::default());
    }
    let LibraryState::Ready(ready) = state else {
        return;
    };
    let Ready {
        tracks,
        playlists,
        albums,
        artists,
        problems,
    } = ready;
    let part = landed.part();
    match landed {
        Landed::Tracks(result) => tracks.extend(
            take(part, result, problems)
                .into_iter()
                .filter(|track| track.playable),
        ),
        Landed::Playlists(result) => playlists.extend(take(part, result, problems)),
        Landed::Albums(result) => albums.extend(take(part, result, problems)),
        Landed::Artists(result) => artists.extend(take(part, result, problems)),
    }
}

/// Drops the rows a snapshot put on one part, the first time that part's own rows arrive. A
/// part that was never primed passes through untouched.
fn shed(state: &mut LibraryState, stale: &mut HashSet<LibraryPart>, part: LibraryPart) {
    if stale.remove(&part) {
        empty(state, part);
    }
}

/// Takes one part's rows off the shelf, leaving the others where they are.
fn empty(state: &mut LibraryState, part: LibraryPart) {
    let LibraryState::Ready(ready) = state else {
        return;
    };
    match part {
        LibraryPart::Tracks => ready.tracks.clear(),
        LibraryPart::Playlists => ready.playlists.clear(),
        LibraryPart::Albums => ready.albums.clear(),
        LibraryPart::Artists => ready.artists.clear(),
    }
}

/// Marks one part as fully arrived. Once every part has, a shelf whose fatal parts all failed
/// is failed as a whole.
fn settle(
    state: &mut LibraryState,
    awaited: &mut Vec<LibraryPart>,
    part: LibraryPart,
    fatal: &[LibraryPart],
) {
    awaited.retain(|waiting| *waiting != part);
    if !awaited.is_empty() {
        return;
    }
    let failure = {
        let LibraryState::Ready(ready) = state else {
            return;
        };
        let reasons: Vec<&str> = fatal
            .iter()
            .filter_map(|part| ready.problems.iter().find(|problem| problem.part == *part))
            .map(|problem| problem.reason.as_str())
            .collect();
        (reasons.len() == fatal.len()).then(|| reasons.join("\n"))
    };
    if let Some(reason) = failure {
        *state = LibraryState::Failed(reason);
    }
}

/// Puts one loaded favorites set onto a catalog shelf and says whether it arrived. A failure
/// only logs and leaves the set alone, since the catalog is still there to show and a snapshot
/// may have filled it.
///
/// Playlists never arrive here. The favorites sets exist because a catalog shelf lists
/// everything the provider has and needs the starred ones beside it; a shelf's playlists are
/// the listener's own whatever its shape, so there is no second set to load and no
/// `saved_playlists` on `MusicApi` to load it from.
fn star(held: &mut Held, landed: Landed) -> bool {
    held.starred.dates.take();
    match landed {
        Landed::Tracks(result) => hold("tracks", result, &mut held.starred.tracks),
        Landed::Albums(result) => hold("albums", result, &mut held.starred.albums),
        Landed::Artists(result) => hold("artists", result, &mut held.starred.artists),
        Landed::Playlists(_) => false,
    }
}

fn hold<T>(what: &str, result: anyhow::Result<Vec<T>>, into: &mut Rows<T>) -> bool {
    match result {
        Ok(rows) => {
            *into = rows.into();
            true
        }
        Err(error) => {
            log::warn!("library: cannot load the starred {what}: {error:#}");
            false
        }
    }
}

/// Maps each dated row with an id to its date.
fn dated<'a>(rows: impl Iterator<Item = (Option<&'a str>, Option<i64>)>) -> HashMap<String, i64> {
    rows.filter_map(|(id, at)| Some((id?.to_owned(), at?)))
        .collect()
}

fn stamp() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

fn take<T>(
    part: LibraryPart,
    result: anyhow::Result<Vec<T>>,
    problems: &mut Vec<Problem>,
) -> Vec<T> {
    result.unwrap_or_else(|error| {
        log::warn!("library: cannot load {}: {error:#}", part.label());
        problems.push(Problem {
            part,
            reason: format!("{error:#}"),
        });
        Vec::new()
    })
}

/// Whether the provider lists `uri` as pinned. A provider may leave unpinned items out
/// entirely, so a missing item reads as unpinned.
fn holds_pin(items: &[music::PinTarget], uri: &str) -> bool {
    items.iter().any(|item| item.uri == uri && item.pinned)
}

/// Reports whether a provider accepted a favorite update when a caller is waiting for it.
fn finish_save(completion: Option<oneshot::Sender<bool>>, succeeded: bool) {
    if let Some(completion) = completion {
        completion.send(succeeded).ok();
    }
}

impl Library {
    /// Favorites `item` or takes it out of the favorites, whichever it is not now. With
    /// `announce`, a removal is reported at once in a toast with an Undo and reaches the
    /// provider only once that toast goes, so an Undo never re-adds the favorite at the top.
    fn toggle_saved<S: Savable>(
        &mut self,
        mut item: S,
        announce: bool,
        completion: Option<oneshot::Sender<bool>>,
        cx: &mut Context<Self>,
    ) {
        let Some(id) = item.id().map(str::to_owned) else {
            finish_save(completion, false);
            return;
        };
        // a second click while the toast holds the removal back takes it back
        if self.release(S::FAMILY, &id, false) {
            self.withdraw(S::FAMILY, &HashSet::from([id]), cx);
            finish_save(completion, true);
            return;
        }
        if S::requests(self).contains_key(&id) {
            finish_save(completion, false);
            return;
        }
        let Some(client) = self.session.read(cx).client_of(Shelf::of(&id)) else {
            finish_save(completion, false);
            return;
        };

        let previous = S::saved_now(self, &id);
        let saved = previous.is_none();
        if saved {
            item.stamp_added();
        }
        let shown = item.clone();
        let wait = (announce && !saved).then(|| {
            let (go, wait) = oneshot::channel();
            self.held_back.insert((S::FAMILY, id), go);
            let sweep = self.gather(S::FAMILY, cx);
            self.answer(sweep, previous.clone().map(S::gone), cx);
            wait
        });

        self.send_saved(shown.clone(), previous, wait, completion, client, cx);
        // held once the request is out, so the shelf keeps the change until it is answered
        S::hold(self, shown, saved);
        cx.notify();
    }

    /// Sends one favorite change to the provider and settles the shelf when it answers.
    /// `item` joins the favorites when `previous` is `None` and leaves them otherwise.
    fn send_saved<S: Savable>(
        &mut self,
        item: S,
        previous: Option<S>,
        wait: Option<oneshot::Receiver<bool>>,
        completion: Option<oneshot::Sender<bool>>,
        client: Arc<dyn MusicApi>,
        cx: &mut Context<Self>,
    ) {
        let saved = previous.is_none();
        let Some(id) = item.id().map(str::to_owned) else {
            finish_save(completion, false);
            return;
        };
        let asked = id.clone();
        let answered = id.clone();
        let target = S::target(&id);
        let io = self.io.clone();
        let task = cx.spawn(async move |this, cx| {
            let go = match wait {
                Some(wait) => wait.await.unwrap_or(false),
                None => true,
            };
            let result = match go {
                true => Some(join(io.spawn(S::ask(client, asked, saved))).await),
                false => None,
            };
            this.update(cx, |this, cx| {
                let succeeded = matches!(result, Some(Ok(())));
                S::requests(this).remove(&answered);
                S::answered(this, &answered);
                if succeeded {
                    item.confirmed(saved, cx);
                }
                match result {
                    Some(Ok(())) if saved => S::admit(this, item, cx),
                    // a refresh while the toast held the removal back can have listed it again
                    Some(Ok(())) => S::hold(this, item, false),
                    None => {
                        if let Some(previous) = previous {
                            S::hold(this, previous, true);
                        }
                    }
                    Some(Err(error)) => {
                        let name = match &previous {
                            Some(previous) => previous.title().to_owned(),
                            None => item.title().to_owned(),
                        };
                        match previous {
                            Some(previous) => S::hold(this, previous, true),
                            None => S::hold(this, item, false),
                        }
                        log::warn!("library: cannot update the {}: {error:#}", S::TROUBLE);
                        let key = match saved {
                            true => "toast-library-add-failed",
                            false => "toast-library-remove-failed",
                        };
                        Toasts::linked(Outcome::Failed, key, name, target, cx);
                    }
                }
                finish_save(completion, succeeded);
                this.schedule_notify(cx);
            })
            .ok();
        });
        S::requests(self).insert(id, task);
    }

    /// Says the library has changed once a pause in the favorite answers has passed. A burst of
    /// answers announces together, so a bulk favorite does not re-sort the open table and wake
    /// every observer once per item.
    fn schedule_notify(&mut self, cx: &mut Context<Self>) {
        if self.settling.is_some() {
            return;
        }
        self.settling = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(SETTLE_PAUSE).await;
            this.update(cx, |this, cx| {
                this.settling = None;
                cx.notify();
            })
            .ok();
        }));
    }

    /// Lets the favorite removal held back for `id` reach the provider, or with `go` false
    /// takes it back. Returns whether a request was still waiting for it.
    fn release(&mut self, family: Family, id: &str, go: bool) -> bool {
        self.held_back
            .remove(&(family, id.to_owned()))
            .is_some_and(|sender| sender.send(go).is_ok())
    }

    /// Drops `ids` from the toast its family shows, closing the toast once nothing is left.
    fn withdraw(&mut self, family: Family, ids: &HashSet<String>, cx: &mut Context<Self>) {
        let Some(Raised { toast, mut gone }) = self.raised.remove(&family) else {
            return;
        };
        if !showing(toast, cx) {
            return;
        }
        gone.retain(|removed| !removed.gone.id().is_some_and(|id| ids.contains(id)));
        match gone.is_empty() {
            true => Toasts::close(toast, cx),
            false => {
                self.raised.insert(
                    family,
                    Raised {
                        toast,
                        gone: Vec::new(),
                    },
                );
                self.raise(family, gone, cx);
            }
        }
    }

    /// The sweep that removals of `family` started during this turn join, opened by the first
    /// of them. The end of the turn counts as one more answer, given once the turn is over, so
    /// a loop of removals is reported once rather than once per item.
    fn gather(&mut self, family: Family, cx: &mut Context<Self>) -> usize {
        if let Some(id) = self.gathering.get(&family)
            && let Some(sweep) = self.sweeps.get_mut(id)
        {
            sweep.left += 1;
            return *id;
        }
        let id = self.next_sweep;
        self.next_sweep += 1;
        self.sweeps.insert(
            id,
            Sweep {
                family,
                left: 2,
                gone: Vec::new(),
            },
        );
        self.gathering.insert(family, id);
        let library = cx.weak_entity();
        cx.defer(move |cx| {
            library
                .update(cx, |this, cx| {
                    if this.gathering.get(&family) == Some(&id) {
                        this.gathering.remove(&family);
                    }
                    this.answer(id, None, cx);
                })
                .ok();
        });
        id
    }

    /// Counts one answer toward sweep `id`, keeping what it removed, and reports the sweep once
    /// every answer is in.
    fn answer(&mut self, id: usize, gone: Option<Gone>, cx: &mut Context<Self>) {
        let Some(sweep) = self.sweeps.get_mut(&id) else {
            return;
        };
        if let Some(gone) = gone {
            let shelf = gone.id().map_or(Shelf::Streaming, Shelf::of);
            let epoch = self.epochs[shelf.slot()];
            sweep.gone.push(Removed { gone, epoch });
        }
        sweep.left = sweep.left.saturating_sub(1);
        if sweep.left > 0 {
            return;
        }
        if let Some(sweep) = self.sweeps.remove(&id) {
            self.raise(sweep.family, sweep.gone, cx);
        }
    }

    /// Reports what a family's removals took, with an Undo that puts all of it back. A toast
    /// the family showed before and is still up takes these in too, rather than a second one
    /// the stack would drop as a duplicate along with its Undo.
    fn raise(&mut self, family: Family, gone: Vec<Removed>, cx: &mut Context<Self>) {
        if gone.is_empty() {
            return;
        }
        // what a toast that has gone could put back is let go of with it
        self.raised.retain(|_, raised| showing(raised.toast, cx));
        let up = self.raised.remove(&family);
        let (shown, mut all) = match up {
            Some(raised) => (Some(raised.toast), raised.gone),
            None => (None, Vec::new()),
        };
        let replaced: HashSet<String> = gone
            .iter()
            .filter_map(|removed| removed.gone.id().map(str::to_owned))
            .collect();
        all.retain(|known| !known.gone.id().is_some_and(|id| replaced.contains(id)));
        all.extend(gone);

        let library = cx.weak_entity();
        let back = all.clone();
        let ids: Rc<[String]> = all
            .iter()
            .filter_map(|removed| removed.gone.id().map(str::to_owned))
            .collect();
        let send = move |cx: &mut App| {
            library
                .update(cx, |this, cx| {
                    for id in ids.iter() {
                        this.release(family, id, true);
                    }
                    cx.notify();
                })
                .ok();
        };
        let library = cx.weak_entity();
        let toast = family
            .notice(&all)
            .undo(move |cx| {
                library
                    .update(cx, |this, cx| this.put_back(back.clone(), cx))
                    .ok();
            })
            .on_dismiss(send.clone())
            .on_expire(send);
        let toast = match shown {
            Some(id) => {
                Toasts::settle(id, toast, cx);
                id
            }
            None => Toasts::post(toast, cx),
        };
        self.raised.insert(family, Raised { toast, gone: all });
    }

    /// Puts back what an Undo reports removed. A favorite's removal is still held back, so it
    /// is only taken back. Anything else goes back through the path a plain add takes, unless
    /// it is back already, on its way back, or removed under an account or folder set that has
    /// since changed.
    fn put_back(&mut self, gone: Vec<Removed>, cx: &mut Context<Self>) {
        let mut playlists = Vec::new();
        for Removed { gone, epoch } in gone {
            let Some(id) = gone.id().map(str::to_owned) else {
                continue;
            };
            if self.release(gone.family(), &id, false)
                || self.epochs[Shelf::of(&id).slot()] != epoch
            {
                continue;
            }
            match gone {
                Gone::LibraryTrack(track) if !self.in_library(&id) => {
                    self.set_track_in_library(track, true, cx)
                }
                Gone::LibraryAlbum(album) if !self.in_library(&id) => {
                    self.set_album_in_library(album, true, cx)
                }
                Gone::Playlist(playlist) if self.playlist(&id).is_none() => {
                    playlists.push(playlist)
                }
                _ => {}
            }
        }
        self.follow_again(playlists, cx);
    }
}

trait Savable: Clone + Send + Sized + 'static {
    const TROUBLE: &'static str;
    /// The family whose toast reports this kind's removals.
    const FAMILY: Family;

    fn id(&self) -> Option<&str>;
    fn title(&self) -> &str;
    /// What an Undo needs to favorite this again.
    fn gone(self) -> Gone;
    fn target(id: &str) -> Option<Target>;
    fn stamp_added(&mut self) {}
    fn saved_now(library: &Library, id: &str) -> Option<Self>;
    fn requests(library: &mut Library) -> &mut HashMap<String, Task<()>>;
    fn hold(library: &mut Library, item: Self, saved: bool);
    /// What else the shelf does once the provider has agreed to the favorite. Nothing for
    /// most kinds.
    fn admit(_library: &mut Library, _item: Self, _cx: &mut Context<Library>) {}
    /// Tells the rest of the app that the provider confirmed the change. Nothing for most kinds.
    fn confirmed(&self, _saved: bool, _cx: &mut Context<Library>) {}
    /// Settles what the shelf kept while the request for `id` was out, once it is answered.
    /// Nothing for most kinds.
    fn answered(_library: &mut Library, _id: &str) {}
    fn ask(
        client: Arc<dyn MusicApi>,
        id: String,
        saved: bool,
    ) -> impl Future<Output = anyhow::Result<()>> + Send;
}

impl Savable for Track {
    const TROUBLE: &'static str = "saved track";
    const FAMILY: Family = Family::SavedTracks;

    fn gone(self) -> Gone {
        Gone::SavedTrack(self)
    }

    fn id(&self) -> Option<&str> {
        self.id.as_deref()
    }

    fn title(&self) -> &str {
        &self.name
    }

    fn target(id: &str) -> Option<Target> {
        Some(Target::Song(SharedString::from(id.to_owned())))
    }

    fn stamp_added(&mut self) {
        self.added_at = Some(stamp());
    }

    fn saved_now(library: &Library, id: &str) -> Option<Self> {
        library.favorites(id)?.tracks.find(id).cloned()
    }

    fn requests(library: &mut Library) -> &mut HashMap<String, Task<()>> {
        &mut library.pending
    }

    fn hold(library: &mut Library, item: Self, saved: bool) {
        library.set_saved(item, saved);
    }

    /// Forgets the change once no load can miss it.
    fn answered(library: &mut Library, id: &str) {
        let held = library.held_mut(Shelf::of(id));
        if !held.reading_favorites() {
            held.edits.retain(|(edited, _)| edited != id);
        }
    }

    /// Puts the track onto the shelf's own pages where the library is a set apart from the
    /// favorites. Apple Music, the one such provider, adds a favorited song to the library
    /// itself, so the Songs page lists it without a reload, at the end Apple will list it.
    fn admit(library: &mut Library, track: Self, cx: &mut Context<Library>) {
        let Some(id) = track.id.clone() else {
            return;
        };
        let shelf = Shelf::of(&id);
        if !library.session.read(cx).shape_of(shelf).editable() {
            return;
        }
        let held = library.held_mut(shelf);
        let arrival = held.arrival.unwrap_or(Arrival::NewestFirst);
        let Some(ready) = held.ready_mut() else {
            return;
        };
        if ready.tracks.iter().any(|known| known.id == track.id) {
            return;
        }
        arrival.admit(&mut ready.tracks, track);
    }

    async fn ask(client: Arc<dyn MusicApi>, id: String, saved: bool) -> anyhow::Result<()> {
        client.set_track_saved(&id, saved).await
    }
}

impl Savable for Album {
    const TROUBLE: &'static str = "saved album";
    const FAMILY: Family = Family::SavedAlbums;

    fn gone(self) -> Gone {
        Gone::SavedAlbum(self)
    }

    fn id(&self) -> Option<&str> {
        Some(&self.id)
    }

    fn title(&self) -> &str {
        &self.name
    }

    fn target(id: &str) -> Option<Target> {
        Some(Target::Album(SharedString::from(id.to_owned())))
    }

    fn stamp_added(&mut self) {
        self.added_at = Some(stamp());
    }

    fn saved_now(library: &Library, id: &str) -> Option<Self> {
        library.favorites(id)?.albums.find(id).cloned()
    }

    fn requests(library: &mut Library) -> &mut HashMap<String, Task<()>> {
        &mut library.pending_albums
    }

    fn hold(library: &mut Library, item: Self, saved: bool) {
        library.set_album_saved(item, saved);
    }

    async fn ask(client: Arc<dyn MusicApi>, id: String, saved: bool) -> anyhow::Result<()> {
        client.set_album_saved(&id, saved).await
    }
}

impl Savable for SavedArtist {
    const TROUBLE: &'static str = "favorite artist";
    const FAMILY: Family = Family::SavedArtists;

    fn gone(self) -> Gone {
        Gone::SavedArtist(self)
    }

    fn id(&self) -> Option<&str> {
        Some(&self.id)
    }

    fn title(&self) -> &str {
        &self.name
    }

    fn target(id: &str) -> Option<Target> {
        Some(Target::Artist(SharedString::from(id.to_owned())))
    }

    fn stamp_added(&mut self) {
        self.added_at = Some(stamp());
    }

    fn saved_now(library: &Library, id: &str) -> Option<Self> {
        library.favorites(id)?.artists.find(id).cloned()
    }

    fn requests(library: &mut Library) -> &mut HashMap<String, Task<()>> {
        &mut library.pending_artists
    }

    fn hold(library: &mut Library, item: Self, saved: bool) {
        library.set_artist_saved(item, saved);
    }

    fn confirmed(&self, saved: bool, cx: &mut Context<Library>) {
        cx.emit(LibraryEvent::ArtistFollowed(self.clone(), saved));
    }

    async fn ask(client: Arc<dyn MusicApi>, id: String, saved: bool) -> anyhow::Result<()> {
        client.set_artist_saved(&id, saved).await
    }
}

pub enum LibraryEvent {
    PlaylistGone(String),
    /// A playlist an Undo brought back into the library after `PlaylistGone` took it out.
    PlaylistBack(String),
    TrackAdded {
        playlist: String,
    },
    /// The provider dropped every copy of `tracks` from the playlist.
    TracksDropped {
        playlist: String,
        tracks: Vec<String>,
    },
    /// Every copy of `tracks` left the playlist on screen, while the provider waits for the
    /// toast with the Undo to go before it hears of it.
    TracksHeld {
        playlist: String,
        tracks: Vec<String>,
    },
    /// An Undo, or a provider that refused the removal, put held tracks back into the playlist.
    TracksRestored {
        playlist: String,
        tracks: Vec<String>,
    },
    TracksHidden(Vec<String>),
    /// The provider confirmed a change to the listener's followed artists.
    ArtistFollowed(SavedArtist, bool),
    /// A playlist a failed change may have altered in part, or whose cover changed, so a page
    /// showing it loads it again.
    PlaylistChanged(String),
    /// The provider answered `open_smart_playlist`; the rules editor reads `smart_editing`.
    SmartPlaylistReady(String),
    /// A playlist's new order was written, so a page that put off loading it again can do it now.
    PlaylistReordered(String),
    /// Writing a playlist's new order failed, so a page showing it loads the order the provider
    /// kept.
    ReorderFailed(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum LibraryPart {
    Tracks,
    Playlists,
    Albums,
    Artists,
}

impl LibraryPart {
    const ALL: [Self; 4] = [Self::Tracks, Self::Playlists, Self::Albums, Self::Artists];

    /// How the part names itself in a snapshot key, which is also how a log line calls it.
    pub(crate) fn key(self) -> &'static str {
        self.label()
    }

    fn label(self) -> &'static str {
        match self {
            Self::Tracks => "songs",
            Self::Playlists => "playlists",
            Self::Albums => "albums",
            Self::Artists => "artists",
        }
    }
}

pub struct Problem {
    pub part: LibraryPart,
    pub reason: String,
}

/// What a shelf shows once loaded. A part that failed is empty and named in `problems`.
#[derive(Default)]
pub struct Ready {
    pub tracks: Rows<Track>,
    pub playlists: Rows<Playlist>,
    pub albums: Rows<Album>,
    pub artists: Rows<SavedArtist>,
    pub problems: Vec<Problem>,
}

/// Library rows that share their allocation with snapshot writers until a mutation needs its own copy.
/// The first lookup after a mutation rebuilds the ID index.
pub struct Rows<T> {
    rows: Arc<Vec<T>>,
    /// Where each id sits, until anything takes the rows for writing. Boxed, so a shelf that
    /// never looks a row up pays a pointer for it.
    index: OnceCell<Box<Index>>,
}

impl<T> Rows<T> {
    /// The rows as they stand, shared rather than copied.
    fn share(&self) -> Arc<Vec<T>> {
        Arc::clone(&self.rows)
    }

    /// Empties the list. Rows a snapshot write still holds are left to it rather than copied.
    fn clear(&mut self) {
        self.index.take();
        match Arc::get_mut(&mut self.rows) {
            Some(rows) => rows.clear(),
            None => self.rows = Arc::default(),
        }
    }
}

impl<T> Rows<T> {
    /// The first row whose id is `key`, found without walking the rows.
    fn find(&self, key: &T::Key) -> Option<&T>
    where
        T: Keyed,
    {
        self.index
            .get_or_init(|| Box::new(Index::of(&self.rows)))
            .find(&self.rows, key)
    }

    /// Whether a row's id is `key`.
    fn holds(&self, key: &T::Key) -> bool
    where
        T: Keyed,
    {
        self.find(key).is_some()
    }
}

impl<T> Default for Rows<T> {
    fn default() -> Self {
        Vec::new().into()
    }
}

impl<T> From<Vec<T>> for Rows<T> {
    fn from(rows: Vec<T>) -> Self {
        Self {
            rows: Arc::new(rows),
            index: OnceCell::new(),
        }
    }
}

impl<T> Deref for Rows<T> {
    type Target = Vec<T>;

    fn deref(&self) -> &Vec<T> {
        &self.rows
    }
}

impl<T: Clone> DerefMut for Rows<T> {
    fn deref_mut(&mut self) -> &mut Vec<T> {
        self.index.take();
        Arc::make_mut(&mut self.rows)
    }
}

/// A row that a shelf can find by its id.
trait Keyed {
    type Key: ?Sized + Eq + Hash;

    fn key(&self) -> Option<&Self::Key>;
}

impl Keyed for Track {
    type Key = str;

    fn key(&self) -> Option<&str> {
        self.id.as_deref()
    }
}

impl Keyed for Album {
    type Key = str;

    fn key(&self) -> Option<&str> {
        Some(&self.id)
    }
}

impl Keyed for SavedArtist {
    type Key = str;

    fn key(&self) -> Option<&str> {
        Some(&self.id)
    }
}

impl Keyed for Playlist {
    type Key = str;

    fn key(&self) -> Option<&str> {
        Some(&self.id)
    }
}

/// Maps ID hashes to row positions using one `u64` and one `u32` per occupied entry.
/// Different IDs with the same hash use `spill`.
#[derive(Default)]
struct Index {
    slots: HashMap<u64, u32, BuildHasherDefault<Hashed>>,
    spill: Vec<u32>,
}

/// Files a key that is a hash already as it is, rather than hashing it a second time.
#[derive(Default)]
struct Hashed(u64);

impl Hasher for Hashed {
    fn write(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            self.0 = self.0.rotate_left(8) ^ u64::from(byte);
        }
    }

    fn write_u64(&mut self, hash: u64) {
        self.0 = hash;
    }

    fn finish(&self) -> u64 {
        self.0
    }
}

impl Index {
    /// Builds the index, keeping the first row for each ID.
    fn of<T: Keyed>(rows: &[T]) -> Self {
        let mut index = Index {
            slots: HashMap::with_capacity_and_hasher(rows.len(), BuildHasherDefault::default()),
            spill: Vec::new(),
        };
        for (at, row) in rows.iter().enumerate() {
            let Some(key) = row.key() else {
                continue;
            };
            match index.slots.entry(hashed(key)) {
                hash_map::Entry::Vacant(slot) => {
                    slot.insert(at as u32);
                }
                // the first row with an id stays the one found, as a walk would find it
                hash_map::Entry::Occupied(slot) => {
                    if rows[*slot.get() as usize].key() != Some(key) {
                        index.spill.push(at as u32);
                    }
                }
            }
        }
        index
    }

    /// Checks the ID on the indexed row and looks through collisions if it differs.
    fn find<'a, T: Keyed>(&self, rows: &'a [T], key: &T::Key) -> Option<&'a T> {
        let held = |at: &u32| rows.get(*at as usize).filter(|row| row.key() == Some(key));
        self.slots
            .get(&hashed(key))
            .and_then(held)
            .or_else(|| self.spill.iter().find_map(held))
    }
}

/// The hash an [`Index`] files an id under.
fn hashed<K: ?Sized + Hash>(key: &K) -> u64 {
    let mut hasher = DefaultHasher::new();
    key.hash(&mut hasher);
    hasher.finish()
}

pub enum LibraryState {
    Empty,
    Loading,
    Ready(Ready),
    Failed(String),
}

impl LibraryState {
    pub fn ready(&self) -> Option<&Ready> {
        match self {
            Self::Ready(ready) => Some(ready),
            _ => None,
        }
    }

    pub fn tracks(&self) -> &[Track] {
        self.ready().map_or(&[], |ready| ready.tracks.as_slice())
    }

    pub fn playlists(&self) -> &[Playlist] {
        self.ready().map_or(&[], |ready| ready.playlists.as_slice())
    }

    pub fn albums(&self) -> &[Album] {
        self.ready().map_or(&[], |ready| ready.albums.as_slice())
    }

    pub fn artists(&self) -> &[SavedArtist] {
        self.ready().map_or(&[], |ready| ready.artists.as_slice())
    }
}

/// The result of adding tracks, with a separate read outcome for a confirmed local write.
enum PlaylistAddition {
    Streaming(Vec<String>),
    Local(anyhow::Result<LocalPlaylistSnapshot>),
}

/// The fields and membership a local add can change, resolved by the provider.
struct LocalPlaylistSnapshot {
    track_count: u32,
    cover: Option<String>,
    modified_at: Option<i64>,
    tracks: HashSet<String>,
}

impl gpui::EventEmitter<LibraryEvent> for Library {}

pub struct Library {
    shelves: [Held; 2],
    session: Entity<Session>,
    io: Io,
    playlist_task: Option<Task<()>>,
    /// Reads the streaming playlists again after one changed elsewhere, without the rest of
    /// the shelf.
    relisting: Option<Task<()>>,
    pin_targets_task: Option<Task<()>>,
    pin_task: Option<Task<()>>,
    pin_targets: Option<Vec<music::PinTarget>>,
    pending: HashMap<String, Task<()>>,
    pending_albums: HashMap<String, Task<()>>,
    pending_artists: HashMap<String, Task<()>>,
    /// Favorite removals whose request waits for their toast to go, by id. Sending `false`
    /// takes one back before the provider hears of it.
    held_back: HashMap<(Family, String), oneshot::Sender<bool>>,
    /// Tracks and albums on their way into or out of the provider's own library, by id.
    pending_library: HashMap<String, Task<()>>,
    contents: HashMap<String, HashSet<String>>,
    hidden_local_tracks: HashSet<String>,
    reading: HashMap<String, Task<()>>,
    mosaics: HashMap<String, Task<()>>,
    snapshots: Snapshots,
    /// The read of every streaming playlist ahead of time, stopped when another starts.
    warming: Option<AbortHandle>,
    priming: [Option<Task<()>>; 2],
    /// Whether each shelf is done reading the last run's snapshot, found or not.
    primed: [bool; 2],
    /// Counts the accounts and folder sets each shelf has had, so an Undo made under one never
    /// acts on the next.
    epochs: [u64; 2],
    sweeps: HashMap<usize, Sweep>,
    /// The sweep each family is gathering this turn's removals into.
    gathering: HashMap<Family, usize>,
    next_sweep: usize,
    raised: HashMap<Family, Raised>,
    /// Row removals the provider has not been asked for yet or has not answered, oldest first.
    held_rows: Vec<HeldRows>,
    next_hold: usize,
    /// Waits for the change running now before the next held row removal is written.
    rows_timer: Option<Task<()>>,
    /// The smart playlist the rules editor has open, once `open_smart_playlist` answers.
    pub smart_editing: Option<SmartEditing>,
    /// Counts the opens so a slow read for an earlier playlist never lands over a later
    /// one's answer.
    smart_opening: u64,
    /// The new orders not written yet, by playlist id.
    reorders: HashMap<String, PendingOrder>,
    /// Waits out a pause in the listener's moves before the next order is written.
    reorder_timer: Option<Task<()>>,
    /// The playlist whose new order is being written now.
    writing_order: Option<String>,
    /// Waits out a pause in the favorite answers before the library announces it.
    settling: Option<Task<()>>,
}

impl Library {
    pub fn new(
        session: Entity<Session>,
        io: Io,
        cache: storage::Cache,
        cx: &mut Context<Self>,
    ) -> Self {
        cx.subscribe(&session, |this, session, event, cx| match event {
            SessionEvent::SignedIn => {
                this.epochs[Shelf::Streaming.slot()] += 1;
                this.smart_opening += 1;
                this.smart_editing = None;
                this.pin_task = None;
                if !session.read(cx).authenticated() {
                    this.pin_targets_task = None;
                    this.pin_targets = None;
                    this.held_mut(Shelf::Streaming).clear(Shape::Saved);
                    cx.notify();
                    return;
                }
                this.playlist_task = None;
                this.relisting = None;
                this.forget_reorders(cx);
                this.pending.clear();
                this.pending_albums.clear();
                this.pending_artists.clear();
                let favorite = |family: &Family| {
                    matches!(
                        family,
                        Family::SavedTracks | Family::SavedAlbums | Family::SavedArtists
                    )
                };
                this.sweeps.retain(|_, sweep| !favorite(&sweep.family));
                this.gathering.retain(|family, _| !favorite(family));
                this.pin_targets = None;
                this.sync_pin_targets(cx);
                this.prime(Shelf::Streaming, cx);
                this.load(Shelf::Streaming, cx);
            }
            SessionEvent::SignedOut => {
                this.epochs[Shelf::Streaming.slot()] += 1;
                this.smart_opening += 1;
                this.smart_editing = None;
                this.sweeps.clear();
                this.gathering.clear();
                this.raised.clear();
                this.held_back.clear();
                if let Some(warming) = this.warming.take() {
                    warming.abort();
                }
                this.forget(Shelf::Streaming, cx);
                this.pin_task = None;
                this.pin_targets_task = None;
                this.pin_targets = None;
                this.contents.clear();
                this.reading.clear();
                this.mosaics.clear();
                this.playlist_task = None;
                this.relisting = None;
                this.forget_reorders(cx);
                this.forget_held_rows(false, cx);
                this.pending.clear();
                this.pending_albums.clear();
                this.pending_artists.clear();
                this.pending_library.clear();
                this.held_mut(Shelf::Streaming).clear(Shape::Saved);
                // once every entity has let go of the account's rows, the heap is handed back
                let io = this.io.clone();
                cx.defer(move |_| io.trim_heap_after_burst());
                cx.notify();
            }
            // What was loaded stays up, read through the downloads filter.
            SessionEvent::WentOffline => {}
            SessionEvent::Reconnected => this.refresh(Shelf::Streaming, cx),
            SessionEvent::LocalChanged => {
                this.epochs[Shelf::Local.slot()] += 1;
                this.hidden_local_tracks.clear();
                this.forget_held_rows(true, cx);
                match session.read(cx).client_of(Shelf::Local) {
                    Some(_) => this.load(Shelf::Local, cx),
                    None => {
                        this.held_mut(Shelf::Local)
                            .clear(Shape::Catalog(Catalog::Fixed));
                        cx.notify();
                    }
                }
            }
        })
        .detach();
        // An account kept offline never signs in, whether at launch or after a switch, so its shelf
        // starts from what the last run kept the moment the session settles there.
        cx.observe(&session, |this, session, cx| {
            let offline = matches!(session.read(cx).state(), SessionState::Offline(_));
            if offline && matches!(this.held(Shelf::Streaming).state, LibraryState::Empty) {
                this.prime(Shelf::Streaming, cx);
            }
        })
        .detach();

        let mut library = Self {
            shelves: [
                Held::empty(Shape::Saved),
                Held::empty(Shape::Catalog(Catalog::Fixed)),
            ],
            session,
            io,
            playlist_task: None,
            relisting: None,
            pin_targets_task: None,
            pin_task: None,
            pin_targets: None,
            pending: HashMap::new(),
            pending_albums: HashMap::new(),
            pending_artists: HashMap::new(),
            held_back: HashMap::new(),
            pending_library: HashMap::new(),
            contents: HashMap::new(),
            hidden_local_tracks: HashSet::new(),
            reading: HashMap::new(),
            mosaics: HashMap::new(),
            snapshots: Snapshots::new(cache),
            warming: None,
            priming: [None, None],
            primed: [true, true],
            epochs: [0, 0],
            sweeps: HashMap::new(),
            gathering: HashMap::new(),
            next_sweep: 0,
            raised: HashMap::new(),
            held_rows: Vec::new(),
            next_hold: 0,
            rows_timer: None,
            smart_editing: None,
            smart_opening: 0,
            reorders: HashMap::new(),
            reorder_timer: None,
            writing_order: None,
            settling: None,
        };
        library.held_mut(Shelf::Streaming).state = LibraryState::Loading;
        library.prime(Shelf::Streaming, cx);
        match library.session.read(cx).client_of(Shelf::Local).is_some() {
            true => library.load(Shelf::Local, cx),
            false => library.prime(Shelf::Local, cx),
        }
        library
    }

    /// Puts the last run's rows on a shelf while this run's are still on their way, so a launch
    /// shows a library before the provider has answered. Every part stays awaited, so the page
    /// still reads as loading, and each part's primed rows stay until the provider has sent all
    /// of that part.
    /// A shelf that has already heard from its provider is left alone.
    fn prime(&mut self, shelf: Shelf, cx: &mut Context<Self>) {
        let session = self.session.read(cx);
        let provider = match shelf {
            Shelf::Streaming => session.provider_slug(),
            Shelf::Local => (!session.local_paths().is_empty()).then(|| session.local_slug()),
        };
        let Some(provider) = provider else {
            return;
        };

        let snapshots = self.snapshots.clone();
        let io = self.io.clone();
        self.primed[shelf.slot()] = false;
        self.priming[shelf.slot()] = Some(cx.spawn(async move |this, cx| {
            let remembered = io
                .spawn_blocking(move || snapshots.restore(provider))
                .await
                .ok()
                .flatten();
            this.update(cx, |this, cx| {
                this.primed[shelf.slot()] = true;
                cx.notify();
                let Some(remembered) = remembered else {
                    return;
                };
                let held = this.held_mut(shelf);
                if !matches!(held.state, LibraryState::Empty | LibraryState::Loading) {
                    return;
                }
                let Remembered {
                    shape,
                    totals,
                    parts,
                    tracks,
                    playlists,
                    albums,
                    artists,
                    starred_tracks,
                    starred_albums,
                    starred_artists,
                } = remembered;
                log::debug!(
                    "library: the {} shelf starts from a snapshot of {} songs, {} playlists, \
                     {} albums and {} artists",
                    shelf.name(),
                    tracks.len(),
                    playlists.len(),
                    albums.len(),
                    artists.len()
                );
                held.shape = shape;
                held.expected = totals;
                held.stale = parts.into_iter().collect();
                held.awaited = LibraryPart::ALL.to_vec();
                held.starred = Starred {
                    tracks: starred_tracks.into(),
                    albums: starred_albums.into(),
                    artists: starred_artists.into(),
                    dates: OnceCell::new(),
                };
                held.state = LibraryState::Ready(Ready {
                    tracks: tracks.into(),
                    playlists: playlists.into(),
                    albums: albums.into(),
                    artists: artists.into(),
                    problems: Vec::new(),
                });
                cx.notify();
            })
            .ok();
        }));
    }

    /// Remembers a list that has just arrived in full, for the next launch to show. A part that
    /// failed keeps whatever was remembered before it.
    fn keep(&self, shelf: Shelf, kind: Kind, part: LibraryPart, cx: &App) {
        let Some(provider) = self.provider_of(shelf, cx) else {
            return;
        };
        let held = self.held(shelf);
        let rows = match kind {
            Kind::Listed => {
                let LibraryState::Ready(ready) = &held.state else {
                    return;
                };
                if ready.problems.iter().any(|problem| problem.part == part) {
                    return;
                }
                Kept::listed(ready, part)
            }
            Kind::Starred => Kept::starred(&held.starred, part),
        };

        let snapshots = self.snapshots.clone();
        let shape = held.shape;
        let io = self.io.clone();
        drop(self.io.spawn_blocking(move || {
            let written = match rows {
                Kept::Tracks(rows) => {
                    snapshots.keep(provider, kind, part, shape, &rows);
                    rows.len()
                }
                Kept::Playlists(rows) => {
                    snapshots.keep(provider, kind, part, shape, &rows);
                    rows.len()
                }
                Kept::Albums(rows) => {
                    snapshots.keep(provider, kind, part, shape, &rows);
                    rows.len()
                }
                Kept::Artists(rows) => {
                    snapshots.keep(provider, kind, part, shape, &rows);
                    rows.len()
                }
            };
            // the snapshot's text of a long list is a burst as big as the list itself
            if written >= TRIM_ROWS {
                io.trim_heap_after_burst();
            }
        }));
    }

    /// Drops what a shelf remembered, so signing out of a provider takes its library with it.
    fn forget(&mut self, shelf: Shelf, cx: &App) {
        let Some(provider) = self.provider_of(shelf, cx) else {
            return;
        };
        self.priming[shelf.slot()] = None;
        self.primed[shelf.slot()] = true;
        let snapshots = self.snapshots.clone();
        drop(self.io.spawn_blocking(move || snapshots.forget(provider)));
    }

    /// The provider whose name a shelf's snapshots are filed under.
    fn provider_of(&self, shelf: Shelf, cx: &App) -> Option<&'static str> {
        let session = self.session.read(cx);
        match shelf {
            Shelf::Streaming => session.provider_slug(),
            Shelf::Local => Some(session.local_slug()),
        }
    }

    pub fn pin_targets(&self) -> Option<&[music::PinTarget]> {
        self.pin_targets.as_deref()
    }

    pub fn pin_pending(&self) -> bool {
        self.pin_task.is_some()
    }

    /// Changes the provider's own pin for `uri` and calls `done` with whether it stuck. A second
    /// change replaces the one in flight, so the last one wins and only its `done` runs. A pin
    /// the provider turns away for being past its limit or outside the library counts as stuck
    /// too, since Sonora keeps the pin itself and the sidebar has no limit of its own.
    pub fn set_pinned(
        &mut self,
        uri: String,
        pinned: bool,
        done: impl FnOnce(bool, &mut App) + 'static,
        cx: &mut Context<Self>,
    ) {
        if self
            .pin_targets
            .as_ref()
            .is_some_and(|items| holds_pin(items, &uri) == pinned)
        {
            return;
        }
        let Some(pins) = self
            .session
            .read(cx)
            .features_of(Shelf::Streaming)
            .get::<dyn Pins>()
        else {
            return;
        };
        // Keep an older refresh from overwriting the result of this mutation.
        self.pin_targets_task = None;
        let io = self.io.clone();
        self.pin_task = Some(cx.spawn(async move |this, cx| {
            let result = join(io.spawn(async move {
                let result = pins.set_pinned(&uri, pinned).await?;
                if result != music::PinOutcome::Updated {
                    return Ok((result, None));
                }
                let items = pins.pin_targets().await?;
                anyhow::ensure!(
                    holds_pin(&items, &uri) == pinned,
                    "the provider did not confirm the updated library pin"
                );
                Ok((result, Some(items)))
            }))
            .await;
            this.update(cx, |this, cx| {
                this.pin_task = None;
                match result {
                    Ok((music::PinOutcome::Updated, items)) => {
                        this.pin_targets = items;
                        done(true, cx);
                    }
                    Ok((music::PinOutcome::LimitReached, _)) => {
                        log::debug!(
                            "library: the provider's pin limit is reached, pinning locally"
                        );
                        done(true, cx);
                    }
                    Ok((music::PinOutcome::Outside, _)) => {
                        log::debug!("library: the item is not in the library, pinning locally");
                        done(true, cx);
                    }
                    Err(error) => {
                        log::warn!("library: cannot update the library pin: {error:#}");
                        Toasts::show(Outcome::Failed, "toast-library-pin-failed", cx);
                        done(false, cx);
                    }
                }
                // the change stopped the pin reads, which pick up again from here
                this.sync_pin_targets(cx);
                cx.notify();
            })
            .ok();
        }));
        cx.notify();
    }

    /// Reads pins from providers that keep them. Polling repeats every `PIN_POLL` while the provider
    /// needs it and still has pins.
    fn sync_pin_targets(&mut self, cx: &mut Context<Self>) {
        if self.pin_pending() {
            return;
        }
        self.pin_targets_task = None;
        let session = self.session.read(cx);
        let Some(pins) = session.features_of(Shelf::Streaming).get::<dyn Pins>() else {
            if self.pin_targets.take().is_some() {
                cx.notify();
            }
            return;
        };
        let Some(client) = session.client_of(Shelf::Streaming) else {
            return;
        };
        let live = client.connect().is_some();
        let io = self.io.clone();
        self.pin_targets_task = Some(cx.spawn(async move |this, cx| {
            loop {
                let pins = pins.clone();
                let loaded = join(io.spawn(async move { pins.pin_targets().await })).await;
                if this
                    .update(cx, |this, cx| match loaded {
                        Ok(items) if this.pin_targets.as_ref() != Some(&items) => {
                            this.pin_targets = Some(items);
                            cx.notify();
                        }
                        Ok(_) => {}
                        Err(error) => {
                            log::warn!("library: cannot read the provider's pins: {error:#}");
                            crate::noted(&error, cx);
                        }
                    })
                    .is_err()
                    || live
                {
                    break;
                }
                cx.background_executor().timer(PIN_POLL).await;
            }
        }));
    }

    fn held(&self, shelf: Shelf) -> &Held {
        &self.shelves[shelf.slot()]
    }

    fn held_mut(&mut self, shelf: Shelf) -> &mut Held {
        &mut self.shelves[shelf.slot()]
    }

    /// The feature `T` of the provider holding `shelf`, when that provider offers it.
    fn feature<T: Feature + ?Sized>(&self, shelf: Shelf, cx: &App) -> Option<Arc<T>> {
        self.session.read(cx).features_of(shelf).get::<T>()
    }

    pub fn state(&self, shelf: Shelf) -> &LibraryState {
        &self.held(shelf).state
    }

    /// Whether the shelf has rows to show, this run's or a snapshot's. The sidebar asks, so
    /// Your Library is there from the first frame a snapshot is read rather than from the
    /// moment the session finishes restoring.
    pub fn stocked(&self, shelf: Shelf) -> bool {
        self.held(shelf).ready().is_some()
    }

    /// What the shelf's pages list: favorites on a `Saved` shelf, everything on a `Catalog` one.
    pub fn shape(&self, shelf: Shelf) -> Shape {
        self.held(shelf).shape
    }

    /// When the listener favorited an item of `part`, on a catalog shelf whose rows carry the day
    /// each item joined the catalog instead. `None` for an item that is not a favorite and on a
    /// shelf whose rows are the favorites, since their `added_at` already holds that day.
    pub fn liked_at(&self, part: LibraryPart, id: &str) -> Option<i64> {
        let held = self.held(Shelf::of(id));
        if !held.shape.is_catalog() {
            return None;
        }
        held.starred.dates().of(part)?.get(id).copied()
    }

    /// When the listener favorited the track `id`, on whichever kind of shelf it is kept.
    /// `None` for a track that is no favorite and for one whose day the provider does not tell.
    pub fn track_saved_at(&self, id: &str) -> Option<i64> {
        self.liked_at(LibraryPart::Tracks, id)
            .or_else(|| self.favorites(id)?.tracks.find(id)?.added_at)
    }

    /// Whether a catalog shelf knows the day any favorite of `part` was made, so a Date liked
    /// column has something to show.
    pub fn dates_likes(&self, part: LibraryPart) -> bool {
        [Shelf::Streaming, Shelf::Local].into_iter().any(|shelf| {
            let held = self.held(shelf);
            held.shape.is_catalog()
                && held
                    .starred
                    .dates()
                    .of(part)
                    .is_some_and(|by_id| !by_id.is_empty())
        })
    }

    /// How many rows a part will have once it has all arrived, when the provider said on the
    /// first page. Nothing while nothing is known and nothing once the part has arrived, since
    /// the rows kept are then the count and the provider's total may have counted unplayable ones.
    pub fn expected(&self, shelf: Shelf, part: LibraryPart) -> Option<usize> {
        self.held(shelf).expected.get(&part).copied()
    }

    pub fn part_failed(&self, shelf: Shelf, part: LibraryPart) -> bool {
        self.part_problem(shelf, part).is_some()
    }

    /// Why a part of a shelf is empty, when it failed rather than arrived empty.
    pub fn part_problem(&self, shelf: Shelf, part: LibraryPart) -> Option<&str> {
        self.held(shelf)
            .ready()?
            .problems
            .iter()
            .find(|problem| problem.part == part)
            .map(|problem| problem.reason.as_str())
    }

    pub fn add_local_folder(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        self.session
            .update(cx, |session, cx| session.add_local_folder(path, cx));
    }

    pub fn add_local_folders(&mut self, paths: Vec<PathBuf>, cx: &mut Context<Self>) {
        self.session
            .update(cx, |session, cx| session.add_local_folders(paths, cx));
    }

    pub fn remove_local_folder(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        self.session
            .update(cx, |session, cx| session.remove_local_folder(&path, cx));
    }

    /// Reads the local folders again. `thorough` is the Rescan button: it distrusts the scan
    /// index, so nothing is taken on the word of a folder's modification time.
    pub fn rescan_local(&mut self, thorough: bool, cx: &mut Context<Self>) {
        self.session
            .update(cx, |session, cx| session.rescan_local(thorough, cx));
    }

    pub fn hide_local_tracks(&mut self, ids: &[String], cx: &mut Context<Self>) {
        if ids.is_empty() {
            return;
        }
        let removed: bool = {
            let held = self.held_mut(Shelf::Local);
            let mut removed = false;
            if let Some(ready) = held.ready_mut() {
                let before = ready.tracks.len();
                ready
                    .tracks
                    .retain(|track| !track.id.as_ref().is_some_and(|id| ids.contains(id)));
                removed |= ready.tracks.len() != before;
            }
            held.starred.dates.take();
            let before = held.starred.tracks.len();
            held.starred
                .tracks
                .retain(|track| !track.id.as_ref().is_some_and(|id| ids.contains(id)));
            removed || held.starred.tracks.len() != before
        };
        if removed {
            self.hidden_local_tracks.extend(ids.iter().cloned());
            cx.emit(LibraryEvent::TracksHidden(ids.to_vec()));
            cx.notify();
        }
    }

    pub fn local_track_hidden(&self, id: &str) -> bool {
        self.hidden_local_tracks.contains(id)
    }

    pub fn loading(&self, shelf: Shelf, part: LibraryPart) -> bool {
        let held = self.held(shelf);
        matches!(held.state, LibraryState::Loading) || held.awaited.contains(&part)
    }

    /// Whether a part of `shelf` still has rows on their way. While offline mode keeps the shelf
    /// to its downloads the provider sends nothing, so only the last run's snapshot is waited on.
    pub fn waiting(&self, shelf: Shelf, part: LibraryPart, cx: &App) -> bool {
        match Network::downloads_only(shelf, cx) {
            true => !self.primed[shelf.slot()],
            false => self.loading(shelf, part),
        }
    }

    /// Favorites credited to this artist, including collaborations, without cloning the library.
    pub fn favorites_by_artist<'a>(
        &'a self,
        artist_id: &'a str,
    ) -> impl Iterator<Item = &'a Track> {
        self.favorites(artist_id)
            .into_iter()
            .flat_map(|favorites| favorites.tracks.iter())
            .filter(move |track| {
                track
                    .artist_refs
                    .iter()
                    .any(|artist| artist.id.as_deref() == Some(artist_id))
            })
    }

    pub fn saved(&self, track_id: &str) -> bool {
        self.favorites(track_id)
            .is_some_and(|favorites| favorites.tracks.holds(track_id))
    }

    fn favorites(&self, id: &str) -> Option<Favorites<'_>> {
        self.held(Shelf::of(id)).favorites()
    }

    /// Whether a favorite change of the track is out with the provider. A removal its toast
    /// still holds back is not, so the heart can take it back.
    pub fn pending(&self, track_id: &str) -> bool {
        self.pending.contains_key(track_id)
            && !self
                .held_back
                .contains_key(&(Family::SavedTracks, track_id.to_owned()))
    }

    /// Flips the heart on a track. A removal is reported in a toast with an Undo, and the
    /// heart takes it back too while the toast is up.
    pub fn toggle(&mut self, track: Track, cx: &mut Context<Self>) {
        self.toggle_saved(track, true, None, cx);
    }

    /// Sets one track's favorite state and reports whether the provider accepted the change.
    pub fn save_track(
        &mut self,
        track: Track,
        saved: bool,
        cx: &mut Context<Self>,
    ) -> oneshot::Receiver<bool> {
        let (completion, result) = oneshot::channel();
        let Some(id) = track.id.as_deref() else {
            finish_save(Some(completion), false);
            return result;
        };
        if self.pending(id) {
            finish_save(Some(completion), false);
            return result;
        }
        if self.saved(id) == saved {
            finish_save(Some(completion), true);
            return result;
        }
        self.toggle_saved(track, false, Some(completion), cx);
        result
    }

    /// Favorites every track not yet a favorite, or takes every favorite out. Taking them out
    /// is reported in one toast with an Undo.
    pub fn save_tracks(&mut self, tracks: Vec<Track>, saved: bool, cx: &mut Context<Self>) {
        // read everything first, so the row index is built once
        let mut seen: HashSet<String> = HashSet::new();
        let mut taken_back: HashSet<String> = HashSet::new();
        let mut changes: [Vec<(Track, Option<Track>)>; 2] = [Vec::new(), Vec::new()];
        for mut track in tracks {
            let Some(id) = track.id.clone() else {
                continue;
            };
            // favoriting a track whose removal its toast still holds back takes the removal back
            if saved && self.release(Family::SavedTracks, &id, false) {
                taken_back.insert(id);
                continue;
            }
            if self.saved(&id) == saved || self.pending(&id) || !seen.insert(id.clone()) {
                continue;
            }
            if saved {
                track.stamp_added();
            }
            let previous = self
                .favorites(&id)
                .and_then(|held| held.tracks.find(&id).cloned());
            changes[Shelf::of(&id).slot()].push((track, previous));
        }
        if !taken_back.is_empty() {
            self.withdraw(Family::SavedTracks, &taken_back, cx);
        }

        for shelf in [Shelf::Streaming, Shelf::Local] {
            let changes = std::mem::take(&mut changes[shelf.slot()]);
            if changes.is_empty() || (shelf == Shelf::Streaming && self.session.read(cx).guest()) {
                continue;
            }
            let Some(client) = self.session.read(cx).client_of(shelf) else {
                continue;
            };
            for (track, previous) in &changes {
                let wait = previous.as_ref().and_then(|previous| {
                    let (go, wait) = oneshot::channel();
                    let id = track.id.clone()?;
                    self.held_back.insert((Family::SavedTracks, id), go);
                    let sweep = self.gather(Family::SavedTracks, cx);
                    self.answer(sweep, Some(Gone::SavedTrack(previous.clone())), cx);
                    Some(wait)
                });
                self.send_saved(
                    track.clone(),
                    previous.clone(),
                    wait,
                    None,
                    client.clone(),
                    cx,
                );
            }
            self.set_saved_all(shelf, &changes);
        }
        cx.notify();
    }

    /// Whether a track or album is in the shelf's own library, apart from its favorites. Only
    /// a `Catalog::Editable` provider draws the distinction, and there the pages list the
    /// library, so this is what they list.
    pub fn in_library(&self, id: &str) -> bool {
        self.held(Shelf::of(id))
            .ready()
            .is_some_and(|ready| ready.albums.holds(id) || ready.tracks.holds(id))
    }

    pub fn pending_library(&self, id: &str) -> bool {
        self.pending_library.contains_key(id)
    }

    pub fn set_track_in_library(
        &mut self,
        mut track: Track,
        present: bool,
        cx: &mut Context<Self>,
    ) {
        let gone = Gone::LibraryTrack(track.clone());
        let arrival = track
            .id
            .as_deref()
            .and_then(|id| self.held(Shelf::of(id)).arrival)
            .unwrap_or(Arrival::NewestFirst);
        track.stamp_added();
        self.set_in_library(MediaKind::Track, present, gone, cx, move |this, shelf| {
            if let Some(ready) = this.held_mut(shelf).ready_mut() {
                ready.tracks.retain(|known| known.id != track.id);
                if present {
                    arrival.admit(&mut ready.tracks, track);
                    return;
                }
            }
            if !present {
                this.set_saved(track, false);
            }
        });
    }

    pub fn set_album_in_library(
        &mut self,
        mut album: Album,
        present: bool,
        cx: &mut Context<Self>,
    ) {
        let gone = Gone::LibraryAlbum(album.clone());
        album.stamp_added();
        self.set_in_library(MediaKind::Album, present, gone, cx, move |this, shelf| {
            if let Some(ready) = this.held_mut(shelf).ready_mut() {
                ready.albums.retain(|known| known.id != album.id);
                if present {
                    ready.albums.insert(0, album);
                    return;
                }
            }
            if !present {
                this.set_album_saved(album, false);
            }
        });
    }

    /// Asks the provider to put one item into its library or take it out, and applies
    /// `place` once it agrees, so the shelf's pages follow without a reload. A favorite on a
    /// `Catalog::Editable` provider is a mark on the library item, so `place` also drops the
    /// favorite of an item that left. A second ask about the same item while the first is out
    /// is dropped. A removal is reported with an Undo that puts `gone` back, and removals in the
    /// same turn share one toast.
    fn set_in_library(
        &mut self,
        kind: MediaKind,
        present: bool,
        gone: Gone,
        cx: &mut Context<Self>,
        place: impl FnOnce(&mut Self, Shelf) + 'static,
    ) {
        let Some(id) = gone.id().map(str::to_owned) else {
            return;
        };
        let name = gone.title().to_owned();
        if self.pending_library.contains_key(&id) {
            return;
        }
        let shelf = Shelf::of(&id);
        let Some(editable) = self.feature::<dyn EditableLibrary>(shelf, cx) else {
            return;
        };
        let sweep = (!present).then(|| self.gather(gone.family(), cx));
        let asked = id.clone();
        let answered = id.clone();
        let io = self.io.clone();
        let task = cx.spawn(async move |this, cx| {
            let result =
                join(io.spawn(async move { editable.set_in_library(kind, &asked, present).await }))
                    .await;
            this.update(cx, |this, cx| {
                this.pending_library.remove(&answered);
                match result {
                    Ok(()) => {
                        place(this, shelf);
                        match sweep {
                            Some(sweep) => this.answer(sweep, Some(gone), cx),
                            None => Toasts::show(Outcome::Done, "toast-library-added", cx),
                        }
                    }
                    Err(error) => {
                        if let Some(sweep) = sweep {
                            this.answer(sweep, None, cx);
                        }
                        log::warn!("library: cannot change the library: {error:#}");
                        let failed = match present {
                            true => "toast-library-add-failed",
                            false => "toast-library-remove-failed",
                        };
                        Toasts::linked(Outcome::Failed, failed, name, None, cx);
                    }
                }
                cx.notify();
            })
            .ok();
        });
        self.pending_library.insert(id, task);
    }

    pub fn saved_album(&self, album_id: &str) -> bool {
        self.favorites(album_id)
            .is_some_and(|favorites| favorites.albums.holds(album_id))
    }

    pub fn pending_album(&self, album_id: &str) -> bool {
        self.pending_albums.contains_key(album_id)
            && !self
                .held_back
                .contains_key(&(Family::SavedAlbums, album_id.to_owned()))
    }

    /// Favorites an album or takes it out of the favorites. A removal is reported with an Undo,
    /// and removals in the same turn share one toast.
    pub fn toggle_album(&mut self, album: Album, cx: &mut Context<Self>) {
        self.toggle_saved(album, true, None, cx);
    }

    /// Flips the heart on an album. Nothing is announced, since the heart is the way back.
    pub fn heart_album(&mut self, album: Album, cx: &mut Context<Self>) {
        self.toggle_saved(album, false, None, cx);
    }

    fn set_album_saved(&mut self, album: Album, saved: bool) {
        let Some(favorites) = self.held_mut(Shelf::of(&album.id)).favorites_mut() else {
            return;
        };
        let albums = favorites.albums;
        match saved {
            true if !albums.iter().any(|known| known.id == album.id) => albums.push(album),
            false => albums.retain(|known| known.id != album.id),
            _ => {}
        }
    }

    pub fn saved_artist(&self, artist_id: &str) -> bool {
        self.favorites(artist_id)
            .is_some_and(|favorites| favorites.artists.holds(artist_id))
    }

    pub fn pending_artist(&self, artist_id: &str) -> bool {
        self.pending_artists.contains_key(artist_id)
            && !self
                .held_back
                .contains_key(&(Family::SavedArtists, artist_id.to_owned()))
    }

    /// A listed artist, from the shelf's pages or its favorites.
    pub fn artist(&self, id: &str) -> Option<&SavedArtist> {
        let held = self.held(Shelf::of(id));
        held.ready()
            .and_then(|ready| ready.artists.find(id))
            .or_else(|| held.starred.artists.find(id))
    }

    /// Follows an artist or unfollows them. An unfollow is reported with an Undo, and
    /// unfollows in the same turn share one toast.
    pub fn toggle_artist(&mut self, artist: SavedArtist, cx: &mut Context<Self>) {
        self.toggle_saved(artist, true, None, cx);
    }

    /// Flips the heart on an artist. Nothing is announced, since the heart is the way back.
    pub fn heart_artist(&mut self, artist: SavedArtist, cx: &mut Context<Self>) {
        self.toggle_saved(artist, false, None, cx);
    }

    fn set_artist_saved(&mut self, artist: SavedArtist, saved: bool) {
        let Some(favorites) = self.held_mut(Shelf::of(&artist.id)).favorites_mut() else {
            return;
        };
        let artists = favorites.artists;
        match saved {
            true if !artists.iter().any(|known| known.id == artist.id) => artists.push(artist),
            false => artists.retain(|known| known.id != artist.id),
            _ => {}
        }
    }

    /// Creates a playlist called `name` and fills it with `addition`, which may be empty.
    pub fn create_playlist(
        &mut self,
        name: String,
        addition: Addition,
        shelf: Shelf,
        cx: &mut Context<Self>,
    ) {
        self.mutate_playlist(
            PlaylistMutation {
                action: "create playlist",
                done: Some("toast-playlist-created"),
                name: None,
                target: None,
                invalidated: Vec::new(),
                shelf,
            },
            move |client| async move {
                let tracks = addition.resolve(&client).await?;
                let id = client.create_playlist(&name).await?;
                client.add_tracks_to_playlist(&id, &tracks).await?;
                let fetched = client.playlist(&id).await.map(|detail| detail.playlist);
                Ok(fetched.unwrap_or_else(|error| {
                    log::warn!("library: a new playlist is not readable yet: {error:#}");
                    Playlist {
                        id,
                        name,
                        owned: true,
                        ..Default::default()
                    }
                }))
            },
            Self::insert_playlist,
            cx,
        );
    }

    /// Opens a playlist in the rules editor: the provider's smart view lands in
    /// `smart_editing` and `LibraryEvent::SmartPlaylistReady` tells the editor. Ordinary
    /// playlists answer with `None` rules, which adding rules turns smart.
    pub fn open_smart_playlist(&mut self, id: String, shelf: Shelf, cx: &mut Context<Self>) {
        self.smart_opening += 1;
        let opening = self.smart_opening;
        let epoch = self.epochs[shelf.slot()];
        self.smart_editing = None;
        if self.session.read(cx).client_of(shelf).is_none() {
            Toasts::show(Outcome::Failed, "toast-playlist-signed-out", cx);
            return;
        }
        let smart = self.feature::<dyn SmartPlaylists>(shelf, cx);
        let io = self.io.clone();
        let asked = id.clone();
        cx.spawn(async move |this, cx| {
            let result = join(io.spawn(async move {
                smart
                    .context("this provider has no smart playlists")?
                    .smart_playlist(&asked)
                    .await
            }))
            .await;
            this.update(cx, |this, cx| {
                // A newer open answers instead, and an answer from before an account
                // change belongs to the account that asked, not this one.
                if this.smart_opening != opening || this.epochs[shelf.slot()] != epoch {
                    return;
                }
                this.smart_editing = Some(SmartEditing {
                    id: id.clone(),
                    outcome: result.map_err(|error| format!("{error:#}")),
                    epoch,
                });
                cx.emit(LibraryEvent::SmartPlaylistReady(id));
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Closes the rules editor: any read still out for it is too old to land.
    pub fn close_smart_playlist(&mut self, cx: &mut Context<Self>) {
        self.smart_opening += 1;
        self.smart_editing = None;
        cx.notify();
    }

    /// Makes a smart playlist from a name and its rules. The provider answers with the new
    /// playlist, which joins the shelf like any other.
    pub fn create_smart_playlist<F>(
        &mut self,
        name: String,
        rules: music::SmartRules,
        shelf: Shelf,
        on_done: F,
        cx: &mut Context<Self>,
    ) where
        F: FnOnce(&mut Self, bool, &mut Context<Self>) + 'static,
    {
        let smart = self.feature::<dyn SmartPlaylists>(shelf, cx);
        self.mutate_playlist_result(
            PlaylistMutation {
                action: "create smart playlist",
                done: Some("toast-playlist-created"),
                name: None,
                target: None,
                invalidated: Vec::new(),
                shelf,
            },
            move |_| async move {
                let smart = smart.context("this provider has no smart playlists")?;
                let id = smart.create_smart_playlist(&name, &rules).await?;
                let fetched = smart.smart_playlist(&id).await;
                Ok(fetched.unwrap_or_else(|error| {
                    log::warn!("library: a new smart playlist is not readable yet: {error:#}");
                    music::SmartPlaylist {
                        id,
                        name,
                        owned: true,
                        rules: Some(rules),
                        ..Default::default()
                    }
                }))
            },
            |this, result, cx| match result {
                Ok(created) => {
                    this.insert_playlist(
                        Playlist {
                            id: created.id,
                            name: created.name,
                            owner: created.owner,
                            owned: created.owned,
                            public: created.public,
                            track_count: created.track_count,
                            read_only: true,
                            ..Default::default()
                        },
                        cx,
                    );
                    on_done(this, true, cx);
                }
                Err(()) => on_done(this, false, cx),
            },
            cx,
        );
    }

    /// Saves the fields a rules editor changed. Only the `Some` fields leave the app, so a
    /// name the editor did not touch stays as it is. The playlist's cached pages go stale:
    /// new rules make a different track list.
    pub fn save_smart_playlist<F>(
        &mut self,
        id: String,
        update: music::SmartPlaylistUpdate,
        on_done: F,
        cx: &mut Context<Self>,
    ) where
        F: FnOnce(&mut Self, bool, &mut Context<Self>) + 'static,
    {
        // An editor whose rules were read under another account must not write them here:
        // the same playlist id on a new account is a different playlist's rules.
        let epoch = self.epochs[Shelf::of(&id).slot()];
        let fresh = self
            .smart_editing
            .as_ref()
            .is_some_and(|editing| editing.id == id && editing.epoch == epoch);
        if !fresh {
            log::warn!("library: refusing a smart playlist save from a stale editor");
            Toasts::show(Outcome::Failed, "toast-playlist-failed", cx);
            on_done(self, false, cx);
            return;
        }
        let changed = id.clone();
        let smart = self.feature::<dyn SmartPlaylists>(Shelf::of(&id), cx);
        self.mutate_playlist_result(
            PlaylistMutation {
                action: "edit smart playlist",
                done: Some("toast-playlist-updated"),
                name: None,
                target: None,
                invalidated: vec![id.clone()],
                shelf: Shelf::of(&id),
            },
            move |_| async move {
                smart
                    .context("this provider has no smart playlists")?
                    .update_smart_playlist(&id, update)
                    .await
            },
            move |this, result, cx| match result {
                Ok(saved) => {
                    let name = saved.name.clone();
                    let public = saved.public;
                    let track_count = saved.track_count;
                    let read_only = saved.rules.is_some();
                    this.amend_playlist(
                        &changed,
                        |playlist| {
                            playlist.name = name;
                            playlist.public = public;
                            playlist.track_count = track_count;
                            playlist.read_only = read_only;
                        },
                        cx,
                    );
                    if let Some(editing) = &mut this.smart_editing
                        && editing.id == changed
                    {
                        editing.outcome = Ok(saved);
                    }
                    cx.emit(LibraryEvent::PlaylistChanged(changed.clone()));
                    cx.emit(LibraryEvent::SmartPlaylistReady(changed));
                    on_done(this, true, cx);
                }
                Err(()) => on_done(this, false, cx),
            },
            cx,
        );
    }

    /// Reads the M3U playlist at `path`, or gathers the folder at `path`, into a new local
    /// playlist named after what was picked. The toast says how many songs were left out for not
    /// being in the library, and nothing is made when none of them is.
    ///
    /// A folder the library does not scan holds no songs it knows, so it is refused by name
    /// rather than reported empty, and the toast offers to add it as a music folder.
    pub fn import_playlist(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        if path.is_dir() && !self.session.read(cx).scans(&path) {
            let session = self.session.clone();
            let folder = path.clone();
            Toasts::post(
                Toast::new(Outcome::Failed, "toast-playlist-folder-unscanned")
                    .name(folder_name(&path))
                    .action("settings-add-folder", move |cx| {
                        session.update(cx, |session, cx| {
                            session.add_local_folder(folder.clone(), cx)
                        });
                    }),
                cx,
            );
            return;
        }
        let files = self.feature::<dyn PlaylistFiles>(Shelf::Local, cx);
        self.mutate_playlist(
            PlaylistMutation {
                action: "import playlist",
                done: None,
                name: None,
                target: None,
                invalidated: Vec::new(),
                shelf: Shelf::Local,
            },
            move |_| async move {
                files
                    .context("this provider cannot import playlist files")?
                    .import_playlist(&path)
                    .await
            },
            |this, imported, cx| {
                let ImportedPlaylist {
                    playlist,
                    name,
                    skipped,
                } = imported;
                let Some(playlist) = playlist else {
                    Toasts::about(Outcome::Failed, "toast-playlist-import-empty", name, cx);
                    return;
                };
                let target = Some(Target::Playlist(SharedString::from(playlist.id.clone())));
                let key = match skipped {
                    0 => "toast-playlist-imported",
                    _ => "toast-playlist-imported-partly",
                };
                this.insert_playlist(playlist, cx);
                Toasts::post(
                    Toast::new(Outcome::Done, key)
                        .name(name)
                        .count(skipped)
                        .target(target),
                    cx,
                );
            },
            cx,
        );
    }

    /// Creates a hybrid playlist holding both local and streaming tracks.
    pub fn create_hybrid_playlist(
        &mut self,
        name: String,
        tracks: Vec<music::Track>,
        cx: &mut Context<Self>,
    ) {
        let title = name.clone();
        self.mutate_playlist(
            PlaylistMutation {
                action: "create hybrid playlist",
                done: None,
                name: Some(name),
                target: None,
                invalidated: Vec::new(),
                shelf: Shelf::Local,
            },
            move |client| async move {
                let id = client.create_hybrid_playlist(&title, &tracks).await?;
                client.playlist(&id).await
            },
            |this, detail, cx| {
                let playlist = detail.playlist;
                let target = Some(Target::Playlist(SharedString::from(playlist.id.clone())));
                this.insert_playlist(playlist.clone(), cx);
                Toasts::post(
                    Toast::new(Outcome::Done, "toast-playlist-created")
                        .name(playlist.name)
                        .target(target),
                    cx,
                );
            },
            cx,
        );
    }

    /// Writes a local playlist to `path` as M3U8.
    pub fn export_playlist(&mut self, id: String, path: PathBuf, cx: &mut Context<Self>) {
        let files = self.feature::<dyn PlaylistFiles>(Shelf::of(&id), cx);
        self.mutate_playlist(
            PlaylistMutation {
                action: "export playlist",
                done: Some("toast-playlist-exported"),
                name: None,
                target: None,
                invalidated: Vec::new(),
                shelf: Shelf::of(&id),
            },
            move |_| async move {
                files
                    .context("this provider cannot export playlist files")?
                    .export_playlist(&id, &path)
                    .await
            },
            |_, (), _| {},
            cx,
        );
    }

    pub fn rename_playlist(&mut self, id: String, name: String, cx: &mut Context<Self>) {
        let renamed = (id.clone(), name.clone());
        self.mutate_playlist(
            PlaylistMutation {
                action: "rename playlist",
                done: Some("toast-playlist-renamed"),
                name: None,
                target: None,
                shelf: Shelf::of(&id),
                invalidated: vec![id.clone()],
            },
            move |client| async move { client.rename_playlist(&id, &name).await },
            move |this, _, cx| {
                let (id, name) = renamed;
                this.amend_playlist(&id, |playlist| playlist.name = name, cx);
            },
            cx,
        );
    }

    pub fn set_playlist_public(&mut self, id: String, public: bool, cx: &mut Context<Self>) {
        let changed = id.clone();
        let visibility = self.feature::<dyn PlaylistVisibility>(Shelf::of(&id), cx);
        self.mutate_playlist(
            PlaylistMutation {
                action: "change playlist visibility",
                done: Some("toast-playlist-visibility"),
                name: None,
                target: None,
                shelf: Shelf::of(&id),
                invalidated: vec![id.clone()],
            },
            move |_| async move {
                visibility
                    .context("this provider cannot change a playlist's visibility")?
                    .set_playlist_public(&id, public)
                    .await
            },
            move |this, _, cx| {
                this.amend_playlist(&changed, |playlist| playlist.public = public, cx);
            },
            cx,
        );
    }

    /// Saves what the edit dialog changed about a playlist: a new name, a new cover or both, in
    /// one write. The playlist then shows the cover the provider reports, or the picked file
    /// while the provider still reports the old one.
    pub fn edit_playlist(
        &mut self,
        id: String,
        name: Option<String>,
        cover: CoverEdit,
        cx: &mut Context<Self>,
    ) {
        let picture = match cover {
            CoverEdit::Keep => {
                if let Some(name) = name {
                    self.rename_playlist(id, name, cx);
                }
                return;
            }
            CoverEdit::Replace(path) => Some(path),
            CoverEdit::Remove => None,
        };
        let before = self
            .playlist(&id)
            .and_then(|playlist| playlist.cover.clone());
        let changed = id.clone();
        let renamed = name.clone();
        let replacing = picture.is_some();
        let shown = before.clone();
        let done = match (name.is_some(), picture.is_some()) {
            (true, _) => "toast-playlist-updated",
            (false, true) => "toast-playlist-cover-changed",
            (false, false) => "toast-playlist-cover-removed",
        };
        let covers = self.feature::<dyn PlaylistCovers>(Shelf::of(&id), cx);
        self.mutate_playlist_result(
            PlaylistMutation {
                action: "edit playlist",
                done: Some(done),
                name: None,
                target: None,
                shelf: Shelf::of(&id),
                invalidated: vec![id.clone()],
            },
            move |_| async move {
                let image = match &picture {
                    Some(path) => Some(tokio::fs::read(path).await.map_err(|error| {
                        anyhow::Error::new(music::cover::Unusable::Unopenable)
                            .context(format!("cannot read {}: {error}", path.display()))
                    })?),
                    None => None,
                };
                let reported = covers
                    .context("this provider cannot change a playlist's cover")?
                    .edit_playlist_appearance(&id, name.as_deref(), image.as_deref())
                    .await?;
                Ok(match picture {
                    Some(path) if reported.is_none() || reported == before => {
                        Some(format!("file://{}", path.display()))
                    }
                    _ => reported,
                })
            },
            move |this, result, cx| {
                let Ok(cover) = result else {
                    // A replace can fail after the picture landed, as when Deezer attaches it
                    // and then refuses the rename, so the cover is no longer known to be the
                    // provider's own.
                    if replacing {
                        this.amend_playlist_quietly(&changed, |playlist| {
                            if playlist.cover_origin == music::CoverOrigin::Provider {
                                playlist.cover_origin = music::CoverOrigin::Unknown;
                            }
                        });
                    }
                    return;
                };
                let bare = cover.is_none();
                this.amend_playlist(
                    &changed,
                    |playlist| {
                        let origin = std::mem::take(&mut playlist.cover_origin);
                        playlist.cover_origin = match replacing {
                            true => origin.replaced(shown),
                            false => origin.removed(),
                        };
                        playlist.cover = cover;
                        if let Some(name) = renamed {
                            playlist.name = name;
                        }
                    },
                    cx,
                );
                if bare {
                    this.build_mosaics(cx);
                }
                cx.emit(LibraryEvent::PlaylistChanged(changed));
            },
            cx,
        );
    }

    pub fn add_to_playlist(
        &mut self,
        playlist_id: String,
        track_id: String,
        cx: &mut Context<Self>,
    ) {
        self.add_tracks_to_playlist(playlist_id, Addition::Tracks(vec![track_id]), cx);
    }

    /// Adds `addition` to a playlist. Local storage ignores duplicates. On streaming, an
    /// album skips tracks the playlist is known to hold, while named tracks can be added again.
    pub fn add_tracks_to_playlist(
        &mut self,
        playlist_id: String,
        mut addition: Addition,
        cx: &mut Context<Self>,
    ) {
        // a track whose removal from the playlist still waits on its toast is only taken back
        if let Addition::Tracks(ids) = &mut addition {
            let back = self.take_back_tracks(&playlist_id, ids, cx);
            ids.retain(|id| !back.contains(id));
        }
        if addition.is_empty() {
            return;
        }
        if self
            .playlist(&playlist_id)
            .is_some_and(|playlist| playlist.read_only)
        {
            Toasts::show(Outcome::Info, "toast-playlist-ruled", cx);
            return;
        }
        let added = playlist_id.clone();
        let shelf = Shelf::of(&playlist_id);
        let epoch = self.epochs[shelf.slot()];
        let known = match addition {
            Addition::Album(_) if !shelf.local() => {
                self.contents.get(&playlist_id).cloned().unwrap_or_default()
            }
            _ => HashSet::new(),
        };
        let name = self
            .playlist(&playlist_id)
            .map(|playlist| playlist.name.clone());
        let target = Some(Target::Playlist(SharedString::from(playlist_id.clone())));
        self.mutate_playlist(
            PlaylistMutation {
                action: "add track to playlist",
                done: Some("toast-track-added"),
                name,
                target,
                shelf,
                invalidated: vec![playlist_id.clone()],
            },
            move |client| async move {
                let mut track_ids = addition.resolve(&client).await?;
                track_ids.retain(|id| !known.contains(id));
                let write = client.add_tracks_to_playlist(&playlist_id, &track_ids);
                if shelf.local() {
                    let snapshot =
                        read_after_local_add(write, || client.playlist(&playlist_id)).await?;
                    Ok(PlaylistAddition::Local(snapshot))
                } else {
                    write.await?;
                    Ok(PlaylistAddition::Streaming(track_ids))
                }
            },
            move |this, outcome, cx| match outcome {
                PlaylistAddition::Streaming(track_ids) => this.note_added(&added, track_ids, cx),
                PlaylistAddition::Local(snapshot) => {
                    if this.epochs[shelf.slot()] == epoch {
                        this.note_local_add(&added, snapshot, cx);
                    } else {
                        // The write succeeded, but only the current client can reconcile it. A
                        // membership read begun before the rescan would land old rows, so drop it.
                        this.reading.remove(&added);
                        this.contents.remove(&added);
                        this.refresh(shelf, cx);
                    }
                    cx.emit(LibraryEvent::PlaylistChanged(added));
                }
            },
            cx,
        );
    }

    /// Adds a track to a playlist and takes it out of `leaving`, reported in one toast whose
    /// Undo reverses both. Both go in the same change, so nothing leaves when the add fails.
    pub fn move_to_playlist(
        &mut self,
        playlist_id: String,
        track_id: String,
        leaving: Leaving,
        cx: &mut Context<Self>,
    ) {
        // a removal from the target that still waits on its toast is taken back, not written
        self.take_back_tracks(&playlist_id, std::slice::from_ref(&track_id), cx);
        // The provider takes out every copy, so an Undo must not touch a track already there.
        let held = self.holds(&playlist_id, &track_id) == Some(true);
        let (origin, liked) = match leaving {
            Leaving::Playlist(origin) => (Some(origin), None),
            Leaving::Liked => (None, self.favorite(&track_id)),
        };
        let mut invalidated = vec![playlist_id.clone()];
        invalidated.extend(origin.clone());
        let (target, track, from, unlike) = (
            playlist_id.clone(),
            track_id.clone(),
            origin.clone(),
            liked.is_some(),
        );
        self.mutate_playlist(
            PlaylistMutation {
                action: "move track to playlist",
                done: None,
                name: None,
                target: None,
                shelf: Shelf::of(&playlist_id),
                invalidated,
            },
            move |client| async move {
                client
                    .add_tracks_to_playlist(&target, std::slice::from_ref(&track))
                    .await?;
                if let Some(from) = &from {
                    client.remove_track_from_playlist(from, &track).await?;
                }
                if unlike {
                    client.set_track_saved(&track, false).await?;
                }
                Ok(())
            },
            move |this, (), cx| {
                this.note_added(&playlist_id, vec![track_id.clone()], cx);
                let left = match (origin, liked) {
                    (Some(origin), _) => {
                        this.note_removed(&origin, vec![track_id.clone()], 1, cx);
                        Some(Left::Playlist(origin))
                    }
                    (None, Some(track)) => {
                        this.set_saved(track.clone(), false);
                        cx.notify();
                        Some(Left::Liked(Box::new(track)))
                    }
                    (None, None) => None,
                };
                this.raise_move(playlist_id, track_id, left, held, cx);
            },
            cx,
        );
    }

    /// The favorite a moved track leaves, kept whole so the Undo can favorite it again. Only a
    /// favorite the shelf lists and no request is changing can leave.
    fn favorite(&self, track_id: &str) -> Option<Track> {
        let track = self
            .held(Shelf::Streaming)
            .ready()
            .and_then(|ready| ready.tracks.find(track_id))
            .filter(|_| self.saved(track_id) && !self.pending(track_id))
            .cloned();
        if track.is_none() {
            log::warn!("library: cannot unlike a moved track the favorites do not list");
        }
        track
    }

    /// Reports a move in one toast. Its Undo takes the track back out of the playlist, unless
    /// the playlist `held` it already, and puts it back where it came from. A track that left
    /// nothing was only added, and is reported that way.
    fn raise_move(
        &mut self,
        playlist_id: String,
        track_id: String,
        left: Option<Left>,
        held: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(name) = self
            .playlist(&playlist_id)
            .map(|playlist| playlist.name.clone())
        else {
            return;
        };
        let target = Some(Target::Playlist(SharedString::from(playlist_id.clone())));
        let Some(left) = left else {
            Toasts::linked(Outcome::Done, "toast-track-added", name, target, cx);
            return;
        };
        let library = cx.weak_entity();
        let epoch = self.epochs[Shelf::of(&playlist_id).slot()];
        let toast = Toast::new(Outcome::Done, "toast-track-moved")
            .name(name)
            .target(target)
            .undo(move |cx| {
                let (playlist_id, track_id, left) =
                    (playlist_id.clone(), track_id.clone(), left.clone());
                library
                    .update(cx, |this, cx| {
                        if this.epochs[Shelf::of(&playlist_id).slot()] == epoch {
                            this.unmove(playlist_id, track_id, left, held, cx);
                        }
                    })
                    .ok();
            });
        Toasts::post(toast, cx);
    }

    /// Reverses a move for its Undo in one change, since a second playlist change would be
    /// refused as busy. An origin that holds the track again is left alone.
    fn unmove(
        &mut self,
        playlist_id: String,
        track_id: String,
        left: Left,
        held: bool,
        cx: &mut Context<Self>,
    ) {
        let (origin, liked) = match left {
            Left::Playlist(origin) => {
                let again = self.holds(&origin, &track_id) == Some(true);
                ((!again).then_some(origin), None)
            }
            Left::Liked(track) => (None, Some(*track)),
        };
        if held && origin.is_none() && liked.is_none() {
            return;
        }
        let mut invalidated = vec![playlist_id.clone()];
        invalidated.extend(origin.clone());
        let (target, track, back, relike) = (
            playlist_id.clone(),
            track_id.clone(),
            origin.clone(),
            liked.is_some(),
        );
        self.mutate_playlist(
            PlaylistMutation {
                action: "undo a move",
                done: None,
                name: None,
                target: None,
                shelf: Shelf::of(&playlist_id),
                invalidated,
            },
            move |client| async move {
                if let Some(back) = &back {
                    client
                        .add_tracks_to_playlist(back, std::slice::from_ref(&track))
                        .await?;
                }
                if relike {
                    client.set_track_saved(&track, true).await?;
                }
                if !held {
                    client.remove_track_from_playlist(&target, &track).await?;
                }
                Ok(())
            },
            move |this, (), cx| {
                if let Some(origin) = origin {
                    this.note_added(&origin, vec![track_id.clone()], cx);
                }
                if let Some(track) = liked {
                    this.set_saved(track, true);
                    cx.notify();
                }
                if !held {
                    this.note_removed(&playlist_id, vec![track_id], 1, cx);
                }
            },
            cx,
        );
    }

    /// Reconciles a confirmed local add without counting the requested ids as inserts.
    fn note_local_add(
        &mut self,
        id: &str,
        snapshot: anyhow::Result<LocalPlaylistSnapshot>,
        cx: &mut Context<Self>,
    ) {
        self.reading.remove(id);
        match snapshot {
            Ok(LocalPlaylistSnapshot {
                track_count,
                cover,
                modified_at,
                tracks,
            }) => {
                let found = self.amend_playlist_quietly(id, |row| {
                    row.track_count = track_count;
                    row.cover = cover;
                    row.modified_at = modified_at;
                });
                self.contents.insert(id.to_owned(), tracks);
                // An in-flight shelf load can still replace the updated row with an older one.
                if !found || self.held(Shelf::Local).loading() {
                    self.refresh(Shelf::Local, cx);
                }
            }
            Err(error) => {
                log::warn!("library: cannot read the changed local playlist: {error:#}");
                self.contents.remove(id);
                self.refresh(Shelf::Local, cx);
            }
        }
    }

    /// Records tracks a provider added to a playlist.
    fn note_added(&mut self, playlist_id: &str, track_ids: Vec<String>, cx: &mut Context<Self>) {
        let added_count = track_ids.len() as u32;
        self.amend_playlist(
            playlist_id,
            |playlist| playlist.track_count += added_count,
            cx,
        );
        if let Some(ids) = self.contents.get_mut(playlist_id) {
            ids.extend(track_ids);
        }
        cx.emit(LibraryEvent::TrackAdded {
            playlist: playlist_id.to_owned(),
        });
    }

    /// Records tracks a provider took out of a playlist, `dropped_count` rows in all.
    fn note_removed(
        &mut self,
        playlist_id: &str,
        track_ids: Vec<String>,
        dropped_count: u32,
        cx: &mut Context<Self>,
    ) {
        self.amend_playlist(
            playlist_id,
            |playlist| playlist.track_count = playlist.track_count.saturating_sub(dropped_count),
            cx,
        );
        if let Some(ids) = self.contents.get_mut(playlist_id) {
            for track in &track_ids {
                ids.remove(track);
            }
        }
        cx.emit(LibraryEvent::TracksDropped {
            playlist: playlist_id.to_owned(),
            tracks: track_ids,
        });
    }

    pub fn remove_from_playlist(
        &mut self,
        playlist_id: String,
        track_id: String,
        cx: &mut Context<Self>,
    ) {
        self.remove_tracks_from_playlist(playlist_id, vec![track_id], cx);
    }

    /// Takes tracks out of a playlist at once and reports it in a toast with an Undo. The
    /// provider hears of it only once that toast goes, so an Undo shows the rows where they were.
    /// Every copy of a named track goes, the way the page drops every row of it, so `rows` names
    /// a track once for each copy the playlist holds and the count follows it.
    pub fn remove_tracks_from_playlist(
        &mut self,
        playlist_id: String,
        rows: Vec<String>,
        cx: &mut Context<Self>,
    ) {
        if rows.is_empty() {
            return;
        }
        let shelf = Shelf::of(&playlist_id);
        if self.reordering(&playlist_id) {
            log::warn!(
                "library: cannot remove tracks before the new order of the playlist is written"
            );
            Toasts::show(Outcome::Failed, "toast-playlist-busy", cx);
            self.arm_reorders(Duration::ZERO, cx);
            return;
        }
        if self.session.read(cx).client_of(shelf).is_none() {
            log::warn!("library: cannot remove tracks from a playlist while signed out");
            Toasts::show(Outcome::Failed, "toast-playlist-signed-out", cx);
            return;
        }
        let tracks = distinct(&rows);
        let dropped_count = rows.len() as u32;
        self.amend_playlist(
            &playlist_id,
            |playlist| playlist.track_count = playlist.track_count.saturating_sub(dropped_count),
            cx,
        );
        if let Some(ids) = self.contents.get_mut(&playlist_id) {
            for track in &tracks {
                ids.remove(track);
            }
        }
        cx.emit(LibraryEvent::TracksHeld {
            playlist: playlist_id.clone(),
            tracks,
        });
        self.hold_rows(playlist_id, rows, cx);
    }

    /// The tracks taken out of a playlist that the provider still lists, which a page leaves
    /// out of what it loads.
    pub fn withheld(&self, playlist_id: &str) -> HashSet<String> {
        let epoch = self.epochs[Shelf::of(playlist_id).slot()];
        self.held_rows
            .iter()
            .filter(|held| held.playlist == playlist_id && held.epoch == epoch)
            .flat_map(|held| held.rows.iter().cloned())
            .collect()
    }

    /// Holds `rows` back from the provider while a toast reports them. The toast still up for
    /// the same playlist counts these too, and its Undo takes all of them back.
    fn hold_rows(&mut self, playlist_id: String, rows: Vec<String>, cx: &mut Context<Self>) {
        let up = self
            .held_rows
            .iter()
            .position(|held| held.playlist == playlist_id && matches!(held.stage, Stage::Shown(_)));
        let joined = up.filter(
            |&at| matches!(self.held_rows[at].stage, Stage::Shown(toast) if showing(toast, cx)),
        );
        let at = match joined {
            Some(at) => {
                self.held_rows[at].rows.extend(rows);
                at
            }
            None => {
                // a toast that went without a word lets its removal go
                if let Some(at) = up {
                    self.held_rows[at].stage = Stage::Waiting;
                }
                let id = self.next_hold;
                self.next_hold += 1;
                self.held_rows.push(HeldRows {
                    id,
                    name: self
                        .playlist(&playlist_id)
                        .map(|playlist| playlist.name.clone()),
                    epoch: self.epochs[Shelf::of(&playlist_id).slot()],
                    playlist: playlist_id,
                    rows,
                    stage: Stage::Waiting,
                });
                self.held_rows.len() - 1
            }
        };
        let toast = Self::rows_toast(&self.held_rows[at], cx);
        let shown = match self.held_rows[at].stage {
            Stage::Shown(shown) => {
                Toasts::settle(shown, toast, cx);
                shown
            }
            _ => Toasts::post(toast, cx),
        };
        self.held_rows[at].stage = Stage::Shown(shown);
        self.write_held_rows(cx);
    }

    /// The toast that reports a held row removal. Its Undo takes the rows back, and its going
    /// any other way lets the provider hear of the removal.
    fn rows_toast(held: &HeldRows, cx: &mut Context<Self>) -> Toast {
        let target = Some(Target::Playlist(SharedString::from(held.playlist.clone())));
        // A playlist no longer in the library has no name to fill `$name`, so it gets the
        // message that does without one.
        let mut toast = match (held.rows.len(), held.name.is_some()) {
            (1, true) => Toast::new(Outcome::Done, "toast-track-removed"),
            (1, false) => Toast::new(Outcome::Done, "toast-track-removed-unnamed"),
            (count, true) => Toast::new(Outcome::Done, "toast-tracks-removed").count(count),
            (count, false) => {
                Toast::new(Outcome::Done, "toast-tracks-removed-unnamed").count(count)
            }
        }
        .target(target);
        if let Some(name) = held.name.clone() {
            toast = toast.name(name);
        }
        let hold = held.id;
        let library = cx.weak_entity();
        let release = move |cx: &mut App| {
            library
                .update(cx, |this, cx| this.release_rows(hold, cx))
                .ok();
        };
        let library = cx.weak_entity();
        toast
            .undo(move |cx| {
                library
                    .update(cx, |this, cx| this.take_back_rows(hold, cx))
                    .ok();
            })
            .on_dismiss(release.clone())
            .on_expire(release)
    }

    /// Lets the row removal held back as `hold` reach the provider, as its toast has gone.
    fn release_rows(&mut self, hold: usize, cx: &mut Context<Self>) {
        if let Some(held) = self
            .held_rows
            .iter_mut()
            .find(|held| held.id == hold && matches!(held.stage, Stage::Shown(_)))
        {
            held.stage = Stage::Waiting;
        }
        self.write_held_rows(cx);
    }

    /// Shows the rows of the removal held back as `hold` again for an Undo. The provider never
    /// heard of the removal, so nothing is written. A removal made under an account or folder
    /// set that has gone since is only let go of.
    fn take_back_rows(&mut self, hold: usize, cx: &mut Context<Self>) {
        let Some(at) = self
            .held_rows
            .iter()
            .position(|held| held.id == hold && matches!(held.stage, Stage::Shown(_)))
        else {
            return;
        };
        let held = self.held_rows.remove(at);
        if self.epochs[Shelf::of(&held.playlist).slot()] == held.epoch {
            self.restore_rows(held.playlist, &held.rows, cx);
        }
    }

    /// Counts the rows of a removal the provider never made as part of their playlist again,
    /// and has the pages that left them out show them where they were.
    fn restore_rows(&mut self, playlist_id: String, rows: &[String], cx: &mut Context<Self>) {
        let tracks = distinct(rows);
        let restored = rows.len() as u32;
        self.amend_playlist(
            &playlist_id,
            |playlist| playlist.track_count += restored,
            cx,
        );
        if let Some(ids) = self.contents.get_mut(&playlist_id) {
            ids.extend(tracks.iter().cloned());
        }
        cx.emit(LibraryEvent::TracksRestored {
            playlist: playlist_id,
            tracks,
        });
    }

    /// Takes `tracks` out of the removal from a playlist whose toast is still up, since adding
    /// them again undoes it, and answers the ones it took back. Their rows show where they were,
    /// and the toast counts the rows left or closes once none are.
    fn take_back_tracks(
        &mut self,
        playlist_id: &str,
        tracks: &[String],
        cx: &mut Context<Self>,
    ) -> HashSet<String> {
        let epoch = self.epochs[Shelf::of(playlist_id).slot()];
        let Some(at) = self.held_rows.iter().position(|held| {
            held.playlist == playlist_id
                && held.epoch == epoch
                && matches!(held.stage, Stage::Shown(toast) if showing(toast, cx))
        }) else {
            return HashSet::new();
        };
        let wanted: HashSet<&str> = tracks.iter().map(String::as_str).collect();
        let held = &mut self.held_rows[at];
        let (back, kept): (Vec<String>, Vec<String>) = std::mem::take(&mut held.rows)
            .into_iter()
            .partition(|row| wanted.contains(row.as_str()));
        held.rows = kept;
        let Stage::Shown(toast) = held.stage else {
            return HashSet::new();
        };
        if back.is_empty() {
            return HashSet::new();
        }
        match self.held_rows[at].rows.is_empty() {
            true => {
                self.held_rows.remove(at);
                Toasts::close(toast, cx);
            }
            false => {
                let shown = Self::rows_toast(&self.held_rows[at], cx);
                Toasts::settle(toast, shown, cx);
            }
        }
        self.restore_rows(playlist_id.to_owned(), &back, cx);
        back.into_iter().collect()
    }

    /// Writes the oldest held row removal whose toast has gone, one at a time and after the
    /// playlist change running now. One made under an account or folder set that has gone
    /// since is dropped unwritten.
    fn write_held_rows(&mut self, cx: &mut Context<Self>) {
        if self
            .held_rows
            .iter()
            .any(|held| held.stage == Stage::Writing)
        {
            return;
        }
        let epochs = self.epochs;
        self.held_rows.retain(|held| {
            held.stage != Stage::Waiting || epochs[Shelf::of(&held.playlist).slot()] == held.epoch
        });
        let Some(at) = self
            .held_rows
            .iter()
            .position(|held| held.stage == Stage::Waiting)
        else {
            return;
        };
        if self.playlist_task.is_some() {
            self.rows_timer = Some(cx.spawn(async move |this, cx| {
                cx.background_executor().timer(REORDER_RETRY).await;
                this.update(cx, |this, cx| {
                    this.rows_timer = None;
                    this.write_held_rows(cx);
                })
                .ok();
            }));
            return;
        }
        let held = &mut self.held_rows[at];
        held.stage = Stage::Writing;
        let hold = held.id;
        let playlist_id = held.playlist.clone();
        let tracks = distinct(&held.rows);
        // A new order of the playlist waits for this write, so the guard that turns changes
        // away for an unwritten order must not see it.
        let order = self.reorders.remove(&playlist_id);
        let written = playlist_id.clone();
        self.mutate_playlist_result(
            PlaylistMutation {
                action: "remove track from playlist",
                done: None,
                name: None,
                target: None,
                shelf: Shelf::of(&playlist_id),
                invalidated: vec![playlist_id.clone()],
            },
            move |client| async move {
                client
                    .remove_tracks_from_playlist(&written, &tracks)
                    .await
            },
            move |this, result, cx| this.held_rows_written(hold, result.is_ok(), cx),
            cx,
        );
        if let Some(order) = order {
            self.reorders.insert(playlist_id, order);
        }
    }

    /// Settles a held row removal once the provider answers, and writes the next one. Rows the
    /// provider kept come back on the pages that left them out.
    fn held_rows_written(&mut self, hold: usize, written: bool, cx: &mut Context<Self>) {
        if let Some(at) = self.held_rows.iter().position(|held| held.id == hold) {
            let held = self.held_rows.remove(at);
            match written {
                true => {
                    let tracks = distinct(&held.rows);
                    self.note_removed(&held.playlist, tracks, 0, cx);
                }
                false => self.restore_rows(held.playlist, &held.rows, cx),
            }
        }
        self.write_held_rows(cx);
    }

    /// Drops the streaming row removals as the account they were made under goes, so the next
    /// account never hears of them. A local write in flight went with the playlist task the
    /// caller dropped and goes again. With `signed_out`, the toasts of local removals go too,
    /// so those are written.
    fn forget_held_rows(&mut self, signed_out: bool, cx: &mut Context<Self>) {
        self.held_rows
            .retain(|held| Shelf::of(&held.playlist).local());
        for held in &mut self.held_rows {
            match held.stage {
                Stage::Writing => held.stage = Stage::Waiting,
                Stage::Shown(_) if signed_out => held.stage = Stage::Waiting,
                _ => {}
            }
        }
        self.write_held_rows(cx);
    }

    /// Lets the provider hear at once of the rows still held back from a playlist, closing their
    /// toast, since a change counted from the page's rows needs them gone first.
    fn release_held_rows(&mut self, playlist_id: &str, cx: &mut Context<Self>) {
        let mut closed = Vec::new();
        for held in &mut self.held_rows {
            if held.playlist == playlist_id
                && let Stage::Shown(toast) = held.stage
            {
                held.stage = Stage::Waiting;
                closed.push(toast);
            }
        }
        for toast in closed {
            Toasts::close(toast, cx);
        }
        self.write_held_rows(cx);
    }

    /// Takes the order the listener left a playlist's page in. `seen` is the order the page
    /// showed before this move, and only the first one taken since the last write counts, since
    /// the provider has not seen the moves after it. Moves made close together are written as
    /// one change once the listener pauses. A failure emits `ReorderFailed` and a success
    /// `PlaylistReordered`.
    pub fn reorder_playlist(
        &mut self,
        playlist_id: String,
        seen: Vec<String>,
        wanted: Vec<String>,
        cx: &mut Context<Self>,
    ) {
        self.forget_ahead(&playlist_id, cx);
        self.release_held_rows(&playlist_id, cx);
        self.reorders
            .entry(playlist_id)
            .and_modify(|pending| pending.wanted.clone_from(&wanted))
            .or_insert(PendingOrder { base: seen, wanted });
        self.arm_reorders(REORDER_PAUSE, cx);
    }

    /// Whether the playlist has a new order that is not written yet, or is being written.
    pub fn reordering(&self, playlist_id: &str) -> bool {
        self.reorders.contains_key(playlist_id)
            || self.writing_order.as_deref() == Some(playlist_id)
    }

    /// Writes the next pending order after `after`, replacing any write already waiting.
    fn arm_reorders(&mut self, after: Duration, cx: &mut Context<Self>) {
        self.reorder_timer = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(after).await;
            this.update(cx, |this, cx| {
                this.reorder_timer = None;
                this.write_reorder(cx);
            })
            .ok();
        }));
    }

    /// Writes one playlist's pending order, or tries again shortly when another change runs.
    fn write_reorder(&mut self, cx: &mut Context<Self>) {
        if self.playlist_task.is_some() {
            self.arm_reorders(REORDER_RETRY, cx);
            return;
        }
        let Some(id) = self.reorders.keys().next().cloned() else {
            return;
        };
        // the order was counted without the rows held back, so the provider drops them first
        if self.held_rows.iter().any(|held| held.playlist == id) {
            self.arm_reorders(REORDER_RETRY, cx);
            return;
        }
        let Some(PendingOrder { base, wanted }) = self.reorders.remove(&id) else {
            return;
        };
        if base == wanted {
            self.reordered(id, Ok(wanted), cx);
            return;
        }
        let changed = id.clone();
        self.writing_order = Some(id.clone());
        let order = self.feature::<dyn PlaylistOrder>(Shelf::of(&id), cx);
        let started = self.mutate_playlist(
            PlaylistMutation {
                action: "reorder a playlist",
                done: None,
                name: None,
                target: None,
                shelf: Shelf::of(&id),
                invalidated: vec![id.clone()],
            },
            move |_| async move {
                let written = match order {
                    Some(order) => order.reorder_playlist(&id, &base, &wanted).await,
                    None => Err(anyhow::anyhow!("this provider cannot reorder a playlist")),
                };
                Ok(written.map(|()| wanted))
            },
            move |this, written, cx| this.reordered(changed, written, cx),
            cx,
        );
        if !started && let Some(id) = self.writing_order.take() {
            self.reorders.remove(&id);
            cx.emit(LibraryEvent::ReorderFailed(id));
            if !self.reorders.is_empty() && self.reorder_timer.is_none() {
                self.arm_reorders(REORDER_RETRY, cx);
            }
        }
    }

    /// Settles a written order. The next order of the same playlist builds on what was written,
    /// while a failure drops it too, since it was counted from an order the provider never took.
    fn reordered(
        &mut self,
        id: String,
        written: anyhow::Result<Vec<String>>,
        cx: &mut Context<Self>,
    ) {
        self.writing_order = None;
        match written {
            Ok(order) => {
                if let Some(next) = self.reorders.get_mut(&id) {
                    next.base = order;
                }
                cx.emit(LibraryEvent::PlaylistReordered(id));
            }
            Err(error) => {
                log::warn!("library: cannot reorder a playlist: {error:#}");
                Toasts::show(Outcome::Failed, "toast-playlist-failed", cx);
                self.reorders.remove(&id);
                cx.emit(LibraryEvent::ReorderFailed(id));
            }
        }
        if !self.reorders.is_empty() && self.reorder_timer.is_none() {
            self.arm_reorders(REORDER_RETRY, cx);
        }
    }

    /// Drops the streaming orders not written yet, as the account they were made under goes
    /// away, while local ones stay queued. The write in flight goes with the playlist task the
    /// caller dropped, so its page loads again like the pages of the dropped orders.
    fn forget_reorders(&mut self, cx: &mut Context<Self>) {
        let dropped: Vec<String> = self
            .reorders
            .keys()
            .filter(|id| !Shelf::of(id).local())
            .cloned()
            .collect();
        for id in &dropped {
            self.reorders.remove(id);
        }
        let cancelled = self.writing_order.take();
        self.reorder_timer = None;
        for id in dropped.into_iter().chain(cancelled) {
            cx.emit(LibraryEvent::ReorderFailed(id));
        }
        if !self.reorders.is_empty() {
            self.arm_reorders(REORDER_RETRY, cx);
        }
    }

    pub fn delete_playlist(&mut self, id: String, cx: &mut Context<Self>) {
        let deleted = id.clone();
        self.mutate_playlist(
            PlaylistMutation {
                action: "delete playlist",
                done: Some("toast-playlist-deleted"),
                name: None,
                target: None,
                shelf: Shelf::of(&id),
                invalidated: vec![id.clone()],
            },
            move |client| async move { client.delete_playlist(&id).await },
            move |this, _, cx| this.forget_playlist(&deleted, cx),
            cx,
        );
    }

    pub fn add_playlist_to_library(&mut self, playlist: Playlist, cx: &mut Context<Self>) {
        let id = playlist.id.clone();
        self.mutate_playlist(
            PlaylistMutation {
                action: "add playlist to library",
                done: Some("toast-playlist-added"),
                name: None,
                target: None,
                shelf: Shelf::of(&id),
                invalidated: vec![id.clone()],
            },
            move |client| async move { client.add_playlist_to_library(&id).await },
            move |this, _, cx| this.insert_playlist(playlist, cx),
            cx,
        );
    }

    pub fn remove_playlist_from_library(&mut self, id: String, cx: &mut Context<Self>) {
        self.remove_playlists_from_library(vec![id], cx);
    }

    /// Takes playlists out of the library in one change, and reports it with an Undo that puts
    /// them back. They all have to sit on the shelf of the first. A failure after some went
    /// through stops the rest, and only the ones that went are reported.
    pub fn remove_playlists_from_library(&mut self, ids: Vec<String>, cx: &mut Context<Self>) {
        let Some(first) = ids.first() else {
            return;
        };
        let shelf = Shelf::of(first);
        let ids: Vec<String> = ids
            .into_iter()
            .filter(|id| Shelf::of(id) == shelf)
            .collect();
        let known: Vec<Playlist> = ids
            .iter()
            .filter_map(|id| self.playlist(id).cloned())
            .collect();
        self.mutate_playlist(
            PlaylistMutation {
                action: "remove playlist from library",
                done: None,
                name: None,
                target: None,
                shelf,
                invalidated: ids.clone(),
            },
            move |client| async move {
                each(ids, |id| {
                    let client = client.clone();
                    async move { client.remove_playlist_from_library(&id).await }
                })
                .await
            },
            move |this, removed, cx| {
                for id in &removed {
                    this.forget_playlist(id, cx);
                }
                let epoch = this.epochs[shelf.slot()];
                let gone: Vec<Removed> = known
                    .into_iter()
                    .filter(|playlist| removed.contains(&playlist.id))
                    .map(|playlist| Removed {
                        gone: Gone::Playlist(playlist),
                        epoch,
                    })
                    .collect();
                match gone.is_empty() {
                    true => Toasts::show(Outcome::Done, "toast-playlist-removed", cx),
                    false => this.raise(Family::Playlists, gone, cx),
                }
            },
            cx,
        );
    }

    /// Follows playlists again for an Undo, in one change, and brings back the pins that left
    /// with them.
    fn follow_again(&mut self, playlists: Vec<Playlist>, cx: &mut Context<Self>) {
        let Some(first) = playlists.first() else {
            return;
        };
        let shelf = Shelf::of(&first.id);
        let ids: Vec<String> = playlists
            .iter()
            .map(|playlist| playlist.id.clone())
            .collect();
        self.mutate_playlist(
            PlaylistMutation {
                action: "add playlist to library",
                done: Some("toast-playlist-added"),
                name: None,
                target: None,
                shelf,
                invalidated: ids.clone(),
            },
            move |client| async move {
                each(ids, |id| {
                    let client = client.clone();
                    async move { client.add_playlist_to_library(&id).await }
                })
                .await
            },
            move |this, added, cx| {
                for playlist in playlists {
                    if !added.contains(&playlist.id) {
                        continue;
                    }
                    let id = playlist.id.clone();
                    this.insert_playlist(playlist, cx);
                    cx.emit(LibraryEvent::PlaylistBack(id));
                }
            },
            cx,
        );
    }

    /// A listed album, from the shelf's pages or its favorites.
    pub fn album(&self, id: &str) -> Option<&Album> {
        let held = self.held(Shelf::of(id));
        held.ready()
            .and_then(|ready| ready.albums.find(id))
            .or_else(|| held.starred.albums.find(id))
    }

    pub fn holds(&self, playlist_id: &str, track_id: &str) -> Option<bool> {
        Some(self.contents.get(playlist_id)?.contains(track_id))
    }

    /// Gives each coverless streaming playlist the mosaic already on disk for it, and answers
    /// the ones still to build with their stamps. The list is written only when a mosaic is
    /// found, so a snapshot write holding it is not copied for nothing.
    fn adopt_mosaics(&mut self) -> Vec<(String, u32)> {
        let Some(ready) = self.held_mut(Shelf::Streaming).ready_mut() else {
            return Vec::new();
        };
        let playlists = &mut ready.playlists;
        let cache = mosaic::cache();

        let mut wanted = Vec::new();
        let mut adopted = Vec::new();
        for (index, playlist) in playlists.iter().enumerate() {
            if playlist
                .cover
                .as_deref()
                .is_some_and(|cover| cache.available(cover))
            {
                continue;
            }
            let enough_tracks = playlist.track_count as usize >= mosaic::TILES;
            let cover = enough_tracks
                .then(|| cache.cached(&playlist.id, playlist.track_count))
                .flatten();
            if cover.is_none() && enough_tracks {
                wanted.push((playlist.id.clone(), playlist.track_count));
            }
            if cover.is_some() || playlist.cover.is_some() {
                adopted.push((index, cover));
            }
        }
        for (index, cover) in adopted {
            playlists[index].cover = cover;
        }

        wanted
    }

    fn build_mosaics(&mut self, cx: &mut Context<Self>) {
        let wanted = self.adopt_mosaics();
        let Some(client) = self.session.read(cx).client() else {
            return;
        };

        for (id, stamp) in wanted {
            if self.mosaics.contains_key(&id) {
                continue;
            }
            if self.is_editable(&id) {
                continue;
            }

            let io = self.io.clone();
            let client = client.clone();
            let asked = id.clone();
            let key = id.clone();
            let task = cx.spawn(async move |this, cx| {
                let covers = join(io.spawn(async move {
                    let _turn = READS.acquire().await;
                    client.playlist_covers(&asked, mosaic::TILES).await
                }))
                .await;
                match covers {
                    Ok(covers) => {
                        this.update(cx, |this, cx| this.paint_mosaic(id, stamp, covers, cx))
                            .ok();
                    }
                    Err(error) => log::warn!("library: cannot read playlist covers: {error:#}"),
                }
            });
            self.mosaics.insert(key, task);
        }
    }

    fn mosaic_stamp(&self, id: &str) -> Option<u32> {
        let playlist = self.playlist(id)?;

        (playlist.cover.is_none() && playlist.track_count as usize >= mosaic::TILES)
            .then_some(playlist.track_count)
    }

    /// Whether the listener may change the tracks of the playlist `id`: one they own or
    /// collaborate on whose provider does not choose its tracks itself.
    pub fn is_editable(&self, id: &str) -> bool {
        self.playlist(id).is_some_and(Playlist::takes_tracks)
    }

    fn paint_mosaic(
        &mut self,
        id: String,
        stamp: u32,
        covers: Vec<String>,
        cx: &mut Context<Self>,
    ) {
        if covers.len() < mosaic::TILES {
            self.mosaics.remove(&id);
            return;
        }

        let io = self.io.clone();
        let http = cx.http_client();
        let built_for = id.clone();
        let key = id.clone();
        let task = cx.spawn(async move |this, cx| {
            let built =
                join(io.spawn(async move { mosaic::build(http, &built_for, stamp, covers).await }))
                    .await;

            this.update(cx, |this, cx| {
                this.mosaics.remove(&id);
                match built {
                    Ok(cover) => {
                        this.set_playlist_cover(&id, cover);
                        cx.notify();
                    }
                    Err(error) => log::warn!("library: cannot build a mosaic: {error:#}"),
                }
            })
            .ok();
        });
        self.mosaics.insert(key, task);
    }

    fn set_playlist_cover(&mut self, id: &str, cover: String) {
        self.amend_playlist_quietly(id, |playlist| playlist.cover = Some(cover));
    }

    /// Drops the read of `id` made while the pointer rested on a link to it, since the listener
    /// changed the playlist after it.
    fn forget_ahead(&self, id: &str, cx: &App) {
        let Some(catalog) = self.session.read(cx).catalog(id) else {
            return;
        };
        let id = id.to_owned();
        drop(
            self.io
                .spawn(async move { catalog.forget_ahead(&id).await }),
        );
    }

    /// Reads every streaming playlist whose kept page is out of date ahead of time, so opening
    /// any of them shows its rows at once rather than after the provider has listed them.
    fn warm_pages(&mut self, cx: &mut Context<Self>) {
        let Some(catalog) = self.session.read(cx).catalog_of(Shelf::Streaming) else {
            return;
        };
        let rows = self.state(Shelf::Streaming).playlists().to_vec();
        let io = self.io.clone();
        let warming = self.io.spawn(async move {
            catalog.warm_playlists(rows).await;
            io.trim_heap_after_burst();
        });
        if let Some(previous) = self.warming.replace(warming.abort_handle()) {
            previous.abort();
        }
    }

    /// Reads the contents of every editable playlist on a shelf that is not known yet. A local
    /// playlist is always re-read, since its contents change without a mutation here.
    pub fn read_playlists(&mut self, shelf: Shelf, cx: &mut Context<Self>) {
        let wanted: Vec<String> = self
            .state(shelf)
            .playlists()
            .iter()
            .filter(|playlist| playlist.owned || playlist.collaborative)
            .map(|playlist| playlist.id.clone())
            .filter(|id| {
                (shelf.local() || !self.contents.contains_key(id)) && !self.reading.contains_key(id)
            })
            .collect();
        let Some(client) = self.session.read(cx).client_of(shelf) else {
            return;
        };
        self.read_contents(wanted, client, cx);
    }

    fn read_contents(
        &mut self,
        wanted: Vec<String>,
        client: Arc<dyn MusicApi>,
        cx: &mut Context<Self>,
    ) {
        for id in wanted {
            let io = self.io.clone();
            let client = client.clone();
            let key = id.clone();
            let asked = id.clone();
            let task = cx.spawn(async move |this, cx| {
                let listed = join(io.spawn(async move {
                    let _turn = READS.acquire().await;
                    let tracks = client.playlist_tracks(&asked).await?;
                    let covers = music::distinct_covers(&tracks, mosaic::TILES);
                    let ids: HashSet<String> =
                        tracks.into_iter().filter_map(|track| track.id).collect();
                    anyhow::Ok((ids, covers))
                }))
                .await;

                this.update(cx, |this, cx| {
                    this.reading.remove(&key);
                    match listed {
                        Ok((mut ids, covers)) => {
                            if let Some(stamp) = this.mosaic_stamp(&key) {
                                this.paint_mosaic(key.clone(), stamp, covers, cx);
                            }
                            // the provider still lists rows held back from it
                            for held in this.withheld(&key) {
                                ids.remove(&held);
                            }
                            this.contents.insert(key, ids);
                            cx.notify();
                        }
                        Err(error) => {
                            log::warn!("library: cannot read a playlist: {error:#}")
                        }
                    }
                })
                .ok();
            });
            self.reading.insert(id.clone(), task);
        }
    }

    pub fn playlist(&self, id: &str) -> Option<&Playlist> {
        self.held(Shelf::of(id)).ready()?.playlists.find(id)
    }

    fn playlists_mut(&mut self, id: &str) -> Option<&mut Rows<Playlist>> {
        self.held_mut(Shelf::of(id))
            .ready_mut()
            .map(|ready| &mut ready.playlists)
    }

    /// Runs one playlist change on the provider, and answers whether it started. Another change
    /// still running, a new order of the playlist not written yet, or no account to make it with
    /// turns it away with a toast. A waiting order is then written at once, so a retry works.
    fn mutate_playlist<F, R, T, A>(
        &mut self,
        mutation_info: PlaylistMutation,
        mutation: F,
        on_done: A,
        cx: &mut Context<Self>,
    ) -> bool
    where
        F: FnOnce(Arc<dyn MusicApi>) -> R + Send + 'static,
        R: Future<Output = anyhow::Result<T>> + Send + 'static,
        T: Send + 'static,
        A: FnOnce(&mut Self, T, &mut Context<Self>) + 'static,
    {
        self.mutate_playlist_result(
            mutation_info,
            mutation,
            |this, result, cx| {
                if let Ok(outcome) = result {
                    on_done(this, outcome, cx);
                }
            },
            cx,
        )
    }

    fn mutate_playlist_result<F, R, T, A>(
        &mut self,
        mutation_info: PlaylistMutation,
        mutation: F,
        on_result: A,
        cx: &mut Context<Self>,
    ) -> bool
    where
        F: FnOnce(Arc<dyn MusicApi>) -> R + Send + 'static,
        R: Future<Output = anyhow::Result<T>> + Send + 'static,
        T: Send + 'static,
        A: FnOnce(&mut Self, Result<T, ()>, &mut Context<Self>) + 'static,
    {
        let PlaylistMutation {
            action,
            done,
            name,
            target,
            invalidated,
            shelf,
        } = mutation_info;
        if self.playlist_task.is_some() {
            log::warn!("library: cannot {action} while another change is running");
            Toasts::show(Outcome::Failed, "toast-playlist-busy", cx);
            on_result(self, Err(()), cx);
            return false;
        }
        if invalidated.iter().any(|id| self.reorders.contains_key(id)) {
            log::warn!("library: cannot {action} before the new order of the playlist is written");
            Toasts::show(Outcome::Failed, "toast-playlist-busy", cx);
            self.arm_reorders(Duration::ZERO, cx);
            on_result(self, Err(()), cx);
            return false;
        }
        let Some(client) = self.session.read(cx).client_of(shelf) else {
            log::warn!("library: cannot {action} while signed out");
            Toasts::show(Outcome::Failed, "toast-playlist-signed-out", cx);
            on_result(self, Err(()), cx);
            return false;
        };
        // A read ahead that lands while the change runs holds the rows from before it, so the
        // reads are dropped as it starts and again before anyone hears it settled.
        for id in &invalidated {
            self.forget_ahead(id, cx);
        }
        let catalog = self.session.read(cx).catalog_of(shelf);
        let invalidate = catalog.clone();
        let stale = invalidated.clone();
        let io = self.io.clone();
        self.playlist_task = Some(cx.spawn(async move |this, cx| {
            let result = join(io.spawn(async move {
                let result = mutation(client).await;
                if let Some(catalog) = catalog {
                    for id in &stale {
                        catalog.forget_ahead(id).await;
                    }
                }
                result
            }))
            .await;
            // A change that failed part way may still have landed in part.
            if let Some(catalog) = invalidate {
                for id in &invalidated {
                    catalog.invalidate_playlist(id).await;
                }
            }
            this.update(cx, |this, cx| {
                this.playlist_task = None;
                match result {
                    Ok(outcome) => {
                        on_result(this, Ok(outcome), cx);
                        match (done, name) {
                            (Some(done), Some(name)) => {
                                Toasts::linked(Outcome::Done, done, name, target, cx)
                            }
                            (Some(done), None) => Toasts::show(Outcome::Done, done, cx),
                            (None, _) => {}
                        }
                    }
                    Err(error) => {
                        log::warn!("library: cannot {action}: {error:#}");
                        let key = match music::cover::unusable(&error) {
                            Some(unusable) => cover_problem(unusable),
                            None => "toast-playlist-failed",
                        };
                        Toasts::show(Outcome::Failed, key, cx);
                        for id in invalidated {
                            cx.emit(LibraryEvent::PlaylistChanged(id));
                        }
                        on_result(this, Err(()), cx);
                    }
                }
                cx.notify();
            })
            .ok();
        }));
        true
    }

    fn insert_playlist(&mut self, playlist: Playlist, cx: &mut Context<Self>) {
        let Some(playlists) = self.playlists_mut(&playlist.id) else {
            return;
        };
        playlists.retain(|known| known.id != playlist.id);
        playlists.push(playlist);
        cx.notify();
    }

    /// Forgets a playlist on the shelf and in the pin snapshot, notifying listeners of its removal.
    fn forget_playlist(&mut self, id: &str, cx: &mut Context<Self>) {
        // rows held back from a playlist that has gone have nowhere to be written
        let mut closed = Vec::new();
        self.held_rows.retain(|held| match held.stage {
            _ if held.playlist != id => true,
            Stage::Writing => true,
            Stage::Shown(toast) => {
                closed.push(toast);
                false
            }
            Stage::Waiting => false,
        });
        for toast in closed {
            Toasts::close(toast, cx);
        }
        if let Some(targets) = self.pin_targets.as_mut() {
            targets.retain(|target| {
                target.kind != music::PinTargetKind::Playlist
                    || target.uri.rsplit_once(':').map(|(_, id)| id) != Some(id)
            });
        }
        cx.emit(LibraryEvent::PlaylistGone(id.to_owned()));
        self.drop_playlist(id, cx);
    }

    fn drop_playlist(&mut self, id: &str, cx: &mut Context<Self>) {
        let Some(playlists) = self.playlists_mut(id) else {
            return;
        };
        playlists.retain(|playlist| playlist.id != id);
        cx.notify();
    }

    fn amend_playlist(
        &mut self,
        id: &str,
        amend: impl FnOnce(&mut Playlist),
        cx: &mut Context<Self>,
    ) {
        if self.amend_playlist_quietly(id, amend) {
            cx.notify();
        }
    }

    fn amend_playlist_quietly(&mut self, id: &str, amend: impl FnOnce(&mut Playlist)) -> bool {
        let Some(playlists) = self.playlists_mut(id) else {
            return false;
        };
        let Some(playlist) = playlists.iter_mut().find(|playlist| playlist.id == id) else {
            return false;
        };
        amend(playlist);
        true
    }

    /// Shows a like, or the taking back of one, made in another of the account's apps, without
    /// asking the provider again. `track` comes with a like; an unlike needs only `id`. A change
    /// still on its way from this app wins.
    pub fn liked_elsewhere(&mut self, id: &str, track: Option<Track>, cx: &mut Context<Self>) {
        if self.pending.contains_key(id) {
            return;
        }
        match track {
            Some(_) if self.saved(id) => return,
            Some(mut track) => {
                track.added_at = Some(stamp());
                self.set_saved(track, true);
            }
            None => {
                let Some(track) = <Track as Savable>::saved_now(self, id) else {
                    return;
                };
                self.set_saved(track, false);
            }
        }
        cx.notify();
    }

    fn set_saved(&mut self, track: Track, saved: bool) {
        let Some(id) = track.id.clone() else {
            return;
        };
        let asked = self.pending.contains_key(&id);
        let held = self.held_mut(Shelf::of(&id));
        let arrival = held.arrival.unwrap_or(Arrival::OldestFirst);
        held.edits.retain(|(edited, _)| *edited != id);
        if asked || held.reading_favorites() {
            held.edits.push((id.clone(), saved.then(|| track.clone())));
        }
        let Some(favorites) = held.favorites_mut() else {
            return;
        };
        let tracks = favorites.tracks;
        let same = |held: &Track| held.id.as_deref() == Some(id.as_str());
        match saved {
            true if !tracks.iter().any(same) => arrival.admit(tracks, track),
            false => tracks.retain(|held| !same(held)),
            _ => {}
        }
    }

    /// Writes a batch of favorite changes onto one shelf in a single pass.
    fn set_saved_all(&mut self, shelf: Shelf, changes: &[(Track, Option<Track>)]) {
        let changed: HashSet<&str> = changes
            .iter()
            .filter_map(|(track, _)| track.id.as_deref())
            .collect();
        let held = self.held_mut(shelf);
        let arrival = held.arrival.unwrap_or(Arrival::OldestFirst);
        held.edits
            .retain(|(edited, _)| !changed.contains(edited.as_str()));
        // every change is out with the provider, so a load landing before its answer keeps it
        for (track, previous) in changes {
            if let Some(id) = &track.id {
                held.edits
                    .push((id.clone(), previous.is_none().then(|| track.clone())));
            }
        }
        let Some(favorites) = held.favorites_mut() else {
            return;
        };
        let tracks = &mut *favorites.tracks;
        tracks.retain(|track| !track.id.as_deref().is_some_and(|id| changed.contains(id)));
        let adds = changes
            .iter()
            .filter(|(_, previous)| previous.is_none())
            .map(|(track, _)| track);
        match arrival {
            Arrival::OldestFirst => tracks.extend(adds.cloned()),
            Arrival::NewestFirst => {
                tracks.splice(0..0, adds.cloned().rev());
            }
        }
    }

    /// Drops what is cached for the playlists another client changed, so their pages read
    /// again. A change to the library's own lists reloads the streaming shelf, while a change
    /// inside a playlist only reads the playlist list again for its name, cover and count.
    pub(crate) fn changed_elsewhere(
        &mut self,
        playlists: HashSet<String>,
        listed: bool,
        cx: &mut Context<Self>,
    ) {
        for id in playlists {
            self.reading.remove(&id);
            self.contents.remove(&id);
            cx.emit(LibraryEvent::PlaylistChanged(id));
        }
        match listed {
            true => self.refresh(Shelf::Streaming, cx),
            false => {
                // a change that only names a playlist may still have moved the pins
                self.sync_pin_targets(cx);
                self.relist(cx);
            }
        }
    }

    /// Reads the streaming shelf's playlists again and leaves its other parts as they are. A
    /// shelf still loading brings its playlists anyway, so nothing more is asked of it.
    fn relist(&mut self, cx: &mut Context<Self>) {
        let Some(client) = self.session.read(cx).client_of(Shelf::Streaming) else {
            return;
        };
        let held = self.held_mut(Shelf::Streaming);
        if !matches!(held.state, LibraryState::Ready(_))
            || held.awaited.contains(&LibraryPart::Playlists)
        {
            return;
        }
        held.stale.insert(LibraryPart::Playlists);
        self.relisting = Some(self.io.load(
            async move { client.playlists().await },
            |this, loaded, cx| {
                this.relisting = None;
                // a failed read leaves the playlists on screen as they were, with no problem
                // noted that only a full refresh would clear
                match loaded {
                    Ok(playlists) => {
                        this.land(Shelf::Streaming, Landed::Playlists(Ok(playlists)), cx)
                    }
                    Err(error) => {
                        log::warn!("library: cannot read the changed playlists: {error:#}");
                        this.held_mut(Shelf::Streaming)
                            .stale
                            .remove(&LibraryPart::Playlists);
                    }
                }
            },
            cx,
        ));
    }

    /// Loads a shelf again from its provider. A shelf that is showing rows keeps them, each part
    /// until all of its new rows have arrived, and its old problems are dropped so the fresh rows
    /// can be snapshotted. Asked while a load is under way, it runs once that load ends, so a
    /// burst of refreshes reads the provider twice at most.
    pub fn refresh(&mut self, shelf: Shelf, cx: &mut Context<Self>) {
        if self.held(shelf).loading() {
            self.refresh_after_load(shelf, cx);
            return;
        }
        self.refresh_now(shelf, cx);
    }

    /// Refreshes `shelf` once its load under way has ended. Asked again before then, it changes
    /// nothing. A new load drops the wait, since it reads everything the refresh would.
    fn refresh_after_load(&mut self, shelf: Shelf, cx: &mut Context<Self>) {
        if self.held(shelf).again.is_some() {
            return;
        }
        let wait = cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(LOAD_CHECK).await;
                match this.read_with(cx, |this, _| this.held(shelf).loading()) {
                    Ok(true) => continue,
                    Ok(false) => break,
                    Err(_) => return,
                }
            }
            this.update(cx, |this, cx| {
                this.held_mut(shelf).again = None;
                this.refresh_now(shelf, cx);
            })
            .ok();
        });
        self.held_mut(shelf).again = Some(wait);
    }

    fn refresh_now(&mut self, shelf: Shelf, cx: &mut Context<Self>) {
        if shelf == Shelf::Streaming {
            self.sync_pin_targets(cx);
        }
        let held = self.held_mut(shelf);
        if let LibraryState::Ready(ready) = &mut held.state {
            ready.problems.clear();
            held.stale = LibraryPart::ALL.into_iter().collect();
        }
        self.load(shelf, cx);
    }

    /// Drops what a shelf shows and loads it again from its provider, so the page goes back to
    /// its loading state until the new rows land. This is the Refresh a user asks for, while
    /// `refresh` is the quiet one that keeps rows on screen. The local shelf is only as fresh as
    /// the last scan, so its folders are scanned again first and the shelf loads once that lands.
    /// Asked while a load is under way, it becomes a refresh once that load ends rather than a
    /// second read of the whole library beside it. A rescan goes ahead at once, since it replaces
    /// the scan under way.
    pub fn reload(&mut self, shelf: Shelf, cx: &mut Context<Self>) {
        let rescan = shelf == Shelf::Local && !self.session.read(cx).local_paths().is_empty();
        if !rescan && self.held(shelf).loading() {
            self.refresh_after_load(shelf, cx);
            return;
        }
        self.held_mut(shelf).stale.clear();
        match shelf {
            Shelf::Streaming => self.sync_pin_targets(cx),
            Shelf::Local if !self.session.read(cx).local_paths().is_empty() => {
                self.rescan_local(false, cx);
                return;
            }
            Shelf::Local => {}
        }
        self.load(shelf, cx);
    }

    /// Loads a shelf from its provider. A `Saved` shape reads the `saved_*` lists; a `Catalog`
    /// shape reads the `all_*` lists and the `saved_*` ones beside them for hearts and filters.
    /// Rows a snapshot primed stay on screen while this runs, each part until all of its own rows
    /// arrive, and so do the rows a refresh finds on screen; a shelf with nothing on it goes back
    /// to loading. The favorites stay up either way until the new ones land, so a Favorites only
    /// filter shows what it showed before rather than nothing. Edits in flight carry on through a
    /// load; only a new sign-in drops them.
    fn load(&mut self, shelf: Shelf, cx: &mut Context<Self>) {
        // a full load lands the playlists too, and two of them would list each one twice
        if shelf == Shelf::Streaming {
            self.relisting = None;
        }
        let session = self.session.read(cx);
        let Some(client) = session.client_of(shelf) else {
            return;
        };
        let shape = session.shape_of(shelf);
        let arrival = session
            .features_of(shelf)
            .get::<SongArrival>()
            .map(|arrival| arrival.0);

        // a change whose request is still out may be missed by the read about to start; one
        // the provider has answered is in what it reads
        let asked: HashSet<String> = self.pending.keys().cloned().collect();
        let held = self.held_mut(shelf);
        held.shape = shape;
        held.arrival = arrival;
        held.started = Some(Instant::now());
        held.again = None;
        held.edits.retain(|(id, _)| asked.contains(id));
        held.awaited = LibraryPart::ALL.to_vec();
        held.starring = shape.is_catalog();
        match held.stale.is_empty() {
            true => {
                held.state = LibraryState::Loading;
                held.expected.clear();
            }
            false => {
                for part in LibraryPart::ALL {
                    if !held.stale.contains(&part) {
                        held.expected.remove(&part);
                        empty(&mut held.state, part);
                    }
                }
            }
        }
        cx.notify();

        let tracks = client.clone();
        let playlists = client.clone();
        let albums = client.clone();
        let artists = client.clone();
        let mut tasks = vec![
            self.stream(
                shelf,
                LibraryPart::Tracks,
                async move {
                    match shape {
                        Shape::Saved => tracks.saved_tracks_paged().await,
                        Shape::Catalog(_) => tracks.all_tracks_paged().await,
                    }
                },
                Landed::Tracks,
                cx,
            ),
            self.io.load(
                async move { playlists.playlists().await },
                move |this, loaded, cx| this.land(shelf, Landed::Playlists(loaded), cx),
                cx,
            ),
            self.stream(
                shelf,
                LibraryPart::Albums,
                async move {
                    match shape {
                        Shape::Saved => albums.saved_albums_paged().await,
                        Shape::Catalog(_) => albums.all_albums_paged().await,
                    }
                },
                Landed::Albums,
                cx,
            ),
            self.stream(
                shelf,
                LibraryPart::Artists,
                async move {
                    match shape {
                        Shape::Saved => artists.saved_artists_paged().await,
                        Shape::Catalog(_) => artists.all_artists_paged().await,
                    }
                },
                Landed::Artists,
                cx,
            ),
        ];
        if shape.is_catalog() {
            let tracks = client.clone();
            let albums = client.clone();
            tasks.extend([
                self.io.load(
                    async move { tracks.saved_tracks().await },
                    move |this, loaded, cx| this.land_starred(shelf, Landed::Tracks(loaded), cx),
                    cx,
                ),
                self.io.load(
                    async move { albums.saved_albums().await },
                    move |this, loaded, cx| this.land_starred(shelf, Landed::Albums(loaded), cx),
                    cx,
                ),
                self.io.load(
                    async move { client.saved_artists().await },
                    move |this, loaded, cx| this.land_starred(shelf, Landed::Artists(loaded), cx),
                    cx,
                ),
            ]);
        }
        self.held_mut(shelf).tasks = tasks;
    }

    /// Loads one part a page at a time. A part with nothing primed shows each page as it lands
    /// and learns how many rows to expect from the first, so a long library reads from its first
    /// hundred rows rather than its last. A part a snapshot primed holds its pages back and swaps
    /// them in together once the last one lands, so the snapshot never shrinks to one page. A
    /// page that fails ends the part with that failure, and a primed part keeps its snapshot.
    fn stream<T, R>(
        &self,
        shelf: Shelf,
        part: LibraryPart,
        work: R,
        wrap: fn(anyhow::Result<Vec<T>>) -> Landed,
        cx: &mut Context<Self>,
    ) -> Task<()>
    where
        R: Future<Output = anyhow::Result<Pages<T>>> + Send + 'static,
        T: Send + 'static,
    {
        let io = self.io.clone();
        cx.spawn(async move |this, cx| {
            let mut pages = match join(io.spawn(work)).await {
                Ok(pages) => pages,
                Err(error) => {
                    this.update(cx, |this, cx| this.land(shelf, wrap(Err(error)), cx))
                        .ok();
                    return;
                }
            };
            let mut held_back = Vec::new();
            while let Some(page) = pages.recv().await {
                let landed = match page {
                    Ok(Page { total, items }) => {
                        let placed = this.update(cx, |this, cx| {
                            let held = this.held_mut(shelf);
                            if held.stale.contains(&part) {
                                return Some(items);
                            }
                            if let Some(total) = total {
                                held.expected.insert(part, total);
                            }
                            extend(&mut held.state, wrap(Ok(items)));
                            cx.notify();
                            None
                        });
                        match placed {
                            Ok(Some(items)) => held_back.extend(items),
                            Ok(None) => {}
                            Err(_) => return,
                        }
                        continue;
                    }
                    Err(error) => wrap(Err(error)),
                };
                this.update(cx, |this, cx| this.land(shelf, landed, cx))
                    .ok();
                return;
            }
            this.update(cx, |this, cx| {
                let trim = held_back.len() >= TRIM_ROWS;
                let held = this.held_mut(shelf);
                held.expected.remove(&part);
                shed(&mut held.state, &mut held.stale, part);
                extend(&mut held.state, wrap(Ok(held_back)));
                // the primed rows this swap dropped are a burst worth handing back
                if trim {
                    this.io.trim_heap_after_burst();
                }
                let held = this.held_mut(shelf);
                if part == LibraryPart::Tracks && held.shape == Shape::Saved {
                    held.reapply_edits();
                }
                settle(&mut held.state, &mut held.awaited, part, shelf.fatal());
                this.keep(shelf, Kind::Listed, part, cx);
                cx.notify();
            })
            .ok();
        })
    }

    fn land(&mut self, shelf: Shelf, landed: Landed, cx: &mut Context<Self>) {
        if !shelf.local() {
            match landed.reason() {
                Some(reason) => Network::failed(&reason, cx),
                None => Network::reached(cx),
            }
        }
        let part = landed.part();
        let arrived = landed.arrived();
        let counts = |this: &Self| -> HashMap<String, u32> {
            this.state(shelf)
                .playlists()
                .iter()
                .map(|playlist| (playlist.id.clone(), playlist.track_count))
                .collect()
        };
        let before =
            (arrived && part == LibraryPart::Playlists && !shelf.local()).then(|| counts(self));
        let held = self.held_mut(shelf);
        held.expected.remove(&part);
        if arrived {
            shed(&mut held.state, &mut held.stale, part);
        }
        place(&mut held.state, &mut held.awaited, landed, shelf.fatal());
        if part == LibraryPart::Tracks && held.shape == Shape::Saved {
            held.reapply_edits();
        }
        if arrived {
            self.keep(shelf, Kind::Listed, part, cx);
        }
        // A streaming playlist's contents are never read again once known, so one whose count
        // moved, or that is gone, drops them here and the read below fetches them afresh.
        if let Some(before) = before {
            let fresh = counts(self);
            self.contents.retain(|id, _| {
                Shelf::of(id) != shelf
                    || (fresh.contains_key(id) && fresh.get(id) == before.get(id))
            });
        }
        if part == LibraryPart::Playlists {
            self.read_playlists(shelf, cx);
            if shelf == Shelf::Streaming {
                self.build_mosaics(cx);
                if arrived {
                    self.warm_pages(cx);
                }
            }
        }
        cx.notify();
    }

    fn land_starred(&mut self, shelf: Shelf, landed: Landed, cx: &mut Context<Self>) {
        let part = landed.part();
        let held = self.held_mut(shelf);
        if part == LibraryPart::Tracks {
            held.starring = false;
        }
        if star(held, landed) {
            if part == LibraryPart::Tracks && held.shape.is_catalog() {
                held.reapply_edits();
            }
            self.keep(shelf, Kind::Starred, part, cx);
        }
        cx.notify();
    }
}

/// Whether toast `id` is still on screen.
fn showing(id: usize, cx: &mut App) -> bool {
    let toasts = Toasts::entity(cx);
    toasts.read(cx).shown().iter().any(|toast| toast.id == id)
}

/// The tracks `rows` names, each once, in the order they first come.
fn distinct(rows: &[String]) -> Vec<String> {
    let mut seen = HashSet::new();
    rows.iter()
        .filter(|track| seen.insert(track.as_str()))
        .cloned()
        .collect()
}

/// Runs `step` for each id in turn and answers the ids it went through for. A failure fails
/// the whole while nothing has gone through yet, and afterwards only stops the rest.
async fn each<F, R>(ids: Vec<String>, mut step: F) -> anyhow::Result<Vec<String>>
where
    F: FnMut(String) -> R,
    R: Future<Output = anyhow::Result<()>>,
{
    let mut done = Vec::new();
    for id in ids {
        match step(id.clone()).await {
            Ok(()) => done.push(id),
            Err(error) if done.is_empty() => return Err(error),
            Err(error) => {
                log::warn!("library: cannot finish a playlist change: {error:#}");
                break;
            }
        }
    }
    Ok(done)
}

/// Writes first; a failed follow-up read does not turn a confirmed write into a failure.
async fn read_after_local_add<R>(
    write: impl Future<Output = anyhow::Result<()>>,
    read: impl FnOnce() -> R,
) -> anyhow::Result<anyhow::Result<LocalPlaylistSnapshot>>
where
    R: Future<Output = anyhow::Result<PlaylistDetail>>,
{
    write.await?;
    Ok(read().await.map(|detail| LocalPlaylistSnapshot {
        track_count: detail.playlist.track_count,
        cover: detail.playlist.cover,
        modified_at: detail.playlist.modified_at,
        tracks: detail
            .tracks
            .into_iter()
            .filter_map(|track| track.id)
            .collect(),
    }))
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use super::*;

    #[tokio::test]
    async fn local_add_uses_the_snapshot_after_the_write() {
        let written = Cell::new(false);
        let track = "local:song.flac".to_owned();
        let result = read_after_local_add(
            async {
                written.set(true);
                Ok(())
            },
            || async {
                assert!(written.get());
                Ok(PlaylistDetail {
                    playlist: Playlist {
                        track_count: 1,
                        cover: Some("file:///cover.png".to_owned()),
                        modified_at: Some(42),
                        ..Playlist::default()
                    },
                    tracks: vec![Track {
                        id: Some(track.clone()),
                        ..Track::default()
                    }],
                    continuation: None,
                })
            },
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(result.track_count, 1);
        assert_eq!(result.cover.as_deref(), Some("file:///cover.png"));
        assert_eq!(result.modified_at, Some(42));
        assert_eq!(result.tracks, HashSet::from([track]));
    }

    #[tokio::test]
    async fn local_add_distinguishes_failed_write_from_failed_read() {
        let failed_write =
            read_after_local_add(async { anyhow::bail!("write failed") }, || async {
                panic!("a failed write must not read the playlist")
            })
            .await;
        assert!(failed_write.is_err());

        let failed_read =
            read_after_local_add(async { Ok(()) }, || async { anyhow::bail!("read failed") }).await;
        assert!(matches!(failed_read, Ok(Err(_))));
    }
}
