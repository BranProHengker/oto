pub(crate) mod auth;
mod client;
mod lyrics;
mod playback;
mod wire;

use std::sync::Arc;

use anyhow::{Context as _, Result};
use async_trait::async_trait;

pub use client::SubsonicClient;
pub use lyrics::SubsonicLyrics;

use crate::features::{
    CollectionRadio, Downloads, Keeps, PlainDownloads, Playcounts, PlaylistArrival, PlaylistCovers,
    PlaylistOrder, PlaylistVisibility, Radio, RadioStations, ServerShares, SmartPlaylists,
    Transcodes,
};
use crate::subsonic::playback::Factory;
use crate::{
    Arrival, Catalog, Features, Library, MusicApi as _, MusicProvider, PlaybackFactory,
    ProviderSession, RadioSeed, Shape, SignIn,
};

/// The name the provider and its lyrics source go by. It is saved in settings and in the lyrics
/// cache, so it must not change.
pub(crate) const NAME: &str = "Subsonic";

/// The collections `getSimilarSongs` takes the id of. A playlist is not one, so its radio is
/// blended from the radios of its songs.
const RADIO_SEEDS: &[RadioSeed] = &[RadioSeed::Album, RadioSeed::Artist];

pub struct SubsonicProvider;

impl SubsonicProvider {
    pub fn new() -> Self {
        Self
    }

    /// A smaller copy of a Subsonic cover that still covers `edge` physical pixels, for the
    /// artwork cache. `None` for a url no Subsonic server handed out through this client.
    pub fn thumbnail_at(cover: &str, edge: u32) -> Option<String> {
        client::thumbnail_at(cover, edge)
    }

    async fn connect(
        server: String,
        username: String,
        password: String,
    ) -> Result<ProviderSession> {
        let server = auth::normalize_server(&server)?;
        let signature = auth::sign(&username, &password);
        let client = SubsonicClient::new(
            server.clone(),
            username.clone(),
            password.clone(),
            &signature,
            None,
        )?;
        let profile = client
            .profile()
            .await
            .context("cannot reach the subsonic server")?;
        let covers = client.takes_playlist_covers().await;
        let smart = client.takes_smart_playlists().await;
        let shares = client.takes_shares().await;
        auth::store(&auth::Credentials {
            server,
            username,
            password,
            signature: Some(signature),
            // a fresh sign-in starts on the whole server; a library is chosen afterwards
            library: None,
        })?;
        let api = Arc::new(client.clone());
        Ok(ProviderSession {
            profile,
            features: features(&api, covers, smart, shares),
            api,
            playback: Arc::new(Factory::new(client)),
            shape: Shape::Catalog(Catalog::Fixed),
            authenticated: true,
        })
    }

    async fn restore_stored() -> Result<Option<ProviderSession>> {
        let Some(mut remembered) = auth::load() else {
            return Ok(None);
        };
        if remembered.signature.is_none() {
            remembered.signature = Some(auth::sign(&remembered.username, &remembered.password));
            if let Err(error) = auth::store(&remembered) {
                log::warn!("subsonic: cannot keep the cover signature: {error:#}");
            }
        }
        let signature = remembered.signature.clone().unwrap_or_default();
        let client = SubsonicClient::new(
            remembered.server.clone(),
            remembered.username.clone(),
            remembered.password.clone(),
            &signature,
            remembered.library.as_ref().map(|library| library.id),
        )?;
        match client.profile().await {
            Ok(profile) => {
                let covers = client.takes_playlist_covers().await;
                let smart = client.takes_smart_playlists().await;
                let shares = client.takes_shares().await;
                let api = Arc::new(client.clone());
                Ok(Some(ProviderSession {
                    profile,
                    features: features(&api, covers, smart, shares),
                    api,
                    playback: Arc::new(Factory::new(client)),
                    shape: Shape::Catalog(Catalog::Fixed),
                    authenticated: true,
                }))
            }
            Err(error) if crate::trouble::offline(&format!("{error:#}")) => Err(error),
            Err(error) => {
                log::warn!("subsonic: the stored session is no longer usable: {error:#}");
                Ok(None)
            }
        }
    }
}

/// What a Subsonic account offers. Playlist covers, smart playlists and share links depend on
/// the server, so the sign-in asks it first and passes the answers in.
fn features(client: &Arc<SubsonicClient>, covers: bool, smart: bool, shares: bool) -> Features {
    Features::default()
        .fact(crate::features::ArtistBios)
        .with::<dyn Radio>(client.clone())
        .with::<dyn CollectionRadio>(client.clone())
        .with::<dyn PlaylistOrder>(client.clone())
        .with::<dyn PlaylistVisibility>(client.clone())
        .fact(PlaylistArrival(Arrival::OldestFirst))
        .with::<dyn RadioStations>(client.clone())
        .with_if::<dyn PlaylistCovers>(covers, || client.clone())
        .with_if::<dyn SmartPlaylists>(smart, || client.clone())
        .with_if::<dyn ServerShares>(shares, || client.clone())
        .fact(Playcounts)
        .fact(Transcodes)
        .fact(Keeps)
        .fact(Downloads)
        .fact(PlainDownloads)
}

/// The library the stored account reads, when it is scoped to one. The picker names the
/// choice from this before the server is asked anything.
fn selected_library() -> Option<Library> {
    auth::load().and_then(|remembered| remembered.library)
}

/// Every library the stored server offers the account, for the settings picker.
async fn libraries() -> Result<Vec<Library>> {
    let remembered = auth::load().context("no subsonic account is stored")?;
    let signature = remembered
        .signature
        .clone()
        .unwrap_or_else(|| auth::sign(&remembered.username, &remembered.password));
    let client = SubsonicClient::new(
        remembered.server,
        remembered.username,
        remembered.password,
        &signature,
        None,
    )?;
    client.music_folders().await
}

/// Points the stored account at one library, or back at the whole server with `None`. This
/// only persists the choice: the live session rebuilds itself to apply it, so no request in
/// flight changes scope under the user.
fn select_library(library: Option<Library>) -> Result<()> {
    let mut remembered = auth::load().context("no subsonic account is stored")?;
    remembered.library = library;
    auth::store(&remembered)
}

impl Default for SubsonicProvider {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl MusicProvider for SubsonicProvider {
    fn name(&self) -> &'static str {
        NAME
    }

    fn slug(&self) -> &'static str {
        "subsonic"
    }

    fn has_libraries(&self) -> bool {
        true
    }

    fn library(&self) -> Option<Library> {
        selected_library()
    }

    async fn libraries(&self) -> Result<Vec<Library>> {
        libraries().await
    }

    fn choose_library(&self, library: Option<Library>) -> Result<()> {
        select_library(library)
    }

    fn sign_in_options(&self) -> Vec<SignIn> {
        vec![SignIn::Credentials {
            server: String::new(),
            username: String::new(),
            password: String::new(),
        }]
    }

    fn stored(&self) -> bool {
        auth::load().is_some()
    }

    fn location(&self) -> Option<String> {
        auth::load().map(|credentials| credentials.server)
    }

    /// The configured server's host, since a self-hosted library has no address in common with
    /// anyone else's.
    fn reach(&self) -> Option<String> {
        let server = auth::load()?.server;
        let host = server
            .split_once("://")
            .map_or(server.as_str(), |(_, rest)| rest);
        let host = host.split(['/', ':', '?']).next()?;
        (!host.is_empty()).then(|| host.to_owned())
    }

    fn offline_playback(&self) -> Option<Arc<dyn PlaybackFactory>> {
        let remembered = auth::load()?;
        let signature = remembered
            .signature
            .clone()
            .unwrap_or_else(|| auth::sign(&remembered.username, &remembered.password));
        let client = SubsonicClient::new(
            remembered.server,
            remembered.username,
            remembered.password,
            &signature,
            remembered.library.as_ref().map(|library| library.id),
        )
        .inspect_err(|error| log::warn!("subsonic: cannot build an offline client: {error:#}"))
        .ok()?;
        Some(Arc::new(Factory::new(client)))
    }

    async fn restore(&self) -> Result<Option<ProviderSession>> {
        Self::restore_stored().await
    }

    async fn sign_in(
        &self,
        method: SignIn,
        _prompt: crate::PromptSink,
        _input: crate::InputSource,
    ) -> Result<ProviderSession> {
        let SignIn::Credentials {
            server,
            username,
            password,
        } = method
        else {
            anyhow::bail!("subsonic signs in with a server address, username and password")
        };
        if username.trim().is_empty() {
            anyhow::bail!("the subsonic username is empty");
        }
        if password.is_empty() {
            anyhow::bail!("the subsonic password is empty");
        }
        Self::connect(server, username, password).await
    }

    fn sign_out(&self) {
        auth::forget();
    }
}
