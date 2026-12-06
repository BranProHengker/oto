//! A song's credits as Spotify's desktop credits dialog lists them.

use anyhow::{Context as _, Result};
use bytes::Bytes;
use http::{Method, Request, header};
use librespot_core::{Session, spclient::CLIENT_TOKEN};
use serde::{Deserialize, Deserializer};

use crate::spotify::pace;
use crate::{Credit, CreditSection, escape};

const ENDPOINT: &str = "https://spclient.wg.spotify.com/track-credits-view/v0/experimental";

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct TrackCredits {
    #[serde(deserialize_with = "null_default")]
    role_credits: Vec<RoleCredits>,
    #[serde(deserialize_with = "null_default")]
    source_names: Vec<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct RoleCredits {
    #[serde(deserialize_with = "null_default")]
    role_title: String,
    #[serde(deserialize_with = "null_default")]
    artists: Vec<CreditedArtist>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct CreditedArtist {
    #[serde(deserialize_with = "null_default")]
    name: String,
    #[serde(deserialize_with = "null_default")]
    uri: String,
    #[serde(deserialize_with = "null_default")]
    subroles: Vec<String>,
}

fn null_default<'de, D, T>(deserializer: D) -> std::result::Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de> + Default,
{
    Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
}

/// Fetches and converts Spotify's credits dialog into song page credits, one per role, then sources.
pub(crate) async fn track_credits(session: &Session, track_id: &str) -> Result<Vec<Credit>> {
    let token = session
        .login5()
        .auth_token()
        .await
        .context("cannot obtain Spotify access token")?;
    let client_token = session
        .spclient()
        .client_token()
        .await
        .context("cannot obtain Spotify client token")?;
    let uri = format!("{ENDPOINT}/{}/credits", escape::component(track_id));
    let request = Request::builder()
        .method(Method::GET)
        .uri(uri)
        .header(header::ACCEPT, "application/json")
        .header(
            header::AUTHORIZATION,
            format!("{} {}", token.token_type, token.access_token),
        )
        .header(CLIENT_TOKEN, client_token)
        .body(Bytes::new())
        .context("cannot build Spotify track credits request")?;
    let body = pace::send(session, request)
        .await
        .context("cannot fetch Spotify track credits")?;
    let found: TrackCredits =
        serde_json::from_slice(&body).context("cannot decode Spotify track credits")?;
    Ok(credits(found))
}

/// Spotify's credits dialog as song page credits, one per role, then its sources.
fn credits(found: TrackCredits) -> Vec<Credit> {
    let mut credits = Vec::new();
    for group in found.role_credits {
        let title = group.role_title.to_ascii_lowercase();
        let section = match title.as_str() {
            "writers" => CreditSection::Writing,
            "producers" => CreditSection::Production,
            "performers" => CreditSection::Performance,
            other => CreditSection::of(other),
        };
        for artist in group.artists {
            let name = artist.name.trim();
            if name.is_empty() {
                continue;
            }
            let id = artist
                .uri
                .strip_prefix("spotify:artist:")
                .filter(|id| !id.is_empty())
                .map(str::to_owned);
            let roles = match artist.subroles.is_empty() {
                true => vec![String::new()],
                false => artist.subroles,
            };
            credits.extend(roles.into_iter().map(|role| Credit {
                name: name.to_owned(),
                role: Credit::role_name(&role),
                id: id.clone(),
                section: Some(section),
            }));
        }
    }
    credits.extend(
        found
            .source_names
            .into_iter()
            .filter(|name| !name.trim().is_empty())
            .map(|name| Credit {
                name,
                section: Some(CreditSection::Source),
                ..Credit::default()
            }),
    );
    credits
}
