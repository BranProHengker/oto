use std::collections::HashMap;
use std::time::Duration;

use anyhow::{Context as _, Result};
use librespot_core::Session;
use librespot_protocol::entity_extension_data::EntityExtensionData;
use librespot_protocol::extended_metadata::{BatchedEntityRequest, EntityRequest, ExtensionQuery};
use librespot_protocol::extension_kind::ExtensionKind;
use librespot_protocol::metadata::image::Size as ImageSize;
use librespot_protocol::metadata::{
    Album as AlbumMessage, Artist as ArtistMessage, Track as TrackMessage,
};
use protobuf::{EnumOrUnknown, Message as _};

use crate::spotify::pace::paced;
use crate::spotify::{collection2, wire};
use crate::{ArtistRef, Meta, Track, TrackMeta};

const TRACK_PREFIX: &str = "spotify:track:";
const UNKNOWN: &str = "Unknown";
const BATCH: usize = 500;

pub async fn saved_tracks(session: &Session) -> Result<Vec<Track>> {
    let items = collection2::saved_items(session, collection2::COLLECTION, TRACK_PREFIX).await?;
    if items.is_empty() {
        return Ok(Vec::new());
    }

    let uris: Vec<_> = items.iter().map(|item| item.uri.clone()).collect();
    let mut known = metadata(session, &uris).await?;
    Ok(items
        .into_iter()
        .filter_map(|item| {
            let mut track = known.remove(&item.uri)?;
            track.added_at = item.added_at;
            Some(track)
        })
        .collect())
}

pub async fn track(session: &Session, track_id: &str) -> Result<Track> {
    let uri = format!("{TRACK_PREFIX}{track_id}");
    metadata(session, std::slice::from_ref(&uri))
        .await?
        .remove(&uri)
        .context("track metadata is missing")
}

pub(crate) async fn metadata(session: &Session, uris: &[String]) -> Result<HashMap<String, Track>> {
    let entities = extended(session, uris, ExtensionKind::TRACK_V4)
        .await
        .context("cannot read track metadata")?;

    let mut tracks = HashMap::new();
    for entity in entities {
        let Ok(message) = TrackMessage::parse_from_bytes(&entity.extension_data.value) else {
            continue;
        };
        let track = track_from(&entity.entity_uri, &message);
        tracks.insert(entity.entity_uri, track);
    }
    Ok(tracks)
}

pub(crate) async fn ai_reputations(
    session: &Session,
    uris: &[String],
) -> Result<HashMap<String, bool>> {
    let mut marks = HashMap::new();
    batched(
        session,
        uris,
        ExtensionKind::ON_PLATFORM_REPUTATION_TRAIT,
        BATCH,
        |batch| {
            for entity in batch {
                let marked = has_ai_persona(&entity.extension_data.value).unwrap_or(false);
                marks.insert(entity.entity_uri, marked);
            }
            Ok(())
        },
    )
    .await?;
    Ok(marks)
}

fn has_ai_persona(bytes: &[u8]) -> Result<bool> {
    let mut reputation = crate::spotify::pb::Reader::new(bytes);
    while let Some((tag, value)) = reputation.field()? {
        if tag == 9
            && let crate::spotify::pb::Value::Bytes(verification) = value
        {
            let mut inner = crate::spotify::pb::Reader::new(verification);
            while let Some((field, _)) = inner.field()? {
                if field == 3 {
                    return Ok(true);
                }
            }
        }
    }
    Ok(false)
}

pub(crate) async fn extended(
    session: &Session,
    uris: &[String],
    kind: ExtensionKind,
) -> Result<Vec<EntityExtensionData>> {
    let mut entities = Vec::with_capacity(uris.len());
    batched(session, uris, kind, BATCH, |batch| {
        entities.extend(batch);
        Ok(())
    })
    .await?;

    Ok(entities)
}

/// Reads extended metadata a batch at a time and hands each batch to `take` before asking
/// for the next one. A caller that turns the entities into its own models here never holds
/// more than one batch of protobufs, which is what keeps a thousand-release discography from
/// costing hundreds of megabytes.
pub(crate) async fn batched(
    session: &Session,
    uris: &[String],
    kind: ExtensionKind,
    batch: usize,
    mut take: impl FnMut(Vec<EntityExtensionData>) -> Result<()>,
) -> Result<()> {
    for uris in uris.chunks(batch.max(1)) {
        let request = BatchedEntityRequest {
            entity_request: uris
                .iter()
                .map(|uri| EntityRequest {
                    entity_uri: uri.clone(),
                    query: vec![ExtensionQuery {
                        extension_kind: EnumOrUnknown::new(kind),
                        ..Default::default()
                    }],
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        };
        let response = paced(|| session.spclient().get_extended_metadata(request.clone())).await?;
        take(
            response
                .extended_metadata
                .into_iter()
                .flat_map(|array| array.extension_data)
                .collect(),
        )?;
    }

    Ok(())
}

fn track_from(uri: &str, track: &TrackMessage) -> Track {
    let (artists, artist_refs) = artists_from(&track.artist);

    Track {
        id: uri.strip_prefix(TRACK_PREFIX).map(str::to_owned),
        playable: !track.file.is_empty() || !track.alternative.is_empty(),
        name: non_empty(track.name.as_deref())
            .unwrap_or(UNKNOWN)
            .to_owned(),
        subtitle_len: 0,
        artists: artists.into(),
        artist_refs: artist_refs.into(),
        album: track
            .album
            .as_ref()
            .and_then(|album| non_empty(album.name.as_deref()))
            .unwrap_or_default()
            .into(),
        album_artist: track
            .album
            .iter()
            .flat_map(|album| &album.artist)
            .filter_map(|artist| non_empty(artist.name.as_deref()))
            .collect::<Vec<_>>()
            .join(", ")
            .into(),
        album_id: track
            .album
            .as_ref()
            .and_then(|album| base62(album.gid()))
            .map(Into::into),
        cover: track.album.as_ref().and_then(cover_url).map(Into::into),
        duration: Duration::from_millis(track.duration.unwrap_or_default().max(0) as u64),
        added_at: None,
        popularity: track.popularity.unwrap_or_default().clamp(0, 100) as u32,
        explicit: track.explicit.unwrap_or_default(),
        track_number: track.number.unwrap_or_default().max(0) as u32,
        disc_number: track.disc_number.unwrap_or_default().max(0) as u32,
        tags: track.tags.clone(),
        meta: Meta::from(TrackMeta {
            isrc: track
                .external_id
                .iter()
                .filter(|external| {
                    external
                        .type_
                        .as_deref()
                        .is_some_and(|kind| kind.eq_ignore_ascii_case("isrc"))
                })
                .find_map(|external| non_empty(external.id.as_deref()).map(str::to_owned)),
            languages: track.language_of_performance.clone(),
            ..TrackMeta::default()
        }),
    }
}

pub(crate) fn artists_from(artists: &[ArtistMessage]) -> (String, Vec<ArtistRef>) {
    let refs: Vec<_> = artists
        .iter()
        .filter_map(|artist| {
            let name = non_empty(artist.name.as_deref())?.to_owned();
            Some(ArtistRef {
                name,
                id: base62(artist.gid()),
                channel: false,
            })
        })
        .collect();
    let names = match refs.is_empty() {
        true => UNKNOWN.to_owned(),
        false => refs
            .iter()
            .map(|artist| artist.name.as_str())
            .collect::<Vec<_>>()
            .join(", "),
    };
    (names, refs)
}

pub(crate) fn base62(gid: &[u8]) -> Option<String> {
    librespot_core::SpotifyId::from_raw(gid)
        .ok()
        .map(|id| id.to_base62())
}

fn non_empty(value: Option<&str>) -> Option<&str> {
    value.filter(|value| !value.is_empty())
}

fn cover_url(album: &AlbumMessage) -> Option<String> {
    let smallest = album
        .cover_group
        .as_ref()?
        .image
        .iter()
        .filter(|image| image.has_file_id())
        .min_by_key(|image| match image.size() {
            ImageSize::SMALL => 0,
            ImageSize::DEFAULT => 1,
            ImageSize::LARGE => 2,
            ImageSize::XLARGE => 3,
        })?;

    wire::image_url(smallest.file_id())
}
