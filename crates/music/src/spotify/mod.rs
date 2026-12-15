pub mod auth;

mod ai;
mod albums;
mod artists;
mod client;
mod collection;
mod collection2;
mod connect;
mod credits;
mod links;
mod lyrics;
mod offline;
mod pace;
mod pathfinder;
mod pb;
mod playback;
mod playlists;
mod profiles;
mod radio;
mod search;
mod sink;
mod streams;
mod wire;

use std::sync::Arc;

use anyhow::Result;
use async_trait::async_trait;

use crate::features::{
    AiMarks, CollectionRadio, DownloadGap, Downloads, IsrcLookup, Keeps, NewReleases, Pins,
    Playcounts, PlaylistCovers, PlaylistOrder, PlaylistVisibility, PublicService, Qualities, Radio,
    ServiceIds,
};
use crate::spotify::playback::Factory;
use crate::{
    Features, MusicApi as _, MusicProvider, PlaybackFactory, ProviderSession, Shape, SignInFailure,
    SignInProblem,
};

pub use auth::AuthConfig;
pub use client::LibrespotClient;
pub use lyrics::SpotifyLyrics;

pub struct SpotifyProvider {
    config: AuthConfig,
}

impl SpotifyProvider {
    /// A smaller copy of a Spotify cover, portrait or playlist picture that still covers `edge`
    /// physical pixels, for the artwork cache. `None` for a url Spotify's image server did not
    /// hand out.
    pub fn thumbnail_at(cover: &str, edge: u32) -> Option<String> {
        wire::thumbnail_at(cover, edge)
    }

    pub fn new(config: AuthConfig) -> Self {
        Self { config }
    }

    pub fn from_env() -> Self {
        Self::new(AuthConfig::from_env())
    }

    fn drop_free(&self, error: anyhow::Error) -> anyhow::Error {
        if matches!(
            error.downcast_ref::<SignInFailure>(),
            Some(SignInFailure(SignInProblem::Premium))
        ) {
            auth::forget(&self.config);
        }
        error
    }

    async fn session(&self, client: LibrespotClient) -> Result<ProviderSession> {
        let client = Arc::new(client);
        let profile = client.profile().await?;
        let marks = Arc::new(ai::Marks::new(client.session().clone()));
        let playback = Arc::new(Factory::new(client.session().clone()));
        let features = Features::default()
            .fact(crate::features::ArtistBios)
            .with::<dyn Radio>(client.clone())
            .with::<dyn CollectionRadio>(client.clone())
            .with::<dyn NewReleases>(client.clone())
            .with::<dyn Pins>(client.clone())
            .with::<dyn PlaylistCovers>(client.clone())
            .with::<dyn PlaylistOrder>(client.clone())
            .with::<dyn PlaylistVisibility>(client.clone())
            .with::<dyn IsrcLookup>(client.clone())
            .with::<dyn AiMarks>(marks)
            .fact(crate::features::AccountPages::Profiles)
            .fact(Playcounts)
            .fact(Keeps)
            .fact(Downloads)
            .fact(DownloadGap(playback::DOWNLOAD_GAP))
            .fact(Qualities(playback::QUALITIES))
            .fact(PublicService {
                domain: "spotify.com",
                ids: ServiceIds::Spotify,
            });
        Ok(ProviderSession {
            profile,
            api: client,
            playback,
            shape: Shape::Saved,
            authenticated: true,
            features,
        })
    }
}

#[async_trait]
impl MusicProvider for SpotifyProvider {
    fn name(&self) -> &'static str {
        "Spotify"
    }

    fn slug(&self) -> &'static str {
        "spotify"
    }

    fn reach(&self) -> Option<String> {
        Some("apresolve.spotify.com".to_owned())
    }

    fn public_art(&self) -> bool {
        true
    }

    fn soloist(&self) -> bool {
        crate::soloist::supported()
    }

    fn link(&self, link: &str) -> Option<crate::link::Linked> {
        links::read(link)
    }

    fn sign_in_options(&self) -> Vec<crate::SignIn> {
        vec![crate::SignIn::Default]
    }

    fn abandon(&self) {
        auth::release(&self.config);
    }

    fn stored(&self) -> bool {
        self.config.file().exists()
    }

    /// A session that never connects, which plays downloads and nothing else. It is built on
    /// the caller's tokio runtime.
    fn offline_playback(&self) -> Option<Arc<dyn PlaybackFactory>> {
        if !self.stored() {
            return None;
        }
        let session = auth::session(&self.config)
            .inspect_err(|error| log::warn!("spotify: cannot open an offline session: {error:#}"))
            .ok()?;
        Some(Arc::new(Factory::offline(session)))
    }

    async fn restore(&self) -> Result<Option<ProviderSession>> {
        let Some(session) = auth::restore(&self.config)
            .await
            .map_err(|error| self.drop_free(error))?
        else {
            return Ok(None);
        };
        self.session(LibrespotClient::new(session)).await.map(Some)
    }

    async fn sign_in(
        &self,
        _method: crate::SignIn,
        prompt: crate::PromptSink,
        _input: crate::InputSource,
    ) -> Result<ProviderSession> {
        let session = auth::login(&self.config, prompt)
            .await
            .map_err(|error| self.drop_free(error))?;
        self.session(LibrespotClient::new(session)).await
    }

    /// Forgets the account and the Soloist pairing with it, since that pairing is this
    /// account's sign-in too.
    fn sign_out(&self) {
        auth::forget(&self.config);
        if let Err(error) = crate::soloist::forget() {
            log::warn!("spotify: cannot remove the soloist setup: {error:#}");
        }
    }
}
