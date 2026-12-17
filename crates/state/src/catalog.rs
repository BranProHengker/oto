use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, UNIX_EPOCH};

use anyhow::{Result, anyhow};
use async_trait::async_trait;
use futures::StreamExt as _;
use moka::{future::Cache, sync::Cache as SyncCache};
use music::Features;
use music::features::SongPages;
use music::{
    AlbumCatalogue, AlbumDetail, Artist, ArtistCatalogue, ArtistProfile, Credit, GenreDetail,
    MediaKind, MusicApi, Playlist, PlaylistDetail, Track,
};

use crate::playlist_pages::{self, PlaylistPages, Stamp};

const ARTISTS: usize = 32;
const ARTIST_PROFILES: usize = 64;
const ALBUMS: usize = 48;
const ALBUM_CATALOGUES: usize = 48;
const PLAYLISTS: usize = 16;
const SONGS: usize = 64;
const GENRES: usize = 24;
/// The most portraits a song page asks for beyond the lead artist's.
const PORTRAITS: usize = 16;
/// How long a song page waits for the provider's full credits before it shows the track's own.
const CREDITS_DEADLINE: Duration = Duration::from_secs(10);
/// How many playlists [`CatalogSource::warm_playlists`] reads at once. The library's own reads of
/// playlist contents run beside it, and Apple's library answers worse the more it is asked at once.
const WARM_AT_ONCE: usize = 2;
/// How many playlists read ahead of a press are held for the page that opens next.
const AHEAD: u64 = 8;
/// How long a playlist read ahead of a press stands in for the read its page makes on opening.
const AHEAD_FRESH: Duration = Duration::from_secs(60);

#[async_trait]
trait CatalogBackend: Send + Sync {
    /// Whether a page of `kind` may be read before anyone asks for it, see
    /// [`MusicApi::reads_ahead`].
    fn reads_ahead(&self, _kind: MediaKind) -> bool {
        true
    }

    async fn artist(&self, id: &str) -> Result<Artist>;

    async fn artist_catalogue(&self, _id: &str, _known: &[Track]) -> Result<ArtistCatalogue> {
        Ok(ArtistCatalogue::default())
    }

    async fn artist_profile(&self, id: &str) -> Result<ArtistProfile>;
    async fn artist_images(&self, ids: Vec<String>) -> Result<HashMap<String, String>>;
    async fn track(&self, id: &str) -> Result<Track>;
    /// The track `id` as the song page shows it, which is the plain track unless the provider
    /// learns more on a song's own page.
    async fn song_track(&self, id: &str) -> Result<Track> {
        self.track(id).await
    }
    async fn credits(&self, _id: &str) -> Result<Vec<Credit>> {
        Ok(Vec::new())
    }
    async fn track_playcount(&self, id: &str) -> Result<Option<u64>>;
    async fn album(&self, id: &str) -> Result<AlbumDetail>;
    async fn album_catalogue(
        &self,
        _album_id: &str,
        _artist_id: Option<&str>,
    ) -> Result<AlbumCatalogue> {
        Ok(AlbumCatalogue::default())
    }
    async fn playlist(&self, id: &str) -> Result<PlaylistDetail>;
    async fn playlist_continuation(
        &self,
        continuation: &str,
    ) -> Result<(Vec<Track>, Option<String>)>;
    async fn genre(&self, id: &str) -> Result<GenreDetail>;
}

/// The signed-in provider, with what it reads for a song's page where it reads more there. An
/// album or playlist it hands over is kept in the cache and copied into every queue it plays
/// from, so its tracks share their repeated text on the way in.
struct ApiBackend(Arc<dyn MusicApi>, Option<Arc<dyn SongPages>>);

#[async_trait]
impl CatalogBackend for ApiBackend {
    fn reads_ahead(&self, kind: MediaKind) -> bool {
        self.0.reads_ahead(kind)
    }

    async fn artist(&self, id: &str) -> Result<Artist> {
        self.0.artist(id).await
    }
    async fn artist_catalogue(&self, id: &str, known: &[Track]) -> Result<ArtistCatalogue> {
        self.0.artist_catalogue(id, known).await
    }
    async fn artist_profile(&self, id: &str) -> Result<ArtistProfile> {
        self.0.artist_profile(id).await
    }
    async fn artist_images(&self, ids: Vec<String>) -> Result<HashMap<String, String>> {
        self.0.artist_images(ids).await
    }
    async fn track(&self, id: &str) -> Result<Track> {
        self.0.track(id).await
    }
    async fn song_track(&self, id: &str) -> Result<Track> {
        match &self.1 {
            Some(pages) => pages.song_track(id).await,
            None => self.0.track(id).await,
        }
    }
    async fn credits(&self, id: &str) -> Result<Vec<Credit>> {
        self.0.credits(id).await
    }
    async fn track_playcount(&self, id: &str) -> Result<Option<u64>> {
        self.0.track_playcount(id).await
    }
    async fn album(&self, id: &str) -> Result<AlbumDetail> {
        let mut album = self.0.album(id).await?;
        music::share_text(&mut album.tracks);
        Ok(album)
    }
    async fn album_catalogue(
        &self,
        album_id: &str,
        artist_id: Option<&str>,
    ) -> Result<AlbumCatalogue> {
        self.0.album_catalogue(album_id, artist_id).await
    }
    async fn playlist(&self, id: &str) -> Result<PlaylistDetail> {
        let mut playlist = self.0.playlist(id).await?;
        music::share_text(&mut playlist.tracks);
        Ok(playlist)
    }
    async fn playlist_continuation(
        &self,
        continuation: &str,
    ) -> Result<(Vec<Track>, Option<String>)> {
        self.0.playlist_continuation(continuation).await
    }
    async fn genre(&self, id: &str) -> Result<GenreDetail> {
        self.0.genre(id).await
    }
}

pub(crate) struct CatalogCache<T> {
    cache: Cache<String, Arc<T>>,
    ready: SyncCache<String, Weak<T>>,
}

impl<T: Send + Sync + 'static> CatalogCache<T> {
    pub(crate) fn new(capacity: usize) -> Self {
        Self {
            cache: Cache::new(capacity as u64),
            ready: SyncCache::new(capacity as u64),
        }
    }

    pub(crate) fn peek(&self, id: &str) -> Option<Arc<T>> {
        match self.ready.get(id).and_then(|value| value.upgrade()) {
            Some(value) => Some(value),
            None => {
                self.ready.invalidate(id);
                None
            }
        }
    }

    pub(crate) async fn load<F>(&self, id: &str, load: F) -> Result<Arc<T>>
    where
        F: Future<Output = Result<T>>,
    {
        let value = self
            .cache
            .try_get_with(id.to_owned(), async { load.await.map(Arc::new) })
            .await
            .map_err(|error| anyhow!("{error:#}"))?;
        self.ready.insert(id.to_owned(), Arc::downgrade(&value));
        Ok(value)
    }

    pub(crate) async fn invalidate(&self, id: &str) {
        self.ready.invalidate(id);
        self.cache.invalidate(id).await;
    }
}

pub(crate) struct SongPage {
    pub(crate) track: Track,
    /// Everyone the provider credits on the track, as [`MusicApi::credits`] answered.
    pub(crate) credits: Vec<Credit>,
    pub(crate) album: Option<Arc<AlbumDetail>>,
    pub(crate) artist: Option<Arc<ArtistProfile>>,
    pub(crate) portraits: HashMap<String, String>,
    pub(crate) playcount: Option<u64>,
}

pub(crate) struct CatalogSource {
    backend: Arc<dyn CatalogBackend>,
    artists: CatalogCache<Artist>,
    catalogues: CatalogCache<ArtistCatalogue>,
    artist_profiles: CatalogCache<ArtistProfile>,
    albums: CatalogCache<AlbumDetail>,
    album_catalogues: CatalogCache<AlbumCatalogue>,
    playlists: CatalogCache<PlaylistDetail>,
    songs: CatalogCache<SongPage>,
    genres: CatalogCache<GenreDetail>,
    /// Where every whole playlist read is kept, for a provider whose playlists are worth it.
    pages: Option<PlaylistPages>,
    /// Whole playlists read while the pointer rested on a link to them, each handed to the one
    /// page that opens next in place of the read it would make.
    ahead: Cache<String, Arc<PlaylistDetail>>,
    /// The playlists whose read ahead is still on its way, so an opening page waits for it
    /// rather than reading the same playlist beside it.
    pending: Arc<Mutex<HashSet<String>>>,
}

/// Marks a playlist read ahead as on its way for as long as it lives, so a read that is aborted
/// or fails takes the mark with it.
struct Pending {
    set: Arc<Mutex<HashSet<String>>>,
    key: String,
}

impl Pending {
    fn new(set: &Arc<Mutex<HashSet<String>>>, key: &str) -> Self {
        if let Ok(mut pending) = set.lock() {
            pending.insert(key.to_owned());
        }
        Self {
            set: set.clone(),
            key: key.to_owned(),
        }
    }
}

impl Drop for Pending {
    fn drop(&mut self) {
        if let Ok(mut pending) = self.set.lock() {
            pending.remove(&self.key);
        }
    }
}

impl CatalogSource {
    /// The catalog of `client`, which reads song pages through the [`SongPages`] of `features`
    /// where it offers them.
    pub(crate) fn new(client: Arc<dyn MusicApi>, features: &Features) -> Self {
        Self::from_backend(Arc::new(ApiBackend(
            client,
            features.get::<dyn SongPages>(),
        )))
    }

    fn from_backend(backend: Arc<dyn CatalogBackend>) -> Self {
        Self {
            backend,
            artists: CatalogCache::new(ARTISTS),
            catalogues: CatalogCache::new(ARTISTS),
            artist_profiles: CatalogCache::new(ARTIST_PROFILES),
            albums: CatalogCache::new(ALBUMS),
            album_catalogues: CatalogCache::new(ALBUM_CATALOGUES),
            playlists: CatalogCache::new(PLAYLISTS),
            songs: CatalogCache::new(SONGS),
            genres: CatalogCache::new(GENRES),
            pages: None,
            ahead: Cache::builder()
                .max_capacity(AHEAD)
                .time_to_live(AHEAD_FRESH)
                .build(),
            pending: Arc::default(),
        }
    }

    /// Keeps every whole playlist this catalog reads under the provider's `slug`, so its page
    /// opens with its rows at once the next time.
    pub(crate) fn keeping_playlists(mut self, slug: &'static str) -> Self {
        self.pages = Some(PlaylistPages::new(storage::Cache::standard(), slug));
        self
    }

    #[cfg(test)]
    fn test(backend: Arc<dyn CatalogBackend>) -> Self {
        Self::from_backend(backend)
    }

    /// Whether a page of `kind` is cheap enough on this provider to read ahead of a press.
    pub(crate) fn reads_ahead(&self, kind: MediaKind) -> bool {
        self.backend.reads_ahead(kind)
    }

    pub(crate) fn peek_artist(&self, id: &str) -> Option<Arc<Artist>> {
        self.artists.peek(id)
    }

    pub(crate) async fn artist(&self, id: &str) -> Result<Arc<Artist>> {
        self.artists.load(id, self.backend.artist(id)).await
    }

    /// Drops the cached artist and the rest of their page, so the next read asks the provider.
    pub(crate) async fn invalidate_artist(&self, id: &str) {
        self.artists.invalidate(id).await;
        self.catalogues.invalidate(id).await;
    }

    pub(crate) fn peek_artist_catalogue(&self, id: &str) -> Option<Arc<ArtistCatalogue>> {
        self.catalogues.peek(id)
    }

    /// The rest of the artist page, which the provider fetches once the overview is up. It is
    /// cached beside the artist, so opening the same page again fills it without asking the
    /// provider twice.
    pub(crate) async fn artist_catalogue(
        &self,
        id: &str,
        known: &[Track],
    ) -> Result<Arc<ArtistCatalogue>> {
        self.catalogues
            .load(id, self.backend.artist_catalogue(id, known))
            .await
    }

    pub(crate) async fn artist_profile(&self, id: &str) -> Result<Arc<ArtistProfile>> {
        self.artist_profiles
            .load(id, self.backend.artist_profile(id))
            .await
    }

    pub(crate) fn peek_album(&self, id: &str) -> Option<Arc<AlbumDetail>> {
        self.albums
            .peek(id)
            .filter(|album| !album_release_ended(album.release_at))
    }

    /// Loads the album again when the cache still holds its prerelease track list.
    pub(crate) async fn album(&self, id: &str) -> Result<Arc<AlbumDetail>> {
        let album = self.albums.load(id, self.backend.album(id)).await?;
        if !album_release_ended(album.release_at) {
            return Ok(album);
        }
        self.invalidate_album(id).await;
        self.albums.load(id, self.backend.album(id)).await
    }

    pub(crate) async fn invalidate_album(&self, id: &str) {
        self.albums.invalidate(id).await;
    }

    pub(crate) fn peek_album_catalogue(&self, id: &str) -> Option<Arc<AlbumCatalogue>> {
        self.album_catalogues.peek(id)
    }

    /// The rest of the album page, which the provider fetches once the tracks are up. It is
    /// cached beside the album, so opening the same page again fills its rails without
    /// asking the provider twice.
    pub(crate) async fn album_catalogue(
        &self,
        album_id: &str,
        artist_id: Option<&str>,
    ) -> Result<Arc<AlbumCatalogue>> {
        let artist_id = artist_id.map(str::to_owned);
        self.album_catalogues
            .load(
                album_id,
                self.backend.album_catalogue(album_id, artist_id.as_deref()),
            )
            .await
    }

    pub(crate) async fn invalidate_album_catalogue(&self, id: &str) {
        self.album_catalogues.invalidate(id).await;
    }

    pub(crate) fn peek_playlist(&self, id: &str) -> Option<Arc<PlaylistDetail>> {
        self.playlists.peek(id)
    }

    pub(crate) async fn playlist(&self, id: &str) -> Result<Arc<PlaylistDetail>> {
        self.playlists.load(id, self.backend.playlist(id)).await
    }

    pub(crate) async fn invalidate_playlist(&self, id: &str) {
        self.playlists.invalidate(id).await;
    }

    pub(crate) async fn playlist_continuation(
        &self,
        continuation: &str,
    ) -> Result<(Vec<Track>, Option<String>)> {
        self.backend.playlist_continuation(continuation).await
    }

    /// The page `id` was kept as after its last whole read, or `None` when none is kept.
    pub(crate) async fn kept_playlist(&self, id: &str) -> Option<PlaylistDetail> {
        let (pages, id) = (self.pages.clone()?, id.to_owned());
        tokio::task::spawn_blocking(move || pages.read(&id))
            .await
            .ok()
            .flatten()
    }

    /// Keeps rows a page made whole itself, by listing the playlist to the end or editing it.
    pub(crate) async fn keep_playlist(&self, playlist: Playlist, tracks: Vec<Track>) {
        let stamp = Stamp::of(&playlist);
        self.keep(stamp, playlist, tracks, playlist_pages::now())
            .await;
    }

    /// Reads a whole playlist before its page opens and holds it for [`AHEAD_FRESH`], so
    /// [`Self::renew_playlist`] takes it instead of reading again. It is kept on disk as well, so
    /// the page shows its rows at once.
    pub(crate) async fn read_playlist_ahead(&self, id: &str) -> Result<()> {
        let _pending = Pending::new(&self.pending, id);
        self.ahead
            .try_get_with(id.to_owned(), async {
                self.read_whole(id, None).await.map(Arc::new)
            })
            .await
            .map_err(|error| anyhow!("{error:#}"))?;
        Ok(())
    }

    /// The whole playlist an opening page reads behind its kept rows. A read made ahead of the
    /// press, or one still on its way, is taken and let go, so the next opening reads afresh.
    pub(crate) async fn renew_playlist(&self, id: &str) -> Result<PlaylistDetail> {
        let key = id.to_owned();
        let read = self
            .ahead
            .try_get_with(key.clone(), async {
                self.read_whole(id, None).await.map(Arc::new)
            })
            .await
            .map_err(|error| anyhow!("{error:#}"));
        self.ahead.invalidate(&key).await;
        read.map(Arc::unwrap_or_clone)
    }

    /// Whether a read ahead of `id` is held or still on its way, which an opening page with no
    /// kept rows waits for rather than reading the playlist a second time.
    pub(crate) fn reading_ahead(&self, id: &str) -> bool {
        self.ahead.contains_key(id)
            || self
                .pending
                .lock()
                .is_ok_and(|pending| pending.contains(id))
    }

    /// Drops a playlist read ahead of a press, once the listener changed the playlist since.
    pub(crate) async fn forget_ahead(&self, id: &str) {
        self.ahead.invalidate(id).await;
    }

    /// Whether the page kept for `row` still matches it, so opening it shows every row at once
    /// and reading it ahead would only move the read its page makes anyway.
    pub(crate) async fn kept_matches(&self, row: &Playlist) -> bool {
        let Some(pages) = self.pages.clone() else {
            return false;
        };
        let (id, stamp) = (row.id.clone(), Stamp::of(row));
        tokio::task::spawn_blocking(move || pages.stamps(&[id]))
            .await
            .ok()
            .and_then(|stamps| stamps.into_iter().next().flatten())
            == Some(stamp)
    }

    /// Reads each of `rows` whose kept page no longer matches it, [`WARM_AT_ONCE`] at a time, so
    /// any of them opens with its rows at once. A playlist that fails is left for its page.
    pub(crate) async fn warm_playlists(&self, rows: Vec<Playlist>) {
        let Some(pages) = self.pages.clone() else {
            return;
        };
        let ids: Vec<String> = rows.iter().map(|row| row.id.clone()).collect();
        let count = ids.len();
        let kept = tokio::task::spawn_blocking(move || pages.stamps(&ids))
            .await
            .unwrap_or_else(|_| vec![None; count]);
        let due = rows
            .into_iter()
            .zip(kept)
            .filter(|(row, kept)| *kept != Some(Stamp::of(row)));
        futures::stream::iter(due)
            .for_each_concurrent(WARM_AT_ONCE, |(row, _)| async move {
                if let Err(error) = self.read_whole(&row.id, Some(Stamp::of(&row))).await {
                    log::debug!("catalog: cannot read {} ahead of time: {error:#}", row.id);
                }
            })
            .await;
    }

    /// Reads a whole playlist and keeps it under `stamp`, or under its own when the read was
    /// not asked for by a library row. No rows of a playlist that says it has some is an error,
    /// since Apple sometimes answers a full playlist as an empty one.
    async fn read_whole(&self, id: &str, stamp: Option<Stamp>) -> Result<PlaylistDetail> {
        let started = playlist_pages::now();
        let mut detail = self.backend.playlist(id).await?;
        let mut next = detail.continuation.take();
        while let Some(link) = next {
            let (tracks, after) = self.backend.playlist_continuation(&link).await?;
            detail.tracks.extend(tracks);
            next = after;
        }
        anyhow::ensure!(
            !detail.tracks.is_empty() || detail.playlist.track_count == 0,
            "the provider listed no rows of a playlist that has some"
        );
        music::share_text(&mut detail.tracks);
        let stamp = stamp.unwrap_or_else(|| Stamp::of(&detail.playlist));
        self.keep(
            stamp,
            detail.playlist.clone(),
            detail.tracks.clone(),
            started,
        )
        .await;
        Ok(detail)
    }

    /// Keeps a page in the store. A page with no rows of a playlist that says it has some is
    /// left out, since Apple sometimes answers a full playlist as an empty one.
    async fn keep(&self, stamp: Stamp, playlist: Playlist, tracks: Vec<Track>, at: i64) {
        let Some(pages) = self.pages.clone() else {
            return;
        };
        if tracks.is_empty() && playlist.track_count > 0 {
            return;
        }
        tokio::task::spawn_blocking(move || pages.keep(stamp, &playlist, &tracks, at))
            .await
            .ok();
    }

    pub(crate) fn peek_genre(&self, id: &str) -> Option<Arc<GenreDetail>> {
        self.genres.peek(id)
    }

    pub(crate) async fn genre(&self, id: &str) -> Result<Arc<GenreDetail>> {
        self.genres.load(id, self.backend.genre(id)).await
    }

    pub(crate) async fn invalidate_genre(&self, id: &str) {
        self.genres.invalidate(id).await;
    }

    pub(crate) fn peek_song(&self, id: &str) -> Option<Arc<SongPage>> {
        self.songs.peek(id)
    }

    /// Drops the cached song page, with the album and artist it was built from, so the next
    /// read asks the provider for all three.
    pub(crate) async fn invalidate_song(&self, id: &str) {
        if let Some(page) = self.songs.peek(id) {
            if let Some(album) = page.track.album_id.as_deref() {
                self.albums.invalidate(album).await;
            }
            if let Some(artist) = page
                .track
                .artist_refs
                .first()
                .and_then(|first| first.id.as_deref())
            {
                self.artist_profiles.invalidate(artist).await;
            }
        }
        self.songs.invalidate(id).await;
    }

    pub(crate) async fn song(&self, id: &str) -> Result<Arc<SongPage>> {
        self.songs
            .load(id, async {
                // The credits are extra, so a provider that never answers for them only costs
                // the page its credits, and the page then credits the track's artists alone.
                let credits = async {
                    tokio::time::timeout(CREDITS_DEADLINE, self.backend.credits(id))
                        .await
                        .unwrap_or_else(|_| Err(anyhow!("timed out")))
                        .unwrap_or_else(|error| {
                            log::warn!("catalog: cannot load the credits of {id}: {error:#}");
                            Vec::new()
                        })
                };
                let (mut track, credits) =
                    tokio::try_join!(self.backend.song_track(id), async { Ok(credits.await) })?;
                let album_id = track.album_id.clone();
                let artist_id = track
                    .artist_refs
                    .first()
                    .and_then(|artist| artist.id.clone());
                // The track's artists first, then the performers, so a sheet of dozens of
                // engineers never asks the provider for dozens of portraits.
                let mut seen = HashSet::new();
                let mut credited = credits.iter().collect::<Vec<_>>();
                credited.sort_by_key(|credit| credit.section());
                let credit_ids = track
                    .artist_refs
                    .iter()
                    .filter_map(|artist| artist.id.clone())
                    .chain(credited.into_iter().filter_map(|credit| credit.id.clone()))
                    .filter(|id| artist_id.as_ref() != Some(id))
                    .filter(|id| seen.insert(id.clone()))
                    .take(PORTRAITS)
                    .collect::<Vec<String>>();
                let primary_artist = artist_id.clone();
                let album = async {
                    match album_id {
                        Some(album_id) => self.album(&album_id).await.ok(),
                        None => None,
                    }
                };
                let artist = async {
                    match artist_id {
                        Some(artist_id) => self.artist_profile(&artist_id).await.ok(),
                        None => None,
                    }
                };
                let portraits = async {
                    match credit_ids.is_empty() {
                        true => HashMap::new(),
                        false => self
                            .backend
                            .artist_images(credit_ids)
                            .await
                            .unwrap_or_default(),
                    }
                };
                let (album, artist, mut portraits) = tokio::join!(album, artist, portraits);
                if let (Some(id), Some(cover)) = (
                    primary_artist,
                    artist
                        .as_ref()
                        .and_then(|artist| artist.cover_large.clone()),
                ) {
                    portraits.insert(id, cover);
                }
                let found = album.as_ref().and_then(|album| {
                    album
                        .tracks
                        .iter()
                        .enumerate()
                        .find(|(_, album_track)| album_track.id == track.id)
                });
                let album_track = found.map(|(_, album_track)| album_track);
                // a track that came without its number takes the album's, else its place there
                if track.track_number == 0
                    && let Some((place, album_track)) = found
                {
                    track.track_number = match album_track.track_number {
                        0 => place as u32 + 1,
                        number => number,
                    };
                    track.disc_number = track.disc_number.max(album_track.disc_number);
                }
                let playcount = match (album_track, track.id.as_deref()) {
                    (Some(album_track), _) => album_track.meta.playcount,
                    (None, Some(track_id)) => match self.backend.track_playcount(track_id).await {
                        Ok(playcount) => playcount,
                        Err(error) => {
                            log::warn!("song: cannot read track play count: {error:#}");
                            None
                        }
                    },
                    (None, None) => None,
                };
                Ok(SongPage {
                    track,
                    credits,
                    album,
                    artist,
                    portraits,
                    playcount,
                })
            })
            .await
    }
}

/// A prerelease snapshot becomes stale at the provider's announced instant.
pub(crate) fn album_release_ended(release_at: Option<i64>) -> bool {
    release_at.is_some_and(|release_at| {
        u64::try_from(release_at).is_ok_and(|deadline| {
            UNIX_EPOCH
                .elapsed()
                .is_ok_and(|now| now.as_secs() >= deadline)
        })
    })
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Mutex, atomic::AtomicBool};
    use std::time::Duration;

    use anyhow::anyhow;
    use async_trait::async_trait;
    use music::{
        Album, AlbumDetail, Artist, ArtistProfile, ArtistRef, GenreDetail, Playlist,
        PlaylistDetail, ReleaseType, Track,
    };

    use super::{CatalogBackend, CatalogCache, CatalogSource};

    struct FakeBackend {
        label: &'static str,
        calls: Mutex<HashMap<String, usize>>,
        fail_optional: AtomicBool,
    }

    impl FakeBackend {
        fn new(label: &'static str) -> Self {
            Self {
                label,
                calls: Mutex::new(HashMap::new()),
                fail_optional: AtomicBool::new(false),
            }
        }

        fn failing_optional(label: &'static str) -> Self {
            Self {
                fail_optional: AtomicBool::new(true),
                ..Self::new(label)
            }
        }

        fn called(&self, method: &str, id: &str) -> usize {
            *self
                .calls
                .lock()
                .unwrap()
                .get(&format!("{method}:{id}"))
                .unwrap_or(&0)
        }

        fn count(&self, method: &str, id: &str) {
            *self
                .calls
                .lock()
                .unwrap()
                .entry(format!("{method}:{id}"))
                .or_default() += 1;
        }

        fn track_value(&self, id: &str) -> Track {
            Track {
                id: Some(id.to_owned()),
                name: format!("{}:{id}", self.label),
                subtitle_len: 0,
                playable: true,
                artists: "Artist".into(),
                artist_refs: Arc::from([ArtistRef {
                    name: "Artist".to_owned(),
                    id: Some("artist".to_owned()),
                    channel: false,
                }]),
                album: "Album".into(),
                album_artist: "".into(),
                album_id: Some("album".into()),
                cover: None,
                duration: Duration::ZERO,
                added_at: None,
                popularity: 0,
                explicit: false,
                track_number: 1,
                disc_number: 1,
                tags: Vec::new(),
                meta: music::Meta::default(),
            }
        }

        fn album_value(&self, id: &str) -> AlbumDetail {
            AlbumDetail {
                album: Album {
                    id: id.to_owned(),
                    name: format!("{}:{id}", self.label),
                    artists: String::new(),
                    artist_refs: Vec::new(),
                    cover: None,
                    cover_large: None,
                    release_type: ReleaseType::Album,
                    year: 0,
                    track_count: 0,
                    release_date: String::new(),
                    label: String::new(),
                    copyrights: Vec::new(),
                    added_at: None,
                },
                tracks: Vec::new(),
                release_at: None,
            }
        }

        fn playlist_value(&self, id: &str) -> PlaylistDetail {
            PlaylistDetail {
                playlist: Playlist {
                    id: id.to_owned(),
                    name: format!("{}:{id}", self.label),
                    owner: String::new(),
                    owner_id: String::new(),
                    owned: false,
                    read_only: false,
                    collaborative: false,
                    blend: false,
                    public: false,
                    cover: None,
                    cover_origin: music::CoverOrigin::Unknown,
                    track_count: 0,
                    modified_at: None,
                },
                tracks: Vec::new(),
                continuation: None,
            }
        }
    }

    #[async_trait]
    impl CatalogBackend for FakeBackend {
        async fn artist(&self, id: &str) -> anyhow::Result<Artist> {
            self.count("artist", id);
            Ok(Artist {
                name: format!("{}:{id}", self.label),
                cover_large: None,
                banner: None,
                biography: None,
                monthly_listeners: None,
                followers: None,
                top_tracks: Vec::new(),
                albums: Vec::new(),
                upcoming_release: None,
            })
        }

        async fn artist_profile(&self, id: &str) -> anyhow::Result<ArtistProfile> {
            self.count("artist_profile", id);
            if self.fail_optional.load(Ordering::Relaxed) {
                return Err(anyhow!("profile failed"));
            }
            Ok(ArtistProfile {
                name: format!("{}:{id}", self.label),
                cover_large: None,
                biography: None,
            })
        }

        async fn artist_images(
            &self,
            _ids: Vec<String>,
        ) -> anyhow::Result<HashMap<String, String>> {
            if self.fail_optional.load(Ordering::Relaxed) {
                Err(anyhow!("images failed"))
            } else {
                Ok(HashMap::new())
            }
        }

        async fn track(&self, id: &str) -> anyhow::Result<Track> {
            self.count("track", id);
            Ok(self.track_value(id))
        }
        async fn track_playcount(&self, _id: &str) -> anyhow::Result<Option<u64>> {
            if self.fail_optional.load(Ordering::Relaxed) {
                Err(anyhow!("playcount failed"))
            } else {
                Ok(None)
            }
        }
        async fn album(&self, id: &str) -> anyhow::Result<AlbumDetail> {
            self.count("album", id);
            if self.fail_optional.load(Ordering::Relaxed) {
                Err(anyhow!("album failed"))
            } else {
                Ok(self.album_value(id))
            }
        }
        async fn playlist(&self, id: &str) -> anyhow::Result<PlaylistDetail> {
            self.count("playlist", id);
            Ok(self.playlist_value(id))
        }
        async fn playlist_continuation(
            &self,
            _continuation: &str,
        ) -> anyhow::Result<(Vec<Track>, Option<String>)> {
            Ok((Vec::new(), None))
        }
        async fn genre(&self, id: &str) -> anyhow::Result<GenreDetail> {
            self.count("genre", id);
            Ok(GenreDetail {
                name: format!("{}:{id}", self.label),
                sections: Vec::new(),
            })
        }
    }

    #[tokio::test]
    async fn hits_and_retries_errors() {
        let cache = CatalogCache::new(2);
        let calls = AtomicUsize::new(0);
        let first = cache
            .load("a", async {
                calls.fetch_add(1, Ordering::Relaxed);
                Ok(7)
            })
            .await
            .unwrap();
        let second = cache
            .load("a", async {
                calls.fetch_add(1, Ordering::Relaxed);
                Ok(8)
            })
            .await
            .unwrap();
        assert!(Arc::ptr_eq(&first, &second));
        assert_eq!(calls.load(Ordering::Relaxed), 1);

        assert!(
            cache
                .load("bad", async { Err(anyhow!("bad")) })
                .await
                .is_err()
        );
        assert_eq!(*cache.load("bad", async { Ok(9) }).await.unwrap(), 9);
    }

    #[tokio::test]
    async fn artist_navigation_reuses_the_first_artist() {
        let api = Arc::new(FakeBackend::new("remote"));
        let catalog = CatalogSource::test(api.clone());
        catalog.artist("a").await.unwrap();
        catalog.artist("b").await.unwrap();
        catalog.artist("a").await.unwrap();
        assert_eq!(api.called("artist", "a"), 1);
        assert_eq!(api.called("artist", "b"), 1);
    }

    #[tokio::test]
    async fn song_reuses_an_album_loaded_by_album_detail() {
        let api = Arc::new(FakeBackend::new("remote"));
        let catalog = CatalogSource::test(api.clone());
        let album = catalog.album("album").await.unwrap();
        let song = catalog.song("song").await.unwrap();
        assert!(Arc::ptr_eq(&album, song.album.as_ref().unwrap()));
        assert_eq!(api.called("album", "album"), 1);
    }

    #[tokio::test]
    async fn song_keeps_its_required_track_when_enrichment_fails() {
        let api = Arc::new(FakeBackend::failing_optional("remote"));
        let catalog = CatalogSource::test(api);
        let song = catalog.song("song").await.unwrap();
        assert_eq!(song.track.id.as_deref(), Some("song"));
        assert!(song.album.is_none());
        assert!(song.artist.is_none());
        assert!(song.portraits.is_empty());
        assert_eq!(song.playcount, None);
    }

    #[tokio::test]
    async fn playlist_invalidation_is_scoped_to_one_id() {
        let api = Arc::new(FakeBackend::new("remote"));
        let catalog = CatalogSource::test(api.clone());
        catalog.playlist("one").await.unwrap();
        catalog.playlist("two").await.unwrap();
        catalog.invalidate_playlist("one").await;
        catalog.playlist("one").await.unwrap();
        catalog.playlist("two").await.unwrap();
        assert_eq!(api.called("playlist", "one"), 2);
        assert_eq!(api.called("playlist", "two"), 1);
    }

    #[tokio::test]
    async fn replacing_a_source_cannot_return_the_old_sessions_values() {
        let old = CatalogSource::test(Arc::new(FakeBackend::new("old")));
        assert_eq!(old.artist("same").await.unwrap().name, "old:same");
        let new = CatalogSource::test(Arc::new(FakeBackend::new("new")));
        assert_eq!(new.artist("same").await.unwrap().name, "new:same");
    }

    #[tokio::test]
    async fn empty_details_are_cache_hits() {
        let api = Arc::new(FakeBackend::new("remote"));
        let catalog = CatalogSource::test(api.clone());
        for _ in 0..2 {
            assert!(catalog.album("empty").await.unwrap().tracks.is_empty());
            assert!(catalog.playlist("empty").await.unwrap().tracks.is_empty());
            assert!(catalog.genre("empty").await.unwrap().sections.is_empty());
        }
        assert_eq!(api.called("album", "empty"), 1);
        assert_eq!(api.called("playlist", "empty"), 1);
        assert_eq!(api.called("genre", "empty"), 1);
    }

    #[tokio::test]
    async fn an_expired_album_reloads_while_an_upcoming_album_stays_cached() {
        let api = Arc::new(FakeBackend::new("remote"));
        let catalog = CatalogSource::test(api.clone());
        for (id, release_at) in [("released", 0), ("upcoming", i64::MAX)] {
            let snapshot = catalog
                .albums
                .load(id, async {
                    Ok(AlbumDetail {
                        release_at: Some(release_at),
                        ..api.album_value(id)
                    })
                })
                .await
                .unwrap();
            let peek = catalog.peek_album(id);
            let opened = catalog.album(id).await.unwrap();
            if id == "released" {
                assert!(peek.is_none());
                assert_eq!(opened.release_at, None);
                assert_eq!(api.called("album", id), 1);
            } else {
                assert!(Arc::ptr_eq(&peek.unwrap(), &snapshot));
                assert!(Arc::ptr_eq(&opened, &snapshot));
                assert_eq!(api.called("album", id), 0);
            }
        }
    }
}
