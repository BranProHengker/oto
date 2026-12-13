use std::fmt::Write as _;

use librespot_protocol::metadata::Image;
use librespot_protocol::metadata::image::Size as ImageSize;
use librespot_protocol::playlist4_external::{ListAttributes, SelectedListContent as RootList};

use crate::models;

pub const UNKNOWN: &str = "Unknown";
const IMAGE_CDN: &str = "https://i.scdn.co/image/";
const ALBUM_COVER: &str = "ab67616d0000";
const ARTIST_PORTRAIT: &str = "ab6761610000";
/// What an editorial playlist picture's id starts with, such as Today's Top Hits.
const EDITORIAL: &str = "ab67706f0000";
const MOSAIC: &str = "https://mosaic.scdn.co/";
/// The size codes that follow `ALBUM_COVER` in an album cover id.
const LARGE: &str = "b273";
const MEDIUM: &str = "1e02";
const ORIGINAL: &str = "82c1";
/// The sides in pixels each kind of picture is served at, and the code that names each. The
/// original upload has no known side, so it is never swapped for a smaller copy.
const ALBUM_SIZES: [(u32, &str); 3] = [(64, "4851"), (300, MEDIUM), (640, LARGE)];
const PORTRAIT_SIZES: [(u32, &str); 3] = [(160, "f178"), (320, "5174"), (640, "e5eb")];
const EDITORIAL_SIZES: [(u32, &str); 4] =
    [(64, "0001"), (300, "0002"), (640, "0003"), (1280, "0004")];
const MOSAIC_SIZES: [(u32, &str); 3] = [(64, "64"), (300, "300"), (640, "640")];
const BLEND: &str = "blend";
const BY_SIZE: [&str; 4] = ["xlarge", "large", "default", "small"];

pub fn image_url(file_id: &[u8]) -> Option<String> {
    if file_id.is_empty() {
        return None;
    }

    let hex = file_id.iter().fold(String::new(), |mut hex, byte| {
        let _ = write!(hex, "{byte:02x}");
        hex
    });
    Some(format!("{IMAGE_CDN}{hex}"))
}

/// An album cover from `image_url` at another size. Album cover ids are `ab67616d0000`, a
/// two-byte size code and a hash shared by every size, and `82c1` asks the CDN for the original
/// upload, up to 2000 pixels where the listed sizes stop at 640.
pub fn cover_at(url: &str, size: models::CoverSize) -> Option<String> {
    let id = url.strip_prefix(IMAGE_CDN)?;
    let (album, rest) = id.split_at_checked(ALBUM_COVER.len())?;
    if album != ALBUM_COVER || rest.len() != 28 {
        return None;
    }
    let code = match size {
        models::CoverSize::Large => LARGE,
        models::CoverSize::Full => ORIGINAL,
    };
    Some(format!(
        "{IMAGE_CDN}{ALBUM_COVER}{code}{}",
        &rest[code.len()..]
    ))
}

/// The smallest copy Spotify's image server holds of an album cover, artist portrait, editorial
/// playlist picture or playlist mosaic that still covers `edge` pixels. `None` for any other url,
/// or when the url already names the smallest copy that does.
pub(super) fn thumbnail_at(url: &str, edge: u32) -> Option<String> {
    if let Some(grid) = url.strip_prefix(MOSAIC) {
        let (current, ids) = grid.split_once('/')?;
        if ids.len() != 160 || !ids.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return None;
        }
        let smaller = smaller(&MOSAIC_SIZES, current, edge)?;
        return Some(format!("{MOSAIC}{smaller}/{ids}"));
    }
    [
        (ALBUM_COVER, &ALBUM_SIZES[..]),
        (ARTIST_PORTRAIT, &PORTRAIT_SIZES[..]),
        (EDITORIAL, &EDITORIAL_SIZES[..]),
    ]
    .into_iter()
    .find_map(|(kind, sizes)| {
        let (current, hash) = sized_image_id(url, kind)?;
        let smaller = smaller(sizes, current, edge)?;
        Some(format!("{IMAGE_CDN}{kind}{smaller}{hash}"))
    })
}

/// Splits a sized Spotify CDN image URL into its 4-hex-char size code and 24-hex-char hash.
fn sized_image_id<'a>(url: &'a str, prefix: &str) -> Option<(&'a str, &'a str)> {
    let rest = url.strip_prefix(IMAGE_CDN)?.strip_prefix(prefix)?;
    if rest.len() != 28 {
        return None;
    }
    Some(rest.split_at(4))
}

/// The code of the smallest of `sizes` that covers `edge` and is smaller than the one `current`
/// names, when `current` is one of them.
fn smaller<'a>(sizes: &[(u32, &'a str)], current: &str, edge: u32) -> Option<&'a str> {
    let (pixels, _) = sizes.iter().find(|(_, code)| *code == current)?;
    sizes
        .iter()
        .find(|(side, _)| *side >= edge && side < pixels)
        .map(|(_, code)| *code)
}

/// An image's width in pixels, taken from its size class when the metadata leaves the width
/// out.
pub fn image_width(image: &Image) -> i32 {
    if image.width() > 0 {
        return image.width();
    }

    match image.size() {
        ImageSize::SMALL => 64,
        ImageSize::DEFAULT => 300,
        ImageSize::LARGE => 640,
        ImageSize::XLARGE => 1_000,
    }
}

pub fn blend(attributes: &ListAttributes) -> bool {
    if attributes.format().to_ascii_lowercase().contains(BLEND) {
        return true;
    }

    attributes
        .format_attributes
        .iter()
        .any(|attribute| attribute.key().to_ascii_lowercase().starts_with(BLEND))
}

pub fn fetchable(url: &str) -> bool {
    url.starts_with("http://") || url.starts_with("https://")
}

fn playlist_cover(attributes: &ListAttributes) -> Option<String> {
    for target in BY_SIZE {
        if let Some(size) = attributes
            .picture_size
            .iter()
            .find(|size| size.target_name() == target)
            .filter(|size| fetchable(size.url()))
        {
            return Some(size.url().to_owned());
        }
    }

    attributes
        .picture_size
        .first()
        .map(|size| size.url())
        .filter(|url| fetchable(url))
        .map(str::to_owned)
        .or_else(|| image_url(attributes.picture()))
}

pub fn playlist_from(id: &str, content: &RootList, username: &str) -> models::Playlist {
    let owner = match content.owner_username() {
        "" => UNKNOWN,
        owner => owner,
    };
    let name = match content.attributes.name() {
        "" => UNKNOWN,
        name => name,
    };

    models::Playlist {
        id: id.to_owned(),
        name: name.to_owned(),
        owner: owner.to_owned(),
        owner_id: content.owner_username().to_owned(),
        owned: owner == username,
        collaborative: content.attributes.collaborative()
            || content
                .capabilities
                .as_ref()
                .is_some_and(|permissions| permissions.can_edit_items()),
        blend: blend(&content.attributes),
        public: false,
        cover: playlist_cover(&content.attributes),
        cover_origin: crate::CoverOrigin::Unknown,
        track_count: content.length().max(0) as u32,
        modified_at: seconds(content.timestamp()),
        read_only: false,
    }
}

pub fn playlists_from(rootlist: &RootList) -> Vec<models::Playlist> {
    let contents = &rootlist.contents;
    let meta = &contents.meta_items;

    contents
        .items
        .iter()
        .enumerate()
        .filter_map(|(index, item)| {
            let id = item.uri().strip_prefix("spotify:playlist:")?;
            let meta = meta.get(index);

            let name = meta
                .map(|meta| meta.attributes.name())
                .filter(|name| !name.is_empty())
                .unwrap_or(UNKNOWN);
            let owner = meta
                .map(|meta| meta.owner_username())
                .filter(|owner| !owner.is_empty())
                .unwrap_or(UNKNOWN);

            Some(models::Playlist {
                id: id.to_owned(),
                name: name.to_owned(),
                owner: owner.to_owned(),
                owner_id: meta
                    .map(|meta| meta.owner_username())
                    .unwrap_or_default()
                    .to_owned(),
                owned: false,
                collaborative: meta.is_some_and(|meta| {
                    meta.attributes.collaborative()
                        || meta
                            .capabilities
                            .as_ref()
                            .is_some_and(|permissions| permissions.can_edit_items())
                }),
                blend: meta.is_some_and(|meta| blend(&meta.attributes)),
                public: item.attributes.public(),
                cover: meta.and_then(|meta| playlist_cover(&meta.attributes)),
                cover_origin: crate::CoverOrigin::Unknown,
                track_count: meta.map(|meta| meta.length()).unwrap_or_default().max(0) as u32,
                modified_at: None,
                read_only: false,
            })
        })
        .collect()
}

/// A copyright line as a release page prints it, led by ℗ for the sound recording or © for
/// the work. Spotify keeps the symbol out of the text and names the kind beside it, so a
/// line that already carries a symbol is left as it is.
pub fn copyright(recording: bool, text: &str) -> String {
    match text.starts_with(['©', '℗']) {
        true => text.to_owned(),
        false => match recording {
            true => format!("℗ {text}"),
            false => format!("© {text}"),
        },
    }
}

pub fn seconds(millis: i64) -> Option<i64> {
    (millis > 0).then_some(millis / 1_000)
}
