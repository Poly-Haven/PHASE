//! Moving sorted files into their assets.
//!
//! Ingest and Prod share one SMB share, so a move is a rename on the server: instant, no
//! bytes over the network, timestamps kept. Only the rare file that belongs to two assets
//! is copied, and that copy is verified before the original moves.
//!
//! The card's manifest is what makes this safe to interrupt. Each move is written to the
//! card's `phase_sort_log.txt` before it happens and recorded in the manifest (in batches,
//! as ingest does) after; a run killed in between is repaired from the log next time,
//! by checking the destination is really there.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::Sender;
use std::time::{Duration, Instant};

use super::{CardIngest, FileId};
use crate::ingest::manifest::Manifest;
use crate::ui::AssetType;

pub const SORT_LOG_NAME: &str = "phase_sort_log.txt";

/// Manifest writes are batched like ingest's: every this many files...
const FLUSH_EVERY: usize = 25;
/// ...or this often, whichever comes first.
const FLUSH_INTERVAL: Duration = Duration::from_secs(2);

/// A card to sort into.
#[derive(Debug, Clone)]
pub struct CardPlan {
    pub page_id: String,
    pub asset_type: AssetType,
    /// The asset folder's name, which the card's Notion title must match.
    pub slug: String,
    /// The Notion title being replaced, when the card still has to be renamed.
    pub rename_from: Option<String>,
}

/// One file and every place it goes.
#[derive(Debug, Clone)]
pub struct FileMove {
    pub file: FileId,
    pub src: PathBuf,
    pub size: u64,
    pub blake3: String,
    pub thumb: Option<PathBuf>,
    /// Page ids of the cards it goes to; the first gets the original, the rest copies.
    pub cards: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct SortPlan {
    pub prod_root: PathBuf,
    pub ingest_root: PathBuf,
    pub cards: Vec<CardPlan>,
    pub files: Vec<FileMove>,
    /// Files set aside, to be marked in their manifests.
    pub ignores: Vec<FileId>,
    /// Who is sorting, for the log.
    pub who: String,
}

impl SortPlan {
    pub fn bytes_copied(&self) -> u64 {
        self.files
            .iter()
            .map(|file| file.size * file.cards.len().saturating_sub(1) as u64)
            .sum()
    }
}

/// `HDRIs/commando_kelder/raw`, relative to the Prod root.
pub fn raw_dir_rel(card: &CardPlan) -> String {
    format!("{}/{}/{}", card.asset_type.folder(), card.slug, card.asset_type.primary_subfolder())
}

#[derive(Debug)]
pub enum SortMsg {
    Progress { done: usize, total: usize },
    /// A card could not be sorted at all (its rename failed); its files were left alone.
    CardFailed { page_id: String, error: String },
    /// A card's Notion title now matches its folder.
    Renamed { page_id: String, title: String },
    Finished(Summary),
}

#[derive(Debug, Default, Clone)]
pub struct Summary {
    pub moved: usize,
    pub copied: usize,
    pub failed: Vec<(FileId, String)>,
    pub ignored: usize,
}

/// A file name that is not taken, adding the camera folder and then a counter.
///
/// Numbering wraps, so one asset can easily receive a `DJI_0006.DNG` from `101MEDIA` and
/// another from `102MEDIA`. The folder is the useful distinction, so it goes first.
pub fn free_name(name: &str, rel: &str, taken: impl Fn(&str) -> bool) -> String {
    if !taken(name) {
        return name.to_string();
    }
    let (stem, ext) = match name.rsplit_once('.') {
        Some((stem, ext)) => (stem.to_string(), format!(".{ext}")),
        None => (name.to_string(), String::new()),
    };
    let folder = rel
        .rsplit('/')
        .nth(1)
        .map(|folder| folder.chars().filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-').collect::<String>())
        .filter(|folder| !folder.is_empty());
    if let Some(folder) = &folder {
        let candidate = format!("{stem}_{folder}{ext}");
        if !taken(&candidate) {
            return candidate;
        }
    }
    let base = folder.map(|folder| format!("{stem}_{folder}")).unwrap_or(stem);
    (2..)
        .map(|n| format!("{base}_{n}{ext}"))
        .find(|candidate| !taken(candidate))
        .unwrap()
}

fn hash_file(path: &Path) -> Option<String> {
    let mut hasher = blake3::Hasher::new();
    let file = std::fs::File::open(path).ok()?;
    hasher.update_reader(file).ok()?;
    Some(hasher.finalize().to_hex().to_string())
}

fn append_log(card_dir: &Path, line: &str) {
    use std::io::Write;
    let path = card_dir.join(SORT_LOG_NAME);
    match std::fs::OpenOptions::new().create(true).append(true).open(&path) {
        Ok(mut file) => {
            let _ = writeln!(file, "{} {line}", crate::ingest::log::local_timestamp());
            let _ = file.flush();
        }
        Err(err) => log::warn!("Could not write {}: {err}", path.display()),
    }
}

/// A sort log line: `moved {rel} → {destination} ({who})`, then ` also {copy}; {copy}`
/// for the copies, which were made (and verified) before the line was written.
fn parse_log_line(line: &str) -> Option<(&str, &str, Vec<&str>)> {
    let (_, rest) = line.split_once(" moved ")?;
    let (rel, rest) = rest.split_once(" → ")?;
    let (head, copies) = match rest.split_once(") also ") {
        Some((head, copies)) => (head, copies.split("; ").map(str::trim).collect()),
        None => (rest, Vec::new()),
    };
    let destination = head.split(" (").next().unwrap_or(head).trim();
    Some((rel.trim(), destination, copies))
}

/// Moves recorded in a card's sort log whose manifest entry never heard about them, from
/// a run that was killed between the two. Only counted when the destination is there.
pub fn recover_from_log(card: &mut CardIngest, prod_root: &Path) -> usize {
    let Ok(text) = std::fs::read_to_string(card.dir.join(SORT_LOG_NAME)) else {
        return 0;
    };
    let mut recovered = 0;
    for line in text.lines() {
        let Some((rel, destination, copies)) = parse_log_line(line) else {
            continue;
        };
        let Some(entry) = card.manifest.entries.get_mut(rel) else {
            continue;
        };
        if !entry.sorted_to.is_empty() {
            continue;
        }
        let there = |rel: &str| std::fs::metadata(prod_root.join(rel)).is_ok_and(|m| m.len() == entry.dst_size);
        if there(destination) && !card.dir.join(rel).exists() {
            let mut sorted_to = vec![destination.to_string()];
            sorted_to.extend(copies.into_iter().filter(|copy| there(copy)).map(String::from));
            entry.sorted_to = sorted_to;
            recovered += 1;
        }
    }
    recovered
}

/// The one part of the job that talks to Notion, so the rest can be tested without it.
pub type Rename = dyn Fn(&str, &str) -> Result<(), String> + Send;

/// Whether a card may be written to at all, checked before its folder is made or its title
/// patched: an asset being renamed in admin, or one whose rename log could not be read,
/// must be left alone.
pub type Guard = dyn Fn(&CardPlan) -> Result<(), String> + Send;

/// Run a sort plan. Blocking: call from a worker thread.
pub fn run(plan: SortPlan, rename: &Rename, guard: &Guard, tx: &Sender<SortMsg>, cancel: &AtomicBool) {
    let mut summary = Summary::default();
    let total = plan.files.len();

    // Cards first: a folder whose name Notion disagrees with is worse than no folder.
    let mut ready: HashMap<String, CardPlan> = HashMap::new();
    for card in &plan.cards {
        if let Err(error) = guard(card) {
            let _ = tx.send(SortMsg::CardFailed {
                page_id: card.page_id.clone(),
                error,
            });
            continue;
        }
        if let Some(old) = &card.rename_from {
            if let Err(error) = rename(&card.page_id, &card.slug) {
                log::warn!("Renaming {old} to {} failed: {error}", card.slug);
                let _ = tx.send(SortMsg::CardFailed {
                    page_id: card.page_id.clone(),
                    error: format!("Could not rename it in Notion: {error}"),
                });
                continue;
            }
            let _ = tx.send(SortMsg::Renamed {
                page_id: card.page_id.clone(),
                title: card.slug.clone(),
            });
        }
        let raw = plan.prod_root.join(raw_dir_rel(card));
        let root = raw.parent().unwrap().to_path_buf();
        let made = std::fs::create_dir_all(&raw)
            .and_then(|_| std::fs::create_dir_all(root.join("staging")))
            .and_then(|_| std::fs::create_dir_all(root.join("work")));
        if let Err(err) = made {
            let _ = tx.send(SortMsg::CardFailed {
                page_id: card.page_id.clone(),
                error: format!("Could not create {}: {err}", raw.display()),
            });
            continue;
        }
        ready.insert(card.page_id.clone(), card.clone());
    }

    // Manifests, read fresh: an ingest may have added to one since the screen loaded.
    let mut manifests: BTreeMap<String, (PathBuf, Manifest, usize, Instant)> = BTreeMap::new();
    let manifest_for = |card: &str, manifests: &mut BTreeMap<String, (PathBuf, Manifest, usize, Instant)>| {
        if !manifests.contains_key(card) {
            let dir = plan.ingest_root.join(card);
            let manifest = Manifest::load(&dir);
            manifests.insert(card.to_string(), (dir, manifest, 0, Instant::now()));
        }
    };
    let flush = |entry: &mut (PathBuf, Manifest, usize, Instant), force: bool| {
        let (dir, manifest, pending, last) = entry;
        if *pending == 0 || !(force || *pending >= FLUSH_EVERY || last.elapsed() >= FLUSH_INTERVAL) {
            return;
        }
        match manifest.save(dir) {
            Ok(()) => {
                *pending = 0;
                *last = Instant::now();
            }
            Err(err) => log::warn!("Could not record sorted files in {}: {err}", dir.display()),
        }
    };

    // Names already given out in this run, per destination folder, so two files with the
    // same name heading to one asset do not collide with each other.
    let mut claimed: HashMap<String, HashSet<String>> = HashMap::new();
    let mut sorted_thumbs = Vec::new();
    for (done, file) in plan.files.iter().enumerate() {
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        let _ = tx.send(SortMsg::Progress { done, total });
        let cards: Vec<&CardPlan> = file.cards.iter().filter_map(|id| ready.get(id)).collect();
        if cards.is_empty() {
            continue;
        }
        manifest_for(&file.file.card, &mut manifests);
        let name = file.file.rel.rsplit('/').next().unwrap_or(&file.file.rel).to_string();
        let card_dir = plan.ingest_root.join(&file.file.card);

        // Where each copy goes.
        let mut destinations = Vec::new();
        for card in &cards {
            let raw_rel = raw_dir_rel(card);
            let raw = plan.prod_root.join(&raw_rel);
            let claimed_here = claimed.entry(raw_rel.clone()).or_default();
            let already_there = std::cell::Cell::new(false);
            let chosen = free_name(&name, &file.file.rel, |candidate| {
                if claimed_here.contains(candidate) {
                    return true;
                }
                let path = raw.join(candidate);
                match std::fs::metadata(&path) {
                    Err(_) => false,
                    Ok(meta) => {
                        // The same file, from an earlier run that was interrupted: done.
                        if candidate == name && meta.len() == file.size && hash_file(&path).as_deref() == Some(file.blake3.as_str()) {
                            already_there.set(true);
                            false
                        } else {
                            true
                        }
                    }
                }
            });
            claimed_here.insert(chosen.clone());
            destinations.push((format!("{raw_rel}/{chosen}"), raw.join(&chosen), already_there.get()));
        }

        let result = (|| -> Result<(usize, usize), String> {
            let mut copied = 0;
            // Copies first, from the original, while it is still in the ingest folder.
            for (_, path, already) in destinations.iter().skip(1) {
                if *already {
                    continue;
                }
                let bytes = AtomicU64::new(0);
                crate::copy::engine::copy_one_file(&file.src, path, &bytes, cancel)
                    .map_err(|err| format!("copy to {} failed: {err}", path.display()))?;
                copied += 1;
            }
            let (rel_dest, primary, already) = &destinations[0];
            if *already {
                // An earlier run moved it and was stopped before recording that.
                if file.src.exists() {
                    std::fs::remove_file(&file.src).map_err(|err| format!("could not tidy {}: {err}", file.src.display()))?;
                }
                return Ok((0, copied));
            }
            let copies: Vec<&str> = destinations.iter().skip(1).map(|(rel, _, _)| rel.as_str()).collect();
            let also = if copies.is_empty() { String::new() } else { format!(" also {}", copies.join("; ")) };
            append_log(&card_dir, &format!("moved {} → {rel_dest} ({}){also}", file.file.rel, plan.who));
            match std::fs::rename(&file.src, primary) {
                Ok(()) => Ok((1, copied)),
                // Roots on different volumes: copy, verify, then remove the original.
                Err(err) if err.raw_os_error() == Some(17) => {
                    let bytes = AtomicU64::new(0);
                    crate::copy::engine::copy_one_file(&file.src, primary, &bytes, cancel)
                        .map_err(|err| format!("copy to {} failed: {err}", primary.display()))?;
                    std::fs::remove_file(&file.src).map_err(|err| format!("could not remove {}: {err}", file.src.display()))?;
                    Ok((1, copied))
                }
                Err(err) => Err(format!("could not move it to {}: {err}", primary.display())),
            }
        })();

        match result {
            Ok((moved, copied)) => {
                summary.moved += moved;
                summary.copied += copied;
                let entry = manifests.get_mut(&file.file.card).unwrap();
                if let Some(record) = entry.1.entries.get_mut(&file.file.rel) {
                    record.sorted_to = destinations.iter().map(|(rel, _, _)| rel.clone()).collect();
                    entry.2 += 1;
                }
                flush(entry, false);
                if let Some(thumb) = &file.thumb {
                    sorted_thumbs.push(thumb.clone());
                }
            }
            Err(error) => {
                log::warn!("Sorting {} failed: {error}", file.file.rel);
                append_log(&card_dir, &format!("FAILED {}: {error}", file.file.rel));
                summary.failed.push((file.file.clone(), error));
            }
        }
    }

    for id in &plan.ignores {
        manifest_for(&id.card, &mut manifests);
        let entry = manifests.get_mut(&id.card).unwrap();
        if let Some(record) = entry.1.entries.get_mut(&id.rel) {
            if !record.ignored {
                record.ignored = true;
                entry.2 += 1;
                summary.ignored += 1;
            }
        }
    }
    for entry in manifests.values_mut() {
        flush(entry, true);
    }
    // Only once the manifests say where the files went: a thumbnail is how the ingest
    // screen shows a file, and it outlives nothing else here.
    for thumb in sorted_thumbs {
        let _ = std::fs::remove_file(thumb);
    }
    let _ = tx.send(SortMsg::Progress { done: total, total });
    let _ = tx.send(SortMsg::Finished(summary));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ingest::manifest::Entry;
    use std::sync::mpsc::channel;

    fn ingest_file(root: &Path, card: &str, rel: &str, body: &[u8]) -> FileMove {
        let dir = root.join(card);
        let path = dir.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, body).unwrap();
        let thumb = dir.join("thumbs").join(format!("{rel}.jpg"));
        std::fs::create_dir_all(thumb.parent().unwrap()).unwrap();
        std::fs::write(&thumb, b"jpg").unwrap();
        let blake3 = blake3::hash(body).to_hex().to_string();
        let mut manifest = Manifest::load(&dir);
        manifest.insert(
            Path::new(rel),
            Entry {
                src_size: body.len() as u64,
                src_mtime: 1,
                dst_size: body.len() as u64,
                dst_mtime: 1,
                blake3: blake3.clone(),
                thumb: Some(format!("thumbs/{rel}.jpg")),
                camera: None,
                sorted_to: Vec::new(),
                ignored: false,
            },
        );
        manifest.save(&dir).unwrap();
        FileMove {
            file: FileId {
                card: card.into(),
                rel: rel.into(),
            },
            src: path,
            size: body.len() as u64,
            blake3,
            thumb: Some(thumb),
            cards: vec!["kelder".into()],
        }
    }

    fn kelder(rename_from: Option<&str>) -> CardPlan {
        CardPlan {
            page_id: "kelder".into(),
            asset_type: AssetType::Hdris,
            slug: "commando_kelder".into(),
            rename_from: rename_from.map(Into::into),
        }
    }

    fn plan(root: &Path, cards: Vec<CardPlan>, files: Vec<FileMove>) -> SortPlan {
        SortPlan {
            prod_root: root.join("Assets"),
            ingest_root: root.join("_INGEST"),
            cards,
            files,
            ignores: Vec::new(),
            who: "Test".into(),
        }
    }

    fn run_plan(plan: SortPlan, rename: &Rename) -> (Summary, Vec<SortMsg>) {
        run_guarded(plan, rename, &|_| Ok(()))
    }

    fn run_guarded(plan: SortPlan, rename: &Rename, guard: &Guard) -> (Summary, Vec<SortMsg>) {
        let (tx, rx) = channel();
        run(plan, rename, guard, &tx, &AtomicBool::new(false));
        let messages: Vec<SortMsg> = rx.try_iter().collect();
        let summary = messages
            .iter()
            .find_map(|m| match m {
                SortMsg::Finished(summary) => Some(summary.clone()),
                _ => None,
            })
            .unwrap();
        (summary, messages)
    }

    fn ok_rename() -> Box<Rename> {
        Box::new(|_, _| Ok(()))
    }

    #[test]
    fn files_move_into_raw_and_the_manifest_says_where() {
        let temp = tempfile::tempdir().unwrap();
        let ingest = temp.path().join("_INGEST");
        let file = ingest_file(&ingest, "CARD", "DCIM/100/PHC_1.NEF", b"one");
        let (summary, _) = run_plan(plan(temp.path(), vec![kelder(None)], vec![file.clone()]), &*ok_rename());
        assert_eq!(summary.moved, 1);
        let dest = temp.path().join("Assets/HDRIs/commando_kelder/raw/PHC_1.NEF");
        assert_eq!(std::fs::read(&dest).unwrap(), b"one");
        assert!(!file.src.exists());
        assert!(temp.path().join("Assets/HDRIs/commando_kelder/staging").is_dir());
        let manifest = Manifest::load(&ingest.join("CARD"));
        assert_eq!(
            manifest.entries["DCIM/100/PHC_1.NEF"].sorted_to,
            vec!["HDRIs/commando_kelder/raw/PHC_1.NEF".to_string()]
        );
        assert!(!file.thumb.unwrap().exists(), "a sorted file's thumbnail goes with it");
        let log = std::fs::read_to_string(ingest.join("CARD").join(SORT_LOG_NAME)).unwrap();
        assert!(log.contains("moved DCIM/100/PHC_1.NEF → HDRIs/commando_kelder/raw/PHC_1.NEF (Test)"));
    }

    #[test]
    fn two_files_of_one_name_both_arrive() {
        // The number-wrap case: 101MEDIA and 102MEDIA both hold a DJI_0006.DNG.
        let temp = tempfile::tempdir().unwrap();
        let ingest = temp.path().join("_INGEST");
        let first = ingest_file(&ingest, "CARD", "DCIM/101MEDIA/DJI_0006.DNG", b"first");
        let second = ingest_file(&ingest, "CARD", "DCIM/102MEDIA/DJI_0006.DNG", b"second");
        let (summary, _) = run_plan(plan(temp.path(), vec![kelder(None)], vec![first, second]), &*ok_rename());
        assert_eq!(summary.moved, 2);
        let raw = temp.path().join("Assets/HDRIs/commando_kelder/raw");
        assert_eq!(std::fs::read(raw.join("DJI_0006.DNG")).unwrap(), b"first");
        assert_eq!(std::fs::read(raw.join("DJI_0006_102MEDIA.DNG")).unwrap(), b"second");
    }

    #[test]
    fn a_file_on_two_cards_is_copied_to_one_and_moved_to_the_other() {
        let temp = tempfile::tempdir().unwrap();
        let ingest = temp.path().join("_INGEST");
        let mut file = ingest_file(&ingest, "CARD", "DCIM/100/PHC_1.NEF", b"shared");
        file.cards = vec!["kelder".into(), "other".into()];
        let other = CardPlan {
            page_id: "other".into(),
            asset_type: AssetType::Hdris,
            slug: "pantse_kaserne".into(),
            rename_from: None,
        };
        let (summary, _) = run_plan(plan(temp.path(), vec![kelder(None), other], vec![file]), &*ok_rename());
        assert_eq!((summary.moved, summary.copied), (1, 1));
        let assets = temp.path().join("Assets/HDRIs");
        assert_eq!(std::fs::read(assets.join("commando_kelder/raw/PHC_1.NEF")).unwrap(), b"shared");
        assert_eq!(std::fs::read(assets.join("pantse_kaserne/raw/PHC_1.NEF")).unwrap(), b"shared");
        let manifest = Manifest::load(&ingest.join("CARD"));
        assert_eq!(manifest.entries["DCIM/100/PHC_1.NEF"].sorted_to.len(), 2);
    }

    #[test]
    fn a_card_whose_rename_fails_is_left_alone_entirely() {
        let temp = tempfile::tempdir().unwrap();
        let ingest = temp.path().join("_INGEST");
        let file = ingest_file(&ingest, "CARD", "DCIM/100/PHC_1.NEF", b"one");
        let failing: Box<Rename> = Box::new(|_, _| Err("offline".into()));
        let (summary, messages) =
            run_plan(plan(temp.path(), vec![kelder(Some("Commando_kelder"))], vec![file.clone()]), &*failing);
        assert_eq!(summary.moved, 0);
        assert!(file.src.exists());
        assert!(!temp.path().join("Assets/HDRIs/commando_kelder").exists());
        assert!(messages.iter().any(|m| matches!(m, SortMsg::CardFailed { .. })));
    }

    #[test]
    fn a_guarded_card_gets_no_folder_and_no_notion_patch() {
        let temp = tempfile::tempdir().unwrap();
        let ingest = temp.path().join("_INGEST");
        let file = ingest_file(&ingest, "CARD", "DCIM/100/PHC_1.NEF", b"one");
        let patched = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let seen = patched.clone();
        let rename: Box<Rename> = Box::new(move |_, _| {
            seen.store(true, Ordering::Relaxed);
            Ok(())
        });
        let guard: Box<Guard> = Box::new(|_| Err("being renamed in admin".into()));
        let (summary, messages) = run_guarded(
            plan(temp.path(), vec![kelder(Some("Commando_kelder"))], vec![file.clone()]),
            &*rename,
            &*guard,
        );
        assert_eq!(summary.moved, 0);
        assert!(file.src.exists());
        assert!(!patched.load(Ordering::Relaxed), "the title must not be patched");
        assert!(!temp.path().join("Assets/HDRIs/commando_kelder").exists());
        assert!(messages
            .iter()
            .any(|m| matches!(m, SortMsg::CardFailed { error, .. } if error.contains("being renamed"))));
    }

    #[test]
    fn a_rename_that_works_is_reported_so_the_card_list_can_follow() {
        let temp = tempfile::tempdir().unwrap();
        let ingest = temp.path().join("_INGEST");
        let file = ingest_file(&ingest, "CARD", "DCIM/100/PHC_1.NEF", b"one");
        let (_, messages) = run_plan(plan(temp.path(), vec![kelder(Some("Commando_kelder"))], vec![file]), &*ok_rename());
        assert!(messages
            .iter()
            .any(|m| matches!(m, SortMsg::Renamed { title, .. } if title == "commando_kelder")));
    }

    #[test]
    fn an_interrupted_run_is_finished_rather_than_duplicated() {
        let temp = tempfile::tempdir().unwrap();
        let ingest = temp.path().join("_INGEST");
        let file = ingest_file(&ingest, "CARD", "DCIM/100/PHC_1.NEF", b"one");
        // As if an earlier run had copied it into place and been killed before the
        // original left and before the manifest heard.
        let raw = temp.path().join("Assets/HDRIs/commando_kelder/raw");
        std::fs::create_dir_all(&raw).unwrap();
        std::fs::write(raw.join("PHC_1.NEF"), b"one").unwrap();
        let (summary, _) = run_plan(plan(temp.path(), vec![kelder(None)], vec![file.clone()]), &*ok_rename());
        assert!(summary.failed.is_empty());
        assert!(!raw.join("PHC_1_100.NEF").exists(), "no second copy under another name");
        assert!(!file.src.exists());
        let manifest = Manifest::load(&ingest.join("CARD"));
        assert_eq!(manifest.entries["DCIM/100/PHC_1.NEF"].sorted_to.len(), 1);
    }

    #[test]
    fn a_different_file_already_in_raw_is_kept_and_the_new_one_renamed() {
        let temp = tempfile::tempdir().unwrap();
        let ingest = temp.path().join("_INGEST");
        let file = ingest_file(&ingest, "CARD", "DCIM/100/PHC_1.NEF", b"new");
        let raw = temp.path().join("Assets/HDRIs/commando_kelder/raw");
        std::fs::create_dir_all(&raw).unwrap();
        std::fs::write(raw.join("PHC_1.NEF"), b"something else entirely").unwrap();
        run_plan(plan(temp.path(), vec![kelder(None)], vec![file]), &*ok_rename());
        assert_eq!(std::fs::read(raw.join("PHC_1.NEF")).unwrap(), b"something else entirely");
        assert_eq!(std::fs::read(raw.join("PHC_1_100.NEF")).unwrap(), b"new");
    }

    #[test]
    fn a_move_killed_before_the_manifest_heard_is_recovered_from_the_log() {
        let temp = tempfile::tempdir().unwrap();
        let ingest = temp.path().join("_INGEST");
        let file = ingest_file(&ingest, "CARD", "DCIM/100/PHC_1.NEF", b"one");
        let raw = temp.path().join("Assets/HDRIs/commando_kelder/raw");
        std::fs::create_dir_all(&raw).unwrap();
        std::fs::rename(&file.src, raw.join("PHC_1.NEF")).unwrap();
        append_log(&ingest.join("CARD"), "moved DCIM/100/PHC_1.NEF → HDRIs/commando_kelder/raw/PHC_1.NEF (Test)");
        let mut cards = super::super::discover(&ingest);
        assert_eq!(cards[0].unsorted().count(), 1);
        assert_eq!(recover_from_log(&mut cards[0], &temp.path().join("Assets")), 1);
        assert_eq!(cards[0].unsorted().count(), 0);
    }

    #[test]
    fn a_recovered_move_keeps_its_copies() {
        let temp = tempfile::tempdir().unwrap();
        let ingest = temp.path().join("_INGEST");
        let file = ingest_file(&ingest, "CARD", "DCIM/100/PHC_1.NEF", b"one");
        let assets = temp.path().join("Assets/HDRIs");
        for slug in ["commando_kelder", "pantse_kaserne"] {
            std::fs::create_dir_all(assets.join(slug).join("raw")).unwrap();
        }
        std::fs::copy(&file.src, assets.join("pantse_kaserne/raw/PHC_1.NEF")).unwrap();
        std::fs::rename(&file.src, assets.join("commando_kelder/raw/PHC_1.NEF")).unwrap();
        append_log(
            &ingest.join("CARD"),
            "moved DCIM/100/PHC_1.NEF → HDRIs/commando_kelder/raw/PHC_1.NEF (Test) also HDRIs/pantse_kaserne/raw/PHC_1.NEF",
        );
        let mut cards = super::super::discover(&ingest);
        assert_eq!(recover_from_log(&mut cards[0], &temp.path().join("Assets")), 1);
        assert_eq!(
            cards[0].manifest.entries["DCIM/100/PHC_1.NEF"].sorted_to,
            vec!["HDRIs/commando_kelder/raw/PHC_1.NEF".to_string(), "HDRIs/pantse_kaserne/raw/PHC_1.NEF".to_string()]
        );
    }

    #[test]
    fn a_log_line_names_its_copies() {
        let temp = tempfile::tempdir().unwrap();
        let ingest = temp.path().join("_INGEST");
        let mut file = ingest_file(&ingest, "CARD", "DCIM/100/PHC_1.NEF", b"shared");
        file.cards = vec!["kelder".into(), "other".into()];
        let other = CardPlan {
            page_id: "other".into(),
            asset_type: AssetType::Hdris,
            slug: "pantse_kaserne".into(),
            rename_from: None,
        };
        run_plan(plan(temp.path(), vec![kelder(None), other], vec![file]), &*ok_rename());
        let log = std::fs::read_to_string(ingest.join("CARD").join(SORT_LOG_NAME)).unwrap();
        let line = log.lines().find(|line| line.contains(" moved ")).unwrap();
        assert_eq!(
            parse_log_line(line),
            Some((
                "DCIM/100/PHC_1.NEF",
                "HDRIs/commando_kelder/raw/PHC_1.NEF",
                vec!["HDRIs/pantse_kaserne/raw/PHC_1.NEF"]
            ))
        );
    }

    #[test]
    fn set_aside_files_are_marked_in_their_manifest() {
        let temp = tempfile::tempdir().unwrap();
        let ingest = temp.path().join("_INGEST");
        let file = ingest_file(&ingest, "CARD", "DCIM/test/DJI_0474.JPG", b"test shot");
        let mut sort = plan(temp.path(), Vec::new(), Vec::new());
        sort.ignores = vec![file.file.clone()];
        let (summary, _) = run_plan(sort, &*ok_rename());
        assert_eq!(summary.ignored, 1);
        assert!(file.src.exists(), "set aside, not moved");
        assert!(Manifest::load(&ingest.join("CARD")).entries["DCIM/test/DJI_0474.JPG"].ignored);
    }

    #[test]
    fn free_names_prefer_the_camera_folder_then_count() {
        let taken: HashSet<&str> = ["A.NEF", "A_100.NEF"].into();
        assert_eq!(free_name("B.NEF", "DCIM/100/B.NEF", |n| taken.contains(n)), "B.NEF");
        assert_eq!(free_name("A.NEF", "DCIM/101/A.NEF", |n| taken.contains(n)), "A_101.NEF");
        assert_eq!(free_name("A.NEF", "DCIM/100/A.NEF", |n| taken.contains(n)), "A_100_2.NEF");
    }
}
