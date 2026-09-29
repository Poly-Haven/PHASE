//! Reading every ingested file's capture details, once.
//!
//! Sorting needs each frame's time, exposure and position, which live in the file header on
//! the NAS. That is a small read per file, but ten thousand of them over SMB is a
//! noticeable wait, so the results are kept beside the card's manifest in
//! `.phase-shots.json`. It is a separate file so the manifest keeps its single writer (the
//! ingest), and it is on the share rather than on this PC so every teammate's PHASE reads
//! a card once between them.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};

use super::{CardIngest, FileId, SortFile};
use crate::ingest::exif::{self, Shot};

pub const SHOTS_CACHE_NAME: &str = ".phase-shots.json";

const CACHE_VERSION: u32 = 1;

/// Header reads in flight at once. Each is a round trip or two; a handful overlap the
/// latency without asking much of a NAS that may be busy with an ingest.
const READ_THREADS: usize = 8;

#[derive(Debug, Default, Serialize, Deserialize)]
struct ShotsCache {
    version: u32,
    #[serde(default)]
    entries: BTreeMap<String, CachedShot>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CachedShot {
    size: u64,
    mtime: i64,
    shot: Shot,
}

/// Everything the sort screen works from.
#[derive(Debug, Default)]
pub struct Loaded {
    pub cards: Vec<CardIngest>,
    pub files: Vec<SortFile>,
}

/// How far a load has got, for the screen to show while it waits.
#[derive(Debug, Default)]
pub struct Progress {
    pub read: AtomicUsize,
    pub total: AtomicUsize,
}

pub fn cache_path(card_dir: &Path) -> PathBuf {
    card_dir.join(SHOTS_CACHE_NAME)
}

fn load_cache(card_dir: &Path) -> ShotsCache {
    std::fs::read_to_string(cache_path(card_dir))
        .ok()
        .and_then(|text| serde_json::from_str::<ShotsCache>(&text).ok())
        .filter(|cache| cache.version == CACHE_VERSION)
        .unwrap_or_default()
}

/// Build the list of files waiting to be sorted, reading any capture details the cache
/// does not already hold.
///
/// `read` is the header reader: [`read_from_disk`] in practice, swapped out in tests.
/// `persist` writes what was read back to each card's cache; the evaluation harness turns
/// it off so it can run against a live ingest folder without writing to it.
pub fn load(
    cards: Vec<CardIngest>,
    progress: &Progress,
    read: &(dyn Fn(&Path) -> Option<Shot> + Sync),
    persist: bool,
) -> Loaded {
    let mut files = Vec::new();
    for card in &cards {
        let cache = load_cache(&card.dir);
        let mut wanted = Vec::new();
        let mut known = BTreeMap::new();
        for (rel, entry) in card.unsorted() {
            match cache.entries.get(rel) {
                Some(cached) if cached.size == entry.dst_size && cached.mtime == entry.dst_mtime => {
                    known.insert(rel.clone(), cached.clone());
                }
                _ => wanted.push(rel.clone()),
            }
        }
        progress.total.fetch_add(known.len() + wanted.len(), Ordering::Relaxed);
        progress.read.fetch_add(known.len(), Ordering::Relaxed);

        let fetched = read_all(&card.dir, &wanted, progress, read);
        if persist && !fetched.is_empty() {
            let mut cache = cache;
            cache.version = CACHE_VERSION;
            // A failed read is not remembered: it may have been a passing network error.
            for (rel, shot) in fetched.iter().filter_map(|(rel, shot)| Some((rel, shot.as_ref()?))) {
                if let Some(entry) = card.manifest.entries.get(rel) {
                    cache.entries.insert(
                        rel.clone(),
                        CachedShot {
                            size: entry.dst_size,
                            mtime: entry.dst_mtime,
                            shot: shot.clone(),
                        },
                    );
                }
            }
            // Only what is still on the card: sorted files have left.
            cache
                .entries
                .retain(|rel, _| card.manifest.entries.get(rel).is_some_and(|e| e.sorted_to.is_empty()));
            match serde_json::to_string(&cache) {
                Ok(text) => {
                    if let Err(err) = crate::config::save_text_atomically(&cache_path(&card.dir), &text) {
                        log::warn!("Could not cache capture details for {}: {err}", card.name);
                    }
                }
                Err(err) => log::warn!("Could not serialise capture details for {}: {err}", card.name),
            }
        }
        for (rel, entry) in card.unsorted() {
            let shot = known
                .get(rel)
                .map(|cached| cached.shot.clone())
                .or_else(|| fetched.get(rel).cloned().flatten())
                .unwrap_or_default();
            files.push(SortFile {
                id: FileId {
                    card: card.name.clone(),
                    rel: rel.clone(),
                },
                abs: card.dir.join(rel),
                thumb: entry.thumb.as_ref().map(|thumb| card.dir.join(thumb)),
                size: entry.dst_size,
                mtime: entry.dst_mtime,
                blake3: entry.blake3.clone(),
                camera: entry.camera.clone(),
                shot,
            });
        }
    }
    Loaded { cards, files }
}

fn read_all(
    card_dir: &Path,
    rels: &[String],
    progress: &Progress,
    read: &(dyn Fn(&Path) -> Option<Shot> + Sync),
) -> BTreeMap<String, Option<Shot>> {
    let results = Mutex::new(BTreeMap::new());
    let next = AtomicUsize::new(0);
    std::thread::scope(|scope| {
        for _ in 0..READ_THREADS.min(rels.len()) {
            scope.spawn(|| loop {
                let index = next.fetch_add(1, Ordering::Relaxed);
                let Some(rel) = rels.get(index) else {
                    break;
                };
                // A file that cannot be read still gets sorted, just on less evidence.
                let shot = read(&card_dir.join(rel));
                results
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .insert(rel.clone(), shot);
                progress.read.fetch_add(1, Ordering::Relaxed);
            });
        }
    });
    results.into_inner().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// The real header reader.
pub fn read_from_disk(path: &Path) -> Option<Shot> {
    match exif::read_shot(path) {
        Ok(shot) => Some(shot),
        Err(err) => {
            log::warn!("Could not read capture details from {}: {err}", path.display());
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ingest::manifest::{Entry, Manifest};

    fn card_with(dir: &Path, names: &[&str]) -> CardIngest {
        let mut manifest = Manifest::default();
        for name in names {
            manifest.insert(
                Path::new(name),
                Entry {
                    src_size: 5,
                    src_mtime: 100,
                    dst_size: 5,
                    dst_mtime: 100,
                    blake3: "h".into(),
                    thumb: Some(format!("thumbs/{name}.jpg")),
                    camera: Some("Nikon Z 7".into()),
                    sorted_to: Vec::new(),
                    ignored: false,
                },
            );
        }
        manifest.save(dir).unwrap();
        CardIngest {
            name: "CARD".into(),
            dir: dir.to_path_buf(),
            manifest,
        }
    }

    #[test]
    fn headers_are_read_once_and_then_come_from_the_cache() {
        let temp = tempfile::tempdir().unwrap();
        let reads = AtomicUsize::new(0);
        let read = |_: &Path| {
            reads.fetch_add(1, Ordering::Relaxed);
            Some(Shot {
                iso: Some(64),
                ..Default::default()
            })
        };
        let loaded = load(vec![card_with(temp.path(), &["A.NEF", "B.NEF"])], &Progress::default(), &read, true);
        assert_eq!(loaded.files.len(), 2);
        assert_eq!(loaded.files[0].shot.iso, Some(64));
        assert_eq!(loaded.files[0].thumb.as_deref(), Some(temp.path().join("thumbs/A.NEF.jpg").as_path()));
        assert_eq!(reads.load(Ordering::Relaxed), 2);

        let progress = Progress::default();
        let again = load(vec![card_with(temp.path(), &["A.NEF", "B.NEF"])], &progress, &read, true);
        assert_eq!(again.files[1].shot.iso, Some(64));
        assert_eq!(reads.load(Ordering::Relaxed), 2, "the second load must not touch the files");
        assert_eq!(progress.read.load(Ordering::Relaxed), 2);
        assert_eq!(progress.total.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn sorted_and_ignored_files_are_not_offered_again() {
        let temp = tempfile::tempdir().unwrap();
        let mut card = card_with(temp.path(), &["A.NEF", "B.NEF", "C.NEF"]);
        card.manifest.entries.get_mut("A.NEF").unwrap().sorted_to = vec!["HDRIs/x/raw/A.NEF".into()];
        card.manifest.entries.get_mut("B.NEF").unwrap().ignored = true;
        let loaded = load(vec![card], &Progress::default(), &|_| Some(Shot::default()), true);
        let names: Vec<_> = loaded.files.iter().map(|f| f.id.rel.as_str()).collect();
        assert_eq!(names, vec!["C.NEF"]);
    }

    #[test]
    fn an_unreadable_file_is_still_listed() {
        let temp = tempfile::tempdir().unwrap();
        let loaded = load(vec![card_with(temp.path(), &["A.NEF"])], &Progress::default(), &|_| None, true);
        assert_eq!(loaded.files.len(), 1);
        assert_eq!(loaded.files[0].shot, Shot::default());
        // ...and is tried again next time rather than remembered as empty.
        let reads = AtomicUsize::new(0);
        load(
            vec![card_with(temp.path(), &["A.NEF"])],
            &Progress::default(),
            &|_| {
                reads.fetch_add(1, Ordering::Relaxed);
                None
            },
            true,
        );
        assert_eq!(reads.load(Ordering::Relaxed), 1);
    }
}
