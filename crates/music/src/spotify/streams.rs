//! Reports what Oto's engine streamed, the way Spotify's own players do, so a play counts for
//! the account and shows up among its recently played. Soloist reports its own streams.

use std::io::Write as _;
use std::sync::LazyLock;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context as _, Result};
use flate2::{Compression, write::GzEncoder};
use http::{HeaderMap, HeaderValue, Method, header};
use librespot_core::Session;
use protobuf::CodedOutputStream;

use crate::soloist;
use crate::spotify::connect::collection_uri;
use crate::{Cause, Stream};

const PUBLISH: &str = "/gabo-receiver-service/v3/events/";
const TRACK_PREFIX: &str = "spotify:track:";

/// The core build and player stack Spotify's desktop client 1.2.95 reports. The sender ignores a
/// stream without a plausible core version or a stack it knows, so those values are stamped here.
const CORE_VERSION: i64 = 6_005_200_000_001_894;
const PLAYBACK_STACK: &str = "boombox";

/// This run's sequence. The sender drops an event whose sequence id and number it already has,
/// so every run counts from 1 under a random id of its own.
static SEQUENCE: LazyLock<(Vec<u8>, AtomicI64)> = LazyLock::new(|| {
    let id = std::iter::repeat_with(|| fastrand::u8(..))
        .take(20)
        .collect();
    (id, AtomicI64::new(1))
});

/// Sends one finished stream as a `RawCoreStream`. A stream that played nothing is dropped, and so
/// is one Soloist played, since Soloist reports its own streams.
pub(crate) async fn report(session: &Session, stream: Stream) -> Result<()> {
    if stream.played < Duration::from_millis(1) || soloist::ready() {
        return Ok(());
    }
    let content_uri = format!("{TRACK_PREFIX}{}", stream.track_id);
    let reason_start = reason(stream.began, true);
    let reason_end = reason(stream.stopped, false);
    let ms_played = i32::try_from(stream.played.as_millis()).unwrap_or(i32::MAX);
    // A track played outside any collection is its own context, as Connect publishes it.
    let play_context = stream.context.as_ref().map_or_else(
        || content_uri.clone(),
        |context| collection_uri(context, &session.username()),
    );
    let stream_id: Vec<u8> = std::iter::repeat_with(|| fastrand::u8(..))
        .take(16)
        .collect();

    let message_bytes = encode_message(|out| {
        out.write_string(10, reason_start)?;
        out.write_string(12, reason_end)?;
        out.write_int64(13, millis(stream.started))?;
        out.write_int32(14, ms_played)?;
        out.write_bool(21, stream.shuffle)?;
        out.write_string(23, &play_context)?;
        out.write_string(24, &content_uri)?;
        out.write_int64(37, CORE_VERSION)?;
        out.write_string(45, PLAYBACK_STACK)?;
        out.write_bytes(53, &stream_id)?;
        out.write_int64(56, millis(stream.ended))?;
        Ok(())
    })?;

    let client_bytes = encode_message(|out| {
        let client_id = hex(&session.client_id());
        out.write_bytes(1, &client_id)?;
        Ok(())
    })?;

    let frag_message = encode_message(|out| {
        out.write_string(1, "message")?;
        out.write_bytes(2, &message_bytes)?;
        Ok(())
    })?;
    let frag_client = encode_message(|out| {
        out.write_string(1, "context_client_id")?;
        out.write_bytes(2, &client_bytes)?;
        Ok(())
    })?;

    let (sequence, next) = &*SEQUENCE;
    let envelope = encode_message(|out| {
        out.write_string(2, "RawCoreStream")?;
        out.write_bytes(3, &frag_message)?;
        out.write_bytes(3, &frag_client)?;
        out.write_bytes(4, sequence)?;
        out.write_int64(5, next.fetch_add(1, Ordering::Relaxed))?;
        Ok(())
    })?;

    let payload = encode_message(|out| {
        out.write_bytes(1, &envelope)?;
        Ok(())
    })?;

    let mut gzip = GzEncoder::new(Vec::new(), Compression::fast());
    gzip.write_all(&payload)?;
    let body = gzip.finish()?;
    let headers = HeaderMap::from_iter([
        (
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/x-protobuf"),
        ),
        (header::CONTENT_ENCODING, HeaderValue::from_static("gzip")),
    ]);
    session
        .spclient()
        .request(&Method::POST, PUBLISH, Some(headers), Some(&body))
        .await
        .context("cannot send events to Spotify")?;
    log::debug!(
        "spotify: reported {ms_played} ms of {content_uri} ({reason_start} to {reason_end})"
    );
    Ok(())
}

fn encode_message(
    write: impl FnOnce(&mut CodedOutputStream<'_>) -> protobuf::Result<()>,
) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    {
        let mut out = CodedOutputStream::vec(&mut bytes);
        write(&mut out).context("cannot encode protobuf message")?;
        out.flush().context("cannot flush protobuf message")?;
    }
    Ok(bytes)
}

/// How Spotify names the way a stream began or ended.
fn reason(cause: Cause, start: bool) -> &'static str {
    match (cause, start) {
        (Cause::Finished, _) => "trackdone",
        (Cause::Skipped, _) => "fwdbtn",
        (Cause::Listener, true) => "playbtn",
        (Cause::Listener, false) => "endplay",
    }
}

fn millis(time: SystemTime) -> i64 {
    time.duration_since(UNIX_EPOCH).map_or(0, |since| {
        i64::try_from(since.as_millis()).unwrap_or(i64::MAX)
    })
}

/// The raw bytes of a hex string such as the client id.
fn hex(text: &str) -> Vec<u8> {
    text.as_bytes()
        .chunks(2)
        .filter_map(|pair| u8::from_str_radix(std::str::from_utf8(pair).ok()?, 16).ok())
        .collect()
}
