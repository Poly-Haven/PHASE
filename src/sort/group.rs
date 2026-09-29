//! Grouping ingested files the way they were shot: camera → session → set → bracket.
//!
//! Nothing here knows how a particular camera brackets. Bodies differ (a Nikon fires five
//! frames in half a second, one drone steps its shutter every two seconds, another takes
//! three files per shot ten seconds apart) and so do photographers, so every level is
//! derived from when each frame was taken and how it was exposed:
//!
//! - **Session**: a camera's frames with no gap over [`SESSION_GAP`] between them.
//! - **Bracket**: frames taken together, ending where an exposure repeats or the camera
//!   clearly paused.
//! - **Set**: consecutive brackets with the same exposure configuration. A change of
//!   configuration always starts a new set, which is what separates test shots, sun shots
//!   and a re-metered second pano from the pano itself. A set is what later becomes a
//!   sub-folder (`pano`, `sun_shot`, `spare`...).
//!
//! Time gaps inside one configuration deliberately do not split a set: waiting for people
//! to walk past, traffic, waves or simply the dark makes pauses inside one dataset as long
//! as those between two, as measured on the first trip. Long pauses are only *marked*
//! ([`Set::cut_points`]) for the person, or the matcher, to split at.
//!
//! Gaps are measured from the end of one exposure to the start of the next, not start to
//! start: a 30 s night frame would otherwise read as a 30 s pause in the middle of its own
//! bracket.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use serde::{Deserialize, Serialize};

use super::{FileId, SortFile};

/// Frames further apart than this belong to different sessions.
pub const SESSION_GAP: f64 = 20.0 * 60.0;

/// Files of one body closer together than this, exposed identically, are one shot: a
/// dual-lens drone writes `UP.DNG`, `DOWN.DNG` and `D.JPG` for every press.
pub const SHOT_GAP: f64 = 0.5;

/// A bracket ends at a pause this many times its own median pause...
pub const BRACKET_PAUSE_FACTOR: f64 = 4.0;
/// ...provided it is also longer than this, so sub-second bursts don't break on jitter.
pub const BRACKET_MIN_PAUSE: f64 = 2.0;
/// No bracket survives a pause this long, whatever its rhythm.
pub const BRACKET_MAX_PAUSE: f64 = 60.0;
/// No camera brackets more frames than this; past it, it is not a bracket.
pub const BRACKET_MAX_FRAMES: usize = 15;

/// An edge bracket cut off by a pause this many times the run's cadence...
pub const EDGE_PAUSE_FACTOR: f64 = 4.0;
/// ...and at least this long, is split into its own set: a chart, floor or sun shot.
pub const EDGE_MIN_PAUSE: f64 = 20.0;

/// Pauses inside a set longer than this are marked as places to split.
pub const CUT_POINT_PAUSE: f64 = 60.0;

/// A run of at least this many sets in a row, none longer than
/// [`MIXED_SET_MAX_BRACKETS`], is someone trying settings rather than shooting a dataset:
/// one set of "mixed settings", which is what a `spare` folder would get, rather than a
/// list of them.
pub const MIXED_RUN: usize = 3;
pub const MIXED_SET_MAX_BRACKETS: usize = 2;

/// Bodies of one model whose frames interleave this closely on one card are one camera.
pub const SAME_BODY_GAP: f64 = 10.0;

/// A body identified only by its card continues onto another card when that card's
/// numbering picks up within this long of where the first left off.
pub const CARD_SWAP_GAP: f64 = 20.0 * 60.0;

/// Where the person has overridden the grouping, by file identity so it survives rebuilds.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Overrides {
    /// A set boundary is forced immediately before each of these files.
    #[serde(default)]
    pub cuts: BTreeSet<FileId>,
    /// Any boundary (session or set) immediately before each of these files is removed.
    #[serde(default)]
    pub joins: BTreeSet<FileId>,
    /// Seconds added to a body's clock, keyed by [`Body::key`], for a camera set wrong.
    #[serde(default)]
    pub clock: BTreeMap<String, i64>,
}

/// One camera, possibly spread over several cards.
#[derive(Debug, Clone, PartialEq)]
pub struct Body {
    pub key: String,
    /// `Nikon Z 7`.
    pub name: String,
    pub aerial: bool,
}

/// Frames taken together, as indices into the loaded files.
#[derive(Debug, Clone, PartialEq)]
pub struct Bracket {
    /// Each shot's files; most shots are one file.
    pub shots: Vec<Vec<usize>>,
}

impl Bracket {
    pub fn files(&self) -> impl Iterator<Item = usize> + '_ {
        self.shots.iter().flatten().copied()
    }
    pub fn len(&self) -> usize {
        self.shots.len()
    }
    pub fn first_file(&self) -> usize {
        self.shots[0][0]
    }
}

/// What a node is, so connections and the session file can refer to it across rebuilds.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum NodeKey {
    Session(FileId),
    Set(FileId),
}

impl NodeKey {
    pub fn first(&self) -> &FileId {
        match self {
            NodeKey::Session(first) | NodeKey::Set(first) => first,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Set {
    pub key: NodeKey,
    pub brackets: Vec<Bracket>,
    /// Bracket indices preceded by a pause of over [`CUT_POINT_PAUSE`]: where two datasets
    /// shot back to back with the same settings are most likely to meet.
    pub cut_points: Vec<usize>,
    pub t0: f64,
    pub t1: f64,
}

impl Set {
    pub fn files(&self) -> impl Iterator<Item = usize> + '_ {
        self.brackets.iter().flat_map(|bracket| bracket.files())
    }
    pub fn file_count(&self) -> usize {
        self.brackets.iter().map(|b| b.files().count()).sum()
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Session {
    pub key: NodeKey,
    pub body: usize,
    pub sets: Vec<Set>,
    pub t0: f64,
    pub t1: f64,
    /// The camera clock's zone, for showing times as they were on the day.
    pub zone: i32,
}

impl Session {
    pub fn files(&self) -> impl Iterator<Item = usize> + '_ {
        self.sets.iter().flat_map(|set| set.files())
    }
    pub fn file_count(&self) -> usize {
        self.sets.iter().map(|set| set.file_count()).sum()
    }
    pub fn brackets(&self) -> impl Iterator<Item = &Bracket> + '_ {
        self.sets.iter().flat_map(|set| set.brackets.iter())
    }
}

#[derive(Debug, Clone, Default)]
pub struct Tree {
    pub bodies: Vec<Body>,
    /// In capture order.
    pub sessions: Vec<Session>,
    /// Each file's corrected capture time (UTC seconds), indexed like the files.
    pub times: Vec<f64>,
}

impl Tree {
    /// The files of a node, or nothing if it no longer exists.
    pub fn node_files(&self, key: &NodeKey) -> Vec<usize> {
        for session in &self.sessions {
            match key {
                NodeKey::Session(_) if &session.key == key => return session.files().collect(),
                NodeKey::Set(_) => {
                    if let Some(set) = session.sets.iter().find(|set| &set.key == key) {
                        return set.files().collect();
                    }
                }
                _ => {}
            }
        }
        Vec::new()
    }

    pub fn session_of(&self, key: &NodeKey) -> Option<&Session> {
        self.sessions
            .iter()
            .find(|session| &session.key == key || session.sets.iter().any(|set| &set.key == key))
    }

    /// Every connectable node: each session, and its sets when it has more than one.
    #[cfg(test)]
    pub fn nodes(&self) -> Vec<NodeKey> {
        let mut out = Vec::new();
        for session in &self.sessions {
            out.push(session.key.clone());
            if session.sets.len() > 1 {
                out.extend(session.sets.iter().map(|set| set.key.clone()));
            }
        }
        out
    }

    pub fn contains(&self, key: &NodeKey) -> bool {
        self.sessions.iter().any(|session| {
            &session.key == key || (session.sets.len() > 1 && session.sets.iter().any(|set| &set.key == key))
        })
    }
}

/// How a frame was exposed: shutter to a third of a stop, aperture to a tenth, ISO.
/// A frame with no recorded shutter speed gets a key of its own.
pub type ExposureKey = (Option<i32>, Option<i32>, Option<u32>);

pub fn exposure_key(file: &SortFile) -> ExposureKey {
    (
        file.shot
            .exposure_time
            .filter(|t| *t > 0.0)
            .map(|t| (3.0 * t.log2()).round() as i32),
        file.shot.f_number.map(|f| (f * 10.0).round() as i32),
        file.shot.iso,
    )
}

/// How long a frame's exposure ran, so pauses can be measured from its end.
fn exposure_seconds(file: &SortFile) -> f64 {
    file.shot
        .exposure_time
        .filter(|t| t.is_finite() && *t > 0.0 && *t < 3600.0)
        .unwrap_or(0.0)
}

/// Group every file.
pub fn build(files: &[SortFile], overrides: &Overrides) -> Tree {
    let (bodies, body_of) = identify_bodies(files);
    let times: Vec<f64> = files
        .iter()
        .enumerate()
        .map(|(index, file)| {
            let correction = overrides.clock.get(&bodies[body_of[index]].key).copied().unwrap_or(0);
            file.capture_time().0 + correction as f64
        })
        .collect();

    let mut per_body: Vec<Vec<usize>> = vec![Vec::new(); bodies.len()];
    for (index, body) in body_of.iter().enumerate() {
        per_body[*body].push(index);
    }

    let mut sessions = Vec::new();
    for (body, mut members) in per_body.into_iter().enumerate() {
        members.sort_by(|a, b| {
            times[*a]
                .total_cmp(&times[*b])
                .then_with(|| files[*a].name().cmp(files[*b].name()))
                .then_with(|| files[*a].id.cmp(&files[*b].id))
        });
        for run in split_sessions(files, &times, &members, overrides) {
            sessions.push(build_session(files, &times, body, run, overrides));
        }
    }
    sessions.sort_by(|a, b| a.t0.total_cmp(&b.t0));
    Tree { bodies, sessions, times }
}

fn end_of(files: &[SortFile], times: &[f64], index: usize) -> f64 {
    times[index] + exposure_seconds(&files[index])
}

fn split_sessions(files: &[SortFile], times: &[f64], members: &[usize], overrides: &Overrides) -> Vec<Vec<usize>> {
    let mut out: Vec<Vec<usize>> = Vec::new();
    for &index in members {
        if let Some(last) = out.last_mut() {
            let previous = *last.last().unwrap();
            let pause = times[index] - end_of(files, times, previous);
            if pause <= SESSION_GAP || overrides.joins.contains(&files[index].id) {
                last.push(index);
                continue;
            }
        }
        out.push(vec![index]);
    }
    out
}

fn build_session(files: &[SortFile], times: &[f64], body: usize, members: Vec<usize>, overrides: &Overrides) -> Session {
    let shots = group_shots(files, times, &members);
    let brackets = group_brackets(files, times, shots, overrides);
    let mut sets = group_sets(files, times, brackets, overrides);
    for set in &mut sets {
        set.cut_points = cut_points(files, times, &set.brackets);
    }
    let zone = members
        .first()
        .map(|index| files[*index].capture_time().1)
        .unwrap_or(0);
    let t0 = members.first().map(|i| times[*i]).unwrap_or(0.0);
    let t1 = members.last().map(|i| end_of(files, times, *i)).unwrap_or(t0);
    Session {
        key: NodeKey::Session(files[members[0]].id.clone()),
        body,
        sets,
        t0,
        t1,
        zone,
    }
}

fn group_shots(files: &[SortFile], times: &[f64], members: &[usize]) -> Vec<Vec<usize>> {
    let mut shots: Vec<Vec<usize>> = Vec::new();
    for &index in members {
        if let Some(shot) = shots.last_mut() {
            let first = shot[0];
            if times[index] - times[first] <= SHOT_GAP && exposure_key(&files[index]) == exposure_key(&files[first]) {
                shot.push(index);
                continue;
            }
        }
        shots.push(vec![index]);
    }
    shots
}

fn median(values: &mut [f64]) -> Option<f64> {
    if values.is_empty() {
        return None;
    }
    values.sort_by(|a, b| a.total_cmp(b));
    Some(values[values.len() / 2])
}

fn group_brackets(files: &[SortFile], times: &[f64], shots: Vec<Vec<usize>>, overrides: &Overrides) -> Vec<Bracket> {
    let mut brackets: Vec<Bracket> = Vec::new();
    let mut current: Vec<Vec<usize>> = Vec::new();
    let mut keys: BTreeSet<ExposureKey> = BTreeSet::new();
    let mut pauses: Vec<f64> = Vec::new();
    for shot in shots {
        let first = shot[0];
        let key = exposure_key(&files[first]);
        if let Some(previous) = current.last() {
            let previous_end = previous.iter().map(|i| end_of(files, times, *i)).fold(f64::MIN, f64::max);
            let pause = (times[first] - previous_end).max(0.0);
            let rhythm = median(&mut pauses.clone());
            let long_pause = pause > BRACKET_MAX_PAUSE
                || rhythm.is_some_and(|rhythm| pause > BRACKET_MIN_PAUSE.max(BRACKET_PAUSE_FACTOR * rhythm));
            let forced = overrides.cuts.contains(&files[first].id);
            if keys.contains(&key) || long_pause || forced || current.len() >= BRACKET_MAX_FRAMES {
                brackets.push(Bracket {
                    shots: std::mem::take(&mut current),
                });
                keys.clear();
                pauses.clear();
            } else {
                pauses.push(pause);
            }
        }
        keys.insert(key);
        current.push(shot);
    }
    if !current.is_empty() {
        brackets.push(Bracket { shots: current });
    }
    brackets
}

fn config_of(files: &[SortFile], bracket: &Bracket) -> BTreeSet<ExposureKey> {
    bracket.shots.iter().map(|shot| exposure_key(&files[shot[0]])).collect()
}

fn bracket_start(times: &[f64], bracket: &Bracket) -> f64 {
    times[bracket.first_file()]
}

fn bracket_end(files: &[SortFile], times: &[f64], bracket: &Bracket) -> f64 {
    bracket.files().map(|i| end_of(files, times, i)).fold(f64::MIN, f64::max)
}

/// Whether a run of brackets is a bracketed one, as opposed to single fixed exposures.
fn is_bracketed_run(brackets: &[Bracket]) -> bool {
    let mut sizes: Vec<f64> = brackets.iter().map(|b| b.len() as f64).collect();
    median(&mut sizes).is_some_and(|size| size >= 3.0)
}

fn group_sets(files: &[SortFile], times: &[f64], brackets: Vec<Bracket>, overrides: &Overrides) -> Vec<Set> {
    // Runs of one configuration.
    let mut runs: Vec<(BTreeSet<ExposureKey>, Vec<Bracket>)> = Vec::new();
    for bracket in brackets {
        let config = config_of(files, &bracket);
        let joined = overrides.joins.contains(&files[bracket.first_file()].id);
        let forced = overrides.cuts.contains(&files[bracket.first_file()].id);
        if let Some((run_config, run)) = runs.last_mut() {
            let same = config == *run_config;
            // An interrupted bracket is a subset of the full one, and still part of it.
            let partial = config.len() < run_config.len() && config.is_subset(run_config) && run_config.len() > 1;
            // A run that so far is one partial bracket grows into the full configuration.
            let grows = run.len() == 1 && config.len() > run_config.len() && run_config.is_subset(&config);
            if !forced && (same || partial || grows || joined) {
                if grows {
                    *run_config = config;
                }
                run.push(bracket);
                continue;
            }
        }
        runs.push((config, vec![bracket]));
    }

    let mut pieces_all: Vec<(usize, Vec<Bracket>)> = Vec::new();
    for (run_index, (_, run)) in runs.into_iter().enumerate() {
        pieces_all.extend(peel_edges(files, times, run, overrides).into_iter().map(|piece| (run_index, piece)));
    }
    let pieces_all = fold_mixed(files, pieces_all, overrides);

    let mut sets = Vec::new();
    for piece in pieces_all {
        let t0 = bracket_start(times, &piece[0]);
        let t1 = bracket_end(files, times, piece.last().unwrap());
        sets.push(Set {
            key: NodeKey::Set(files[piece[0].first_file()].id.clone()),
            brackets: piece,
            cut_points: Vec::new(),
            t0,
            t1,
        });
    }
    sets
}

/// Fold runs of tiny sets (trial exposures, a burst of test shots) into one.
///
/// Only sets that differ from their neighbour in configuration count: brackets peeled off
/// the ends of one configuration (a chart, a sun shot and a floor shot around a pano) are
/// separate parts of the dataset and stay separate.
fn fold_mixed(files: &[SortFile], pieces: Vec<(usize, Vec<Bracket>)>, overrides: &Overrides) -> Vec<Vec<Bracket>> {
    let mut out: Vec<Vec<Bracket>> = Vec::new();
    let mut run: Vec<Vec<Bracket>> = Vec::new();
    let mut last_config: Option<usize> = None;
    let flush = |run: &mut Vec<Vec<Bracket>>, out: &mut Vec<Vec<Bracket>>| {
        if run.len() >= MIXED_RUN {
            out.push(run.drain(..).flatten().collect());
        } else {
            out.append(run);
        }
    };
    for (config, piece) in pieces {
        let tiny = piece.len() <= MIXED_SET_MAX_BRACKETS;
        // A boundary someone put there by hand is never folded away.
        let forced = overrides.cuts.contains(&files[piece[0].first_file()].id);
        let changed = last_config != Some(config);
        last_config = Some(config);
        if !tiny || forced || !changed {
            flush(&mut run, &mut out);
        }
        if tiny && changed {
            run.push(piece);
        } else {
            out.push(piece);
        }
    }
    flush(&mut run, &mut out);
    out
}

/// Split brackets at either end of a bracketed run off into their own sets when a clear
/// pause separates them from the rest: the chart, floor and sun shots taken around a pano
/// with the same settings. Only the outer quarter of a run is eligible, so a pause in the
/// middle of a pano (someone walking through) never cuts it in two.
fn peel_edges(files: &[SortFile], times: &[f64], run: Vec<Bracket>, overrides: &Overrides) -> Vec<Vec<Bracket>> {
    if run.len() < 3 || !is_bracketed_run(&run) {
        return vec![run];
    }
    let pauses: Vec<f64> = run
        .windows(2)
        .map(|pair| (bracket_start(times, &pair[1]) - bracket_end(files, times, &pair[0])).max(0.0))
        .collect();
    let cadence = median(&mut pauses.clone()).unwrap_or(0.0);
    let threshold = EDGE_MIN_PAUSE.max(EDGE_PAUSE_FACTOR * cadence);
    let edge = (run.len() / 4).max(1);
    let cut_before: BTreeSet<usize> = pauses
        .iter()
        .enumerate()
        .filter(|(gap, pause)| **pause > threshold && (*gap < edge || *gap >= pauses.len() - edge))
        .map(|(gap, _)| gap + 1)
        .filter(|next| !overrides.joins.contains(&files[run[*next].first_file()].id))
        .collect();
    let mut pieces: Vec<Vec<Bracket>> = vec![Vec::new()];
    for (index, bracket) in run.into_iter().enumerate() {
        if cut_before.contains(&index) {
            pieces.push(Vec::new());
        }
        pieces.last_mut().unwrap().push(bracket);
    }
    pieces
}

fn cut_points(files: &[SortFile], times: &[f64], brackets: &[Bracket]) -> Vec<usize> {
    brackets
        .windows(2)
        .enumerate()
        .filter(|(_, pair)| bracket_start(times, &pair[1]) - bracket_end(files, times, &pair[0]) > CUT_POINT_PAUSE)
        .map(|(index, _)| index + 1)
        .collect()
}

/// The display name of a camera.
fn camera_name(file: &SortFile) -> String {
    let make = file.shot.make.as_deref().unwrap_or("");
    let model = file.shot.model.as_deref().unwrap_or("");
    if !make.is_empty() || !model.is_empty() {
        return crate::ingest::format_camera(make, model);
    }
    file.camera.clone().unwrap_or_else(|| "Unknown camera".into())
}

fn is_aerial(file: &SortFile) -> bool {
    let make = file.shot.make.as_deref().unwrap_or("").to_ascii_lowercase();
    let camera = file.camera.as_deref().unwrap_or("").to_ascii_lowercase();
    ["dji", "autel", "skydio", "parrot", "yuneec"]
        .iter()
        .any(|maker| make.contains(maker) || camera.starts_with(maker))
}

/// The trailing digits of a file name, for following a camera's numbering onto a new card.
fn file_number(name: &str) -> Option<u32> {
    let stem = name.rsplit_once('.').map(|(stem, _)| stem).unwrap_or(name);
    let digits: String = stem
        .chars()
        .rev()
        .take_while(|c| c.is_ascii_digit())
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    digits.parse().ok()
}

struct UnionFind(Vec<usize>);

impl UnionFind {
    fn find(&mut self, x: usize) -> usize {
        let mut root = x;
        while self.0[root] != root {
            root = self.0[root];
        }
        let mut node = x;
        while self.0[node] != root {
            let next = self.0[node];
            self.0[node] = root;
            node = next;
        }
        root
    }
    fn union(&mut self, a: usize, b: usize) {
        let (a, b) = (self.find(a), self.find(b));
        if a != b {
            self.0[a.max(b)] = a.min(b);
        }
    }
}

/// Work out which files came from the same camera.
///
/// A serial number settles it across cards. Without one, a body is its card, joined to
/// another card's when the numbering continues. And one body may write two serials — a
/// dual-lens drone stamps its DNGs and JPGs differently — which shows as two "bodies" of
/// one model taking frames seconds apart on one card.
fn identify_bodies(files: &[SortFile]) -> (Vec<Body>, Vec<usize>) {
    let raw_key = |file: &SortFile| {
        let model = camera_name(file);
        match file.shot.serial.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            Some(serial) => (model, format!("serial:{serial}")),
            None => (model, format!("card:{}", file.id.card)),
        }
    };
    let mut ids: HashMap<(String, String), usize> = HashMap::new();
    let mut key_of = Vec::with_capacity(files.len());
    for file in files {
        let key = raw_key(file);
        let next = ids.len();
        key_of.push(*ids.entry(key).or_insert(next));
    }
    let mut keys: Vec<(String, String)> = vec![Default::default(); ids.len()];
    for (key, id) in &ids {
        keys[*id] = key.clone();
    }
    let mut union = UnionFind((0..keys.len()).collect());
    let times: Vec<f64> = files.iter().map(|f| f.capture_time().0).collect();

    // Two serials of one model interleaving on one card.
    let mut by_card: BTreeMap<&str, Vec<usize>> = BTreeMap::new();
    for (index, file) in files.iter().enumerate() {
        by_card.entry(file.id.card.as_str()).or_default().push(index);
    }
    for members in by_card.values_mut() {
        members.sort_by(|a, b| times[*a].total_cmp(&times[*b]));
        for pair in members.windows(2) {
            let (a, b) = (pair[0], pair[1]);
            if key_of[a] != key_of[b]
                && keys[key_of[a]].0 == keys[key_of[b]].0
                && (times[b] - times[a]).abs() <= SAME_BODY_GAP
            {
                union.union(key_of[a], key_of[b]);
            }
        }
    }

    // A card-keyed body carrying on onto the next card: per key, its first and last
    // capture times and file numbers.
    type Span = (usize, f64, f64, Option<u32>, Option<u32>);
    let mut spans: Vec<Span> = Vec::new();
    for (id, key) in keys.iter().enumerate() {
        if !key.1.starts_with("card:") {
            continue;
        }
        let mut members: Vec<usize> = (0..files.len()).filter(|i| key_of[*i] == id).collect();
        members.sort_by(|a, b| times[*a].total_cmp(&times[*b]));
        let (Some(first), Some(last)) = (members.first(), members.last()) else {
            continue;
        };
        spans.push((
            id,
            times[*first],
            times[*last],
            file_number(files[*first].name()),
            file_number(files[*last].name()),
        ));
    }
    spans.sort_by(|a, b| a.1.total_cmp(&b.1));
    for pair in spans.windows(2) {
        let (a, b) = (&pair[0], &pair[1]);
        let same_model = keys[a.0].0 == keys[b.0].0;
        let soon_after = b.1 >= a.2 && b.1 - a.2 <= CARD_SWAP_GAP;
        let continues = match (a.4, b.3) {
            (Some(last), Some(first)) => {
                let step = (first as i64 - last as i64).rem_euclid(10_000);
                (1..=5).contains(&step)
            }
            _ => false,
        };
        if same_model && soon_after && continues {
            union.union(a.0, b.0);
        }
    }

    // One body per union root, keyed by the root's key so it is stable.
    let mut body_index: HashMap<usize, usize> = HashMap::new();
    let mut bodies: Vec<Body> = Vec::new();
    let mut body_of = Vec::with_capacity(files.len());
    for (index, file) in files.iter().enumerate() {
        let root = union.find(key_of[index]);
        let body = *body_index.entry(root).or_insert_with(|| {
            let (model, id) = &keys[root];
            bodies.push(Body {
                key: format!("{model}|{id}"),
                name: model.clone(),
                aerial: is_aerial(file),
            });
            bodies.len() - 1
        });
        body_of.push(body);
    }
    (bodies, body_of)
}

/// A node's summary for display and matching: how many brackets, how big, and whether it
/// is bracketed at all, judged on its middle half so exposure tests at either end do not
/// decide it.
#[derive(Debug, Clone, PartialEq)]
pub struct Summary {
    pub files: usize,
    pub brackets: usize,
    /// The typical bracket size, 1 for fixed exposure.
    pub bracket_size: usize,
    pub bracketed: bool,
}

pub fn summarize<'a>(brackets: impl Iterator<Item = &'a Bracket>) -> Summary {
    let brackets: Vec<&Bracket> = brackets.collect();
    let files = brackets.iter().map(|b| b.files().count()).sum();
    let quarter = brackets.len() / 4;
    let middle = &brackets[quarter..brackets.len() - quarter];
    let mut middle_sizes: Vec<f64> = middle.iter().map(|b| b.len() as f64).collect();
    let mut all_sizes: Vec<f64> = brackets.iter().map(|b| b.len() as f64).collect();
    let typical = median(&mut middle_sizes).or_else(|| median(&mut all_sizes)).unwrap_or(0.0);
    Summary {
        files,
        brackets: brackets.len(),
        bracket_size: typical as usize,
        bracketed: typical >= 3.0,
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::ingest::exif::Shot;
    use std::path::PathBuf;

    /// Builds files the way a camera would write them.
    pub struct Camera {
        pub card: &'static str,
        pub make: &'static str,
        pub model: &'static str,
        pub serial: Option<&'static str>,
        pub prefix: &'static str,
        pub number: u32,
        pub files: Vec<SortFile>,
    }

    /// A fixed afternoon on the first trip, in UTC.
    pub const T0: f64 = 1_788_800_000.0;

    impl Camera {
        pub fn nikon(card: &'static str) -> Self {
            Camera {
                card,
                make: "NIKON CORPORATION",
                model: "NIKON Z 7",
                serial: Some("7400929"),
                prefix: "PHC_",
                number: 3000,
                files: Vec::new(),
            }
        }

        /// One frame at `t` seconds after [`T0`].
        pub fn frame(&mut self, t: f64, shutter: f64) -> &mut Self {
            self.frame_iso(t, shutter, 64)
        }

        pub fn frame_iso(&mut self, t: f64, shutter: f64, iso: u32) -> &mut Self {
            self.number += 1;
            let name = format!("{}{:04}.NEF", self.prefix, self.number % 10_000);
            let utc = T0 + t;
            // Wall clock in SAST, written with an explicit zone as the Nikon does.
            let wall = utc as i64 + 7200;
            let days = wall.div_euclid(86_400);
            let (y, m, d) = super::super::civil_from_days(days);
            let in_day = wall.rem_euclid(86_400);
            let dto = format!(
                "{y:04}:{m:02}:{d:02} {:02}:{:02}:{:02}",
                in_day / 3600,
                in_day % 3600 / 60,
                in_day % 60
            );
            let subsec = format!("{:02}", ((utc.fract()) * 100.0).round() as u32 % 100);
            self.files.push(SortFile {
                id: FileId {
                    card: self.card.into(),
                    rel: format!("DCIM/100/{name}"),
                },
                abs: PathBuf::from(&name),
                thumb: None,
                size: 1,
                mtime: utc as i64,
                blake3: format!("{}-{}", self.card, self.number),
                camera: None,
                shot: Shot {
                    make: Some(self.make.into()),
                    model: Some(self.model.into()),
                    serial: self.serial.map(Into::into),
                    date_time_original: Some(dto),
                    subsec: Some(subsec),
                    offset: Some("+02:00".into()),
                    exposure_time: Some(shutter),
                    f_number: Some(8.0),
                    iso: Some(iso),
                    ..Default::default()
                },
            });
            self
        }

        /// A 5-frame Nikon-style burst: 0, -6, -3, +3, +6 EV around 1/125.
        pub fn bracket(&mut self, t: f64) -> &mut Self {
            for (i, shutter) in [1.0 / 125.0, 1.0 / 8000.0, 1.0 / 1000.0, 1.0 / 15.0, 0.5].iter().enumerate() {
                self.frame(t + i as f64 * 0.1, *shutter);
            }
            self
        }

        /// The same bracket three stops brighter, a different configuration.
        pub fn bright_bracket(&mut self, t: f64) -> &mut Self {
            for (i, shutter) in [1.0 / 15.0, 1.0 / 1000.0, 1.0 / 125.0, 0.5, 4.0].iter().enumerate() {
                self.frame(t + i as f64 * 0.1, *shutter);
            }
            self
        }

        /// `count` brackets every `every` seconds.
        pub fn pano(&mut self, t: f64, count: usize, every: f64) -> &mut Self {
            for i in 0..count {
                self.bracket(t + i as f64 * every);
            }
            self
        }
    }

    pub fn tree_of(cameras: &[&Camera]) -> (Vec<SortFile>, Tree) {
        let files: Vec<SortFile> = cameras.iter().flat_map(|c| c.files.clone()).collect();
        let tree = build(&files, &Overrides::default());
        (files, tree)
    }

    fn set_sizes(tree: &Tree) -> Vec<Vec<usize>> {
        tree.sessions
            .iter()
            .map(|s| s.sets.iter().map(|set| set.file_count()).collect())
            .collect()
    }

    #[test]
    fn a_pano_is_one_set_of_five_frame_brackets() {
        let mut nikon = Camera::nikon("A");
        nikon.pano(0.0, 25, 4.5);
        let (_, tree) = tree_of(&[&nikon]);
        assert_eq!(tree.sessions.len(), 1);
        assert_eq!(set_sizes(&tree), vec![vec![125]]);
        let set = &tree.sessions[0].sets[0];
        assert_eq!(set.brackets.len(), 25);
        assert!(set.brackets.iter().all(|b| b.len() == 5));
        let summary = summarize(set.brackets.iter());
        assert!(summary.bracketed);
        assert_eq!(summary.bracket_size, 5);
    }

    #[test]
    fn a_long_pause_inside_one_configuration_does_not_split_it() {
        // Waiting three minutes for someone to walk out of frame, mid-pano.
        let mut nikon = Camera::nikon("A");
        nikon.pano(0.0, 12, 4.5).pano(12.0 * 4.5 + 180.0, 12, 4.5);
        let (_, tree) = tree_of(&[&nikon]);
        assert_eq!(set_sizes(&tree), vec![vec![120]]);
        // ...but the pause is marked as a place to cut.
        assert_eq!(tree.sessions[0].sets[0].cut_points, vec![12]);
    }

    #[test]
    fn a_change_of_configuration_starts_a_new_set() {
        // Pendoorn camp, then the clubhouse re-metered three stops brighter, five minutes on.
        let mut nikon = Camera::nikon("A");
        nikon.pano(0.0, 26, 4.5);
        let later = 26.0 * 4.5 + 300.0;
        for i in 0..25 {
            nikon.bright_bracket(later + i as f64 * 4.5);
        }
        let (_, tree) = tree_of(&[&nikon]);
        assert_eq!(set_sizes(&tree), vec![vec![130, 125]]);
    }

    #[test]
    fn test_shots_at_other_settings_come_apart_from_the_pano() {
        let mut nikon = Camera::nikon("A");
        // Two trial brackets at a different base exposure, then the real thing.
        for i in 0..2 {
            let t = i as f64 * 6.0;
            for (j, shutter) in [1.0 / 80.0, 1.0 / 5000.0, 1.0 / 640.0, 0.1, 1.0].iter().enumerate() {
                nikon.frame(t + j as f64 * 0.1, *shutter);
            }
        }
        nikon.pano(20.0, 20, 4.5);
        let (_, tree) = tree_of(&[&nikon]);
        assert_eq!(set_sizes(&tree), vec![vec![10, 100]]);
    }

    #[test]
    fn a_lone_bracket_either_side_of_a_pano_is_its_own_set() {
        // Colour chart 70 s before, floor shot 40 s after.
        let mut nikon = Camera::nikon("A");
        nikon.bracket(0.0).pano(70.0, 30, 4.5).bracket(70.0 + 30.0 * 4.5 + 40.0);
        let (_, tree) = tree_of(&[&nikon]);
        assert_eq!(set_sizes(&tree), vec![vec![5, 150, 5]]);
    }

    #[test]
    fn a_night_bracket_is_not_split_by_its_own_long_exposures() {
        // 1/125 .. 30 s: frame starts are 30 s apart at the end, but the camera never paused.
        let mut nikon = Camera::nikon("A");
        let mut t = 0.0;
        for _ in 0..6 {
            for shutter in [1.0 / 125.0, 1.0 / 15.0, 0.5, 4.0, 30.0] {
                nikon.frame(t, shutter);
                t += shutter + 0.2;
            }
            t += 8.0;
        }
        let (_, tree) = tree_of(&[&nikon]);
        let set = &tree.sessions[0].sets[0];
        assert_eq!(set_sizes(&tree), vec![vec![30]]);
        assert!(set.brackets.iter().all(|b| b.len() == 5));
    }

    #[test]
    fn fixed_exposure_frames_are_one_frame_brackets_in_one_set() {
        // A texture scan: 1/200 every ten seconds or so, walking around.
        let mut sony = Camera::nikon("S");
        for i in 0..120 {
            sony.frame(i as f64 * (6.0 + (i % 5) as f64 * 3.0), 1.0 / 200.0);
        }
        let (_, tree) = tree_of(&[&sony]);
        let set = &tree.sessions[0].sets[0];
        assert_eq!(set_sizes(&tree), vec![vec![120]]);
        assert!(!summarize(set.brackets.iter()).bracketed);
    }

    #[test]
    fn a_slow_stepping_drone_bracket_is_found_by_its_repeating_shutter() {
        // A frame every 2.5 s, stepping 1/30 → 1/8000, then starting over.
        let mut drone = Camera::nikon("D");
        drone.make = "DJI";
        drone.model = "FC3582";
        let mut t = 0.0;
        for _ in 0..10 {
            for shutter in [1.0 / 30.0, 1.0 / 250.0, 1.0 / 2000.0, 1.0 / 8000.0] {
                drone.frame(t, shutter);
                t += 2.5;
            }
        }
        let (_, tree) = tree_of(&[&drone]);
        assert!(tree.bodies[0].aerial);
        let set = &tree.sessions[0].sets[0];
        assert_eq!(set.brackets.len(), 10);
        assert!(set.brackets.iter().all(|b| b.len() == 4));
    }

    #[test]
    fn a_string_of_trial_exposures_is_one_set_not_a_list_of_them() {
        // A pre-trip test flight: every burst at different settings.
        let mut drone = Camera::nikon("D");
        drone.make = "DJI";
        drone.model = "FC3582";
        for i in 0..8 {
            let t = i as f64 * 20.0;
            let base = 1.0 / (30.0 * (i + 1) as f64);
            drone.frame(t, base).frame(t + 2.0, base / 8.0).frame(t + 4.0, base / 64.0);
        }
        let (_, tree) = tree_of(&[&drone]);
        assert_eq!(set_sizes(&tree), vec![vec![24]]);
    }

    #[test]
    fn chart_sun_and_floor_brackets_after_a_pano_stay_apart() {
        // Same settings as the pano, each set off by a pause: three parts, not trials.
        let mut nikon = Camera::nikon("A");
        nikon.pano(0.0, 30, 4.5);
        let end = 30.0 * 4.5;
        nikon.bracket(end + 60.0).bracket(end + 120.0).bracket(end + 180.0);
        let (_, tree) = tree_of(&[&nikon]);
        assert_eq!(set_sizes(&tree), vec![vec![150, 5, 5, 5]]);
    }

    #[test]
    fn a_chart_and_a_sun_shot_before_a_pano_are_not_folded_together() {
        // Two lone brackets are not a run of trials.
        let mut nikon = Camera::nikon("A");
        nikon.bracket(0.0);
        for (j, shutter) in [1.0 / 500.0, 1.0 / 4000.0, 1.0 / 8000.0].iter().enumerate() {
            nikon.frame(60.0 + j as f64 * 0.1, *shutter);
        }
        nikon.pano(120.0, 30, 4.5);
        let (_, tree) = tree_of(&[&nikon]);
        assert_eq!(set_sizes(&tree), vec![vec![5, 3, 150]]);
    }

    #[test]
    fn sessions_split_at_long_gaps() {
        let mut nikon = Camera::nikon("A");
        nikon.pano(0.0, 10, 4.5).pano(3600.0, 10, 4.5);
        let (_, tree) = tree_of(&[&nikon]);
        assert_eq!(tree.sessions.len(), 2);
    }

    #[test]
    fn a_cut_splits_a_set_and_a_join_puts_it_back() {
        let mut nikon = Camera::nikon("A");
        nikon.pano(0.0, 20, 4.5);
        let files = nikon.files.clone();
        let cut_at = files[50].id.clone();
        let mut overrides = Overrides::default();
        overrides.cuts.insert(cut_at.clone());
        let tree = build(&files, &overrides);
        assert_eq!(set_sizes(&tree), vec![vec![50, 50]]);
        assert_eq!(tree.sessions[0].sets[1].key, NodeKey::Set(cut_at.clone()));

        // A join where there is no boundary to remove changes nothing.
        let mut joined = Overrides::default();
        joined.joins.insert(cut_at);
        assert_eq!(set_sizes(&build(&files, &joined)), vec![vec![100]]);
    }

    #[test]
    fn joining_across_a_session_boundary_merges_the_sessions() {
        let mut nikon = Camera::nikon("A");
        nikon.pano(0.0, 10, 4.5).pano(2000.0, 10, 4.5);
        let files = nikon.files.clone();
        let mut overrides = Overrides::default();
        overrides.joins.insert(files[50].id.clone());
        let tree = build(&files, &overrides);
        assert_eq!(tree.sessions.len(), 1);
        assert_eq!(set_sizes(&tree), vec![vec![100]]);
    }

    #[test]
    fn capture_order_wins_over_file_numbering_that_wrapped() {
        let mut nikon = Camera::nikon("A");
        nikon.number = 9_997;
        nikon.pano(0.0, 2, 4.5);
        let (files, tree) = tree_of(&[&nikon]);
        let order: Vec<&str> = tree.sessions[0].files().map(|i| files[i].name()).collect();
        assert_eq!(order.first(), Some(&"PHC_9998.NEF"));
        assert_eq!(order.last(), Some(&"PHC_0007.NEF"));
    }

    #[test]
    fn one_camera_on_two_cards_is_one_body() {
        let mut first = Camera::nikon("CARD_A");
        first.pano(0.0, 10, 4.5);
        let mut second = Camera::nikon("CARD_B");
        second.number = first.number;
        second.pano(10.0 * 4.5 + 30.0, 10, 4.5);
        let (_, tree) = tree_of(&[&first, &second]);
        assert_eq!(tree.bodies.len(), 1);
        assert_eq!(tree.sessions.len(), 1, "a card swap mid-shoot is still one session");
    }

    #[test]
    fn a_camera_with_no_serial_is_followed_across_cards_by_its_numbering() {
        let mut first = Camera::nikon("CARD_A");
        first.serial = None;
        first.pano(0.0, 5, 4.5);
        let mut second = Camera::nikon("CARD_B");
        second.serial = None;
        second.number = first.number;
        second.pano(5.0 * 4.5 + 60.0, 5, 4.5);
        let mut unrelated = Camera::nikon("CARD_C");
        unrelated.serial = None;
        unrelated.number = 5000;
        unrelated.pano(5000.0, 5, 4.5);
        let (_, tree) = tree_of(&[&first, &second, &unrelated]);
        assert_eq!(tree.bodies.len(), 2);
    }

    #[test]
    fn a_body_writing_two_serials_is_still_one_camera() {
        let mut dngs = Camera::nikon("D");
        dngs.make = "DJI";
        dngs.model = "FCA188";
        dngs.serial = Some("9VNQP242A116RC");
        let mut jpgs = Camera::nikon("D");
        jpgs.make = "DJI";
        jpgs.model = "FCA188";
        jpgs.serial = Some("9VMQNBP2A11316");
        jpgs.number = 5000;
        for i in 0..10 {
            dngs.frame(i as f64 * 10.0, 1.0 / 500.0);
            jpgs.frame(i as f64 * 10.0 + 0.3, 1.0 / 500.0);
        }
        let (_, tree) = tree_of(&[&dngs, &jpgs]);
        assert_eq!(tree.bodies.len(), 1);
        // Each press is one shot of two files.
        let set = &tree.sessions[0].sets[0];
        assert!(set.brackets.iter().flat_map(|b| b.shots.iter()).all(|shot| shot.len() == 2));
    }

    #[test]
    fn a_wrong_camera_clock_can_be_corrected() {
        let mut nikon = Camera::nikon("A");
        nikon.pano(0.0, 5, 4.5);
        let files = nikon.files.clone();
        let plain = build(&files, &Overrides::default());
        let mut overrides = Overrides::default();
        overrides.clock.insert(plain.bodies[0].key.clone(), 3600);
        let shifted = build(&files, &overrides);
        assert_eq!(shifted.sessions[0].t0, plain.sessions[0].t0 + 3600.0);
    }

    #[test]
    fn a_session_with_one_set_offers_only_the_session() {
        let mut nikon = Camera::nikon("A");
        nikon.pano(0.0, 20, 4.5);
        let (_, tree) = tree_of(&[&nikon]);
        assert_eq!(tree.nodes().len(), 1);
    }
}
