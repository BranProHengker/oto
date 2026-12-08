mod client;
mod id3;
mod index;
mod lyrics;
mod m3u;
mod playback;
mod scan;
mod store;
mod tags;
mod wire;

pub use lyrics::LocalLyrics;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context as _, Result, anyhow};
use async_trait::async_trait;
use storage::{Cache, Database};

use crate::features::{
    FileDeletion, PlaylistArrival, PlaylistCovers, PlaylistFiles, PlaylistOrder, TagEditing,
};
use crate::{
    Arrival, Catalog, Features, InputSource, MusicProvider, PlaybackFactory, PromptSink,
    ProviderSession, Shape, SignIn, Track, UserProfile,
};

pub struct LocalProvider {
    cache_dir: PathBuf,
    database: Database,
    index: index::Index,
}

impl LocalProvider {
    pub fn new(cache_dir: PathBuf, database: Database, cache: Cache) -> Self {
        Self {
            cache_dir,
            database,
            index: index::Index::new(cache),
        }
    }

    async fn scan_paths(&self, paths: Vec<PathBuf>) -> Result<ProviderSession> {
        let scanned = match paths.is_empty() {
            true => scan::Scanned::default(),
            false => {
                let cache_dir = self.cache_dir.clone();
                let index = self.index.clone();
                tokio::task::spawn_blocking(move || scan::scan(&paths, &cache_dir, &index))
                    .await
                    .context("local scan task panicked")?
            }
        };

        let client = Arc::new(client::LocalClient::new(
            scanned,
            self.database.clone(),
            self.index.clone(),
        ));
        let playback: Arc<dyn PlaybackFactory> = Arc::new(playback::Factory);

        Ok(ProviderSession {
            profile: UserProfile {
                id: "local".to_owned(),
                display_name: "Local Files".to_owned(),
                avatar: None,
            },
            playback,
            shape: Shape::Catalog(Catalog::Fixed),
            authenticated: false,
            // Files on disk: favorites are kept here, but nothing suggests a station and
            // nothing counts a play. A song's date is its file's, which says nothing about when
            // it went into a playlist, but a playlist only ever grows at its end.
            features: Features::default()
                .with::<dyn PlaylistCovers>(client.clone())
                .with::<dyn PlaylistOrder>(client.clone())
                .with::<dyn TagEditing>(client.clone())
                .with::<dyn FileDeletion>(client.clone())
                .with::<dyn PlaylistFiles>(client.clone())
                .fact(PlaylistArrival(Arrival::OldestFirst)),
            api: client,
        })
    }
}

#[async_trait]
impl MusicProvider for LocalProvider {
    fn name(&self) -> &'static str {
        "Local Files"
    }

    fn slug(&self) -> &'static str {
        "local"
    }

    fn forget_scan(&self) {
        self.index.distrust();
    }

    fn playback_factory(&self) -> Option<Arc<dyn PlaybackFactory>> {
        Some(Arc::new(playback::Factory))
    }

    fn track_from_path(&self, path: &Path) -> Option<Track> {
        let tagged = wire::track_from_file(path, None, None, &self.cache_dir)?;
        if !tagged.track.playable {
            return None;
        }
        let mut track = tagged.track;
        if track.cover.is_none() {
            track.cover = path.parent().and_then(wire::folder_cover).map(Into::into);
        }
        Some(track)
    }

    fn files_from_folder(&self, path: &Path) -> Option<Vec<PathBuf>> {
        if !path.is_dir() {
            return None;
        }
        let listing = match std::fs::read_dir(path) {
            Ok(listing) => listing,
            Err(error) => {
                log::warn!("local: cannot read folder {}: {error}", path.display());
                return None;
            }
        };
        let mut files: Vec<PathBuf> = listing
            .flatten()
            .filter_map(|entry| {
                let path = entry.path();
                match scan::is_folder(&entry, &path) {
                    true => None,
                    false if scan::is_audio_file(&path) => Some(path),
                    false => None,
                }
            })
            .collect();
        files.sort();
        Some(files)
    }

    fn files_from_playlist(&self, path: &Path) -> Option<Vec<PathBuf>> {
        let extension = path.extension()?.to_str()?;
        if !extension.eq_ignore_ascii_case("m3u") && !extension.eq_ignore_ascii_case("m3u8") {
            return None;
        }
        let bytes = std::fs::read(path).ok()?;
        let beside = path.parent().unwrap_or_else(|| Path::new(""));
        Some(m3u::read(&bytes, beside))
    }

    fn listening_to(&self) -> &'static str {
        "Local Music"
    }

    fn sign_in_options(&self) -> Vec<SignIn> {
        Vec::new()
    }

    fn stored(&self) -> bool {
        false
    }

    async fn restore(&self) -> Result<Option<ProviderSession>> {
        Ok(None)
    }

    async fn sign_in(
        &self,
        method: SignIn,
        _prompt: PromptSink,
        _input: InputSource,
    ) -> Result<ProviderSession> {
        let SignIn::Path(paths) = method else {
            return Err(anyhow!(
                "local files can only be configured with a folder path"
            ));
        };
        self.scan_paths(paths).await
    }

    fn sign_out(&self) {}
}
