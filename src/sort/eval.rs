//! Replays a real trip against the photographers' own pre-sort, to measure grouping and
//! matching rather than guess at them.
//!
//! `cargo test --release sort::eval -- --ignored --nocapture`
//!
//! Reads, never writes, the ingest folder (`PHASE_SORT_EVAL_INGEST`, default `P:\_INGEST`)
//! and the pre-sort file tree (`PHASE_SORT_EVAL_PRESORT`, default `T:\laptop_filetree.json`,
//! as written by `rclone lsjson`). Capture details are cached under `target\` so a second
//! run does not re-read ten thousand headers off the NAS. Cards come from PHASE's own
//! Notion cache; `PHASE_SORT_EVAL_CREATED` can point at a `{page_id: {created}}` JSON to
//! fill in creation times for a cache written before PHASE fetched them.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use super::group::{build, NodeKey, Overrides, Tree};
use super::matcher::{self, Card, Link, NodeInfo};
use super::shots::{self, Progress};
use super::SortFile;
use crate::ingest::exif::Shot;
use crate::notion::AssetList;
use crate::ui::AssetType;

fn env_path(name: &str, default: &str) -> PathBuf {
    std::env::var(name).map(PathBuf::from).unwrap_or_else(|_| PathBuf::from(default))
}

/// Load the trip, reading headers through a local cache.
fn load_trip() -> Vec<SortFile> {
    let ingest = env_path("PHASE_SORT_EVAL_INGEST", r"P:\_INGEST");
    let cache_path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target").join("sort-eval-shots.json");
    let cache: HashMap<String, Shot> = std::fs::read_to_string(&cache_path)
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default();
    let fresh = Mutex::new(HashMap::new());
    let read = |path: &Path| -> Option<Shot> {
        let key = path.to_string_lossy().to_string();
        if let Some(shot) = cache.get(&key) {
            return Some(shot.clone());
        }
        let shot = shots::read_from_disk(path)?;
        fresh.lock().unwrap().insert(key, shot.clone());
        Some(shot)
    };
    let cards = super::discover(&ingest);
    let loaded = shots::load(cards, &Progress::default(), &read, false);
    let fresh = fresh.into_inner().unwrap();
    if !fresh.is_empty() {
        let mut all = cache;
        all.extend(fresh);
        let _ = std::fs::write(&cache_path, serde_json::to_string(&all).unwrap());
    }
    loaded.files
}

/// The pre-sort folder each file landed in, by (upper-cased name, size).
fn presort_labels() -> HashMap<(String, u64), Vec<String>> {
    let path = env_path("PHASE_SORT_EVAL_PRESORT", r"T:\laptop_filetree.json");
    let bytes = std::fs::read(path).expect("pre-sort file tree");
    let words: Vec<u16> = bytes[2..].chunks_exact(2).map(|p| u16::from_le_bytes([p[0], p[1]])).collect();
    let text = String::from_utf16_lossy(&words);
    let mut out: HashMap<(String, u64), Vec<String>> = HashMap::new();
    let mut rest = text.trim();
    while !rest.is_empty() {
        let mut stream = serde_json::Deserializer::from_str(rest).into_iter::<serde_json::Value>();
        let Some(Ok(value)) = stream.next() else {
            break;
        };
        let used = stream.byte_offset();
        rest = rest[used..].trim_start();
        for entry in value.as_array().into_iter().flatten() {
            if entry["IsDir"].as_bool() == Some(true) {
                continue;
            }
            let path = entry["Path"].as_str().unwrap_or_default();
            let Some((folder, name)) = path.rsplit_once('/') else {
                continue;
            };
            // The pre-sort has copies in two trees; fold them together.
            let folder = folder
                .replace("Drone/102MEDIA/", "HDRI/")
                .replace("Sony/", "textures/")
                .replace("onzo_rust", "onze_rust");
            let asset = ["/Lamp", "/lamp", "/HDRI", "/higher", "/lower"]
                .iter()
                .fold(folder, |acc, suffix| acc.replace(suffix, ""));
            let size = entry["Size"].as_u64().unwrap_or(0);
            let labels = out.entry((name.to_uppercase(), size)).or_default();
            if !labels.contains(&asset) {
                labels.push(asset);
            }
        }
    }
    out
}

fn normalise(name: &str) -> String {
    super::slug::suggested_slug(name).replace("aerial", "drone")
}

fn similarity(a: &str, b: &str) -> f64 {
    let (a, b): (Vec<char>, Vec<char>) = (a.chars().collect(), b.chars().collect());
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.iter().enumerate() {
        let mut previous = row[0];
        row[0] = i + 1;
        for (j, cb) in b.iter().enumerate() {
            let substitution = previous + usize::from(ca != cb);
            previous = row[j + 1];
            row[j + 1] = substitution.min(row[j] + 1).min(row[j + 1] + 1);
        }
    }
    1.0 - row[b.len()] as f64 / a.len().max(b.len()).max(1) as f64
}

fn load_cards() -> Vec<Card> {
    let created: HashMap<String, String> = std::env::var("PHASE_SORT_EVAL_CREATED")
        .ok()
        .and_then(|path| std::fs::read_to_string(path).ok())
        .and_then(|text| serde_json::from_str::<HashMap<String, serde_json::Value>>(&text).ok())
        .map(|map| {
            map.into_iter()
                .filter_map(|(id, value)| Some((id, value["created"].as_str()?.to_string())))
                .collect()
        })
        .unwrap_or_default();
    let mut lists = Vec::new();
    for asset_type in [AssetType::Hdris, AssetType::Textures] {
        let mut list: AssetList = crate::cache::load(asset_type.cache_name()).expect("Notion cache");
        for asset in &mut list.assets {
            if asset.created_time.is_none() {
                asset.created_time = created.get(&asset.page_id).cloned();
            }
        }
        lists.push((asset_type, list));
    }
    let refs: Vec<(AssetType, &AssetList)> = lists.iter().map(|(t, l)| (*t, l)).collect();
    // Cards from earlier trips have nothing on these cards; they only add noise.
    matcher::to_do_cards(&refs)
        .into_iter()
        .filter(|card| card.created.is_some_and(|c| c > super::parse_iso_utc("2026-09-01T00:00:00Z").unwrap()))
        .collect()
}

struct Truth {
    /// Each file's pre-sort asset, when it has exactly one.
    file_asset: Vec<Option<String>>,
    /// Pre-sort asset → card page id.
    card_for: HashMap<String, String>,
}

fn truth(files: &[SortFile], cards: &[Card]) -> Truth {
    let labels = presort_labels();
    let file_asset: Vec<Option<String>> = files
        .iter()
        .map(|file| {
            let hits = labels.get(&(file.name().to_uppercase(), file.size))?;
            (hits.len() == 1).then(|| hits[0].clone())
        })
        .collect();
    let mut card_for = HashMap::new();
    let assets: HashSet<&String> = file_asset.iter().flatten().collect();
    for asset in assets {
        let leaf = asset.rsplit('/').next().unwrap_or(asset);
        if matches!(leaf, "drone" | "New folder" | "360Drone" | "Nikon") {
            continue;
        }
        let best = cards
            .iter()
            .map(|card| (similarity(&normalise(leaf), &normalise(&card.title)), card))
            .max_by(|a, b| a.0.total_cmp(&b.0));
        if let Some((score, card)) = best {
            if score >= 0.6 {
                card_for.insert(asset.clone(), card.page_id.clone());
            }
        }
    }
    Truth { file_asset, card_for }
}

/// The card a node's files belong to according to the pre-sort, if 60% of them agree.
fn node_truth(tree: &Tree, truth: &Truth, key: &NodeKey) -> Option<String> {
    let members = tree.node_files(key);
    let mut counts: BTreeMap<&String, usize> = BTreeMap::new();
    for index in &members {
        if let Some(asset) = &truth.file_asset[*index] {
            if let Some(card) = truth.card_for.get(asset) {
                *counts.entry(card).or_default() += 1;
            }
        }
    }
    let (card, count) = counts.into_iter().max_by_key(|(_, count)| *count)?;
    (count * 10 >= members.len() * 6).then(|| card.clone())
}

fn grade(tree: &Tree, truth: &Truth, proposals: &[(NodeKey, String)]) -> (usize, usize, usize) {
    let mut result = (0, 0, 0);
    for (node, page_id) in proposals {
        match node_truth(tree, truth, node) {
            Some(card) if &card == page_id => result.0 += 1,
            Some(_) => result.1 += 1,
            None => result.2 += 1,
        }
    }
    result
}

#[test]
#[ignore = "replays a real trip from the NAS"]
fn evaluate_grouping_against_the_presort() {
    let files = load_trip();
    let cards = load_cards();
    let truth = truth(&files, &cards);
    let tree = build(&files, &Overrides::default());
    println!(
        "{} files, {} bodies, {} sessions, {} sets",
        files.len(),
        tree.bodies.len(),
        tree.sessions.len(),
        tree.sessions.iter().map(|s| s.sets.len()).sum::<usize>()
    );
    for body in &tree.bodies {
        println!("  body {} (aerial: {})", body.name, body.aerial);
    }

    // How many pre-sort assets come out as one node, or as consecutive sets of one session.
    let mut members: HashMap<(&String, usize), HashSet<usize>> = HashMap::new();
    for session in &tree.sessions {
        for index in session.files() {
            if let Some(asset) = &truth.file_asset[index] {
                members.entry((asset, session.body)).or_default().insert(index);
            }
        }
    }
    let f1 = |a: &HashSet<usize>, b: &HashSet<usize>| 2.0 * a.intersection(b).count() as f64 / (a.len() + b.len()) as f64;
    let (mut as_session, mut as_set, mut as_sets, mut missed) = (0, 0, 0, Vec::new());
    for ((asset, _), wanted) in &members {
        if wanted.len() < 5 {
            continue;
        }
        let session_fit = tree
            .sessions
            .iter()
            .map(|s| f1(wanted, &s.files().collect()))
            .fold(0.0, f64::max);
        if session_fit >= 0.97 {
            as_session += 1;
            continue;
        }
        let set_fit = tree
            .sessions
            .iter()
            .flat_map(|s| s.sets.iter())
            .map(|set| f1(wanted, &set.files().collect()))
            .fold(0.0, f64::max);
        if set_fit >= 0.97 {
            as_set += 1;
            continue;
        }
        let sets_fit = tree
            .sessions
            .iter()
            .map(|s| {
                let chosen: HashSet<usize> = s
                    .sets
                    .iter()
                    .filter(|set| {
                        let set_files: Vec<usize> = set.files().collect();
                        set_files.iter().filter(|i| wanted.contains(i)).count() * 2 > set_files.len()
                    })
                    .flat_map(|set| set.files())
                    .collect();
                if chosen.is_empty() { 0.0 } else { f1(wanted, &chosen) }
            })
            .fold(0.0, f64::max);
        if sets_fit >= 0.97 {
            as_sets += 1;
        } else {
            missed.push(asset.as_str());
        }
    }
    missed.sort();
    println!(
        "pre-sort assets (per camera, 5+ files): {} as a session, {} as a set, {} as several sets, {} not ({:?})",
        as_session,
        as_set,
        as_sets,
        missed.len(),
        missed
    );
}

/// The header reader against exiftool, file by file: `PHASE_SORT_EVAL_INGEST` holds the
/// files, and the harness cache (seeded from `exiftool -json -n`) the expected values.
#[test]
#[ignore = "reads real files"]
fn capture_details_match_exiftool() {
    let ingest = env_path("PHASE_SORT_EVAL_INGEST", r"P:\_INGEST");
    let cache_path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target").join("sort-eval-shots.json");
    let expected: HashMap<String, Shot> = serde_json::from_str(&std::fs::read_to_string(cache_path).unwrap()).unwrap();
    let (mut checked, mut mismatched) = (0, 0);
    for (key, want) in expected.iter().step_by(37) {
        let rest = key.trim_start_matches(r"P:\_INGEST\");
        let path = ingest.join(rest);
        let Ok(got) = crate::ingest::exif::read_shot(&path) else {
            continue;
        };
        checked += 1;
        let close = |a: Option<f64>, b: Option<f64>| match (a, b) {
            (Some(a), Some(b)) => (a - b).abs() <= 1e-6 * a.abs().max(1.0),
            (None, None) => true,
            _ => false,
        };
        let problems: Vec<&str> = [
            (got.date_time_original == want.date_time_original, "time"),
            (got.subsec.as_deref().map(|s| s.trim_start_matches('0')) == want.subsec.as_deref().map(|s| s.trim_start_matches('0')), "subsec"),
            (got.offset == want.offset, "offset"),
            (close(got.exposure_time, want.exposure_time), "shutter"),
            (close(got.f_number, want.f_number), "aperture"),
            (got.iso == want.iso, "iso"),
            (got.serial == want.serial, "serial"),
            (close(got.latitude, want.latitude) && close(got.longitude, want.longitude), "gps"),
        ]
        .into_iter()
        .filter(|(ok, _)| !ok)
        .map(|(_, what)| what)
        .collect();
        if !problems.is_empty() {
            mismatched += 1;
            if mismatched <= 10 {
                println!("{rest}: {problems:?}\n  got  {got:?}\n  want {want:?}");
            }
        }
    }
    println!("{checked} files compared with exiftool, {mismatched} differ");
    assert!(checked > 100);
    assert_eq!(mismatched, 0);
}

/// Finished HDRIs on Prod whose `raw\` was split into `pano`, `color_chart`, `floor_shot`,
/// `sun_shot` and so on by the person who processed them: the ground truth for whether a
/// set is a sub-folder. Reads an exiftool dump (`exiftool -json -n` over those `raw\`
/// folders) from `PHASE_SORT_EVAL_PARTS`.
#[test]
#[ignore = "needs an exiftool dump of Prod raw folders"]
fn evaluate_sets_against_processed_subfolders() {
    let Ok(path) = std::env::var("PHASE_SORT_EVAL_PARTS") else {
        println!("set PHASE_SORT_EVAL_PARTS");
        return;
    };
    let rows: Vec<serde_json::Value> = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    let mut by_asset: BTreeMap<String, Vec<(String, SortFile)>> = BTreeMap::new();
    for row in &rows {
        let source = row["SourceFile"].as_str().unwrap_or_default();
        let Some((asset_path, inside)) = source.split_once("/raw/") else {
            continue;
        };
        let asset = asset_path.rsplit('/').next().unwrap_or_default().to_string();
        let part = inside.split('/').next().unwrap_or_default().to_lowercase();
        if !inside.contains('/') {
            continue;
        }
        let number = |key: &str| row[key].as_f64();
        let dto = row["DateTimeOriginal"].as_str().map(str::to_string);
        let wall = dto.as_deref().and_then(super::parse_exif_datetime).unwrap_or(0);
        let file = SortFile {
            id: super::FileId {
                card: asset.clone(),
                rel: inside.to_string(),
            },
            abs: PathBuf::from(source),
            thumb: None,
            size: 0,
            mtime: wall - 7200,
            blake3: String::new(),
            camera: None,
            shot: Shot {
                model: row["Model"].as_str().map(str::to_string),
                serial: row["SerialNumber"].as_str().map(str::to_string).or_else(|| row["SerialNumber"].as_u64().map(|n| n.to_string())),
                date_time_original: dto,
                subsec: row["SubSecTimeOriginal"].as_str().map(str::to_string).or_else(|| row["SubSecTimeOriginal"].as_u64().map(|n| format!("{n:02}"))),
                offset: row["OffsetTimeOriginal"].as_str().map(str::to_string),
                exposure_time: number("ExposureTime"),
                f_number: number("FNumber"),
                iso: number("ISO").map(|iso| iso as u32),
                exposure_bias: number("ExposureCompensation"),
                ..Default::default()
            },
        };
        by_asset.entry(asset).or_default().push((part, file));
    }
    let (mut pure, mut impure, mut exact, mut parts_total) = (0, 0, 0, 0);
    for (asset, entries) in &by_asset {
        let files: Vec<SortFile> = entries.iter().map(|(_, f)| f.clone()).collect();
        let part_of: Vec<&str> = entries.iter().map(|(p, _)| p.as_str()).collect();
        let tree = build(&files, &Overrides::default());
        let mut line = Vec::new();
        let mut set_parts: Vec<HashSet<&str>> = Vec::new();
        for session in &tree.sessions {
            for set in &session.sets {
                let parts: HashSet<&str> = set.files().map(|i| part_of[i]).collect();
                let mut names: Vec<&&str> = parts.iter().collect();
                names.sort();
                line.push(format!("{}{:?}", set.file_count(), names));
                if parts.len() == 1 {
                    pure += 1;
                } else {
                    impure += 1;
                }
                set_parts.push(parts);
            }
        }
        // A sub-folder is found exactly when one set holds all of it and nothing else.
        let wanted: HashSet<&str> = part_of.iter().copied().collect();
        for part in &wanted {
            parts_total += 1;
            let holders: Vec<&HashSet<&str>> = set_parts.iter().filter(|p| p.contains(part)).collect();
            if holders.len() == 1 && holders[0].len() == 1 {
                exact += 1;
            }
        }
        println!("{asset}: {}", line.join(" | "));
    }
    println!("sets: {pure} within one sub-folder, {impure} spanning several; sub-folders found exactly: {exact} of {parts_total}");
}

#[test]
#[ignore = "replays a real trip from the NAS"]
fn evaluate_matching_against_the_presort() {
    let files = load_trip();
    let cards = load_cards();
    let truth = truth(&files, &cards);
    let tree = build(&files, &Overrides::default());
    let nodes: Vec<NodeInfo> = matcher::nodes_of(&tree, &files);
    let wanted: HashSet<String> = tree.nodes().iter().filter_map(|n| node_truth(&tree, &truth, n)).collect();
    println!("{} cards, {} of them have photos on these cards", cards.len(), wanted.len());

    let mut links: Vec<Link> = Vec::new();
    let initial = matcher::propose(&nodes, &cards, &links);
    let pairs: Vec<(NodeKey, String)> = initial.iter().map(|p| (p.node.clone(), p.page_id.clone())).collect();
    let (right, wrong, unknown) = grade(&tree, &truth, &pairs);
    println!("on open: {} connected, {right} right, {wrong} wrong, {unknown} not in the pre-sort", initial.len());
    let title = |page: &str| cards.iter().find(|c| c.page_id == page).map(|c| c.title.clone()).unwrap_or_default();
    for (node, page) in &pairs {
        let truth_card = node_truth(&tree, &truth, node);
        if let Some(truth_card) = truth_card.as_deref().filter(|t| t != page) {
            println!("   WRONG {} -> {} (pre-sort: {})", node.first().rel, title(page), title(truth_card));
            for card in [page.as_str(), truth_card] {
                if let Some(scored) = matcher::explain(&nodes, &cards, &links, node, card) {
                    println!("      {:>6.2} {}: {}", scored.score, title(card), scored.reasons.join(" · "));
                }
            }
        }
    }
    links.extend(initial.into_iter().map(|p| Link { node: p.node, page_id: p.page_id }));

    let splits = matcher::propose_splits(&tree, &files, &nodes, &cards, &links);
    for split in &splits {
        println!(
            "   split proposed at {} -> {} + {}",
            split.cut_at.rel,
            title(&split.left.page_id),
            title(&split.right.page_id)
        );
    }

    // A person working down the tree, connecting the next node the pre-sort knows the card for.
    let mut by_hand = 0;
    let mut suggested = (0, 0, 0);
    loop {
        let context_taken = |key: &NodeKey| {
            links.iter().any(|link| {
                &link.node == key
                    || tree.session_of(key).is_some_and(|s| s.key == link.node)
                    || tree.session_of(&link.node).is_some_and(|s| &s.key == key)
            })
        };
        let connected: HashSet<&String> = links.iter().map(|l| &l.page_id).collect();
        let next = tree
            .nodes()
            .into_iter()
            .filter(|node| !context_taken(node))
            .find_map(|node| {
                let card = node_truth(&tree, &truth, &node)?;
                (!connected.contains(&card)).then_some((node, card))
            });
        let Some((node, card)) = next else {
            break;
        };
        by_hand += 1;
        links.push(Link { node, page_id: card });
        let proposals = matcher::propose(&nodes, &cards, &links);
        let pairs: Vec<(NodeKey, String)> = proposals.iter().map(|p| (p.node.clone(), p.page_id.clone())).collect();
        let graded = grade(&tree, &truth, &pairs);
        suggested = (suggested.0 + graded.0, suggested.1 + graded.1, suggested.2 + graded.2);
        for (node, page) in &pairs {
            let truth_card = node_truth(&tree, &truth, node);
            if truth_card.as_deref().is_some_and(|t| t != page) {
                println!("   WRONG suggestion {} -> {} (pre-sort: {})", node.first().rel, title(page), title(truth_card.as_deref().unwrap()));
            }
        }
        links.extend(proposals.into_iter().map(|p| Link { node: p.node, page_id: p.page_id }));
    }
    println!(
        "then {by_hand} by hand, which prompted {} suggestions: {} right, {} wrong, {} not in the pre-sort",
        suggested.0 + suggested.1 + suggested.2,
        suggested.0,
        suggested.1,
        suggested.2
    );
}
