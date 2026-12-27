use std::collections::HashSet;
use std::hash::Hash;
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};

/// A size of the same cover that a provider can name without fetching anything.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CoverSize {
    /// Big enough for a header or a desktop widget, 640 pixels on Spotify.
    Large,
    /// The original upload, for a cover that fills the screen.
    Full,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct UserProfile {
    pub id: String,
    pub display_name: String,
    /// A picture for the account, when the provider hands one out. `None` falls back to the
    /// initials of `display_name`.
    pub avatar: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct UserDetail {
    pub id: String,
    pub name: String,
    pub avatar: Option<String>,
    pub followers: Option<u64>,
    pub following: Option<u64>,
    pub playlists: Vec<Playlist>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Contributor {
    pub id: String,
    pub name: String,
    pub avatar: Option<String>,
}

impl Contributor {
    pub fn unnamed(id: impl Into<String>) -> Self {
        let id = id.into();
        Self {
            name: id.clone(),
            id,
            avatar: None,
        }
    }
}

/// How listeners took to a track: how many liked it, reposted it and commented on it. A count
/// the provider keeps no tally of stays empty.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Engagement {
    pub likes: Option<u64>,
    pub reposts: Option<u64>,
    pub comments: Option<u64>,
    /// Whoever uploaded the track turned its comments off, so nobody can leave one.
    pub closed: bool,
}

/// What a track's own page tells beyond the track: how listeners took to it, what its uploader
/// wrote about it and the label that put it out.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TrackNotes {
    pub engagement: Engagement,
    /// The uploader's description, or `None` where they left none or the provider keeps none.
    pub description: Option<String>,
    /// The record label the track itself names, for a provider that keeps one apart from the
    /// album's, as for a single that came out on none.
    pub label: Option<String>,
}

/// The listeners who played a track the most, as a provider that ranks them shows them on the
/// track's page.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Fans {
    /// Who played it the most of all, the most first.
    pub top: Vec<Fan>,
    /// Who played it the most in its first `first_days` days out, the most first.
    pub first: Vec<Fan>,
    pub first_days: u32,
}

/// One of a track's fans and how many times they played it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Fan {
    /// Their id names the page `Destination::User` opens.
    pub who: Contributor,
    pub plays: u64,
    /// The provider vouches that the account is who it says.
    pub verified: bool,
}

/// A listener's comment on a track, as the track's own page lists it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Comment {
    pub id: String,
    /// Who wrote it. Their id names the page `Destination::User` opens.
    pub author: Contributor,
    pub body: String,
    /// The moment of the track it was left at, for a comment pinned to one.
    pub at: Option<Duration>,
    /// When it was written, in seconds since the Unix epoch.
    pub posted: Option<i64>,
    /// How many listeners liked it, on a provider that counts likes on comments.
    pub likes: Option<u64>,
    /// Whether the listener liked it.
    pub liked: bool,
    /// The track's own artist, when they liked it.
    pub artist_liked: Option<Contributor>,
    /// Whether the track's own artist wrote it.
    pub by_artist: bool,
    /// The comment it answers, for a reply listed among the comments.
    pub parent: Option<String>,
    /// How many replies it has, on a provider that reads them apart through
    /// `MusicApi::comment_replies` with `thread`. One that lists replies among the comments
    /// leaves it at zero, and their `parent` counts them.
    pub reply_count: usize,
    /// What the provider needs to read its replies apart.
    pub thread: Option<String>,
    /// How a reply to it starts, naming whoever wrote it, such as `@permalink`, on a provider
    /// whose replies do.
    pub mention: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(default)]
pub struct ArtistRef {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// True when the credit links to the account that uploaded the song rather than to the
    /// credited artist's own page, as for a fan upload on YouTube or a re-upload on SoundCloud.
    /// Search does not offer such an account as an artist.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub channel: bool,
}

/// How much a local scan may take from what the previous one recorded. The variants run from
/// the cheapest to the most thorough, so two pending requests merge into the larger one.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum ScanDepth {
    /// Trusts every folder whose modification time has not moved, so an edit in place goes
    /// unnoticed. Startup and Oto's own tag edits use it.
    #[default]
    Quick,
    /// The Refresh button. It means `Changed` when every folder sits on a local disk and `Quick`
    /// when any of them is on network storage, where a stat per file costs a round trip.
    Refresh,
    /// Lists every folder and stats every file, then reads the tags again of every file whose
    /// modification time or size moved.
    Changed,
    /// Reads the tags of every file again, whatever the index holds for it.
    Full,
}

/// Diagnostics and exact file moves discovered by a local library scan.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ScanReport {
    pub issues: Vec<String>,
    pub moved: Vec<(String, String)>,
    pub moved_albums: Vec<(String, String)>,
    /// Original file IDs proving the folder scope of each durable album alias.
    pub album_move_paths: std::collections::HashMap<String, Vec<String>>,
}

/// Someone credited on a track. A provider lists one credit per role, so a person who both
/// wrote and produced a song appears twice, and the song page joins them.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Credit {
    pub name: String,
    /// What they did, in English. The song page translates the roles of [`CreditSection::of`]
    /// and shows any other as the provider wrote it. Empty for a [`CreditSection::Source`].
    pub role: String,
    pub id: Option<String>,
    /// The group the provider filed the credit under. `None` lets [`Credit::section`] tell it
    /// from the role.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub section: Option<CreditSection>,
}

impl Credit {
    /// Where the song page lists the credit.
    pub fn section(&self) -> CreditSection {
        self.section
            .unwrap_or_else(|| CreditSection::of(&self.role))
    }

    /// A role as a provider spells it, trimmed and with its first letter raised, so
    /// `music publisher` reads `Music publisher` the way every provider names a role.
    pub fn role_name(raw: &str) -> String {
        let mut chars = raw.trim().chars();
        chars
            .next()
            .map(|first| first.to_uppercase().chain(chars).collect())
            .unwrap_or_default()
    }
}

/// The groups of a song's credits, in the order the song page shows them.
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
pub enum CreditSection {
    /// Who sings and plays on the recording.
    #[default]
    Performance,
    /// Who wrote the music and the lyrics.
    Writing,
    /// Who produced, recorded, mixed and mastered it.
    Production,
    /// The labels and distributors that delivered the credits.
    Source,
}

impl CreditSection {
    /// The group of a role named in English, any case, as DDEX and the services name roles. A
    /// role it does not know is a performance, as instruments and voices are.
    pub fn of(role: &str) -> Self {
        let role = role.to_ascii_lowercase();
        let has = |words: &[&str]| words.iter().any(|word| role.contains(word));
        if has(&[
            "publisher",
            "label",
            "distribut",
            "copyright",
            "manufacturer",
        ]) {
            Self::Source
        } else if has(&[
            "composer",
            "lyricist",
            "writer",
            "author",
            "arranger",
            "librettist",
            "orchestrat",
            "adapter",
            "translator",
        ]) {
            Self::Writing
        } else if has(&[
            "produc",
            "engineer",
            "mixer",
            "mixing",
            "mastering",
            "recording",
            "programm",
            "editor",
            "editing",
            "sound design",
            "tonmeister",
            "tape operator",
            "recordist",
            "studio personnel",
        ]) {
            Self::Production
        } else {
            Self::Performance
        }
    }
}

/// A song or episode as a provider lists it. The default is an unplayable track with no id, so a
/// caller that builds one from `..Default::default()` sets `playable` itself.
///
/// A library holds tens of thousands of these, and every queue, history and page holds clones,
/// so the album, cover and artist text is shared rather than owned: tracks of one album point at
/// one copy once [`share_text`] has run over them, and a clone copies no text. What only some
/// providers fill in lives in [`TrackMeta`], boxed only when a provider fills any of it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Track {
    pub id: Option<String>,
    pub name: String,
    /// How many bytes at the end of `name` are a subtitle the provider keeps apart from the
    /// title, such as a version in brackets, so a list can draw it fainter. Set it through
    /// `mark_subtitle`. Zero when there is none.
    pub subtitle_len: u16,
    pub playable: bool,
    pub artists: Arc<str>,
    pub artist_refs: Arc<[ArtistRef]>,
    pub album: Arc<str>,
    /// Who the album is credited to, as the provider names it. Empty when the provider does not
    /// say, rather than the track's own artists.
    pub album_artist: Arc<str>,
    pub album_id: Option<Arc<str>>,
    pub cover: Option<Arc<str>>,
    pub duration: Duration,
    pub added_at: Option<i64>,
    pub popularity: u32,
    pub explicit: bool,
    pub track_number: u32,
    pub disc_number: u32,
    pub tags: Vec<String>,
    /// Stored as the top-level fields it always was, so rows written by any build read back.
    #[serde(flatten)]
    pub meta: Meta,
}

/// What only some providers know about a track. YouTube Music and Tidal list tracks with none of
/// it, so a [`Track`] keeps it in a [`Meta`] that boxes it only when some of it is known.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TrackMeta {
    pub added_by: Option<Arc<Contributor>>,
    pub playcount: Option<u64>,
    pub languages: Vec<String>,
    /// The classical work the track is a movement of, such as a symphony, so an album can head
    /// each work's tracks with its name. Left out of a stored row when unknown.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub work: Option<String>,
    /// The year the track came out, when the provider names it on a track listing.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub released_year: Option<i32>,
    /// The International Standard Recording Code, when the provider names it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub isrc: Option<String>,
    /// Whether the service marks the track as made by AI. Only Tidal says so with every listing,
    /// and the other services answer through [`crate::features::AiMarks`].
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub ai: bool,
}

/// What a track with no [`TrackMeta`] reads as.
static NO_META: TrackMeta = TrackMeta {
    added_by: None,
    playcount: None,
    languages: Vec::new(),
    work: None,
    released_year: None,
    isrc: None,
    ai: false,
};

impl TrackMeta {
    /// Whether the provider knew none of it.
    pub fn is_empty(&self) -> bool {
        *self == NO_META
    }
}

/// A track's [`TrackMeta`], boxed only while some of it is known: it never holds an empty box,
/// so a track that knows none of it costs a pointer. It reads as the meta itself, empty when
/// nothing is known, and changes through [`Meta::edit`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Meta(Option<Box<TrackMeta>>);

impl Meta {
    /// Changes the meta, boxing it only when some of it is known afterwards. Clearing the last
    /// known field drops the box, and a change to a track that knows nothing allocates nothing
    /// unless it adds something.
    pub fn edit(&mut self, edit: impl FnOnce(&mut TrackMeta)) {
        match &mut self.0 {
            Some(meta) => {
                edit(meta);
                if meta.is_empty() {
                    self.0 = None;
                }
            }
            None => {
                let mut meta = TrackMeta::default();
                edit(&mut meta);
                *self = meta.into();
            }
        }
    }
}

impl From<TrackMeta> for Meta {
    fn from(meta: TrackMeta) -> Self {
        Self((!meta.is_empty()).then(|| Box::new(meta)))
    }
}

impl std::ops::Deref for Meta {
    type Target = TrackMeta;

    fn deref(&self) -> &TrackMeta {
        self.0.as_deref().unwrap_or(&NO_META)
    }
}

impl Serialize for Meta {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        (**self).serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for Meta {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        TrackMeta::deserialize(deserializer).map(Self::from)
    }
}

/// An internet radio station: a name and the address of a stream that never ends. Sonora keeps
/// stations of its own, and a server such as Navidrome can list more.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RadioStation {
    /// Sonora's own id for a station it keeps, or the server's id for one the server lists.
    pub id: String,
    pub name: String,
    /// Where the stream plays from. It may name a `.pls` or `.m3u` file that points at the
    /// stream rather than the stream itself.
    pub address: String,
    /// The station's own website.
    pub homepage: Option<String>,
    /// A picture of the station's logo, as a web address or a `file://` path.
    pub cover: Option<String>,
}

impl RadioStation {
    /// The station as a playable track. It has no artist and no length, so nothing scrobbles
    /// or seeks it.
    pub fn track(&self) -> Track {
        Track {
            id: Some(format!("{}{}", crate::STATION_PREFIX, self.address)),
            name: self.name.clone(),
            cover: self.cover.as_deref().map(Arc::from),
            playable: true,
            ..Track::default()
        }
    }

    /// The station's website when it is one a browser opens. A server can name any address, a
    /// file or another app's link included, so whatever opens the website reads it from here.
    pub fn website(&self) -> Option<&str> {
        let homepage = self.homepage.as_deref()?.trim();
        crate::stations::on_web(homepage).then_some(homepage)
    }

    /// The host of the station's website, or of its stream when it names no website.
    pub fn caption(&self) -> Option<&str> {
        self.homepage
            .as_deref()
            .and_then(crate::stations::host)
            .or_else(|| crate::stations::host(&self.address))
    }
}

/// What the listener typed for a station they add or change.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StationDraft {
    pub name: String,
    pub address: String,
    pub homepage: Option<String>,
    pub cover: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Playlist {
    pub id: String,
    pub name: String,
    pub owner: String,
    pub owner_id: String,
    pub owned: bool,
    pub collaborative: bool,
    pub blend: bool,
    pub public: bool,
    pub cover: Option<String>,
    /// Whether `cover` is a picture the listener put on the playlist or the provider's own.
    pub cover_origin: CoverOrigin,
    /// How many tracks the playlist holds. Zero also stands for a count the provider does not
    /// report, as for a Tidal mix, so a screen leaves it out rather than showing it.
    pub track_count: u32,
    pub modified_at: Option<i64>,
    /// The provider chooses the tracks itself, as for a Navidrome smart playlist, so none can
    /// be added, removed or moved by hand even by its owner.
    pub read_only: bool,
}

impl Playlist {
    /// Whether the listener can add, remove or move this playlist's tracks.
    pub fn takes_tracks(&self) -> bool {
        (self.owned || self.collaborative) && !self.read_only
    }
}

/// Whose picture a playlist's cover is, as far as its provider can tell from what it already
/// reads.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum CoverOrigin {
    /// The provider cannot tell, so the listener may always try to take the cover off.
    #[default]
    Unknown,
    /// The provider chose the cover, so there is no picture of the listener's to take off.
    Provider,
    /// A picture the listener put on the playlist. `fallback` is the cover the playlist shows
    /// once it comes off, or `None` when that is no cover or the provider only knows after the
    /// change.
    Own { fallback: Option<String> },
}

impl CoverOrigin {
    /// Whether the playlist may show a picture of the listener's that taking the cover off
    /// would remove.
    pub fn removable(&self) -> bool {
        !matches!(self, Self::Provider)
    }

    /// The origin once the listener puts a picture of their own on a playlist that showed
    /// `shown`.
    pub fn replaced(self, shown: Option<String>) -> Self {
        match self {
            Self::Provider => Self::Own { fallback: shown },
            kept => kept,
        }
    }

    /// The origin once the listener takes their own picture off.
    pub fn removed(self) -> Self {
        match self {
            Self::Unknown => Self::Unknown,
            _ => Self::Provider,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ReleaseType {
    #[default]
    Album,
    Single,
    Compilation,
    Ep,
    Audiobook,
    Podcast,
}

impl ReleaseType {
    pub fn label(self) -> &'static str {
        match self {
            Self::Album => "Album",
            Self::Single => "Single",
            Self::Compilation => "Compilation",
            Self::Ep => "EP",
            Self::Audiobook => "Audiobook",
            Self::Podcast => "Podcast",
        }
    }

    /// Reads the MusicBrainz release types a tag or an OpenSubsonic server lists, such as
    /// `["album", "compilation"]` or a single `"EP; Live"`, in any case. A primary EP or single
    /// wins over a compilation, and a release naming neither is an album.
    pub fn from_musicbrainz<'a>(
        types: impl IntoIterator<Item = &'a str>,
        compilation: bool,
    ) -> Self {
        let mut named = compilation.then_some(Self::Compilation);
        let parts = types
            .into_iter()
            .flat_map(|types| types.split([';', '/', ',', '\0']))
            .map(str::trim);
        for part in parts {
            match part.to_ascii_lowercase().as_str() {
                "ep" => return Self::Ep,
                "single" => return Self::Single,
                "compilation" => named = Some(Self::Compilation),
                _ => {}
            }
        }
        named.unwrap_or(Self::Album)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Album {
    pub id: String,
    pub name: String,
    pub artists: String,
    pub artist_refs: Vec<ArtistRef>,
    pub cover: Option<String>,
    pub cover_large: Option<String>,
    pub release_type: ReleaseType,
    pub year: i32,
    pub track_count: u32,
    pub release_date: String,
    pub label: String,
    pub copyrights: Vec<String>,
    pub added_at: Option<i64>,
}

impl Album {
    /// Credits the album to `artist` when it names no one. A provider calls this on releases
    /// read from an artist's own listing, which often leaves the artist out of each entry.
    pub fn credit(mut self, artist: &ArtistRef) -> Self {
        if self.artists.is_empty() && self.artist_refs.is_empty() && !artist.name.is_empty() {
            self.artists = artist.name.clone();
            self.artist_refs = vec![artist.clone()];
        }
        self
    }

    /// The record label to show, trimmed. `None` when the provider names no label or the
    /// placeholder MusicBrainz tags a release with when it has none (`[no label]`).
    pub fn label_name(&self) -> Option<&str> {
        let label = self.label.trim();
        match label.is_empty() || is_no_label(label) {
            true => None,
            false => Some(label),
        }
    }

    /// The copyright lines to show: the provider's own, minus any that credit the `[no label]`
    /// placeholder. Empty when the provider gives none.
    pub fn copyright_lines(&self) -> Vec<&str> {
        self.copyrights
            .iter()
            .map(String::as_str)
            .filter(|line| !line.to_lowercase().contains(NO_LABEL))
            .collect()
    }

    /// True when this album credits at least one artist `other` credits. Two credits with
    /// ids match by id, and a credit without one matches by name, ignoring case.
    pub fn shares_artist(&self, other: &Album) -> bool {
        self.artist_refs.iter().any(|mine| {
            other
                .artist_refs
                .iter()
                .any(|theirs| match (&mine.id, &theirs.id) {
                    (Some(mine), Some(theirs)) => mine == theirs,
                    _ => !mine.name.is_empty() && mine.name.eq_ignore_ascii_case(&theirs.name),
                })
        })
    }
}

impl Track {
    /// The name split into the title and its subtitle, with the space between them left on the
    /// title. The subtitle is empty when there is none.
    pub fn title_parts(&self) -> (&str, &str) {
        let at = self.name.len().saturating_sub(self.subtitle_len.into());
        match self.subtitle_len > 0 && at > 0 && self.name.is_char_boundary(at) {
            true => self.name.split_at(at),
            false => (&self.name, ""),
        }
    }

    /// Marks `subtitle` as the subtitle of the name. It is left unmarked unless the name ends
    /// with it after a space and some title comes before it.
    pub fn mark_subtitle(&mut self, subtitle: &str) {
        let fits = !subtitle.trim().is_empty()
            && self.name.strip_suffix(subtitle).is_some_and(|title| {
                title.ends_with(char::is_whitespace) && !title.trim().is_empty()
            });
        self.subtitle_len = match fits {
            true => u16::try_from(subtitle.len()).unwrap_or(0),
            false => 0,
        };
    }
}

/// Points the album, cover and artist text that `tracks` repeat at one copy each. A provider
/// builds every track's text apart, so a batch of whole albums holds a copy per track until this
/// runs over it. Run it on a batch that is kept, such as a library or a long playlist.
pub fn share_text<'a>(tracks: impl IntoIterator<Item = &'a mut Track>) {
    // Seeded with the empty values, which share a static copy and never allocate.
    let mut text = HashSet::from([Arc::<str>::default()]);
    let mut artists = HashSet::from([Arc::<[ArtistRef]>::default()]);
    for track in tracks {
        let fields = [
            &mut track.artists,
            &mut track.album,
            &mut track.album_artist,
        ];
        let optional = [&mut track.album_id, &mut track.cover];
        for field in fields.into_iter().chain(optional.into_iter().flatten()) {
            share(&mut text, field);
        }
        share(&mut artists, &mut track.artist_refs);
    }
}

/// Swaps `value` for the copy `seen` holds of it, or keeps it as that copy.
fn share<T: Eq + Hash + ?Sized>(seen: &mut HashSet<Arc<T>>, value: &mut Arc<T>) {
    match seen.get(&**value) {
        Some(kept) => value.clone_from(kept),
        None => {
            seen.insert(Arc::clone(value));
        }
    }
}

/// The label MusicBrainz tags a release with when it has none.
const NO_LABEL: &str = "[no label]";

/// Whether `label` is the `[no label]` placeholder, in any letter case.
fn is_no_label(label: &str) -> bool {
    label.eq_ignore_ascii_case(NO_LABEL)
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AlbumDetail {
    pub album: Album,
    pub tracks: Vec<Track>,
    /// The provider's countdown target, in Unix seconds, when it publishes one.
    pub release_at: Option<i64>,
}

impl AlbumDetail {
    /// Keeps the tracks a pre-release cannot play yet listed without an id, so nobody can save,
    /// queue or download them before the album comes out.
    pub fn hold_unreleased(&mut self) {
        if self.release_at.is_none() {
            return;
        }
        for track in self.tracks.iter_mut().filter(|track| !track.playable) {
            track.id = None;
        }
    }
}

/// What an album page fills in once its tracks are already on screen: the releases the
/// provider lists as related, with more from the same artist first and similar artists'
/// releases topping the rail up, plus the similar artists themselves for the rail's
/// artists tab. Every list replaces what the page held, and an empty one leaves that
/// part alone.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AlbumCatalogue {
    pub also_like: Vec<Album>,
    pub similar: Vec<SavedArtist>,
}

impl AlbumCatalogue {
    pub fn is_empty(&self) -> bool {
        self.also_like.is_empty() && self.similar.is_empty()
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Genre {
    pub id: String,
    pub name: String,
    pub cover: Option<String>,
}

/// One card of a browse shelf. A provider's home and genre pages mix whatever the shelf holds,
/// so a track or an artist sits beside albums and playlists in the same row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GenreItem {
    Playlist(Playlist),
    Album(Album),
    Genre(Genre),
    Track(Track),
    Artist(SavedArtist),
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GenreSection {
    pub title: String,
    pub items: Vec<GenreItem>,
}

/// One kind of a search that landed early, handed to `MusicApi::search_with_preview`.
#[derive(Clone, Debug)]
pub enum SearchPart {
    Tracks(Vec<Track>),
    Albums(Vec<Album>),
    Artists(Vec<SavedArtist>),
    Playlists(Vec<Playlist>),
}

/// What one search found for every kind it looks for. Each kind keeps its own outcome, so a
/// part the provider refused leaves the others standing.
#[derive(Debug)]
pub struct Found {
    pub tracks: anyhow::Result<Vec<Track>>,
    pub albums: anyhow::Result<Vec<Album>>,
    pub playlists: anyhow::Result<Vec<Playlist>>,
    pub artists: anyhow::Result<Vec<SavedArtist>>,
    /// Where each row stood in the provider's one ranking across every kind, for a search that
    /// mixes them. `None` where each kind was ranked on its own.
    pub mixed: Option<Mixed>,
}

/// One page of the account's listening history, newest first, and where the page after it
/// starts: a cursor to hand back to `recently_played_page`, or `None` after the oldest play.
#[derive(Clone, Debug, Default)]
pub struct Plays {
    pub tracks: Vec<Track>,
    pub next: Option<String>,
    /// Whether each track's `added_at` is when it was played, so the history can keep the plays
    /// a provider forgets after a while.
    pub dated: bool,
}

/// The places the rows of a mixed search held in the provider's one ranking, counted from the
/// top. Each list follows the rows of its kind in `Found`, so `tracks[2]` is where the third
/// song stood.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Mixed {
    pub tracks: Vec<usize>,
    pub albums: Vec<usize>,
    pub playlists: Vec<usize>,
    pub artists: Vec<usize>,
}

impl Found {
    /// Every kind failed with `error`, for a provider that asks for all of them in one request.
    pub fn failed(error: anyhow::Error) -> Self {
        let again = || anyhow::anyhow!("{error:#}");
        Self {
            albums: Err(again()),
            playlists: Err(again()),
            artists: Err(again()),
            tracks: Err(error),
            mixed: None,
        }
    }

    /// Whether no kind came back at all.
    pub fn is_failed(&self) -> bool {
        self.tracks.is_err()
            && self.albums.is_err()
            && self.playlists.is_err()
            && self.artists.is_err()
    }

    /// Runs the four searches at once and hands each kind to `preview` as it lands, so a quick
    /// kind shows while a slow one is still on its way.
    pub async fn streamed(
        tracks: impl Future<Output = anyhow::Result<Vec<Track>>>,
        albums: impl Future<Output = anyhow::Result<Vec<Album>>>,
        playlists: impl Future<Output = anyhow::Result<Vec<Playlist>>>,
        artists: impl Future<Output = anyhow::Result<Vec<SavedArtist>>>,
        preview: &tokio::sync::mpsc::Sender<SearchPart>,
    ) -> Self {
        let (tracks, albums, playlists, artists) = futures::join!(
            handed(tracks, preview, SearchPart::Tracks),
            handed(albums, preview, SearchPart::Albums),
            handed(playlists, preview, SearchPart::Playlists),
            handed(artists, preview, SearchPart::Artists),
        );
        Self {
            tracks,
            albums,
            playlists,
            artists,
            mixed: None,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HomeFeed {
    /// What the user has been playing lately, in every shape the provider lists it: songs and
    /// videos, but also the albums, playlists and artists they came from.
    pub listen_again: Vec<GenreItem>,
    pub quick_picks: Option<Vec<Track>>,
    pub sections: Vec<GenreSection>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GenreDetail {
    pub name: String,
    pub sections: Vec<GenreSection>,
}

impl GenreDetail {
    /// The picture a tile for this genre wears: the first album cover on the page, else the
    /// first playlist cover.
    pub fn cover(&self) -> Option<String> {
        let items = || self.sections.iter().flat_map(|section| &section.items);
        let album = items().find_map(|item| match item {
            GenreItem::Album(album) => album.cover.clone(),
            _ => None,
        });
        album.or_else(|| {
            items().find_map(|item| match item {
                GenreItem::Playlist(playlist) => playlist.cover.clone(),
                _ => None,
            })
        })
    }
}

/// What reading a playlist file into the library came to.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ImportedPlaylist {
    /// The playlist made from the file, or `None` when none of its songs is in the library,
    /// in which case nothing was made.
    pub playlist: Option<Playlist>,
    /// The file's name without its extension, which the new playlist is called.
    pub name: String,
    /// How many entries named a file the library does not hold, and so were left out.
    pub skipped: usize,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TrackTags {
    pub title: String,
    /// The track's artists, one name each, in the order the file credits them.
    pub artists: Vec<String>,
    pub album: String,
    /// The album's artists, one name each, in the order the file credits them.
    pub album_artists: Vec<String>,
    pub track_number: String,
    pub track_total: String,
    pub disc_number: String,
    pub disc_total: String,
    /// The release date as the file holds it, a bare year such as `2004` or a full date such as
    /// `2004-05-12`.
    pub date: String,
    pub genre: String,
    pub composer: String,
    pub publisher: String,
    pub isrc: String,
    pub comment: String,
    pub lyrics: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PlaylistDetail {
    pub playlist: Playlist,
    pub tracks: Vec<Track>,
    pub continuation: Option<String>,
}

/// Which end of a list holds the songs added last, for a list that comes in the order its songs
/// were added but has no date on each. A Date added sort on such a list follows its order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Arrival {
    OldestFirst,
    NewestFirst,
}

impl Arrival {
    /// Puts a row the listener just added where the provider will list it: last in an
    /// oldest-first list, first in a newest-first one.
    pub fn admit<T>(self, rows: &mut Vec<T>, row: T) {
        match self {
            Self::OldestFirst => rows.push(row),
            Self::NewestFirst => rows.insert(0, row),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ArtistProfile {
    pub name: String,
    pub cover_large: Option<String>,
    pub biography: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SavedArtist {
    pub id: String,
    pub name: String,
    pub cover: Option<String>,
    pub added_at: Option<i64>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Artist {
    pub name: String,
    pub cover_large: Option<String>,
    /// A wide picture for the top of the artist page, when the provider keeps one apart from
    /// the portrait in `cover_large`.
    pub banner: Option<String>,
    pub biography: Option<String>,
    pub monthly_listeners: Option<u64>,
    /// How many accounts follow the artist, when the provider counts followers apart from
    /// listeners. Left empty rather than zero when the provider does not say.
    pub followers: Option<u64>,
    pub top_tracks: Vec<Track>,
    pub albums: Vec<Album>,
    pub upcoming_release: Option<UpcomingRelease>,
}

/// A release the provider puts on an artist page while its countdown runs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UpcomingRelease {
    pub album: Album,
    /// The provider's countdown target in Unix seconds.
    pub release_at: i64,
}

/// What an artist page fills in once its overview is already on screen. Every list
/// replaces what `MusicApi::artist` answered with, and an empty one leaves that part alone.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ArtistCatalogue {
    pub albums: Vec<Album>,
    pub top_tracks: Vec<Track>,
    /// What the artist guests on, from the provider's appears-on listing.
    pub appears_on: Vec<Album>,
    /// The playlists the artist put together, apart from their releases.
    pub playlists: Vec<Playlist>,
}

impl ArtistCatalogue {
    pub fn is_empty(&self) -> bool {
        self.albums.is_empty()
            && self.top_tracks.is_empty()
            && self.appears_on.is_empty()
            && self.playlists.is_empty()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Lyrics {
    Plain {
        text: String,
        /// One line for each line of `text`, blank where that line needs no romanization.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        romanized: Option<RomanizedText>,
    },
    Synced {
        lines: Arc<[LyricsLine]>,
    },
}

/// No lyrics at all, as empty plain text.
impl Default for Lyrics {
    fn default() -> Self {
        Self::Plain {
            text: String::new(),
            romanized: None,
        }
    }
}

impl Lyrics {
    /// Plain unsynced lyrics without an LRC header left in the text. [`crate::lyrics::romanize::Romanizer`]
    /// adds the romanization once the sheet is shown.
    pub fn plain(text: impl Into<String>) -> Self {
        Self::Plain {
            text: crate::lyrics::lrc::untagged(&text.into()),
            romanized: None,
        }
    }

    pub fn synced(&self) -> bool {
        matches!(self, Self::Synced { .. })
    }

    pub fn worded(&self) -> bool {
        match self {
            Self::Plain { .. } => false,
            Self::Synced { lines } => lines.iter().any(LyricsLine::worded),
        }
    }

    pub fn is_empty(&self) -> bool {
        match self {
            Self::Plain { text, .. } => text.trim().is_empty(),
            Self::Synced { lines } => lines.is_empty(),
        }
    }

    pub fn span(&self) -> Option<Duration> {
        let Self::Synced { lines } = self else {
            return None;
        };
        lines
            .iter()
            .map(|line| line.end.unwrap_or(line.start))
            .max()
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct LyricsLine {
    pub start: Duration,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end: Option<Duration>,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub romanized: Option<RomanizedText>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub words: Option<Vec<LyricsWord>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub secondary: Vec<LyricsLane>,
    #[serde(default, skip_serializing_if = "Voice::lead")]
    pub voice: Voice,
}

impl LyricsLine {
    pub fn worded(&self) -> bool {
        self.words.as_ref().is_some_and(|words| !words.is_empty())
            || self.secondary.iter().any(LyricsLane::worded)
    }

    pub fn sung_end(&self) -> Option<Duration> {
        let primary = self
            .words
            .as_ref()
            .and_then(|words| words.iter().rev().find(|word| !word.text.trim().is_empty()))
            .map(|word| word.end.max(word.start).max(self.start))
            .or(self.end);
        self.secondary
            .iter()
            .filter_map(LyricsLane::sung_end)
            .chain(primary)
            .max()
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct LyricsLane {
    pub start: Duration,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end: Option<Duration>,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub romanized: Option<RomanizedText>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub words: Option<Vec<LyricsWord>>,
}

impl LyricsLane {
    pub fn worded(&self) -> bool {
        self.words.as_ref().is_some_and(|words| !words.is_empty())
    }

    pub fn sung_end(&self) -> Option<Duration> {
        self.words
            .as_ref()
            .and_then(|words| words.iter().rev().find(|word| !word.text.trim().is_empty()))
            .map(|word| word.end.max(word.start).max(self.start))
            .or(self.end)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RomanizedText {
    pub text: String,
    pub writing_system: WritingSystem,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tokens: Vec<(String, String)>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum WritingSystem {
    Japanese,
    Chinese,
    Korean,
    Cyrillic,
    Greek,
    Arabic,
    #[default]
    Other,
}

impl WritingSystem {
    pub const ALL: [Self; 7] = [
        Self::Japanese,
        Self::Chinese,
        Self::Korean,
        Self::Cyrillic,
        Self::Greek,
        Self::Arabic,
        Self::Other,
    ];
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Voice {
    #[default]
    Lead,
    Counter,
    Duet,
}

impl Voice {
    pub fn lead(&self) -> bool {
        matches!(self, Self::Lead)
    }

    pub fn counter(&self) -> bool {
        matches!(self, Self::Counter)
    }

    pub fn duet(&self) -> bool {
        matches!(self, Self::Duet)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct LyricsWord {
    pub start: Duration,
    pub end: Duration,
    pub text: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TrackKey {
    pub provider: &'static str,
    pub id: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LyricsQuery {
    pub title: String,
    pub artist: String,
    pub album: Option<String>,
    pub duration: Duration,
    pub track: Option<TrackKey>,
}

impl LyricsQuery {
    pub fn id_for(&self, provider: &str) -> Option<&str> {
        self.track
            .as_ref()
            .filter(|track| track.provider == provider)
            .map(|track| track.id.as_str())
    }

    /// Whether `other` asks about the same song. Lengths a couple of seconds apart count as one,
    /// since a player learns the exact length from the decoder only after a song starts, and the
    /// lyrics found for the listed length still fit it.
    pub fn asks_same(&self, other: &LyricsQuery) -> bool {
        self.title == other.title
            && self.artist == other.artist
            && self.album == other.album
            && self.track == other.track
            && self.fits_length(other.duration)
    }

    /// Whether a song of `duration` is as long as the one asked about, give or take the rounding
    /// of a listed length. A length learned where none was known is a new question.
    pub fn fits_length(&self, duration: Duration) -> bool {
        const TOLERANCE: Duration = Duration::from_secs(2);
        match (self.duration.is_zero(), duration.is_zero()) {
            (true, true) => true,
            (false, false) => self.duration.abs_diff(duration) <= TOLERANCE,
            _ => false,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LyricsHit {
    pub source: &'static str,
    pub trust: u32,
    pub lyrics: Lyrics,
    pub instrumental: bool,
    pub title: String,
    pub artist: String,
    pub album: Option<String>,
    pub duration: Option<Duration>,
    pub writers: Vec<String>,
    /// The page and submitter a community source asks to be credited with for this one sheet,
    /// on top of its own name.
    pub attribution: Option<LyricsAttribution>,
}

/// Where a sheet from a community source lives and who submitted it, both of which the source
/// asks every app that shows the sheet to link.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LyricsAttribution {
    /// The sheet's own page at the source, where a listener can vote on it or fix it.
    pub page: String,
    pub submitter: Option<LyricsSubmitter>,
}

/// The person who submitted a sheet, with their profile at the source.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LyricsSubmitter {
    pub name: String,
    pub page: String,
}

/// Something the provider keeps sidebar pins for, with whether it is pinned now. The uri is
/// the provider's own and is what `MusicApi::set_pinned` takes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PinTarget {
    pub uri: String,
    pub name: String,
    pub subtitle: String,
    pub cover: Option<String>,
    pub kind: PinTargetKind,
    pub pinned: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PinTargetKind {
    Playlist,
    Album,
    Artist,
    LikedSongs,
    Audiobook,
    Show,
    Folder,
}

/// How a provider answered a pin change. `LimitReached` means it turned the pin away for
/// holding too many already, and `Outside` that it can only pin what is in the listener's
/// library. Either way the pin stays a local one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PinOutcome {
    Updated,
    LimitReached,
    Outside,
}

/// Awaits one kind of a search and hands a copy of what it found to `preview`, unless nobody
/// listens any more.
async fn handed<T: Clone>(
    work: impl Future<Output = anyhow::Result<Vec<T>>>,
    preview: &tokio::sync::mpsc::Sender<SearchPart>,
    wrap: impl FnOnce(Vec<T>) -> SearchPart,
) -> anyhow::Result<Vec<T>> {
    let rows = work.await?;
    if !preview.is_closed() {
        preview.send(wrap(rows.clone())).await.ok();
    }
    Ok(rows)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn labelled(label: &str, copyrights: &[&str]) -> Album {
        Album {
            label: label.to_owned(),
            copyrights: copyrights.iter().map(|line| (*line).to_owned()).collect(),
            ..Album::default()
        }
    }

    #[test]
    fn no_label_placeholder_shows_no_label_or_copyright() {
        let album = labelled("[no label]", &["℗ 2020 [No Label]"]);
        assert_eq!(album.label_name(), None);
        assert!(album.copyright_lines().is_empty());
        assert_eq!(labelled(" [NO LABEL] ", &[]).label_name(), None);
    }

    #[test]
    fn real_label_and_copyrights_are_kept() {
        let album = labelled(" Warp ", &["℗ 2020 Warp Records", "© 2020 Warp"]);
        assert_eq!(album.label_name(), Some("Warp"));
        assert_eq!(
            album.copyright_lines(),
            ["℗ 2020 Warp Records", "© 2020 Warp"]
        );
    }

    #[test]
    fn missing_label_is_unchanged() {
        let album = labelled("", &[]);
        assert_eq!(album.label_name(), None);
        assert!(album.copyright_lines().is_empty());
        assert_eq!(labelled("  ", &["© 2020 Someone"]).label_name(), None);
        assert_eq!(
            labelled("", &["© 2020 Someone"]).copyright_lines(),
            ["© 2020 Someone"]
        );
    }

    #[test]
    fn musicbrainz_types_name_the_release() {
        let cases = [
            (&["ep"][..], false, ReleaseType::Ep),
            (&["EP", "Live"], false, ReleaseType::Ep),
            (&["single"], false, ReleaseType::Single),
            (&["album", "compilation"], false, ReleaseType::Compilation),
            (&["Album; Compilation"], false, ReleaseType::Compilation),
            (&["ep/compilation"], false, ReleaseType::Ep),
            (&["album"], true, ReleaseType::Compilation),
            (&["album", "soundtrack"], false, ReleaseType::Album),
            (&[], false, ReleaseType::Album),
        ];
        for (types, compilation, expected) in cases {
            assert_eq!(
                ReleaseType::from_musicbrainz(types.iter().copied(), compilation),
                expected,
                "{types:?}"
            );
        }
    }

    #[test]
    fn a_decoded_length_asks_the_same_lyrics_question() {
        let listed = LyricsQuery {
            title: "Heavener".to_owned(),
            artist: "Invent Animate".to_owned(),
            duration: Duration::from_millis(229_000),
            ..LyricsQuery::default()
        };
        let decoded = LyricsQuery {
            duration: Duration::from_millis(229_640),
            ..listed.clone()
        };
        assert!(listed.asks_same(&decoded));
        let other_cut = LyricsQuery {
            duration: Duration::from_secs(260),
            ..listed.clone()
        };
        assert!(!listed.asks_same(&other_cut));
        let unlisted = LyricsQuery {
            duration: Duration::ZERO,
            ..listed.clone()
        };
        assert!(!unlisted.asks_same(&listed));
    }

    #[test]
    fn a_station_website_is_only_ever_on_the_web() {
        let website = |homepage: &str| {
            let station = RadioStation {
                homepage: Some(homepage.to_owned()),
                ..RadioStation::default()
            };
            station.website().map(str::to_owned)
        };
        for open in ["https://somafm.com/", "HTTP://somafm.com"] {
            assert_eq!(website(open).as_deref(), Some(open));
        }
        for shut in [
            "",
            "somafm.com",
            "file:///etc/passwd",
            "smb://server/share",
            r"\\server\share\radio.exe",
            "javascript:https://somafm.com",
        ] {
            assert_eq!(website(shut), None, "{shut}");
        }
    }
}
