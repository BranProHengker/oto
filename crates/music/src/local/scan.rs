use std::collections::{HashMap, HashSet};
use std::fs::Metadata;
use std::path::{Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};

use crate::progress;
use crate::{Album, ReleaseType, SavedArtist, Track};

use super::index::{Changes, Index, Remembered};
use super::wire::{self, Tagged};

const SEPARATORS: [char; 8] = ['-', '–', '—', '.', '_', '·', ':', ' '];

/// How many threads read tags at once. Past this a spinning disk seeks more than it reads.
const MAX_READERS: usize = 8;
/// How often a scan that changed nothing still looks for covers gone out of use. A song opened
/// from outside the library leaves its cover behind without any scan changing.
const IDLE_SWEEP: Duration = Duration::from_secs(24 * 60 * 60);

const AUDIO_EXTENSIONS: &[&str] = &[
    "mp3", "flac", "m4a", "mp4", "aac", "ogg", "oga", "opus", "wav", "aiff", "aif", "aifc", "wv",
    "ape", "webm", "mka",
];

#[derive(Default)]
pub struct Scanned {
    pub tracks: Vec<Track>,
    pub albums: Vec<Album>,
    pub artists: Vec<SavedArtist>,
    pub portraits: HashMap<String, String>,
    pub banners: HashMap<String, String>,
}

/// One file the walk turned up. A file in a folder whose time has not moved is taken on trust:
/// its time and size come from the index and it is never stat'd, let alone opened.
pub(super) struct Found {
    pub path: PathBuf,
    pub mtime: i64,
    pub size: u64,
    /// Whether the index already holds the tags for exactly this time and size.
    pub known: bool,
}

/// One folder the walk entered, with the time it was listed at.
pub(super) struct Folder {
    pub path: PathBuf,
    pub mtime: i64,
    /// Whether the index was trusted for its contents, which also settles its portrait.
    pub known: bool,
}

/// One track as this scan has it, beside what the index should record for its file.
pub(super) struct Reading {
    pub path: PathBuf,
    pub mtime: i64,
    pub size: u64,
    /// The track and album tags, kept so dating and labelling an album never reopens a file.
    pub tagged: Tagged,
    /// Whether the file was opened this time round, so its row has to be written back.
    pub fresh: bool,
}

/// What a folder answered about an artist portrait and banner.
pub(super) struct Look {
    pub path: PathBuf,
    pub mtime: i64,
    pub portrait: Option<String>,
    pub banner: Option<String>,
    pub fresh: bool,
}

/// Scans every root and merges the results into one library: tracks are collected from all
/// roots before albums/artists are grouped, so the same artist or album spread across more
/// than one folder still merges into a single entry, seamlessly.
///
/// Only what changed is read. The index holds every file's time, size and tags, and every
/// folder's time, so a folder that has not been touched is listed from memory and the files in
/// it are never opened. A folder's time moves when an entry is added, removed or renamed, so an
/// edit in place hides from it: Sonora's own tag editor drops the file it wrote from the index,
/// and the Rescan button drops every folder, which is what makes it thorough.
pub fn scan(roots: &[PathBuf], cache_dir: &Path, index: &Index) -> Scanned {
    let started = std::time::Instant::now();
    let progress = progress::start();
    let mut scanned = Scanned::default();
    let remembered = index.load();

    let mut files = Vec::new();
    let mut folders = Vec::new();
    let mut reached = Vec::new();
    for root in roots {
        if root.is_dir() {
            reached.push(root.clone());
            walk(root, &remembered, &mut files, &mut folders, &progress);
        }
    }
    let found = files.len();
    // Every folder is looked at again for an artist portrait, so the count covers both passes
    // and the percentage does not sit at full while the second one runs.
    progress.found(found + folders.len());
    let walked = started.elapsed();
    if !progress.live() {
        return scanned;
    }

    let readings = read_tags(&files, &remembered, roots, cache_dir, &progress);
    let read = started.elapsed();
    if !progress.live() {
        return scanned;
    }

    let looks = look_for_artist_art(&folders, &remembered, &readings, &progress);
    if !progress.live() {
        return scanned;
    }

    let changes = Changes::between(&remembered, &readings, &looks, &reached);
    let opened = readings.iter().filter(|reading| reading.fresh).count();
    (scanned.portraits, scanned.banners) = name_artist_art(&looks, &readings);
    let parsed: Vec<Tagged> = readings.into_iter().map(|reading| reading.tagged).collect();
    scanned.albums = group_albums(&parsed);
    scanned.artists = group_artists(&parsed, &scanned.portraits, &scanned.albums);
    scanned.tracks = parsed.into_iter().map(|tagged| tagged.track).collect();
    crate::share_text(&mut scanned.tracks);
    index.save(&changes);
    // a cover stops being used when a file changed or left, or ages out of a song's
    // use from outside the library, which changes nothing here
    if !changes.is_empty() || index.sweep_due(IDLE_SWEEP) {
        let elsewhere = remembered
            .files
            .iter()
            .filter(|(path, _)| !reached.iter().any(|root| path.starts_with(root)))
            .filter_map(|(_, known)| known.tagged.track.cover.as_deref());
        let held = scanned
            .tracks
            .iter()
            .filter_map(|track| track.cover.as_deref());
        wire::forget_unused_covers(cache_dir, held.chain(elsewhere));
    }

    log::debug!(
        "local: scanned {found} files and {} folders in {}ms \
         ({}ms walking, {}ms reading {opened} changed tags, {}ms portraits), \
         {} tracks over {} albums",
        folders.len(),
        started.elapsed().as_millis(),
        walked.as_millis(),
        (read - walked).as_millis(),
        (started.elapsed() - read).as_millis(),
        scanned.tracks.len(),
        scanned.albums.len()
    );
    scanned
}

/// Reads the tags of every file the index does not already hold. Each one is a file open and a
/// tag parse, as much waiting on the disk as parsing, which is why it is spread over threads.
fn read_tags(
    files: &[Found],
    remembered: &Remembered,
    roots: &[PathBuf],
    cache_dir: &Path,
    progress: &progress::Scan,
) -> Vec<Reading> {
    spread(files, progress, |found| {
        let reading = match found.known {
            true => remembered.files.get(&found.path).map(|known| Reading {
                path: found.path.clone(),
                mtime: found.mtime,
                size: found.size,
                tagged: known.tagged.clone(),
                fresh: false,
            }),
            false => read_one(&found.path, roots, cache_dir).map(|tagged| Reading {
                path: found.path.clone(),
                mtime: found.mtime,
                size: found.size,
                tagged,
                fresh: true,
            }),
        };
        progress.read();
        reading
    })
}

/// One file's tags, with the folders above it standing in for whatever the tag does not say.
fn read_one(path: &Path, roots: &[PathBuf], cache_dir: &Path) -> Option<Tagged> {
    let artist_hint = path
        .parent()
        .and_then(Path::parent)
        .filter(|dir| roots.iter().any(|root| dir.starts_with(root)))
        .map(folder_name);
    let (album_hint, _) = path
        .parent()
        .map(|dir| dated(&folder_name(dir)))
        .unwrap_or_default();
    let album_hint = (!album_hint.is_empty()).then_some(album_hint);

    wire::track_from_file(
        path,
        artist_hint.as_deref(),
        album_hint.as_deref(),
        cache_dir,
    )
}

/// Runs `work` over every item, a contiguous chunk to a thread, and returns what it kept in the
/// order it was given. Order is what the album grouping, the songs list and the first portrait
/// found all go by, so the chunks are joined in turn rather than raced together.
fn spread<T, R>(
    items: &[T],
    progress: &progress::Scan,
    work: impl Fn(&T) -> Option<R> + Sync,
) -> Vec<R>
where
    T: Sync,
    R: Send,
{
    let threads = std::thread::available_parallelism()
        .map_or(4, std::num::NonZero::get)
        .min(MAX_READERS);
    let chunk = items.len().div_ceil(threads).max(1);

    std::thread::scope(|scope| {
        let workers: Vec<_> = items
            .chunks(chunk)
            .map(|chunk| {
                scope.spawn(|| {
                    chunk
                        .iter()
                        .take_while(|_| progress.live())
                        .filter_map(&work)
                        .collect::<Vec<_>>()
                })
            })
            .collect();

        workers
            .into_iter()
            .filter_map(|worker| worker.join().ok())
            .flatten()
            .collect()
    })
}

/// Asks every folder named after an artist whether it holds a portrait and banner. A folder the
/// index was trusted for answers from the index; the rest are stats on disk, so they are spread
/// over threads like the tag reads. A folder matching no artist is recorded without either, so a
/// folder that only becomes an artist's later needs a thorough Rescan to be looked at again.
fn look_for_artist_art(
    folders: &[Folder],
    remembered: &Remembered,
    readings: &[Reading],
    progress: &progress::Scan,
) -> Vec<Look> {
    let named: HashSet<String> = readings
        .iter()
        .flat_map(|reading| reading.tagged.track.artist_refs.iter())
        .map(|artist| wire::artist_id(&artist.name))
        .collect();

    spread(folders, progress, |folder| {
        let known = folder
            .known
            .then(|| remembered.folders.get(&folder.path))
            .flatten();
        let (portrait, banner) = match known {
            Some(seen) => (seen.portrait.clone(), seen.banner.clone()),
            None => {
                let artist = named.contains(&wire::artist_id(&folder_name(&folder.path)));
                (
                    artist.then(|| wire::artist_cover(&folder.path)).flatten(),
                    artist.then(|| wire::artist_banner(&folder.path)).flatten(),
                )
            }
        };
        progress.read();
        Some(Look {
            path: folder.path.clone(),
            mtime: folder.mtime,
            portrait,
            banner,
            fresh: known.is_none(),
        })
    })
}

/// Files each portrait and banner under the artist its folder is named after, first one in walk
/// order.
fn name_artist_art(
    looks: &[Look],
    readings: &[Reading],
) -> (HashMap<String, String>, HashMap<String, String>) {
    let artists: HashSet<String> = readings
        .iter()
        .flat_map(|reading| reading.tagged.track.artist_refs.iter())
        .map(|artist| wire::artist_id(&artist.name))
        .collect();

    let mut portraits = HashMap::new();
    let mut banners = HashMap::new();
    for look in looks {
        if look.portrait.is_none() && look.banner.is_none() {
            continue;
        }
        let artist = wire::artist_id(&folder_name(&look.path));
        if !artists.contains(&artist) {
            continue;
        }
        if let Some(portrait) = &look.portrait {
            portraits
                .entry(artist.clone())
                .or_insert_with(|| portrait.clone());
        }
        if let Some(banner) = &look.banner {
            banners.entry(artist).or_insert_with(|| banner.clone());
        }
    }
    (portraits, banners)
}

/// Groups tracks into albums by the id each one carries, in scan order. An album is credited to
/// the first album artist its tags name, or to the artists all of its tracks share, and takes the
/// first release type any of its tracks names.
fn group_albums(parsed: &[Tagged]) -> Vec<Album> {
    let mut order: Vec<&str> = Vec::new();
    let mut groups: HashMap<&str, Vec<usize>> = HashMap::new();

    for (index, tagged) in parsed.iter().enumerate() {
        let Some(id) = tagged.track.album_id.as_deref() else {
            continue;
        };
        if !groups.contains_key(id) {
            order.push(id);
        }
        groups.entry(id).or_default().push(index);
    }

    order
        .into_iter()
        .filter_map(|id| {
            let indices = groups.get(id)?;
            let mut tracks: Vec<Track> = indices.iter().map(|&i| parsed[i].track.clone()).collect();
            tracks.sort_by_key(|track| (track.disc_number, track.track_number, track.name.clone()));

            let album_artists = indices
                .iter()
                .map(|&i| &parsed[i].album_artists)
                .find(|artists| !artists.is_empty())
                .cloned()
                .unwrap_or_else(|| wire::shared_artists(&tracks));
            let name = tracks[0].album.clone();
            let (year, release_date) = album_date(indices, parsed);
            let release = indices
                .iter()
                .find_map(|&i| parsed[i].release)
                .unwrap_or(ReleaseType::Album);
            let label = indices
                .iter()
                .map(|&i| &parsed[i].label)
                .find(|label| !label.is_empty())
                .cloned()
                .unwrap_or_default();

            Some(wire::album_from_tracks(
                id,
                &name,
                &album_artists,
                &tracks,
                year,
                release_date,
                release,
                label,
            ))
        })
        .collect()
}

/// The year and full release date an album is dated by: the first track carrying a release date,
/// falling back to the track's year or the year in its folder's name. The dates come from the
/// scan's own reads, so dating an album of a hundred tracks costs nothing on top.
fn album_date(indices: &[usize], parsed: &[Tagged]) -> (i32, String) {
    indices
        .iter()
        .find(|&&i| !parsed[i].release_date.is_empty())
        .map(|&i| (parsed[i].year, parsed[i].release_date.clone()))
        .or_else(|| {
            indices
                .iter()
                .map(|&i| parsed[i].year)
                .find(|year| *year > 0)
                .map(|year| (year, year.to_string()))
        })
        .or_else(|| {
            parsed[indices[0]]
                .track
                .id
                .as_deref()
                .and_then(wire::path_from_track_id)
                .and_then(Path::parent)
                .and_then(|dir| dated(&folder_name(dir)).1)
                .map(|year| (year, year.to_string()))
        })
        .unwrap_or_else(|| (0, String::new()))
}

/// Groups track credits by artist id, keeping the first spelling and best available cover.
fn group_artists(
    parsed: &[Tagged],
    portraits: &HashMap<String, String>,
    albums: &[Album],
) -> Vec<SavedArtist> {
    let mut order: Vec<String> = Vec::new();
    let mut groups: HashMap<String, Vec<usize>> = HashMap::new();

    for (index, tagged) in parsed.iter().enumerate() {
        let track = &tagged.track;
        for artist_ref in track.artist_refs.iter() {
            let id = artist_ref
                .id
                .clone()
                .unwrap_or_else(|| wire::artist_id(&artist_ref.name));
            if !groups.contains_key(&id) {
                order.push(id.clone());
            }
            groups.entry(id).or_default().push(index);
        }
    }

    // The first album that credits each artist, found in one pass rather than once per artist.
    let mut credited: HashMap<&str, &Album> = HashMap::new();
    for album in albums {
        for artist in &album.artist_refs {
            if let Some(id) = artist.id.as_deref() {
                credited.entry(id).or_insert(album);
            }
        }
    }

    order
        .into_iter()
        .filter_map(|id| {
            let indices = groups.get(&id)?;
            let name = indices.iter().find_map(|&i| {
                parsed[i].track.artist_refs.iter().find_map(|artist_ref| {
                    (artist_ref.id.as_deref() == Some(id.as_str())).then(|| artist_ref.name.clone())
                })
            })?;
            let cover = portraits
                .get(&id)
                .cloned()
                .or_else(|| credited.get(id.as_str())?.cover.clone())
                .or_else(|| {
                    indices
                        .iter()
                        .find_map(|&i| parsed[i].track.cover.as_deref().map(str::to_owned))
                });
            Some(SavedArtist {
                id,
                name,
                cover,
                added_at: indices
                    .iter()
                    .filter_map(|&i| parsed[i].track.added_at)
                    .max(),
            })
        })
        .collect()
}

/// One pass over a folder tree, collecting the audio files to read and the folders to look for
/// portraits in. A folder whose time matches the index is listed from memory: no listing of it,
/// and no stat for any file in it but one whose stored row no longer parses. Children come out
/// sorted either way, so the library holds the same order whichever path a folder took.
fn walk(
    dir: &Path,
    remembered: &Remembered,
    files: &mut Vec<Found>,
    folders: &mut Vec<Folder>,
    progress: &progress::Scan,
) {
    let Some(mtime) = std::fs::metadata(dir)
        .ok()
        .and_then(|info| folder_stamp(&info))
    else {
        return;
    };
    let known = remembered.unchanged(dir, mtime);
    let listing = match known {
        true => listable(dir).map(|()| None),
        false => std::fs::read_dir(dir).map(Some),
    };
    let Ok(listing) = listing else {
        return;
    };
    folders.push(Folder {
        path: dir.to_path_buf(),
        mtime,
        known,
    });

    match listing {
        None => {
            let Some(children) = remembered.children(dir) else {
                return;
            };
            for path in &children.files {
                let found = match remembered.files.get(path) {
                    Some(known) => Found {
                        path: path.clone(),
                        mtime: known.mtime,
                        size: known.size,
                        known: true,
                    },
                    None => {
                        let Some((mtime, size)) = stat(path) else {
                            continue;
                        };
                        Found {
                            path: path.clone(),
                            mtime,
                            size,
                            known: false,
                        }
                    }
                };
                files.push(found);
            }
            for child in &children.folders {
                if !progress.live() {
                    return;
                }
                walk(child, remembered, files, folders, progress);
            }
        }
        Some(listing) => {
            let mut here: Vec<(PathBuf, bool)> = listing
                .filter_map(|entry| entry.ok())
                .map(|entry| {
                    let path = entry.path();
                    let folder = is_folder(&entry, &path);
                    (path, folder)
                })
                .collect();
            here.sort();
            for (path, folder) in here {
                if !progress.live() {
                    return;
                }
                if folder {
                    walk(&path, remembered, files, folders, progress);
                } else if is_audio_file(&path) {
                    let Some((mtime, size)) = stat(&path) else {
                        continue;
                    };
                    let known = remembered
                        .files
                        .get(&path)
                        .is_some_and(|known| known.mtime == mtime && known.size == size);
                    files.push(Found {
                        path,
                        mtime,
                        size,
                        known,
                    });
                }
            }
        }
    }
    progress.walking(files.len() + folders.len());
}

/// Whether a listed entry is a folder, without a stat where the listing already said so. A
/// share charges for every stat, and a big library has one entry per track; a symlink is the one
/// case that still has to be followed to find out.
pub(super) fn is_folder(entry: &std::fs::DirEntry, path: &Path) -> bool {
    match entry.file_type() {
        Ok(kind) if !kind.is_symlink() => kind.is_dir(),
        _ => path.is_dir(),
    }
}

/// When a path was last written, in nanoseconds since the epoch, and how big it is.
fn stat(path: &Path) -> Option<(i64, u64)> {
    let metadata = std::fs::metadata(path).ok()?;
    Some((modified(&metadata)?, metadata.len()))
}

fn modified(metadata: &Metadata) -> Option<i64> {
    let mtime = metadata
        .modified()
        .ok()?
        .duration_since(UNIX_EPOCH)
        .ok()?
        .as_nanos();
    i64::try_from(mtime).ok()
}

/// Detects Unix permission changes using the same metadata read that checks the folder.
#[cfg(unix)]
fn folder_stamp(metadata: &Metadata) -> Option<i64> {
    use std::os::unix::fs::MetadataExt as _;

    metadata
        .ctime()
        .checked_mul(1_000_000_000)?
        .checked_add(metadata.ctime_nsec())
}

/// Uses the directory modification time on platforms without a metadata change time.
#[cfg(not(unix))]
fn folder_stamp(metadata: &Metadata) -> Option<i64> {
    modified(metadata)
}

/// Whether a folder the index holds as it is can still be listed. On Unix taking listing away
/// moves the folder's stamp, so it is never opened for this.
#[cfg(unix)]
fn listable(_dir: &Path) -> std::io::Result<()> {
    Ok(())
}

/// Whether a folder the index holds as it is can still be listed. A change of its ACL moves no
/// time here, so the folder is opened, though its listing is not read.
#[cfg(not(unix))]
fn listable(dir: &Path) -> std::io::Result<()> {
    std::fs::read_dir(dir).map(drop)
}

fn dated(name: &str) -> (String, Option<i32>) {
    let name = name.trim();
    if let Some(dated) = leading_year(name) {
        return dated;
    }
    if let Some(dated) = trailing_year(name) {
        return dated;
    }
    if let Some(dated) = trailing_plain_year(name) {
        return dated;
    }

    (name.to_owned(), None)
}

fn plausible(year: i32) -> bool {
    (1000..=2999).contains(&year)
}

fn leading_year(name: &str) -> Option<(String, Option<i32>)> {
    let (open, rest) = match name.strip_prefix(['[', '(']) {
        Some(rest) => (true, rest),
        None => (false, name),
    };
    let (digits, rest) = rest
        .split_at_checked(4)
        .filter(|(_, rest)| !rest.starts_with(|letter: char| letter.is_ascii_digit()))?;
    let year = digits.parse::<i32>().ok().filter(|year| plausible(*year))?;
    let rest = match open {
        true => rest.strip_prefix([']', ')'])?,
        false => rest,
    };
    let rest = rest.trim_start_matches(SEPARATORS).trim();
    match rest.is_empty() {
        true => None,
        false => Some((rest.to_owned(), Some(year))),
    }
}

fn trailing_year(name: &str) -> Option<(String, Option<i32>)> {
    let rest = name.strip_suffix([']', ')'])?;
    let cut = rest.len().checked_sub(4)?;
    let (rest, digits) = rest.split_at_checked(cut)?;
    let year = digits.parse::<i32>().ok().filter(|year| plausible(*year))?;
    let rest = rest.strip_suffix(['[', '('])?.trim();
    match rest.is_empty() {
        true => None,
        false => Some((rest.to_owned(), Some(year))),
    }
}

fn trailing_plain_year(name: &str) -> Option<(String, Option<i32>)> {
    let cut = name.len().checked_sub(4)?;
    let (rest, digits) = name.split_at_checked(cut)?;
    let year = digits.parse::<i32>().ok().filter(|year| plausible(*year))?;
    let rest = rest.trim_end_matches(SEPARATORS).trim();
    match rest.is_empty() {
        true => None,
        false => Some((rest.to_owned(), Some(year))),
    }
}

fn folder_name(dir: &Path) -> String {
    dir.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| dir.display().to_string())
}

/// Whether the walk takes this file as music. A macOS resource fork beside a real file carries
/// the same extension and none of its audio, so it never counts.
pub(super) fn is_audio_file(path: &Path) -> bool {
    if path
        .file_name()
        .is_some_and(|name| name.as_encoded_bytes().starts_with(b"._"))
    {
        return false;
    }
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            AUDIO_EXTENSIONS.contains(&extension.to_ascii_lowercase().as_str())
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::{Mutex, MutexGuard};

    /// The scan generation is process-wide: whichever test starts a scan last cancels every other
    /// one in flight, so the tests that start one take this in turn.
    static SCANNING: Mutex<()> = Mutex::new(());

    /// The lock without the poisoning, so one failing test does not take the rest with it.
    fn alone() -> MutexGuard<'static, ()> {
        SCANNING.lock().unwrap_or_else(|held| held.into_inner())
    }

    fn touch(path: &Path) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, []).unwrap();
    }

    /// An empty folder and an index of its own, so one test never sees another's rows.
    fn scratch(name: &str) -> (PathBuf, Index) {
        let dir = std::env::temp_dir().join(name);
        let database = std::env::temp_dir().join(format!("{name}-index.sqlite"));
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_file(&database);
        (dir, Index::new(storage::Cache::at(database)))
    }

    #[test]
    fn ignores_non_audio_files() {
        let _scanning = alone();
        let (dir, index) = scratch("sonora-scan-test-ignore");
        touch(&dir.join("notes.txt"));
        let scanned = scan(std::slice::from_ref(&dir), &dir, &index);
        assert!(scanned.tracks.is_empty());
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn empty_root_yields_nothing() {
        let _scanning = alone();
        let (dir, index) = scratch("sonora-scan-test-missing");
        let scanned = scan(std::slice::from_ref(&dir), &dir, &index);
        assert!(scanned.tracks.is_empty());
        assert!(scanned.albums.is_empty());
    }

    #[test]
    fn a_folder_opening_with_a_year_gives_the_album_and_the_year() {
        assert_eq!(dated("1999 - Album"), ("Album".to_owned(), Some(1999)));
        assert_eq!(dated("[2004] Album"), ("Album".to_owned(), Some(2004)));
    }

    #[test]
    fn a_longer_number_opening_a_folder_is_not_a_year() {
        assert_eq!(dated("10000 Days"), ("10000 Days".to_owned(), None));
        assert_eq!(dated("20000 Leagues"), ("20000 Leagues".to_owned(), None));
    }

    #[test]
    fn walks_nested_folders_for_stray_audio_files() {
        let _scanning = alone();
        let (dir, _) = scratch("sonora-scan-test-stragglers");
        touch(&dir.join("top.mp3"));
        touch(&dir.join("a/b/c/deep.flac"));
        touch(&dir.join("a/b/c/notes.txt"));

        let mut found = Vec::new();
        let mut folders = Vec::new();
        walk(
            &dir,
            &Remembered::default(),
            &mut found,
            &mut folders,
            &crate::progress::start(),
        );

        let paths: Vec<PathBuf> = found.into_iter().map(|file| file.path).collect();
        assert_eq!(
            paths,
            vec![dir.join("a/b/c/deep.flac"), dir.join("top.mp3")]
        );
        let mut walked: Vec<PathBuf> = folders.into_iter().map(|folder| folder.path).collect();
        walked.sort();
        assert_eq!(
            walked,
            vec![
                dir.clone(),
                dir.join("a"),
                dir.join("a/b"),
                dir.join("a/b/c")
            ]
        );
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn an_album_keeps_its_release_type_across_an_index_from_before_it() {
        let _scanning = alone();
        let name = "sonora-scan-test-release-type";
        let (dir, index) = scratch(name);
        let album = dir.join("Sylosis/The Path");
        fs::create_dir_all(&album).unwrap();
        for number in 1..=5 {
            let title = format!("TITLE=Track {number}");
            let track = format!("TRACKNUMBER={number}");
            let comments = [
                "ALBUM=The Path",
                "ALBUMARTIST=Sylosis",
                "RELEASETYPE=ep",
                title.as_str(),
                track.as_str(),
            ];
            super::super::tags::tests::flac(&album.join(format!("0{number}.flac")), &comments);
        }

        let first = scan(std::slice::from_ref(&dir), &dir, &index);
        assert_eq!(first.albums.len(), 1);
        assert_eq!(first.albums[0].release_type, ReleaseType::Ep);

        let database = std::env::temp_dir().join(format!("{name}-index.sqlite"));
        rusqlite::Connection::open(&database)
            .unwrap()
            .execute("UPDATE local_files SET track = '[null, null, null]'", [])
            .unwrap();
        let second = scan(std::slice::from_ref(&dir), &dir, &index);

        assert_eq!(second.tracks.len(), 5);
        assert_eq!(second.albums[0].release_type, ReleaseType::Ep);
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn an_artist_folder_banner_is_picked_up_without_replacing_portrait() {
        let _scanning = alone();
        let name = "sonora-scan-test-artist-banner";
        let (dir, index) = scratch(name);
        let artist_dir = dir.join("Radiohead");
        let album_dir = artist_dir.join("OK Computer");
        fs::create_dir_all(&album_dir).unwrap();
        super::super::tags::tests::flac(
            &album_dir.join("01.flac"),
            &[
                "ALBUM=OK Computer",
                "ALBUMARTIST=Radiohead",
                "ARTIST=Radiohead",
                "TITLE=Airbag",
            ],
        );
        let banner = artist_dir.join("Banner.png");
        fs::write(&banner, [0x89, b'P', b'N', b'G']).unwrap();

        let roots = std::slice::from_ref(&dir);
        let first = scan(roots, &dir, &index);
        let artist_id = wire::artist_id("Radiohead");
        let expected = format!("file://{}", banner.display());

        assert_eq!(
            first.banners.get(&artist_id).map(String::as_str),
            Some(expected.as_str())
        );
        assert!(!first.portraits.contains_key(&artist_id));

        let cached = scan(roots, &dir, &index);
        assert_eq!(
            cached.banners.get(&artist_id).map(String::as_str),
            Some(expected.as_str())
        );
        fs::remove_dir_all(&dir).ok();
    }
}
