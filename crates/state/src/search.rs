use std::collections::{HashMap, HashSet, VecDeque, hash_map::Entry};
use std::time::Duration;

use anyhow::Result;
use gpui::{App, Context, Entity, Task};
use music::link::{self, Linked};
use music::{Album, ArtistRef, Found, Mixed, MusicApi, Playlist, RadioStation, SavedArtist, Track};
use serde::{Deserialize, Serialize};
use tokio::task::AbortHandle;

use crate::{
    Io, Library, Network, Peek, RadioStations, Session, SessionEvent, Shelf, Sonora, join,
};

const DEBOUNCE: Duration = Duration::from_millis(250);
/// How many artists' portraits are remembered between searches.
const KEPT_PORTRAITS: usize = 512;
const LIMIT: usize = 20;
const EXACT: u32 = 100;
const PREFIX: u32 = 80;
const WORD: u32 = 60;
const INSIDE: u32 = 40;
const TITLE: u32 = 3;
const ARTIST: u32 = 2;
const ALBUM: u32 = 1;
const NAME: u32 = 1;
const TOP: u32 = 95;
const TAIL: u32 = 35;
const DERIVED: u32 = 80;
const MINE: u32 = 60;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Song,
    Artist,
    Album,
    Playlist,
    Station,
}

impl Kind {
    pub const ALL: [Kind; 5] = [
        Kind::Song,
        Kind::Artist,
        Kind::Album,
        Kind::Playlist,
        Kind::Station,
    ];
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ArtistHit {
    pub name: String,
    pub id: Option<String>,
    pub cover: Option<String>,
    pub saved: usize,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AlbumHit {
    pub id: String,
    pub name: String,
    pub artists: String,
    pub artist_refs: Vec<ArtistRef>,
    pub cover: Option<String>,
    pub year: i32,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PlaylistHit {
    pub id: String,
    pub name: String,
    pub owner: String,
    pub cover: Option<String>,
}

/// One result of a search. The search history keeps these too, so it serializes.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum Hit {
    Song(Box<Track>),
    Artist(ArtistHit),
    Album(AlbumHit),
    Playlist(PlaylistHit),
    /// One of the listener's own radio stations, which search finds by name and address.
    Station(Box<RadioStation>),
}

impl Hit {
    /// The page the hit opens that is worth reading ahead while the pointer rests on it.
    pub fn peek(&self) -> Option<Peek> {
        match self {
            Hit::Artist(artist) => artist.id.clone().map(Peek::Artist),
            Hit::Album(album) => Some(Peek::Album(album.id.clone())),
            Hit::Playlist(list) => Some(Peek::Playlist(list.id.clone(), 0)),
            Hit::Song(_) | Hit::Station(_) => None,
        }
    }

    pub fn kind(&self) -> Kind {
        match self {
            Hit::Song(_) => Kind::Song,
            Hit::Artist(_) => Kind::Artist,
            Hit::Album(_) => Kind::Album,
            Hit::Playlist(_) => Kind::Playlist,
            Hit::Station(_) => Kind::Station,
        }
    }

    /// The provider id of what the hit opens. A song or an artist the provider gave no id has
    /// none, and neither has a station, which belongs to no provider. The search history does
    /// not keep such a hit.
    pub fn id(&self) -> Option<&str> {
        match self {
            Hit::Song(track) => track.id.as_deref(),
            Hit::Artist(artist) => artist.id.as_deref(),
            Hit::Album(album) => Some(&album.id),
            Hit::Playlist(list) => Some(&list.id),
            Hit::Station(_) => None,
        }
    }

    /// Whether the hit has a page to open or something to play. Only an artist the provider gave
    /// no id has neither, as when it is a name credited on a song with no account behind it.
    pub fn opens(&self) -> bool {
        !matches!(self, Hit::Artist(artist) if artist.id.is_none())
    }

    /// Tells one hit from another across answers and in the history, by kind and id, or by
    /// name when there is no id.
    pub fn key(&self) -> String {
        let (kind, name) = match self {
            Hit::Station(station) => return format!("station:{}", station.address),
            Hit::Song(track) => ("song", &track.name),
            Hit::Artist(artist) => ("artist", &artist.name),
            Hit::Album(album) => ("album", &album.name),
            Hit::Playlist(list) => ("playlist", &list.name),
        };
        format!("{kind}:{}", self.id().unwrap_or(name))
    }

    /// Files the hit at the top of the search history of the provider it belongs to. A hit
    /// without an id is not kept.
    pub fn remember(&self, cx: &mut App) {
        let sonora = Sonora::global(cx);
        let Some(slug) = self
            .id()
            .and_then(|id| sonora.session.read(cx).slug_for(id))
        else {
            return;
        };
        let hit = self.clone();
        sonora
            .settings
            .clone()
            .update(cx, |settings, cx| settings.remember_pick(slug, hit, cx));
    }

    /// Drops the hit from the search history.
    pub fn forget(&self, cx: &mut App) {
        let key = self.key();
        Sonora::global(cx)
            .settings
            .clone()
            .update(cx, |settings, cx| settings.forget_pick(&key, cx));
    }

    /// What the listener chose out of searches on the providers signed in now, newest first.
    pub fn recent(cx: &App) -> Vec<Hit> {
        let sonora = Sonora::global(cx);
        let slugs = sonora.session.read(cx).active_slugs();
        sonora.settings.read(cx).picks(&slugs)
    }
}

/// What the provider answered a search with, before it is ranked against the library.
#[derive(Clone, Default)]
pub(crate) struct Catalog {
    pub(crate) tracks: Vec<Track>,
    pub(crate) albums: Vec<Album>,
    pub(crate) playlists: Vec<Playlist>,
    pub(crate) artists: Vec<SavedArtist>,
    /// Where each row stood in the provider's one ranking across every kind, when its search
    /// mixed them. The rows then keep that order rather than being ranked here.
    pub(crate) mixed: Option<Mixed>,
}

impl Catalog {
    fn clear(&mut self) {
        self.tracks.clear();
        self.albums.clear();
        self.playlists.clear();
        self.artists.clear();
        self.mixed = None;
    }

    fn is_empty(&self) -> bool {
        self.tracks.is_empty()
            && self.albums.is_empty()
            && self.playlists.is_empty()
            && self.artists.is_empty()
    }
}

/// A typed query lowercased and split into the terms that each have to fit.
struct Query {
    terms: Vec<String>,
    whole: String,
}

impl Query {
    fn new(query: &str) -> Self {
        let terms: Vec<String> = query.split_whitespace().map(str::to_lowercase).collect();
        Self {
            whole: terms.join(" "),
            terms,
        }
    }
}

/// A candidate with what orders it. Ranking keeps `T` borrowed from the library while it picks
/// the best and builds a `Hit` only for those.
struct Scored<T = Hit> {
    score: u32,
    popularity: u32,
    hit: T,
}

impl<T> Scored<T> {
    fn map<U>(self, into: impl FnOnce(T) -> U) -> Scored<U> {
        Scored {
            score: self.score,
            popularity: self.popularity,
            hit: into(self.hit),
        }
    }
}

/// Buffers that hold the fields of one row trimmed and lowercased, reused from row to row so a
/// search over the library does not allocate for every field it compares.
#[derive(Default)]
struct Folded {
    fields: Vec<String>,
}

impl Folded {
    /// Trims and lowercases each of `values` exactly as `str::to_lowercase` would, returning
    /// them in the same order.
    fn fold<'a>(&mut self, values: impl ExactSizeIterator<Item = &'a str>) -> &[String] {
        let count = values.len();
        if self.fields.len() < count {
            self.fields.resize_with(count, String::new);
        }
        for (value, into) in values.zip(&mut self.fields) {
            let value = value.trim();
            into.clear();
            if value.is_ascii() {
                into.push_str(value);
                into.make_ascii_lowercase();
            } else if value.contains('Σ') {
                // only a capital sigma lowercases by its place in a word
                into.push_str(&value.to_lowercase());
            } else {
                into.extend(value.chars().flat_map(char::to_lowercase));
            }
        }
        &self.fields[..count]
    }
}

/// Aborts a provider request when the search task waiting on it is dropped, so a query the
/// user typed past stops asking and stops retrying.
struct Abort(AbortHandle);

impl Drop for Abort {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// The portrait URLs and known misses for recent searches, in insertion order.
#[derive(Default)]
struct Portraits {
    urls: HashMap<String, String>,
    oldest_first: VecDeque<String>,
}

impl Portraits {
    /// Updates a portrait in place or evicts the oldest entry to make room for a new one.
    fn remember(&mut self, id: String, url: String) {
        match self.urls.entry(id) {
            Entry::Occupied(mut entry) => {
                entry.insert(url);
            }
            Entry::Vacant(entry) => {
                self.oldest_first.push_back(entry.key().clone());
                entry.insert(url);
                if self.oldest_first.len() > KEPT_PORTRAITS
                    && let Some(oldest) = self.oldest_first.pop_front()
                {
                    self.urls.remove(&oldest);
                }
            }
        }
    }

    fn clear(&mut self) {
        self.urls.clear();
        self.oldest_first.clear();
    }
}

/// A search against the provider and the library, ranked into hits as the answers land. The
/// search page holds two: one for the results of a submitted query and one that suggests hits
/// while the query is typed.
pub struct Search {
    query: String,
    served: Option<String>,
    /// The typed query or the linked item's name used to rank matching results.
    matching: String,
    /// The resolved item kept ahead of ordinary matches for the same name.
    linked: Option<Hit>,
    catalog: Catalog,
    portraits: Portraits,
    hits: Vec<Hit>,
    loading: bool,
    error: Option<String>,
    session: Entity<Session>,
    library: Entity<Library>,
    stations: Entity<RadioStations>,
    io: Io,
    task: Option<Task<()>>,
    faces: Option<Task<()>>,
}

impl Search {
    pub fn new(
        session: Entity<Session>,
        library: Entity<Library>,
        stations: Entity<RadioStations>,
        io: Io,
        cx: &mut Context<Self>,
    ) -> Self {
        cx.subscribe(&session, |this, _, event, cx| match event {
            SessionEvent::SignedOut => {
                this.forget_results();
                cx.notify();
            }
            SessionEvent::SignedIn => {
                let pending = this.query.clone();
                this.query.clear();
                this.ask(&pending, cx);
            }
            SessionEvent::Reconnected | SessionEvent::WentOffline | SessionEvent::LocalChanged => {}
        })
        .detach();

        cx.observe(&library, |this, _, cx| this.rank(cx)).detach();
        cx.observe(&stations, |this, _, cx| this.rank(cx)).detach();

        Self {
            query: String::new(),
            served: None,
            matching: String::new(),
            linked: None,
            catalog: Catalog::default(),
            portraits: Portraits::default(),
            hits: Vec::new(),
            loading: false,
            error: None,
            session,
            library,
            stations,
            io,
            task: None,
            faces: None,
        }
    }

    /// Asks `query` like [`ask`](Self::ask), starting from what `suggested` already found for it
    /// in full, so a submitted query shows the suggested hits at once while the whole answer
    /// loads.
    pub fn ask_after(&mut self, query: &str, suggested: &Entity<Search>, cx: &mut Context<Self>) {
        let query = query.trim();
        let them = suggested.read(cx);
        if self.query != query && them.served.as_deref() == Some(query) && them.linked.is_none() {
            self.catalog = them.catalog.clone();
        }
        self.ask(query, cx);
    }

    pub fn query(&self) -> &str {
        &self.query
    }

    /// The resolved item name used to search for matches to a pasted link.
    pub fn linked_query(&self) -> Option<&str> {
        self.linked.as_ref().map(|_| self.matching.as_str())
    }

    pub fn hits(&self) -> &[Hit] {
        &self.hits
    }

    pub fn of(&self, kind: Kind) -> impl Iterator<Item = &Hit> {
        self.hits.iter().filter(move |hit| hit.kind() == kind)
    }

    pub fn best(&self) -> Option<&Hit> {
        self.hits.first()
    }

    pub fn is_loading(&self) -> bool {
        self.loading
    }

    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    fn forget_results(&mut self) {
        self.task = None;
        self.faces = None;
        self.query.clear();
        self.served = None;
        self.matching.clear();
        self.linked = None;
        self.catalog.clear();
        self.portraits.clear();
        self.hits.clear();
        self.loading = false;
        self.error = None;
    }

    /// Debounces text searches and resolves active-provider links into metadata and name searches.
    /// Changing the query cancels pending work and signing out clears the results.
    pub fn ask(&mut self, query: &str, cx: &mut Context<Self>) {
        let query = query.trim().to_owned();
        let answered = self.loading || self.served.as_deref() == Some(query.as_str());
        if query == self.query && answered {
            return;
        }
        self.query = query.clone();
        self.matching = query.clone();
        self.linked = None;
        self.error = None;
        self.task = None;
        let linked = self.session.read(cx).read_link(&query);
        if linked.is_some() {
            self.matching.clear();
            self.catalog.clear();
            self.faces = None;
            self.portraits.clear();
        }

        if query.is_empty() {
            self.task = None;
            self.catalog.clear();
            self.served = Some(String::new());
            self.loading = false;
            self.rank(cx);
            return;
        }

        self.rank(cx);

        let Some(client) = self.session.read(cx).client() else {
            self.loading = false;
            cx.notify();
            return;
        };

        if let Some((slug, _)) = &linked
            && self.session.read(cx).provider_slug() != Some(*slug)
        {
            self.loading = false;
            cx.notify();
            return;
        }
        self.loading = true;
        cx.notify();

        let io = self.io.clone();
        self.task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(DEBOUNCE).await;

            let mut asked = query.clone();
            if let Some((slug, mut linked)) = linked {
                if linked == Linked::Short {
                    let address = query.clone();
                    let followed =
                        join(io.spawn(async move { Ok(link::follow(&address).await) })).await;
                    let resolved = this
                        .update(cx, |this, cx| {
                            let followed = followed.ok().flatten()?;
                            let session = this.session.read(cx);
                            std::iter::once(followed.address.as_str())
                                .chain(link::addresses(&followed.page))
                                .find_map(|address| {
                                    let (owner, linked) = session.read_link(address)?;
                                    (owner == slug && linked != Linked::Short).then_some(linked)
                                })
                        })
                        .ok()
                        .flatten();
                    linked = resolved.unwrap_or(Linked::Short);
                }
                let api = client.clone();
                let found =
                    join(io.spawn(async move { linked_hit(api.as_ref(), linked).await })).await;
                let Ok(hit) = found else {
                    this.update(cx, |this, cx| {
                        if this.query == query {
                            this.loading = false;
                            cx.notify();
                        }
                    })
                    .ok();
                    return;
                };
                asked = hit_name(&hit).to_owned();
                this.update(cx, |this, cx| {
                    if this.query == query {
                        this.matching = asked.clone();
                        this.linked = Some(hit);
                        this.rank(cx);
                    }
                })
                .ok();
            }

            let request = io.spawn(async move { client.search_all(&asked).await });
            let _abort = Abort(request.abort_handle());
            let found = request
                .await
                .unwrap_or_else(|error| Found::failed(error.into()));

            this.update(cx, |this, cx| {
                if this.query != query {
                    return;
                }
                this.loading = false;

                // a part that failed keeps what it showed before, so a refused request
                // never blanks the page; the query counts as served only once every part
                // answered, so asking it again fetches the rest
                let mut trouble = Vec::new();
                let Catalog {
                    tracks,
                    albums: kept_albums,
                    playlists: kept_playlists,
                    artists: kept_artists,
                    ..
                } = std::mem::take(&mut this.catalog);
                this.catalog = Catalog {
                    tracks: salvaged(found.tracks, tracks, &mut trouble),
                    albums: salvaged(found.albums, kept_albums, &mut trouble),
                    playlists: salvaged(found.playlists, kept_playlists, &mut trouble),
                    artists: salvaged(found.artists, kept_artists, &mut trouble),
                    // a kind kept from before has no place in the new ranking
                    mixed: found.mixed.filter(|_| trouble.is_empty()),
                };
                match trouble.first() {
                    Some(reason) => Network::failed(reason, cx),
                    None => {
                        Network::reached(cx);
                        this.served = Some(query);
                    }
                }
                trouble.dedup();
                this.error =
                    (!trouble.is_empty() && this.catalog.is_empty()).then(|| trouble.join(" · "));
                this.rank(cx);
            })
            .ok();
        }));
    }

    fn fetch_portraits(&mut self, cx: &mut Context<Self>) {
        let wanted: Vec<String> = self
            .hits
            .iter()
            .filter_map(|hit| match hit {
                Hit::Artist(artist) if artist.cover.is_none() => artist.id.clone(),
                Hit::Artist(_) => None,
                Hit::Song(_) | Hit::Album(_) | Hit::Playlist(_) | Hit::Station(_) => None,
            })
            .filter(|id| !self.portraits.urls.contains_key(id))
            .collect();

        if wanted.is_empty() {
            return;
        }

        let Some(client) = self.session.read(cx).client() else {
            return;
        };

        let io = self.io.clone();
        let asked = wanted.clone();
        self.faces = Some(cx.spawn(async move |this, cx| {
            let found = join(io.spawn(async move { client.artist_images(wanted).await })).await;

            this.update(cx, |this, cx| {
                let Ok(found) = found else {
                    return;
                };
                for id in asked {
                    if !found.contains_key(&id) && !this.portraits.urls.contains_key(&id) {
                        this.portraits.remember(id, String::new());
                    }
                }
                for (id, url) in found {
                    this.portraits.remember(id, url);
                }
                this.rank(cx);
            })
            .ok();
        }));
    }

    fn rank(&mut self, cx: &mut Context<Self>) {
        let query = self.matching.trim();
        if query.is_empty() {
            self.hits.clear();
            cx.notify();
            return;
        }

        self.hits = {
            let held = self.library.read(cx);
            let state = held.state(Shelf::Streaming);
            let stations = self.stations.read(cx).stations();
            let stations: Vec<&RadioStation> =
                stations.iter().map(|listed| &listed.station).collect();
            rank(
                state.tracks(),
                state.albums(),
                state.playlists(),
                &stations,
                &self.catalog,
                &self.portraits.urls,
                query,
            )
        };
        if let Some(linked) = &self.linked {
            self.hits.retain(|hit| !same_hit(hit, linked));
            self.hits.insert(0, linked.clone());
        }
        self.fetch_portraits(cx);
        cx.notify();
    }
}

/// Loads the linked item's metadata without changing the active provider or playback.
async fn linked_hit(client: &dyn MusicApi, linked: Linked) -> Result<Hit> {
    match linked {
        Linked::Track(id) => Ok(Hit::Song(Box::new(client.track(&id).await?))),
        Linked::Artist(id) => {
            let artist = client.artist(&id).await?;
            Ok(Hit::Artist(ArtistHit {
                name: artist.name,
                id: Some(id),
                cover: artist.cover_large,
                saved: 0,
            }))
        }
        Linked::Album(id) => {
            let album = client.album(&id).await?.album;
            Ok(Hit::Album(AlbumHit {
                id: album.id,
                name: album.name,
                artists: album.artists,
                artist_refs: album.artist_refs,
                cover: album.cover,
                year: album.year,
            }))
        }
        Linked::Playlist(id) => {
            let playlist = client.playlist(&id).await?.playlist;
            Ok(Hit::Playlist(PlaylistHit {
                id: playlist.id,
                name: playlist.name,
                owner: playlist.owner,
                cover: playlist.cover,
            }))
        }
        _ => anyhow::bail!("link has no searchable metadata"),
    }
}

fn hit_name(hit: &Hit) -> &str {
    match hit {
        Hit::Song(track) => &track.name,
        Hit::Artist(artist) => &artist.name,
        Hit::Album(album) => &album.name,
        Hit::Playlist(playlist) => &playlist.name,
        Hit::Station(station) => &station.name,
    }
}

/// Tells whether two hits are the same item, so the linked item appears only once in the
/// suggestions and the best match only once on the page.
fn same_hit(left: &Hit, right: &Hit) -> bool {
    match (left, right) {
        (Hit::Song(left), Hit::Song(right)) => left.id.is_some() && left.id == right.id,
        (Hit::Artist(left), Hit::Artist(right)) => left.id.is_some() && left.id == right.id,
        (Hit::Album(left), Hit::Album(right)) => left.id == right.id,
        (Hit::Playlist(left), Hit::Playlist(right)) => left.id == right.id,
        (Hit::Station(left), Hit::Station(right)) => left.address == right.address,
        _ => false,
    }
}

/// The hits for `asked`, best first: the provider's `catalog`, what the library holds that fits
/// and the listener's radio `stations`, artists drawn from the first two. The command line ranks
/// with this too, so it finds what the search page finds.
pub(crate) fn rank(
    library: &[Track],
    albums: &[Album],
    playlists: &[Playlist],
    stations: &[&RadioStation],
    catalog: &Catalog,
    portraits: &HashMap<String, String>,
    asked: &str,
) -> Vec<Hit> {
    let query = Query::new(asked);
    if query.terms.is_empty() {
        return Vec::new();
    }
    if let Some(mixed) = &catalog.mixed {
        return in_provider_order(
            library, albums, playlists, stations, catalog, mixed, portraits, asked,
        );
    }

    let mut folded = Folded::default();
    let mut all = songs(library, &catalog.tracks, &query, &mut folded);
    all.extend(artists(
        library,
        catalog,
        albums,
        portraits,
        &query,
        &mut folded,
    ));
    all.extend(albums_of(albums, library, catalog, &query, &mut folded));
    all.extend(playlists_of(
        playlists,
        &catalog.playlists,
        &query,
        &mut folded,
    ));
    all.extend(stations_of(stations, &query, &mut folded));
    order(&mut all);

    all.into_iter().map(|scored| scored.hit).collect()
}

/// The hits of a search the provider ranked across every kind at once: the provider's first row
/// when it is not a song, then what the library and the stations hold that fits `asked`, ranked
/// as `rank` ranks them, then the provider's other rows in its own order, less those already
/// listed. No artist or album is drawn from the provider's songs, since its ranking already picked
/// the ones that fit.
#[allow(clippy::too_many_arguments)]
fn in_provider_order(
    library: &[Track],
    albums: &[Album],
    playlists: &[Playlist],
    stations: &[&RadioStation],
    catalog: &Catalog,
    mixed: &Mixed,
    portraits: &HashMap<String, String>,
    asked: &str,
) -> Vec<Hit> {
    let mut hits = rank(
        library,
        albums,
        playlists,
        stations,
        &Catalog::default(),
        portraits,
        asked,
    );
    let mut listed: HashSet<String> = hits.iter().map(Hit::key).collect();

    let mut found: Vec<(usize, Hit)> = Vec::new();
    found.extend(
        mixed
            .tracks
            .iter()
            .zip(&catalog.tracks)
            .map(|(&at, track)| (at, Hit::Song(Box::new(track.clone())))),
    );
    found.extend(
        mixed
            .albums
            .iter()
            .zip(&catalog.albums)
            .map(|(&at, album)| {
                let hit = Hit::Album(AlbumHit {
                    id: album.id.clone(),
                    name: album.name.clone(),
                    artists: album.artists.clone(),
                    artist_refs: album.artist_refs.clone(),
                    cover: album.cover.clone(),
                    year: album.year,
                });
                (at, hit)
            }),
    );
    found.extend(
        mixed
            .playlists
            .iter()
            .zip(&catalog.playlists)
            .map(|(&at, list)| {
                let hit = Hit::Playlist(PlaylistHit {
                    id: list.id.clone(),
                    name: list.name.clone(),
                    owner: list.owner.clone(),
                    cover: list.cover.clone(),
                });
                (at, hit)
            }),
    );
    found.extend(
        mixed
            .artists
            .iter()
            .zip(&catalog.artists)
            .map(|(&at, artist)| {
                let hit = Hit::Artist(ArtistHit {
                    name: artist.name.clone(),
                    id: Some(artist.id.clone()),
                    cover: pictured(artist.cover.as_ref(), Some(&artist.id), portraits)
                        .map(str::to_owned),
                    saved: 0,
                });
                (at, hit)
            }),
    );
    found.sort_by_key(|(at, _)| *at);
    let mut found = found.into_iter().map(|(_, hit)| hit).peekable();
    if let Some(top) = found.next_if(|hit| hit.kind() != Kind::Song) {
        let key = top.key();
        match hits.iter().position(|hit| hit.key() == key) {
            Some(at) => hits[..=at].rotate_right(1),
            None => {
                listed.insert(key);
                hits.insert(0, top);
            }
        }
    }
    hits.extend(found.filter(|hit| listed.insert(hit.key())));
    hits
}

/// The hits of `kind` for `asked` in the local library alone, best first and at most `take` of
/// them. `sonora play -s --local` and its siblings ask this, so they find what the search page
/// finds on the local library, with no provider searched.
pub(crate) fn matching(
    tracks: &[Track],
    albums: &[Album],
    playlists: &[Playlist],
    asked: &str,
    kind: Kind,
    take: usize,
) -> Vec<Hit> {
    rank(
        tracks,
        albums,
        playlists,
        &[],
        &Catalog::default(),
        &HashMap::new(),
        asked,
    )
    .into_iter()
    .filter(|hit| hit.kind() == kind)
    .take(take)
    .collect()
}

fn songs(library: &[Track], catalog: &[Track], query: &Query, folded: &mut Folded) -> Vec<Scored> {
    let mut scored = Vec::new();
    for (track, rank) in sources(library, catalog) {
        if rank.is_some() && kept(library, track) {
            continue;
        }

        let fields = [
            (TITLE, track.name.as_str()),
            (ARTIST, &*track.artists),
            (ALBUM, &*track.album),
        ];
        let Some(score) = favored(fit(&fields, query, folded), rank).max(rank) else {
            continue;
        };

        scored.push(Scored {
            score,
            popularity: track.popularity,
            hit: track,
        });
    }

    capped(scored)
        .into_iter()
        .map(|scored| scored.map(|track| Hit::Song(Box::new(track.clone()))))
        .collect()
}

/// An album as one of the lists `albums_of` draws from holds it, borrowed until it makes the cut.
struct AlbumRow<'a> {
    id: &'a str,
    name: &'a str,
    artists: &'a str,
    artist_refs: &'a [ArtistRef],
    cover: Option<&'a str>,
    rank: Option<u32>,
    popularity: u32,
    year: i32,
    /// Whether the row is a track's album rather than one listed as an album, so its id may be
    /// no more than the track's pointer at it.
    guessed: bool,
}

impl AlbumRow<'_> {
    fn hit(&self) -> Hit {
        Hit::Album(AlbumHit {
            id: self.id.to_owned(),
            name: self.name.to_owned(),
            artists: self.artists.to_owned(),
            artist_refs: self.artist_refs.to_vec(),
            cover: self.cover.map(str::to_owned),
            year: self.year,
        })
    }
}

fn albums_of(
    albums: &[Album],
    library: &[Track],
    catalog: &Catalog,
    query: &Query,
    folded: &mut Folded,
) -> Vec<Scored> {
    let saved = albums.iter().map(|album| AlbumRow {
        id: &album.id,
        name: &album.name,
        artists: &album.artists,
        artist_refs: &album.artist_refs,
        cover: album.cover.as_deref(),
        rank: None,
        popularity: 0,
        year: album.year,
        guessed: false,
    });
    let total = catalog.albums.len();
    let found = catalog
        .albums
        .iter()
        .enumerate()
        .map(move |(at, album)| AlbumRow {
            id: &album.id,
            name: &album.name,
            artists: &album.artists,
            artist_refs: &album.artist_refs,
            cover: album.cover.as_deref(),
            rank: Some(placed(at, total)),
            popularity: 0,
            year: album.year,
            guessed: false,
        });
    let derived = sources(library, &catalog.tracks).filter_map(|(track, rank)| {
        Some(AlbumRow {
            id: track.album_id.as_deref()?,
            name: &track.album,
            artists: &track.artists,
            artist_refs: &track.artist_refs,
            cover: track.cover.as_deref(),
            rank,
            popularity: track.popularity,
            year: 0,
            guessed: true,
        })
    });

    let mut scored = Vec::new();
    let mut seen: HashSet<&str> = HashSet::new();
    let mut named: HashSet<(String, String)> = HashSet::new();
    for row in saved.chain(found).chain(derived) {
        // an album already listed stays as it was first found, however this row fits
        if !seen.is_empty() && seen.contains(row.id) {
            continue;
        }
        // and so does one of the same name by the same artists, which a track's album is
        // whatever id it points at it by
        let name = (row.name.to_lowercase(), row.artists.to_lowercase());
        if row.guessed && named.contains(&name) {
            continue;
        }
        let fields = [(TITLE, row.name), (ARTIST, row.artists)];
        let Some(score) = favored(fit(&fields, query, folded), row.rank).max(inherited(row.rank))
        else {
            continue;
        };
        seen.insert(row.id);
        named.insert(name);

        scored.push(Scored {
            score,
            popularity: row.popularity,
            hit: row,
        });
    }

    capped(scored)
        .into_iter()
        .map(|scored| scored.map(|row| row.hit()))
        .collect()
}

fn playlists_of(
    playlists: &[Playlist],
    catalog: &[Playlist],
    query: &Query,
    folded: &mut Folded,
) -> Vec<Scored> {
    let total = catalog.len();
    let saved = playlists.iter().map(|playlist| (playlist, None));
    let found = catalog
        .iter()
        .enumerate()
        .map(move |(at, playlist)| (playlist, Some(placed(at, total))));

    let mut scored = Vec::new();
    let mut seen: HashSet<&str> = HashSet::new();
    for (playlist, rank) in saved.chain(found) {
        if !seen.is_empty() && seen.contains(playlist.id.as_str()) {
            continue;
        }
        let fields = [
            (TITLE, playlist.name.as_str()),
            (ARTIST, playlist.owner.as_str()),
        ];
        let Some(score) = favored(fit(&fields, query, folded), rank).max(inherited(rank)) else {
            continue;
        };
        seen.insert(&playlist.id);

        scored.push(Scored {
            score,
            popularity: 0,
            hit: playlist,
        });
    }

    capped(scored)
        .into_iter()
        .map(|scored| {
            scored.map(|playlist| {
                Hit::Playlist(PlaylistHit {
                    id: playlist.id.clone(),
                    name: playlist.name.clone(),
                    owner: playlist.owner.clone(),
                    cover: playlist.cover.clone(),
                })
            })
        })
        .collect()
}

/// The `stations` that fit `query` by name, or by the host of their website or stream. They are
/// the listener's own, so they rank as the library does.
fn stations_of(stations: &[&RadioStation], query: &Query, folded: &mut Folded) -> Vec<Scored> {
    let mut scored = Vec::new();
    for &station in stations {
        let fields = [
            (TITLE, station.name.as_str()),
            (ALBUM, station.caption().unwrap_or_default()),
        ];
        let Some(score) = favored(fit(&fields, query, folded), None) else {
            continue;
        };
        scored.push(Scored {
            score,
            popularity: 0,
            hit: station,
        });
    }

    capped(scored)
        .into_iter()
        .map(|scored| scored.map(|station| Hit::Station(Box::new(station.clone()))))
        .collect()
}

/// One artist `artists` has gathered so far, borrowed from the rows that credit it until it
/// makes the cut.
struct Tally<'a> {
    name: &'a str,
    id: Option<&'a str>,
    cover: Option<&'a str>,
    saved: usize,
}

impl Tally<'_> {
    fn hit(&self) -> Hit {
        Hit::Artist(ArtistHit {
            name: self.name.to_owned(),
            id: self.id.map(str::to_owned),
            cover: self.cover.map(str::to_owned),
            saved: self.saved,
        })
    }
}

/// The artists `artists` has gathered, with indexes that find the tally a credit belongs to
/// without scanning them all. Each index holds the earliest tally it applies to, so a credit
/// joins the same tally a front-to-back scan would pick.
#[derive(Default)]
struct Tallies<'a> {
    rows: Vec<Scored<Tally<'a>>>,
    /// The earliest tally holding each id.
    by_id: HashMap<&'a str, usize>,
    /// The tally of each name that has no id yet. There is at most one, since a credit without
    /// an id joins it. Names are matched in lower case, as credits write one name either way.
    nameless: HashMap<String, usize>,
    /// The earliest tally of each name holding a streaming id, in lower case.
    streaming: HashMap<String, usize>,
}

impl<'a> Tallies<'a> {
    /// The first tally the credit belongs to. Credits with the same id share one, and a credit
    /// without an id joins one of the same name, except that a local artist keeps apart from a
    /// streaming one of the same name.
    fn find(&self, name: &str, id: Option<&str>) -> Option<usize> {
        let name = named_key(name);
        let [first, second] = match id {
            Some(id) => [
                self.by_id.get(id),
                self.nameless.get(&name).filter(|_| !music::is_local_id(id)),
            ],
            None => [self.streaming.get(&name), self.nameless.get(&name)],
        };
        first.into_iter().chain(second).copied().min()
    }

    /// Adds a credit to the tally it belongs to, or starts a tally for it.
    fn record(
        &mut self,
        name: &'a str,
        id: Option<&'a str>,
        cover: Option<&'a str>,
        score: u32,
        popularity: u32,
        mine: usize,
    ) {
        let Some(at) = self.find(name, id) else {
            let at = self.rows.len();
            match id {
                Some(id) => self.identified(name, id, at),
                None => {
                    self.nameless.insert(named_key(name), at);
                }
            }
            self.rows.push(Scored {
                score,
                popularity,
                hit: Tally {
                    name,
                    id,
                    cover,
                    saved: mine,
                },
            });
            return;
        };

        let row = &mut self.rows[at];
        row.score = row.score.max(score);
        row.popularity = row.popularity.max(popularity);
        row.hit.saved += mine;
        row.hit.cover = row.hit.cover.or(cover);
        if let Some(id) = id
            && row.hit.id.is_none()
        {
            row.hit.id = Some(id);
            let name = row.hit.name;
            self.nameless.remove(&named_key(name));
            self.identified(name, id, at);
        }
    }

    /// Files the tally at `at` under the id it now holds.
    fn identified(&mut self, name: &'a str, id: &'a str, at: usize) {
        let earliest = self.by_id.entry(id).or_insert(at);
        *earliest = (*earliest).min(at);
        if !music::is_local_id(id) {
            let earliest = self.streaming.entry(named_key(name)).or_insert(at);
            *earliest = (*earliest).min(at);
        }
    }
}

/// How `Tallies` matches an artist's name: trimmed and in lower case.
fn named_key(name: &str) -> String {
    name.trim().to_lowercase()
}

/// The artists that fit `query`. The ones the provider's artist search found rank by their whole
/// place in its answer, as found songs do. Artists drawn from songs get only part of their song's
/// place, so they come after the found ones unless their name fits the query better. A plain video
/// channel credited on a track or album is never offered as an artist.
fn artists(
    library: &[Track],
    catalog: &Catalog,
    albums: &[Album],
    portraits: &HashMap<String, String>,
    query: &Query,
    folded: &mut Folded,
) -> Vec<Scored> {
    let mut tallies = Tallies::default();
    let face = |face, id| pictured(face, id, portraits);

    let total = catalog.artists.len();
    for (at, found) in catalog.artists.iter().enumerate() {
        let rank = Some(placed(at, total));
        let Some(score) = favored(named(&found.name, query, folded), rank).max(rank) else {
            continue;
        };
        let id = Some(found.id.as_str());
        let cover = face(found.cover.as_ref(), id);
        tallies.record(&found.name, id, cover, score, 0, 0);
    }
    for (track, rank) in sources(library, &catalog.tracks) {
        for artist in track.artist_refs.iter().filter(|artist| !artist.channel) {
            let Some(score) =
                favored(named(&artist.name, query, folded), rank).max(inherited(rank))
            else {
                continue;
            };
            let id = artist.id.as_deref();
            let mine = usize::from(rank.is_none());
            tallies.record(
                &artist.name,
                id,
                face(None, id),
                score,
                track.popularity,
                mine,
            );
        }
    }
    for album in albums {
        for artist in album.artist_refs.iter().filter(|artist| !artist.channel) {
            let Some(score) = favored(named(&artist.name, query, folded), None) else {
                continue;
            };
            let id = artist.id.as_deref();
            tallies.record(&artist.name, id, face(None, id), score, 0, 0);
        }
    }

    capped(tallies.rows)
        .into_iter()
        .map(|scored| scored.map(|tally| tally.hit()))
        .collect()
}

/// The picture of an artist credit: the one it came with, else the portrait fetched for its id.
/// An empty address counts as none.
fn pictured<'a>(
    face: Option<&'a String>,
    id: Option<&str>,
    portraits: &'a HashMap<String, String>,
) -> Option<&'a str> {
    face.or_else(|| id.and_then(|id| portraits.get(id)))
        .filter(|url| !url.is_empty())
        .map(String::as_str)
}

fn sources<'a>(
    library: &'a [Track],
    catalog: &'a [Track],
) -> impl Iterator<Item = (&'a Track, Option<u32>)> {
    let total = catalog.len();

    library.iter().map(|track| (track, None)).chain(
        catalog
            .iter()
            .enumerate()
            .map(move |(at, track)| (track, Some(placed(at, total)))),
    )
}

fn placed(at: usize, total: usize) -> u32 {
    if total <= 1 {
        return TOP;
    }
    let last = total - 1;
    TOP - (TOP - TAIL) * at.min(last) as u32 / last as u32
}

fn inherited(rank: Option<u32>) -> Option<u32> {
    rank.map(|score| score * DERIVED / 100)
}

fn favored(score: Option<u32>, rank: Option<u32>) -> Option<u32> {
    match rank {
        Some(_) => score,
        None => score.map(|score| score + MINE),
    }
}

/// Orders by score, then popularity, best first. Ties keep the order they came in.
fn order<T>(scored: &mut [Scored<T>]) {
    scored.sort_by(ahead);
}

/// Puts the higher score first, and the more popular of two equal scores.
fn ahead<T>(left: &Scored<T>, right: &Scored<T>) -> std::cmp::Ordering {
    right
        .score
        .cmp(&left.score)
        .then(right.popularity.cmp(&left.popularity))
}

/// The best `LIMIT` of `scored` in `order`. It picks them out before sorting, so a query that
/// fits most of the library does not sort all of it.
fn capped<T>(scored: Vec<Scored<T>>) -> Vec<Scored<T>> {
    let mut placed: Vec<(usize, Scored<T>)> = scored.into_iter().enumerate().collect();
    let first = |(left_at, left): &(usize, Scored<T>), (right_at, right): &(usize, Scored<T>)| {
        ahead(left, right).then(left_at.cmp(right_at))
    };
    if placed.len() > LIMIT {
        placed.select_nth_unstable_by(LIMIT - 1, first);
        placed.truncate(LIMIT);
    }
    placed.sort_unstable_by(first);
    placed.into_iter().map(|(_, scored)| scored).collect()
}

/// The rows a search part answered with, or the rows it showed before when the request
/// failed. The failure is logged and recorded in `trouble`.
fn salvaged<T>(found: Result<Vec<T>>, kept: Vec<T>, trouble: &mut Vec<String>) -> Vec<T> {
    match found {
        Ok(found) => found,
        Err(error) => {
            log::warn!("search: {error:#}");
            trouble.push(format!("{error:#}"));
            kept
        }
    }
}

/// Whether the library holds `track`. Only the provider's few answers are checked, so a scan
/// costs less than hashing every id the library holds.
fn kept(library: &[Track], track: &Track) -> bool {
    track
        .id
        .as_ref()
        .is_some_and(|id| library.iter().any(|kept| kept.id.as_ref() == Some(id)))
}

/// How well a trimmed, lowercased `value` fits `term`. Every closer fit also contains the term,
/// so a value without it is turned away before the costlier checks.
fn score(value: &str, term: &str) -> u32 {
    if !value.contains(term) {
        return 0;
    }
    if value == term {
        return EXACT;
    }
    if value.starts_with(term) {
        return PREFIX;
    }
    match value.split_whitespace().any(|word| word.starts_with(term)) {
        true => WORD,
        false => INSIDE,
    }
}

fn fit(fields: &[(u32, &str)], query: &Query, folded: &mut Folded) -> Option<u32> {
    let ceiling = fields.iter().map(|(weight, _)| *weight).max()? * EXACT;
    // every term has to fit, so a row the first one cannot is turned away before lowercasing
    if !fields
        .iter()
        .any(|(_, value)| may_hold(value, &query.terms[0]))
    {
        return None;
    }
    let values = folded.fold(fields.iter().map(|(_, value)| *value));
    let best = |term: &str| {
        fields
            .iter()
            .zip(values)
            .map(|((weight, _), value)| weight * score(value, term))
            .max()
            .unwrap_or(0)
    };

    let spread = query.terms.iter().try_fold(0, |total, term| {
        let hit = best(term);
        (hit > 0).then_some(total + hit)
    })?;
    let mean = spread * 100 / (ceiling * query.terms.len() as u32);

    // a single term is the whole query, so it would score the same again
    let whole = match query.terms.len() {
        1 => 0,
        _ => best(&query.whole) * 100 / ceiling,
    };
    Some(mean.max(whole).min(100))
}

/// Whether `value` lowercased could contain the lowercased `term`, told without lowercasing it.
/// An ASCII term can only lie in the ASCII runs of the value, since outside ASCII only `İ` and the
/// Kelvin sign lowercase to ASCII letters. A term with other letters never lies in an ASCII value.
fn may_hold(value: &str, term: &str) -> bool {
    match (term.is_ascii(), value.is_ascii()) {
        (true, true) => holds_ascii(value, term),
        (true, false) => value.contains(['\u{130}', '\u{212A}']) || holds_ascii(value, term),
        (false, true) => false,
        (false, false) => true,
    }
}

/// Whether `value` contains the ASCII `term`, ignoring ASCII case.
fn holds_ascii(value: &str, term: &str) -> bool {
    value
        .as_bytes()
        .windows(term.len())
        .any(|window| window.eq_ignore_ascii_case(term.as_bytes()))
}

fn named(value: &str, query: &Query, folded: &mut Folded) -> Option<u32> {
    fit(&[(NAME, value)], query, folded)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;

    fn rank(library: &[Track], albums: &[Album], catalog: &[Track], asked: &str) -> Vec<Hit> {
        let catalog = Catalog {
            tracks: catalog.to_vec(),
            ..Catalog::default()
        };

        super::rank(library, albums, &[], &[], &catalog, &HashMap::new(), asked)
    }

    fn track(name: &str, artists: &str, album: &str) -> Track {
        Track {
            id: Some(format!("{name}:{artists}")),
            name: name.to_owned(),
            playable: true,
            artists: artists.into(),
            artist_refs: artists
                .split(", ")
                .map(|name| ArtistRef {
                    name: name.to_owned(),
                    id: None,
                    channel: false,
                })
                .collect(),
            album: album.into(),
            album_id: Some(album.into()),
            ..Default::default()
        }
    }

    fn liked(name: &str, artists: &str, album: &str, popularity: u32) -> Track {
        Track {
            popularity,
            ..track(name, artists, album)
        }
    }

    fn rhapsody() -> Track {
        track("Bohemian Rhapsody", "Queen", "A Night at the Opera")
    }

    fn dora() -> Track {
        track("Дорога", "Дора", "Дорадура")
    }

    fn titles(hits: &[Hit]) -> Vec<&str> {
        hits.iter()
            .filter_map(|hit| match hit {
                Hit::Song(track) => Some(track.name.as_str()),
                _ => None,
            })
            .collect()
    }

    fn count(hits: &[Hit], kind: Kind) -> usize {
        hits.iter().filter(|hit| hit.kind() == kind).count()
    }

    #[test]
    fn whole_string_query_matches() {
        let hits = rank(&[rhapsody()], &[], &[], "bohemian rhapsody");
        assert_eq!(titles(&hits), ["Bohemian Rhapsody"]);
    }

    #[test]
    fn title_and_artist_terms_match_in_any_order() {
        let hits = rank(&[rhapsody()], &[], &[], "queen bohemian");
        assert_eq!(titles(&hits), ["Bohemian Rhapsody"]);
    }

    #[test]
    fn every_term_must_match() {
        let hits = rank(&[rhapsody()], &[], &[], "queen zeppelin");
        assert!(hits.is_empty());
    }

    #[test]
    fn unmatched_catalog_entries_survive() {
        let hits = rank(&[], &[], &[dora()], "dora");
        assert_eq!(titles(&hits), ["Дорога"]);
        assert_eq!(count(&hits, Kind::Artist), 1);
        assert_eq!(count(&hits, Kind::Album), 1);
    }

    #[test]
    fn saved_track_is_listed_once() {
        let saved = rhapsody();
        let library = [saved.clone()];
        let hits = rank(&library, &[], &[saved], "queen");
        assert_eq!(titles(&hits), ["Bohemian Rhapsody"]);
    }

    #[test]
    fn catalog_keeps_the_order_it_answered_with() {
        let catalog = [
            track("First", "Nobody", "One"),
            track("Second", "Nobody", "Two"),
            track("Third", "Nobody", "Three"),
        ];
        let hits = rank(&[], &[], &catalog, "lyric phrase");
        assert_eq!(titles(&hits), ["First", "Second", "Third"]);
    }

    #[test]
    fn library_exact_title_outranks_the_catalog_top() {
        let hits = rank(&[rhapsody()], &[], &[dora()], "bohemian rhapsody");
        assert_eq!(titles(&hits), ["Bohemian Rhapsody", "Дорога"]);
    }

    #[test]
    fn a_library_hit_holds_its_place_when_the_catalog_answers() {
        let library = [rhapsody()];
        assert_eq!(
            titles(&rank(&library, &[], &[], "bohe")),
            ["Bohemian Rhapsody"]
        );
        assert_eq!(
            titles(&rank(&library, &[], &[dora()], "bohe")),
            ["Bohemian Rhapsody", "Дорога"]
        );
    }

    #[test]
    fn a_weak_library_hit_still_beats_the_catalog_top() {
        let hits = rank(&[rhapsody()], &[], &[dora()], "hapsod");
        assert_eq!(titles(&hits), ["Bohemian Rhapsody", "Дорога"]);
    }

    #[test]
    fn popularity_breaks_ties() {
        let library = [
            liked("Fever", "Bullet For My Valentine", "Fever", 10),
            liked("Fever", "Peggy Lee", "Black Coffee", 80),
        ];
        let hits = rank(&library, &[], &[], "fever");
        let Some(Hit::Song(first)) = hits.first() else {
            panic!("expected a song first");
        };
        assert_eq!(&*first.artists, "Peggy Lee");
    }

    #[test]
    fn library_songs_are_counted_for_artists() {
        let hits = rank(&[rhapsody()], &[], &[rhapsody()], "queen");
        let Some(Hit::Artist(artist)) = hits.iter().find(|hit| hit.kind() == Kind::Artist) else {
            panic!("expected an artist hit");
        };
        assert_eq!(artist.saved, 1);
    }

    #[test]
    fn artists_with_the_same_name_keep_separate_ids() {
        let mut first = track("One", "Echo", "First");
        Arc::make_mut(&mut first.artist_refs)[0].id = Some("artist-one".to_owned());
        let mut second = track("Two", "Echo", "Second");
        Arc::make_mut(&mut second.artist_refs)[0].id = Some("artist-two".to_owned());

        let hits = rank(&[], &[], &[first, second], "echo");
        let ids: Vec<_> = hits
            .iter()
            .filter_map(|hit| match hit {
                Hit::Artist(artist) => artist.id.as_deref(),
                _ => None,
            })
            .collect();
        assert_eq!(ids.len(), 2);
        assert!(ids.contains(&"artist-one"));
        assert!(ids.contains(&"artist-two"));
    }

    #[test]
    fn artist_pictures_come_from_portraits() {
        let mut portrait = track("One", "Echo", "First");
        Arc::make_mut(&mut portrait.artist_refs)[0].id = Some("artist-one".to_owned());
        portrait.cover = Some("https://album-cover".into());

        let portraits = HashMap::from([("artist-one".to_owned(), "https://portrait".to_owned())]);
        let hits = super::rank(
            &[portrait],
            &[],
            &[],
            &[],
            &Catalog::default(),
            &portraits,
            "echo",
        );

        let Some(Hit::Artist(artist)) = hits.iter().find(|hit| hit.kind() == Kind::Artist) else {
            panic!("expected an artist hit");
        };
        assert_eq!(artist.cover.as_deref(), Some("https://portrait"));
    }

    fn local_album(id: &str, name: &str, artists: &str) -> Album {
        Album {
            id: id.to_owned(),
            name: name.to_owned(),
            artists: artists.to_owned(),
            ..Default::default()
        }
    }

    #[test]
    fn local_matching_finds_a_song_of_its_kind() {
        let library = [rhapsody()];
        let hits = matching(&library, &[], &[], "rhapsody", Kind::Song, 1);
        assert_eq!(titles(&hits), vec!["Bohemian Rhapsody"]);
    }

    #[test]
    fn local_matching_finds_an_album_of_its_kind() {
        let albums = [local_album("album-a", "A Night at the Opera", "Queen")];
        let hits = matching(&[], &albums, &[], "night opera", Kind::Album, 1);
        assert_eq!(count(&hits, Kind::Album), 1);
        assert!(matches!(&hits[0], Hit::Album(album) if album.id == "album-a"));
    }

    #[test]
    fn local_matching_finds_an_artist_of_its_kind() {
        let library = [rhapsody()];
        let hits = matching(&library, &[], &[], "queen", Kind::Artist, 1);
        assert!(matches!(&hits[0], Hit::Artist(artist) if artist.name == "Queen"));
    }

    #[test]
    fn local_matching_leaves_out_other_kinds() {
        let library = [rhapsody()];
        let hits = matching(&library, &[], &[], "queen", Kind::Album, 20);
        assert!(hits.iter().all(|hit| hit.kind() == Kind::Album));
    }

    #[test]
    fn local_matching_takes_at_most_the_asked_number() {
        let library = [
            track("Night Train", "Echo", "One"),
            track("Night Owl", "Echo", "Two"),
        ];
        let hits = matching(&library, &[], &[], "night", Kind::Song, 1);
        assert_eq!(hits.len(), 1);
    }

    #[test]
    fn local_matching_is_empty_when_nothing_fits() {
        let library = [rhapsody()];
        let albums = [local_album("album-a", "A Night at the Opera", "Queen")];
        assert!(matching(&library, &albums, &[], "zzzz", Kind::Song, 20).is_empty());
        assert!(matching(&library, &albums, &[], "zzzz", Kind::Album, 20).is_empty());
        assert!(matching(&library, &albums, &[], "zzzz", Kind::Artist, 20).is_empty());
    }
}
