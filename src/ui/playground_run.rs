//! Sorting for real, in the playground.
//!
//! These drive the sort screen through the headless harness and let it move real files, so
//! they run only against a directory whose path names it a playground, never a share. The
//! playground's state is backed up the first time (every card's manifest and sort log, every
//! thumbnail, which asset folders existed) and each run starts by putting that back, so the
//! runs are repeatable. `playground_reset` puts it back without sorting anything.
//!
//! ```text
//! PHASE_PLAYGROUND_SORT=E:\tmp\PHASE_playground PHASE_VISUAL_OUT=<dir> \
//!     cargo test --release playground_ -- --ignored --nocapture --test-threads 1
//! ```

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use super::visual::{resumed_sandbox_state, sandbox_state, Harness};
use super::AssetType;
use crate::ingest::manifest::Manifest;
use crate::sort::group::NodeKey;
use crate::sort::job::{SortPlan, SORT_LOG_NAME};
use crate::ui::sort::Load;

const BACKUP: &str = "sort_test_backup";

fn playground() -> Option<PathBuf> {
    let dir = PathBuf::from(std::env::var_os("PHASE_PLAYGROUND_SORT")?);
    let text = dir.to_string_lossy().to_lowercase();
    assert!(text.contains("playground"), "{} does not look like a playground", dir.display());
    assert!(!text.starts_with("p:") && !text.starts_with(r"\\") && !text.starts_with("//"), "refusing a share: {}", dir.display());
    assert!(dir.join("_INGEST").is_dir() && dir.join("notion").is_dir(), "{} has no _INGEST and notion", dir.display());
    Some(dir)
}

fn out_dir(name: &str) -> PathBuf {
    std::env::var_os("PHASE_VISUAL_OUT")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target").join("visual"))
        .join(name)
}

fn card_dirs(dir: &Path) -> Vec<PathBuf> {
    crate::sort::discover(&dir.join("_INGEST")).into_iter().map(|card| card.dir).collect()
}

fn dirs_under(root: &Path, out: &mut BTreeSet<PathBuf>) {
    for entry in std::fs::read_dir(root).into_iter().flatten().flatten() {
        if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            out.insert(entry.path());
            dirs_under(&entry.path(), out);
        }
    }
}

fn files_under(root: &Path, out: &mut BTreeSet<PathBuf>) {
    for entry in std::fs::read_dir(root).into_iter().flatten().flatten() {
        if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            files_under(&entry.path(), out);
        } else {
            out.insert(entry.path());
        }
    }
}

fn hash(path: &Path) -> String {
    let mut hasher = blake3::Hasher::new();
    hasher.update_reader(std::fs::File::open(path).unwrap()).unwrap();
    hasher.finalize().to_hex().to_string()
}

/// Take the backup, the first time only: later runs must restore the untouched state, not
/// whatever the last run left.
fn backup(dir: &Path) {
    let backup = dir.join(BACKUP);
    if backup.join("done").exists() {
        return;
    }
    let _ = std::fs::remove_dir_all(&backup);
    for card in card_dirs(dir) {
        let name = card.file_name().unwrap();
        let into = backup.join(name);
        std::fs::create_dir_all(&into).unwrap();
        let manifest_path = Manifest::path_in(&card);
        std::fs::copy(&manifest_path, into.join(manifest_path.file_name().unwrap())).unwrap();
        if card.join(SORT_LOG_NAME).exists() {
            std::fs::copy(card.join(SORT_LOG_NAME), into.join(SORT_LOG_NAME)).unwrap();
        }
        for entry in Manifest::load(&card).entries.values() {
            if let Some(thumb) = &entry.thumb {
                let from = card.join(thumb);
                if from.exists() {
                    let to = into.join(thumb);
                    std::fs::create_dir_all(to.parent().unwrap()).unwrap();
                    std::fs::copy(&from, &to).unwrap();
                }
            }
        }
    }
    let mut dirs = BTreeSet::new();
    dirs_under(&dir.join("Assets"), &mut dirs);
    std::fs::write(backup.join("asset_dirs.json"), serde_json::to_string_pretty(&dirs).unwrap()).unwrap();
    let mut files = BTreeSet::new();
    files_under(&dir.join("Assets"), &mut files);
    std::fs::write(backup.join("asset_files.json"), serde_json::to_string_pretty(&files).unwrap()).unwrap();
    std::fs::write(backup.join("done"), b"").unwrap();
    println!("backed up the playground to {}", backup.display());
}

/// Put every sorted file back where ingest left it and restore the backup.
fn reset(dir: &Path) {
    let backup = dir.join(BACKUP);
    assert!(backup.join("done").exists(), "no backup to reset to");
    let prod = dir.join("Assets");
    let mut returned = 0;
    let mut removed = 0;
    for card in card_dirs(dir) {
        let manifest = Manifest::load(&card);
        let mut destinations: BTreeMap<String, Vec<String>> = manifest
            .entries
            .iter()
            .filter(|(_, entry)| !entry.sorted_to.is_empty())
            .map(|(rel, entry)| (rel.clone(), entry.sorted_to.clone()))
            .collect();
        // A run killed before its manifest heard still logged each move first.
        if let Ok(log) = std::fs::read_to_string(card.join(SORT_LOG_NAME)) {
            for line in log.lines() {
                let Some((_, rest)) = line.split_once(" moved ") else { continue };
                let Some((rel, destination)) = rest.split_once(" → ") else { continue };
                let destination = destination.split(" (").next().unwrap_or(destination).trim().to_string();
                destinations.entry(rel.trim().to_string()).or_insert_with(|| vec![destination]);
            }
        }
        for (rel, sorted_to) in &destinations {
            let Some(entry) = manifest.entries.get(rel) else { continue };
            let home = card.join(rel);
            let (first, copies) = sorted_to.split_first().unwrap();
            let primary = prod.join(first);
            if !home.exists() && primary.exists() {
                std::fs::rename(&primary, &home).unwrap();
                returned += 1;
            }
            for copy in copies {
                let path = prod.join(copy);
                if path.exists() && std::fs::metadata(&path).unwrap().len() == entry.dst_size {
                    std::fs::remove_file(&path).unwrap();
                    removed += 1;
                }
            }
        }
        let saved = backup.join(card.file_name().unwrap());
        let manifest_path = Manifest::path_in(&card);
        std::fs::copy(saved.join(manifest_path.file_name().unwrap()), &manifest_path).unwrap();
        if saved.join(SORT_LOG_NAME).exists() {
            std::fs::copy(saved.join(SORT_LOG_NAME), card.join(SORT_LOG_NAME)).unwrap();
        } else {
            let _ = std::fs::remove_file(card.join(SORT_LOG_NAME));
        }
        for entry in Manifest::load(&card).entries.values() {
            if let Some(thumb) = &entry.thumb {
                let (from, to) = (saved.join(thumb), card.join(thumb));
                if from.exists() && !to.exists() {
                    std::fs::create_dir_all(to.parent().unwrap()).unwrap();
                    std::fs::copy(&from, &to).unwrap();
                }
            }
        }
    }
    // A copy made just before a run was killed is in no manifest. Anything new under Assets
    // that is an ingested file by name and size, or a half-made copy, came from a sort.
    let known: BTreeSet<PathBuf> = serde_json::from_str(&std::fs::read_to_string(backup.join("asset_files.json")).unwrap()).unwrap();
    let mut ingested: BTreeSet<(String, u64)> = BTreeSet::new();
    for card in card_dirs(dir) {
        for (rel, entry) in Manifest::load(&card).entries {
            ingested.insert((rel.rsplit('/').next().unwrap().to_string(), entry.dst_size));
        }
    }
    let mut now_files = BTreeSet::new();
    files_under(&prod, &mut now_files);
    for path in now_files.difference(&known) {
        let name = path.file_name().unwrap().to_string_lossy().to_string();
        let size = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
        let stem_match = ingested.iter().any(|(ingested_name, ingested_size)| {
            *ingested_size == size && {
                // Renamed on arrival: `DJI_0006_102MEDIA.DNG` for `DJI_0006.DNG`.
                let (stem, ext) = ingested_name.rsplit_once('.').unwrap_or((ingested_name, ""));
                name == *ingested_name || (name.starts_with(&format!("{stem}_")) && name.ends_with(&format!(".{ext}")))
            }
        });
        if name.ends_with(".partial") || stem_match {
            std::fs::remove_file(path).unwrap();
            removed += 1;
        } else {
            println!("left {} alone: not from a sort", path.display());
        }
    }
    // Folders the runs made, deepest first, only once empty: anything else in them stays.
    let before: BTreeSet<PathBuf> = serde_json::from_str(&std::fs::read_to_string(backup.join("asset_dirs.json")).unwrap()).unwrap();
    let mut now = BTreeSet::new();
    dirs_under(&prod, &mut now);
    let mut made: Vec<&PathBuf> = now.difference(&before).collect();
    made.sort_by_key(|path| std::cmp::Reverse(path.components().count()));
    for path in made {
        for entry in std::fs::read_dir(path).into_iter().flatten().flatten() {
            if entry.path().extension().is_some_and(|ext| ext == "partial") {
                std::fs::remove_file(entry.path()).unwrap();
            }
        }
        let _ = std::fs::remove_dir(path);
    }
    println!("reset the playground: {returned} files back in _INGEST, {removed} copies removed");
}

fn open(h: &mut Harness) {
    h.state.start_sort_count();
    assert!(h.until(60.0, |s| s.sort.unsorted.is_some()), "the unsorted count never arrived");
    h.settle(2);
    let open = *h.state.sort.geometry.buttons.get("sort_ingests").expect("the SORT INGESTS button");
    h.click(open.center());
    assert!(h.until(300.0, |s| matches!(s.sort.load, Load::Ready)), "the sort screen never loaded");
    h.settle(3);
    h.state.sort.suggestions = None;
    h.settle(1);
}

fn button(h: &Harness, name: &str) -> egui::Rect {
    *h.state.sort.geometry.buttons.get(name).unwrap_or_else(|| panic!("no {name} button on screen"))
}

fn page_of(h: &Harness, slug: &str) -> String {
    h.state
        .sort
        .cards
        .iter()
        .find(|card| h.state.sort.name_of(card) == slug)
        .unwrap_or_else(|| panic!("no card {slug}"))
        .page_id
        .clone()
}

/// The node a file's row is drawn as: its set, or its session when that has only one.
fn node_of(h: &Harness, id: &crate::sort::FileId) -> NodeKey {
    let sort = &h.state.sort;
    let index = sort.files.iter().position(|f| &f.id == id).unwrap_or_else(|| panic!("{id:?} is not waiting"));
    for session in &sort.tree.sessions {
        for set in &session.sets {
            if set.files().any(|i| i == index) {
                return if session.sets.len() > 1 { set.key.clone() } else { session.key.clone() };
            }
        }
    }
    unreachable!()
}

/// Every drawn node with nothing connected, smallest first.
fn free_nodes(h: &Harness) -> Vec<(NodeKey, usize)> {
    let sort = &h.state.sort;
    let mut out = Vec::new();
    for session in &sort.tree.sessions {
        if session.sets.len() == 1 {
            if sort.session.cards_for(&sort.tree, &session.key).is_empty() {
                out.push((session.key.clone(), session.file_count()));
            }
        } else {
            for set in &session.sets {
                if sort.session.cards_for(&sort.tree, &set.key).is_empty() {
                    out.push((set.key.clone(), set.file_count()));
                }
            }
        }
    }
    out.sort_by_key(|(_, count)| *count);
    out
}

/// Leave only the connections `keep` says to.
fn keep_only(h: &mut Harness, keep: impl Fn(&str) -> bool) {
    let drop: Vec<(NodeKey, String)> = h
        .state
        .sort
        .session
        .connections
        .iter()
        .filter(|c| !keep(&c.page_id))
        .map(|c| (c.node.clone(), c.page_id.clone()))
        .collect();
    for (node, page) in drop {
        h.state.sort.disconnect(&node, &page);
    }
    h.state.sort.suggestions = None;
}

/// Click Sort files and then Sort, and return the plan the dialog showed. `before` sees
/// the plan first.
fn sort_through_the_dialog(h: &mut Harness, name: &str, before: impl FnOnce(&SortPlan)) -> SortPlan {
    h.settle(2);
    let sort = button(h, "sort_files");
    h.click(sort.center());
    h.settle(3);
    println!("{}", h.snapshot(&format!("{name}_confirm")).display());
    let plan = h.state.sort.confirm.as_ref().expect("the confirm dialog").plan.clone();
    before(&plan);
    let go = button(h, "sort_sort");
    h.click(go.center());
    plan
}

fn wait_for_sort(h: &mut Harness) {
    assert!(
        h.until(1800.0, |s| s.sort.job.is_none() && matches!(s.sort.load, Load::Ready)),
        "the sort never finished"
    );
    h.settle(3);
}

/// Every file in `plan` is where the manifest says, with nothing left behind, and every copy
/// (and one move in ten) hashes to what ingest verified.
fn check_sorted(plan: &SortPlan) {
    let mut manifests: BTreeMap<String, Manifest> = BTreeMap::new();
    for (index, file) in plan.files.iter().enumerate() {
        let manifest = manifests
            .entry(file.file.card.clone())
            .or_insert_with(|| Manifest::load(&plan.ingest_root.join(&file.file.card)));
        let entry = &manifest.entries[&file.file.rel];
        assert!(!file.src.exists(), "{} is still in _INGEST", file.file.rel);
        assert!(!entry.sorted_to.is_empty(), "{} was not recorded as sorted", file.file.rel);
        for (k, rel) in entry.sorted_to.iter().enumerate() {
            let path = plan.prod_root.join(rel);
            let size = std::fs::metadata(&path).unwrap_or_else(|_| panic!("{} is missing", path.display())).len();
            assert_eq!(size, file.size, "{}", path.display());
            if k > 0 || index % 10 == 0 {
                assert_eq!(hash(&path), file.blake3, "{} does not match what was ingested", path.display());
            }
        }
        if let Some(thumb) = &file.thumb {
            assert!(!thumb.exists(), "{}'s thumbnail outlived it", file.file.rel);
        }
    }
}

fn raw(dir: &Path, slug: &str) -> PathBuf {
    dir.join("Assets").join(AssetType::Hdris.folder()).join(slug).join("raw")
}

fn names_in(path: &Path) -> BTreeSet<String> {
    std::fs::read_dir(path)
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().to_string())
        .collect()
}

#[test]
#[ignore = "moves real files in a playground (PHASE_PLAYGROUND_SORT)"]
fn playground_reset() {
    let Some(dir) = playground() else {
        println!("set PHASE_PLAYGROUND_SORT");
        return;
    };
    backup(&dir);
    reset(&dir);
}

/// A plain move, a node going to two cards (copied, then moved), two files of one name
/// landing in one asset, a raw folder that already has files, and a Notion rename.
#[test]
#[ignore = "moves real files in a playground (PHASE_PLAYGROUND_SORT)"]
fn playground_sort_end_to_end() {
    let Some(dir) = playground() else {
        println!("set PHASE_PLAYGROUND_SORT");
        return;
    };
    backup(&dir);
    reset(&dir);
    let out = out_dir("playground_e2e");
    let _ = std::fs::remove_dir_all(&out);
    std::fs::create_dir_all(&out).unwrap();
    std::env::set_var("PHASE_SORT_SESSION_FILE", out.join("sort_session.json"));
    let mut h = Harness::new(sandbox_state(&dir, &out), egui::vec2(1400.0, 860.0), out.clone());
    open(&mut h);
    let unsorted_before = h.state.sort.unsorted.unwrap();

    let winburg = page_of(&h, "winburg_aerial");
    let onze = page_of(&h, "onze_rust_sunrise");
    let target = page_of(&h, "bloemfontein_n1_aerial");
    assert!(h.state.sort.session.connections.iter().any(|c| c.page_id == winburg), "winburg_aerial should connect itself");
    assert!(h.state.sort.session.connections.iter().any(|c| c.page_id == onze), "onze_rust_sunrise should connect itself");
    keep_only(&mut h, |page| page == winburg || page == onze);

    // The two DJI_0006.DNG from either side of the number wrap, to one card.
    let wrap = ["DCIM/101MEDIA", "DCIM/102MEDIA"].map(|folder| crate::sort::FileId {
        card: "256GB_48b9c9".into(),
        rel: format!("{folder}/DJI_0006.DNG"),
    });
    let wrap_nodes: Vec<NodeKey> = wrap.iter().map(|id| node_of(&h, id)).collect();
    assert_ne!(wrap_nodes[0], wrap_nodes[1]);
    for node in &wrap_nodes {
        for page in h.state.sort.session.cards_for(&h.state.sort.tree, node) {
            h.state.sort.disconnect(node, &page);
        }
        h.state.sort.connect(node.clone(), target.clone());
    }
    // A small free node, to both of the others.
    let (shared, shared_count) = free_nodes(&h).into_iter().find(|(key, count)| *count >= 3 && !wrap_nodes.contains(key)).unwrap();
    h.state.sort.connect(shared.clone(), winburg.clone());
    h.state.sort.connect(shared.clone(), onze.clone());
    h.state.sort.suggestions = None;
    // Something to see survive a restart: a split nobody sorts.
    let (split_node, _) = free_nodes(&h).into_iter().rev().find(|(_, count)| *count >= 40).unwrap();
    let split_files = h.state.sort.tree.node_files(&split_node);
    let cut_at = h.state.sort.files[split_files[split_files.len() / 2]].id.clone();
    h.state.sort.split(&split_node, cut_at.clone());
    h.state.sort.suggestions = None;
    h.settle(3);

    let plan = sort_through_the_dialog(&mut h, "e2e", |_| {});
    let slugs: BTreeSet<String> = plan.cards.iter().map(|card| card.slug.clone()).collect();
    assert_eq!(
        slugs,
        ["winburg_aerial", "onze_rust_sunrise", "bloemfontein_n1_aerial"].map(String::from).into()
    );
    let copies = plan.files.iter().filter(|f| f.cards.len() == 2).count();
    assert_eq!(copies, shared_count);
    wait_for_sort(&mut h);
    println!("{}", h.snapshot("e2e_after").display());
    println!("{}", h.state.sort.result.clone().unwrap_or_default());

    check_sorted(&plan);
    let onze_raw = names_in(&raw(&dir, "onze_rust_sunrise"));
    for earlier in ["EARLIER_1.NEF", "EARLIER_2.NEF", "EARLIER_3.NEF"] {
        assert!(onze_raw.contains(earlier), "{earlier} was disturbed");
    }
    let target_raw = names_in(&raw(&dir, "bloemfontein_n1_aerial"));
    assert!(target_raw.contains("DJI_0006.DNG"), "{target_raw:?}");
    assert!(
        target_raw.contains("DJI_0006_101MEDIA.DNG") || target_raw.contains("DJI_0006_102MEDIA.DNG"),
        "the second DJI_0006.DNG was not renamed: {target_raw:?}"
    );
    let fixture: crate::notion::AssetList =
        serde_json::from_str(&std::fs::read_to_string(out.join("playground").join("notion").join("hdris.json")).unwrap()).unwrap();
    let renamed = fixture.assets.iter().find(|asset| asset.page_id == winburg).unwrap();
    assert_eq!(renamed.slug, "winburg_aerial", "Winburg drone was not renamed in the fixture");
    let log = std::fs::read_to_string(dir.join("_INGEST").join(&plan.files[0].file.card).join(SORT_LOG_NAME)).unwrap();
    assert!(log.contains(" moved ") && log.contains("(Walkthrough)"));

    // The tree no longer offers what was sorted, and the header count went down by as much.
    h.state.start_sort_count();
    assert!(h.until(60.0, |s| s.sort.count_rx.is_none()));
    let unsorted_after = h.state.sort.unsorted.unwrap();
    assert_eq!(unsorted_before - unsorted_after, plan.files.len());
    let moved: BTreeSet<_> = plan.files.iter().map(|f| f.file.clone()).collect();
    assert!(h.state.sort.files.iter().all(|f| !moved.contains(&f.id)));

    // PHASE restarted: the split is still there.
    drop(h);
    let mut again = Harness::new(resumed_sandbox_state(&dir, &out), egui::vec2(1400.0, 860.0), out.clone());
    open(&mut again);
    assert!(again.state.sort.session.overrides.cuts.contains(&cut_at), "the split did not survive a restart");
    assert!(again.state.sort.tree.contains(&NodeKey::Set(cut_at.clone())), "the split is not in the tree");
    println!("{}", again.snapshot("e2e_restarted").display());
    println!(
        "sorted {} files into {} assets, {copies} copied; {unsorted_after} left",
        plan.files.len(),
        plan.cards.len()
    );
}

/// The half of the kill test that gets killed: set up a slow sort (every file also copied
/// to a second card) and run it until the parent pulls the plug.
#[test]
#[ignore = "run by playground_sort_survives_being_killed"]
fn playground_child_sort() {
    if std::env::var_os("PHASE_PLAYGROUND_CHILD").is_none() {
        return;
    }
    let dir = playground().unwrap();
    let out = out_dir("playground_killed");
    let mut h = Harness::new(sandbox_state(&dir, &out), egui::vec2(1400.0, 860.0), out.clone());
    open(&mut h);
    let dawn = page_of(&h, "unnamed_road_overpass_dawn");
    let second = page_of(&h, "leeuwberg_dawn_aerial");
    keep_only(&mut h, |page| page == dawn);
    let node = h.state.sort.session.connections.iter().find(|c| c.page_id == dawn).expect("the dawn connection").node.clone();
    h.state.sort.connect(node, second);
    h.state.sort.suggestions = None;
    let plan = sort_through_the_dialog(&mut h, "killed", |plan| {
        let listing: String = plan.files.iter().map(|f| format!("{}\n", f.file.rel)).collect();
        std::fs::write(out.join("child_plan.txt"), listing).unwrap();
    });
    println!("child: sorting {} files", plan.files.len());
    wait_for_sort(&mut h);
    println!("child: finished before it was killed");
}

/// Kill PHASE part way through a sort, start it again, and finish: nothing lost, nothing
/// sorted twice, and the connection still there for the files that were left.
#[test]
#[ignore = "moves real files in a playground (PHASE_PLAYGROUND_SORT)"]
fn playground_sort_survives_being_killed() {
    let Some(dir) = playground() else {
        println!("set PHASE_PLAYGROUND_SORT");
        return;
    };
    backup(&dir);
    reset(&dir);
    let out = out_dir("playground_killed");
    let _ = std::fs::remove_dir_all(&out);
    std::fs::create_dir_all(&out).unwrap();
    let session_file = out.join("sort_session.json");

    // Moves are logged before they happen, so the logs say how far the child got.
    let logs: Vec<PathBuf> = card_dirs(&dir).into_iter().map(|card| card.join(SORT_LOG_NAME)).collect();
    let moved_lines = |logs: &[PathBuf]| -> usize {
        logs.iter()
            .map(|log| std::fs::read_to_string(log).map(|text| text.matches(" moved ").count()).unwrap_or(0))
            .sum()
    };
    let before = moved_lines(&logs);
    let mut child = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["ui::playground_run::playground_child_sort", "--exact", "--ignored", "--nocapture"])
        .env("PHASE_PLAYGROUND_CHILD", "1")
        .env("PHASE_SORT_SESSION_FILE", &session_file)
        .spawn()
        .unwrap();
    let started = Instant::now();
    loop {
        let moved = moved_lines(&logs) - before;
        if moved >= 15 {
            child.kill().unwrap();
            let _ = child.wait();
            println!("killed the sort after {moved} moves, {:.1}s in", started.elapsed().as_secs_f64());
            break;
        }
        if let Some(status) = child.try_wait().unwrap() {
            panic!("the child finished ({status}) before it could be killed");
        }
        assert!(started.elapsed() < Duration::from_secs(900), "the child never got going");
        std::thread::sleep(Duration::from_millis(20));
    }
    let planned: Vec<String> = std::fs::read_to_string(out.join("child_plan.txt")).unwrap().lines().map(String::from).collect();

    // Started again.
    std::env::set_var("PHASE_SORT_SESSION_FILE", &session_file);
    let mut h = Harness::new(resumed_sandbox_state(&dir, &out), egui::vec2(1400.0, 860.0), out.clone());
    open(&mut h);
    let dawn = page_of(&h, "unnamed_road_overpass_dawn");
    let second = page_of(&h, "leeuwberg_dawn_aerial");
    let waiting: Vec<_> = h.state.sort.files.iter().filter(|f| planned.contains(&f.id.rel)).map(|f| f.id.clone()).collect();
    let done = planned.len() - waiting.len();
    println!("after the restart: {done} of {} were already sorted, {} waiting", planned.len(), waiting.len());
    assert!(done >= 15 && !waiting.is_empty());
    // Both connections followed the files still waiting.
    for page in [&dawn, &second] {
        let connection = h.state.sort.session.connections.iter().find(|c| &c.page_id == page).expect("a connection lost in the restart");
        let files = h.state.sort.tree.node_files(&connection.node);
        assert_eq!(files.len(), waiting.len(), "the connection does not cover the files left");
    }
    println!("{}", h.snapshot("killed_restarted").display());
    // The matcher may have grown sure of something new since; this test is about the rest.
    for extra in h.state.sort.session.connections.iter().filter(|c| c.page_id != dawn && c.page_id != second) {
        println!("new since the restart: {:?} to {}", extra.node, extra.page_id);
    }
    keep_only(&mut h, |page| page == dawn || page == second);

    let plan = sort_through_the_dialog(&mut h, "killed_again", |_| {});
    assert_eq!(plan.files.len(), waiting.len());
    wait_for_sort(&mut h);
    println!("{}", h.state.sort.result.clone().unwrap_or_default());
    check_sorted(&plan);

    // Every planned file is in both assets exactly once, and nothing half-copied is left.
    for slug in ["unnamed_road_overpass_dawn", "leeuwberg_dawn_aerial"] {
        let names = names_in(&raw(&dir, slug));
        assert!(names.iter().all(|name| !name.ends_with(".partial")), "{slug} has a partial copy: {names:?}");
        assert_eq!(names.len(), planned.len(), "{slug} holds {} files, not {}", names.len(), planned.len());
        for rel in &planned {
            let name = rel.rsplit('/').next().unwrap();
            assert!(names.contains(name), "{name} is missing from {slug}");
        }
    }
    let card_dir = card_dirs(&dir)
        .into_iter()
        .find(|card| Manifest::load(card).entries.contains_key(&planned[0]))
        .unwrap();
    let manifest = Manifest::load(&card_dir);
    for rel in &planned {
        let entry = &manifest.entries[rel];
        assert_eq!(entry.sorted_to.len(), 2, "{rel} is not recorded in both assets: {:?}", entry.sorted_to);
        assert!(!card_dir.join(rel).exists(), "{rel} is still in _INGEST");
        let primary = dir.join("Assets").join(&entry.sorted_to[0]);
        assert_eq!(std::fs::metadata(&primary).unwrap().len(), entry.dst_size);
    }
}
