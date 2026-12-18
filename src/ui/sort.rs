//! The sort screen: ingested photos on the left, grouped the way they were shot, To-do
//! cards on the right, and noodles between them saying which photos go to which asset.
//!
//! Nothing moves until **Sort files**. Until then everything here is a plan, remembered on
//! this PC ([`crate::sort::session`]) and undoable.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::Arc;
use std::thread;

use super::{colors, layout, small_icon, AppState, AssetListState, AssetType, Screen, SmallIcon};
use crate::sort::group::{self, Bracket, NodeKey, Tree};
use crate::sort::job::{self as sort_job, CardPlan, FileMove, SortMsg, SortPlan};
use crate::sort::matcher::{self, Card, Link, NodeInfo, Proposal, SplitProposal};
use crate::sort::session::{History, Origin, SortSession};
use crate::sort::shots::{self, Loaded, Progress};
use crate::sort::{self as sorting, CardIngest, FileId, SortFile};

/// Where a noodle ends.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Socket {
    Node(NodeKey),
    Card(String),
}

/// A noodle being dragged.
pub struct Drag {
    pub from: Socket,
    /// A connection picked up to re-route (Ctrl+drag), removed when it lands elsewhere.
    pub picked: Option<(NodeKey, String)>,
    /// How well each socket on the other side fits, for lighting them up.
    pub fits: HashMap<Socket, f64>,
}

pub struct Job {
    rx: Receiver<SortMsg>,
    cancel: Arc<AtomicBool>,
    pub done: usize,
    pub total: usize,
    pub failed_cards: Vec<String>,
}

impl Job {
    /// Asked to stop, and not there yet.
    pub fn stopping(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }
}

/// One row of the suggestions dialog.
pub enum Suggestion {
    Connect(Proposal),
    Split(Box<SplitProposal>),
}

pub struct Suggestions {
    pub items: Vec<(Suggestion, bool)>,
}

pub struct SplitConfirm {
    pub node: NodeKey,
    pub cut_at: FileId,
    pub before: usize,
    pub after: usize,
}

pub struct SortConfirm {
    pub plan: SortPlan,
    /// Per card: title shown, destination, file count, notes (warnings, renames).
    pub rows: Vec<(String, String, usize, Vec<String>)>,
    pub blocked: Vec<String>,
}

#[derive(Default)]
pub struct NameState {
    pub text: String,
    pub editing: bool,
    pub error: Option<String>,
    /// Committed by the person, so it is renamed in Notion now rather than at sort time.
    pub committed: bool,
}

/// Decoded thumbnails, loaded on a couple of worker threads so a scroll never waits on
/// the NAS.
#[derive(Default)]
pub struct Thumbs {
    textures: HashMap<PathBuf, egui::TextureHandle>,
    pending: HashSet<PathBuf>,
    failed: HashSet<PathBuf>,
    tx: Option<Sender<PathBuf>>,
    rx: Option<Receiver<(PathBuf, Option<egui::ColorImage>)>>,
}


/// Thumbnails are scene-linear, with no exposure applied, so a dark frame is nearly black.
/// For picking a set out by eye they are lifted so their brightest few percent sit near
/// white. Display only: the files on disk are untouched.
fn lift(image: &mut image::RgbaImage) {
    let mut luma: Vec<u8> = image
        .pixels()
        .map(|p| ((p[0] as u32 * 3 + p[1] as u32 * 6 + p[2] as u32) / 10) as u8)
        .collect();
    if luma.is_empty() {
        return;
    }
    luma.sort_unstable();
    let high = luma[luma.len() * 97 / 100].max(1) as f32;
    let gain = (220.0 / high).clamp(1.0, 48.0);
    if gain <= 1.05 {
        return;
    }
    for pixel in image.pixels_mut() {
        for channel in 0..3 {
            pixel[channel] = (pixel[channel] as f32 * gain).min(255.0) as u8;
        }
    }
}

impl Thumbs {
    /// Nothing requested is still on its way.
    #[cfg(test)]
    pub fn idle(&self) -> bool {
        self.pending.is_empty()
    }

    fn ensure_workers(&mut self) {
        if self.tx.is_some() {
            return;
        }
        let (request_tx, request_rx) = channel::<PathBuf>();
        let (result_tx, result_rx) = channel();
        let request_rx = Arc::new(std::sync::Mutex::new(request_rx));
        for _ in 0..3 {
            let requests = request_rx.clone();
            let results = result_tx.clone();
            thread::spawn(move || loop {
                let next = requests.lock().unwrap_or_else(|p| p.into_inner()).recv();
                let Ok(path) = next else {
                    return;
                };
                let image = std::fs::read(&path)
                    .ok()
                    .and_then(|bytes| image::load_from_memory(&bytes).ok())
                    .map(|decoded| {
                        let mut rgba = decoded.to_rgba8();
                        lift(&mut rgba);
                        egui::ColorImage::from_rgba_unmultiplied(
                            [rgba.width() as usize, rgba.height() as usize],
                            rgba.as_raw(),
                        )
                    });
                if results.send((path, image)).is_err() {
                    return;
                }
            });
        }
        self.tx = Some(request_tx);
        self.rx = Some(result_rx);
    }

    /// The thumbnail, if it has loaded; asks for it if not.
    pub fn get(&mut self, path: &std::path::Path) -> Option<&egui::TextureHandle> {
        if !self.textures.contains_key(path) && !self.pending.contains(path) && !self.failed.contains(path) {
            self.ensure_workers();
            if let Some(tx) = &self.tx {
                if tx.send(path.to_path_buf()).is_ok() {
                    self.pending.insert(path.to_path_buf());
                }
            }
        }
        self.textures.get(path)
    }

    fn pump(&mut self, ctx: &egui::Context) {
        let Some(rx) = &self.rx else {
            return;
        };
        for _ in 0..64 {
            let Ok((path, image)) = rx.try_recv() else {
                break;
            };
            self.pending.remove(&path);
            match image {
                Some(image) => {
                    let texture = ctx.load_texture(format!("sort-thumb:{}", path.display()), image, egui::TextureOptions::LINEAR);
                    self.textures.insert(path, texture);
                }
                None => {
                    self.failed.insert(path);
                }
            }
        }
        if !self.pending.is_empty() {
            ctx.request_repaint();
        }
    }
}

/// Where things were drawn last frame, in screen points. The headless UI walkthrough
/// aims its clicks with this; nothing else reads it.
#[derive(Default, Clone)]
pub struct Geometry {
    pub columns: Vec<egui::Rect>,
    pub sockets: HashMap<Socket, egui::Pos2>,
    pub nodes: HashMap<NodeKey, egui::Rect>,
    pub cards: HashMap<String, egui::Rect>,
    pub names: HashMap<String, egui::Rect>,
    pub squares: HashMap<NodeKey, egui::Rect>,
    /// Thumbnails of expanded nodes: the node, the bracket's index in it, where.
    pub thumbs: Vec<(NodeKey, usize, egui::Rect)>,
    /// Gaps between thumbnails that a split can go in.
    pub gaps: Vec<(NodeKey, egui::Rect)>,
    pub merges: Vec<(NodeKey, egui::Rect)>,
    /// Named buttons: header and dialog controls.
    pub buttons: HashMap<&'static str, egui::Rect>,
}

#[derive(Default)]
pub enum Load {
    #[default]
    Idle,
    Loading {
        rx: Receiver<Loaded>,
        progress: Arc<Progress>,
    },
    Ready,
}

#[derive(Default)]
pub struct SortScreen {
    pub load: Load,
    /// Every loaded file, set-aside ones included.
    pub all_files: Vec<SortFile>,
    /// The files the tree is built from (not set aside), which its indices point into.
    pub files: Vec<SortFile>,
    pub cards_on_disk: Vec<CardIngest>,
    pub tree: Tree,
    pub nodes: Vec<NodeInfo>,
    pub cards: Vec<Card>,
    pub cards_stale: bool,
    pub session: SortSession,
    pub session_loaded: bool,
    pub history: History,
    pub expanded: HashSet<NodeKey>,
    pub drag: Option<Drag>,
    pub scroll: [f32; 2],
    pub scroll_to: [Option<f32>; 2],
    /// A tree row to bring into view on the next frame.
    pub reveal: Option<NodeKey>,
    pub filter: String,
    pub hide_connected: bool,
    pub show_older: bool,
    /// HDRIs and textures filtered out of the card list; nothing is, to start with.
    pub hidden_types: [bool; 2],
    pub suggestions: Option<Suggestions>,
    pub split_confirm: Option<SplitConfirm>,
    pub confirm: Option<SortConfirm>,
    pub names: HashMap<String, NameState>,
    pub thumbs: Thumbs,
    pub job: Option<Job>,
    pub result: Option<String>,
    /// Files going to each card, for the counts on the right.
    pub counts: HashMap<String, usize>,
    /// Unsorted files waiting under the ingest root, for the header button.
    pub unsorted: Option<usize>,
    /// Files connected to at least one card, each counted once however many it goes to.
    pub pending_files: usize,
    /// Suggestions put off with "Not now": not asked again, or quietly applied on the next
    /// load, until PHASE restarts.
    pub snoozed: HashSet<(NodeKey, String)>,
    pub snoozed_splits: HashSet<FileId>,
    pub count_rx: Option<Receiver<usize>>,
    pub geometry: Geometry,
}

impl SortScreen {
    #[cfg(test)]
    pub fn thumbs_idle(&self) -> bool {
        self.thumbs.idle()
    }

    /// Files connected to somewhere, and how many cards they go to, for the header button.
    pub fn pending(&self) -> (usize, usize) {
        (self.pending_files, self.counts.len())
    }

    fn card(&self, page_id: &str) -> Option<&Card> {
        self.cards.iter().find(|card| card.page_id == page_id)
    }

    /// The name a card will be sorted under: what the person typed, or the fix of its
    /// Notion title.
    pub fn name_of(&self, card: &Card) -> String {
        match self.names.get(&card.page_id) {
            Some(state) if state.committed || state.editing => state.text.clone(),
            _ => sorting::slug::suggested_slug(&card.title),
        }
    }

    fn links(&self) -> Vec<Link> {
        self.session
            .connections
            .iter()
            .map(|c| Link {
                node: c.node.clone(),
                page_id: c.page_id.clone(),
            })
            .collect()
    }

    /// Rebuild the tree after anything that changes grouping, keeping connections on the
    /// nodes that now hold their files.
    fn rebuild(&mut self) {
        self.files = self
            .all_files
            .iter()
            .filter(|file| !self.session.ignored.contains(&file.id))
            .cloned()
            .collect();
        self.tree = group::build(&self.files, &self.session.overrides);
        self.nodes = matcher::nodes_of(&self.tree, &self.files);
        self.session.reconcile(&self.tree, &self.files);
        self.recount();
    }

    fn recount(&mut self) {
        let mut counts: HashMap<String, usize> = HashMap::new();
        let mut pending = 0;
        for session in &self.tree.sessions {
            for set in &session.sets {
                let key = if session.sets.len() > 1 { &set.key } else { &session.key };
                let cards = self.session.cards_for(&self.tree, key);
                if !cards.is_empty() {
                    pending += set.file_count();
                }
                for page in cards {
                    *counts.entry(page).or_default() += set.file_count();
                }
            }
        }
        self.counts = counts;
        self.pending_files = pending;
    }

    fn filtered(&self, proposals: Vec<Proposal>) -> Vec<Proposal> {
        proposals
            .into_iter()
            .filter(|p| {
                let pair = (p.node.clone(), p.page_id.clone());
                !self.session.dismissed.contains(&pair) && !self.snoozed.contains(&pair)
            })
            .collect()
    }

    /// What the matcher is confident about now, less anything someone already removed.
    fn proposals(&self) -> (Vec<Proposal>, Vec<SplitProposal>) {
        let links = self.links();
        let proposals = self.filtered(matcher::propose(&self.nodes, &self.cards, &links));
        let splits = matcher::propose_splits(&self.tree, &self.files, &self.nodes, &self.cards, &links)
            .into_iter()
            .filter(|split| !self.session.declined_splits.contains(&split.cut_at) && !self.snoozed_splits.contains(&split.cut_at))
            .collect();
        (proposals, splits)
    }

    fn persist(&mut self) {
        // Stamp every connection with its node's last file on the way to disk, so one made
        // just before a sort that gets interrupted can still find the files left behind.
        self.session.reconcile(&self.tree, &self.files);
        sorting::session::save(&self.session);
    }

    /// Record the state before a change, for undo.
    fn checkpoint(&mut self) {
        self.history.record(&self.session);
    }

    /// Offer whatever became confident after a person's change.
    fn suggest(&mut self) {
        let (proposals, splits) = self.proposals();
        if proposals.is_empty() && splits.is_empty() {
            return;
        }
        let mut items: Vec<(Suggestion, bool)> = splits.into_iter().map(|s| (Suggestion::Split(Box::new(s)), true)).collect();
        items.extend(proposals.into_iter().map(|p| (Suggestion::Connect(p), true)));
        self.suggestions = Some(Suggestions { items });
    }

    pub fn connect(&mut self, node: NodeKey, page_id: String) {
        self.checkpoint();
        self.session.connect(node, page_id, Origin::Human);
        self.recount();
        self.persist();
        self.suggest();
    }

    pub fn disconnect(&mut self, node: &NodeKey, page_id: &str) {
        self.checkpoint();
        self.session.disconnect(node, page_id);
        self.recount();
        self.persist();
    }

    /// Split a node before `cut_at`. If it was connected, the half the card fits better
    /// keeps the connection, and the other half is left for the matcher to offer a card.
    pub fn split(&mut self, node: &NodeKey, cut_at: FileId) {
        self.checkpoint();
        let moving: Vec<(String, Origin)> = self
            .session
            .connections
            .iter()
            .filter(|c| &c.node == node)
            .map(|c| (c.page_id.clone(), c.origin))
            .collect();
        self.session.overrides.joins.remove(&cut_at);
        self.session.overrides.cuts.insert(cut_at.clone());
        self.rebuild();
        if !moving.is_empty() {
            let first = NodeKey::Set(node.first().clone());
            let second = NodeKey::Set(cut_at);
            for (page_id, origin) in moving {
                let links: Vec<Link> = self.links().into_iter().filter(|l| l.page_id != page_id).collect();
                let score_of = |key: &NodeKey| {
                    matcher::explain(&self.nodes, &self.cards, &links, key, &page_id)
                        .map(|s| s.score)
                        .unwrap_or(f64::MIN)
                };
                let keeper = if score_of(&second) > score_of(&first) { second.clone() } else { first.clone() };
                self.session.connections.retain(|c| !(c.page_id == page_id && (c.node == *node || c.node == first || c.node == second)));
                self.session.connect(keeper, page_id, origin);
            }
        }
        self.recount();
        self.persist();
        self.suggest();
    }

    /// Undo the boundary before `first_of_lower`: the lower node merges into the one above.
    pub fn merge(&mut self, upper: &NodeKey, lower: &NodeKey) {
        self.checkpoint();
        let upper_has = self.session.connections.iter().any(|c| &c.node == upper);
        let lower_links: Vec<(String, Origin)> = self
            .session
            .connections
            .iter()
            .filter(|c| &c.node == lower)
            .map(|c| (c.page_id.clone(), c.origin))
            .collect();
        let at = lower.first().clone();
        self.session.overrides.cuts.remove(&at);
        self.session.overrides.joins.insert(at);
        self.rebuild();
        if !upper_has {
            // The merged node carries the upper one's key, or its session's.
            let merged = [upper.clone(), NodeKey::Session(upper.first().clone()), NodeKey::Set(upper.first().clone())]
                .into_iter()
                .find(|key| self.tree.contains(key));
            if let Some(merged) = merged {
                for (page_id, origin) in lower_links {
                    self.session.connect(merged.clone(), page_id, origin);
                }
            }
        }
        self.recount();
        self.persist();
    }

    pub fn ignore(&mut self, node: &NodeKey) {
        self.checkpoint();
        let members: Vec<FileId> = self.tree.node_files(node).into_iter().map(|i| self.files[i].id.clone()).collect();
        self.session.ignored.extend(members);
        self.rebuild();
        self.persist();
    }

    pub fn restore(&mut self, ids: &[FileId]) {
        self.checkpoint();
        for id in ids {
            self.session.ignored.remove(id);
        }
        self.rebuild();
        self.persist();
    }

    pub fn undo(&mut self) {
        if self.history.undo(&mut self.session) {
            self.rebuild();
            self.persist();
        }
    }

    pub fn redo(&mut self) {
        if self.history.redo(&mut self.session) {
            self.rebuild();
            self.persist();
        }
    }

    /// "Not now": leave them all be for the rest of this run of PHASE.
    fn snooze(&mut self) {
        let Some(suggestions) = self.suggestions.take() else {
            return;
        };
        for (item, _) in suggestions.items {
            match item {
                Suggestion::Connect(p) => {
                    self.snoozed.insert((p.node, p.page_id));
                }
                Suggestion::Split(split) => {
                    self.snoozed_splits.insert(split.cut_at);
                }
            }
        }
    }

    fn accept(&mut self) {
        let Some(suggestions) = self.suggestions.take() else {
            return;
        };
        self.checkpoint();
        // Unticked means wrong: never offered again.
        let (chosen, declined): (Vec<_>, Vec<_>) = suggestions.items.into_iter().partition(|(_, ticked)| *ticked);
        for (item, _) in declined {
            match item {
                Suggestion::Connect(p) => {
                    self.session.dismissed.insert((p.node, p.page_id));
                }
                Suggestion::Split(split) => {
                    self.session.declined_splits.insert(split.cut_at);
                }
            }
        }
        let chosen: Vec<Suggestion> = chosen.into_iter().map(|(item, _)| item).collect();
        if chosen.is_empty() {
            self.persist();
            return;
        }
        let mut regroup = false;
        for item in &chosen {
            if let Suggestion::Split(split) = item {
                self.session.overrides.joins.remove(&split.cut_at);
                self.session.overrides.cuts.insert(split.cut_at.clone());
                regroup = true;
            }
        }
        if regroup {
            self.rebuild();
        }
        for item in chosen {
            match item {
                Suggestion::Connect(p) => self.session.connect(p.node, p.page_id, Origin::Accepted),
                Suggestion::Split(split) => {
                    for half in [split.left, split.right] {
                        self.session.connect(half.node, half.page_id, Origin::Accepted);
                    }
                }
            }
        }
        self.session.reconcile(&self.tree, &self.files);
        self.recount();
        self.persist();
        // Accepting is new evidence too.
        self.suggest();
    }
}

impl AppState {
    /// Count what is waiting to be sorted, for the header button.
    pub(super) fn start_sort_count(&mut self) {
        if self.sort.count_rx.is_some() {
            return;
        }
        let root = self.config.ingest_root.clone();
        let (tx, rx) = channel();
        thread::spawn(move || {
            let _ = tx.send(sorting::unsorted_count(&sorting::discover(&root)));
        });
        self.sort.count_rx = Some(rx);
    }

    pub(super) fn open_sort(&mut self) {
        self.screen = Screen::Sort;
        if matches!(self.sort.load, Load::Idle) {
            self.start_sort_load();
        }
    }

    pub(super) fn start_sort_load(&mut self) {
        if matches!(self.sort.load, Load::Loading { .. }) {
            return;
        }
        let ingest_root = self.config.ingest_root.clone();
        let prod_root = self.config.prod_root.clone();
        // A card still being ingested has another writer for its manifest.
        let busy: HashSet<String> = self
            .ingest_runs
            .iter()
            .filter(|run| run.is_running())
            .filter_map(|run| run.dest_dir.file_name().map(|n| n.to_string_lossy().to_string()))
            .collect();
        let progress = Arc::new(Progress::default());
        let counter = progress.clone();
        let (tx, rx) = channel();
        thread::spawn(move || {
            let mut cards = sorting::discover(&ingest_root);
            for card in &mut cards {
                let recovered = sort_job::recover_from_log(card, &prod_root);
                if recovered > 0 && !busy.contains(&card.name) {
                    // Written back, not just believed: the manifest is what stops the next
                    // ingest of this card copying those files off it again.
                    match card.manifest.save(&card.dir) {
                        Ok(()) => log::info!("Recovered {recovered} sorted files for {} from its sort log", card.name),
                        Err(err) => log::warn!("Recovered {recovered} sorted files for {} but could not save that: {err}", card.name),
                    }
                }
            }
            let loaded = shots::load(cards, &counter, &shots::read_from_disk, true);
            let _ = tx.send(loaded);
        });
        self.sort.load = Load::Loading { rx, progress };
    }

    fn refresh_sort_cards(&mut self) {
        let lists: Vec<(AssetType, &crate::notion::AssetList)> = [AssetType::Hdris, AssetType::Textures]
            .into_iter()
            .filter_map(|t| match self.assets_by_type.get(&t) {
                Some(AssetListState::Loaded(list)) => Some((t, list)),
                _ => None,
            })
            .collect();
        self.sort.cards = matcher::to_do_cards(&lists);
        self.sort.cards_stale = false;
    }

    pub(super) fn pump_sort(&mut self, ctx: &egui::Context) {
        self.sort.geometry = Geometry::default();
        if let Some(count) = self.sort.count_rx.as_ref().and_then(|rx| rx.try_recv().ok()) {
            self.sort.count_rx = None;
            self.sort.unsorted = Some(count);
        }
        self.sort.thumbs.pump(ctx);

        let loaded = match &self.sort.load {
            Load::Loading { rx, .. } => rx.try_recv().ok(),
            _ => None,
        };
        if let Some(loaded) = loaded {
            self.sort.load = Load::Ready;
            if !self.sort.session_loaded {
                self.sort.session = sorting::session::load();
                self.sort.session_loaded = true;
            }
            self.sort.unsorted = Some(loaded.files.len());
            self.sort.all_files = loaded.files;
            self.sort.cards_on_disk = loaded.cards;
            self.refresh_sort_cards();
            self.sort.rebuild();
            // What the matcher is sure of goes straight in; splits need a person's say-so.
            let (proposals, splits) = self.sort.proposals();
            for proposal in proposals {
                self.sort.session.connect(proposal.node, proposal.page_id, Origin::Auto);
            }
            self.sort.recount();
            self.sort.persist();
            if !splits.is_empty() {
                self.sort.suggestions = Some(Suggestions {
                    items: splits.into_iter().map(|s| (Suggestion::Split(Box::new(s)), true)).collect(),
                });
            }
        }
        if self.sort.cards_stale && matches!(self.sort.load, Load::Ready) {
            self.refresh_sort_cards();
        }

        let mut finished = None;
        if let Some(job) = self.sort.job.as_mut() {
            while let Ok(msg) = job.rx.try_recv() {
                match msg {
                    SortMsg::Progress { done, total } => {
                        job.done = done;
                        job.total = total;
                    }
                    SortMsg::CardFailed { page_id, error } => {
                        job.failed_cards.push(format!("{page_id}: {error}"));
                    }
                    SortMsg::Renamed { page_id, title } => {
                        rename_in_lists(&mut self.assets_by_type, &page_id, &title);
                        self.sort.names.remove(&page_id);
                        self.sort.cards_stale = true;
                    }
                    SortMsg::Finished(summary) => finished = Some(summary),
                }
            }
            ctx.request_repaint();
        }
        if let Some(summary) = finished {
            let job = self.sort.job.take().unwrap();
            let mut text = format!("Sorted {} files", summary.moved);
            if summary.copied > 0 {
                text.push_str(&format!(", copied {}", summary.copied));
            }
            if summary.ignored > 0 {
                text.push_str(&format!(", set aside {}", summary.ignored));
            }
            if !summary.failed.is_empty() {
                text.push_str(&format!(". {} could not be moved: {}", summary.failed.len(), summary.failed[0].1));
            }
            if !job.failed_cards.is_empty() {
                text.push_str(&format!(". {} cards skipped: {}", job.failed_cards.len(), job.failed_cards.join("; ")));
            }
            log::info!("{text}");
            self.sort.result = Some(text);
            for t in [AssetType::Hdris, AssetType::Textures] {
                if let Some(AssetListState::Loaded(list)) = self.assets_by_type.get(&t) {
                    let _ = crate::cache::save(t.cache_name(), list);
                }
            }
            // Sorted files have left: start again from what is still waiting.
            self.sort.load = Load::Idle;
            self.start_sort_load();
        }
    }

    fn start_sort_job(&mut self, plan: SortPlan) {
        let (tx, rx) = channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let stop = cancel.clone();
        let tokens = self.auth_tokens.clone();
        let guard_tokens = self.auth_tokens.clone();
        let sink = self.token_sink();
        let guard_sink = sink.clone();
        let total = plan.files.len();
        log::info!("Sorting {total} files into {} cards", plan.cards.len());
        thread::spawn(move || {
            let rename = move |page_id: &str, title: &str| -> Result<(), String> {
                let token = super::rename::access_token(&tokens, &sink)?;
                crate::notion::rename_page_title(&token, page_id, title).map_err(|e| e.to_string())
            };
            // The rename log is read afresh, once, as the job starts: what the screen
            // showed when Sort was clicked may be minutes old.
            let log = std::sync::OnceLock::<Result<crate::rename::Snapshot, String>>::new();
            let guard = move |card: &CardPlan| -> Result<(), String> {
                let log = log.get_or_init(|| super::rename::fresh_log(&guard_tokens, &guard_sink));
                crate::rename::guard_write(log.as_ref().map_err(String::as_str), card.asset_type, Some(&card.page_id), &card.slug)
            };
            sort_job::run(plan, &rename, &guard, &tx, &stop);
        });
        self.sort.job = Some(Job {
            rx,
            cancel,
            done: 0,
            total,
            failed_cards: Vec::new(),
        });
    }

    /// Everything Sort files would do, for the confirmation.
    /// Every card PHASE knows of, of every type, for the slug uniqueness check:
    /// (page id, title, whether it is To-do, what it is).
    fn every_card_name(&self) -> Vec<(String, String, bool, &'static str)> {
        let mut every = Vec::new();
        for (asset_type, state) in &self.assets_by_type {
            let AssetListState::Loaded(list) = state else {
                continue;
            };
            let kind = match asset_type {
                AssetType::Hdris => "HDRI",
                AssetType::Textures => "texture",
                AssetType::Models => "model",
            };
            for asset in &list.assets {
                let to_do = asset.status.as_ref().is_some_and(|s| s.group == crate::notion::StatusGroup::ToDo);
                every.push((asset.page_id.clone(), asset.slug.clone(), to_do, kind));
            }
        }
        every
    }

    fn build_sort_plan(&self) -> SortConfirm {
        let sort = &self.sort;
        let every = self.every_card_name();
        let named: Vec<sorting::slug::NamedCard> = every
            .iter()
            .map(|(page_id, title, to_do, kind)| sorting::slug::NamedCard {
                page_id,
                title,
                to_do: *to_do,
                kind,
            })
            .collect();

        let mut blocked = Vec::new();
        let busy: HashSet<String> = self
            .ingest_runs
            .iter()
            .filter(|run| run.is_running())
            .filter_map(|run| run.dest_dir.file_name().map(|n| n.to_string_lossy().to_string()))
            .collect();
        let mut plans: BTreeMap<String, CardPlan> = BTreeMap::new();
        let mut files = Vec::new();
        for session in &sort.tree.sessions {
            for set in &session.sets {
                let key = if session.sets.len() > 1 { &set.key } else { &session.key };
                let cards = sort.session.cards_for(&sort.tree, key);
                if cards.is_empty() {
                    continue;
                }
                let mut usable = Vec::new();
                for page_id in cards {
                    if plans.contains_key(&page_id) {
                        usable.push(page_id);
                        continue;
                    }
                    let Some(card) = sort.card(&page_id) else {
                        continue;
                    };
                    let name = sort.name_of(card);
                    if let Err(problem) = sorting::slug::check(&name, &page_id, &named) {
                        let note = format!("{name}: {}", problem.message());
                        if !blocked.contains(&note) {
                            blocked.push(note);
                        }
                        continue;
                    }
                    if let Err(why) = self.check_rename_guard(card.asset_type, Some(&page_id), &name) {
                        let note = format!("{name}: {why}");
                        if !blocked.contains(&note) {
                            blocked.push(note);
                        }
                        continue;
                    }
                    let renamed = sort.names.get(&page_id).is_some_and(|n| n.committed);
                    plans.insert(
                        page_id.clone(),
                        CardPlan {
                            page_id: page_id.clone(),
                            asset_type: card.asset_type,
                            slug: name.clone(),
                            rename_from: (card.title != name && !renamed).then(|| card.title.clone()),
                        },
                    );
                    usable.push(page_id);
                }
                if usable.is_empty() {
                    continue;
                }
                for index in set.files() {
                    let file = &sort.files[index];
                    if busy.contains(&file.id.card) {
                        continue;
                    }
                    files.push(FileMove {
                        file: file.id.clone(),
                        src: file.abs.clone(),
                        size: file.size,
                        blake3: file.blake3.clone(),
                        thumb: file.thumb.clone(),
                        cards: usable.clone(),
                    });
                }
            }
        }
        for card in &busy {
            blocked.push(format!("{card} is still being ingested; its files are left for later"));
        }

        let mut rows = Vec::new();
        for plan in plans.values() {
            let count = files.iter().filter(|f| f.cards.contains(&plan.page_id)).count();
            let raw = self.config.prod_root.join(sort_job::raw_dir_rel(plan));
            let mut notes = Vec::new();
            if let Some(old) = &plan.rename_from {
                notes.push(format!("renames \"{old}\" in Notion"));
            }
            let existing = std::fs::read_dir(&raw).map(|entries| entries.count()).unwrap_or(0);
            if existing > 0 {
                notes.push(format!("raw already has {existing} files"));
            }
            let copies = files
                .iter()
                .filter(|f| f.cards.len() > 1 && f.cards[1..].contains(&plan.page_id))
                .count();
            if copies > 0 {
                notes.push(format!("{copies} copied, also going elsewhere"));
            }
            rows.push((plan.slug.clone(), raw.display().to_string(), count, notes));
        }
        let ignores: Vec<FileId> = sort.session.ignored.iter().cloned().collect();
        SortConfirm {
            plan: SortPlan {
                prod_root: self.config.prod_root.clone(),
                ingest_root: self.config.ingest_root.clone(),
                cards: plans.into_values().collect(),
                files,
                ignores,
                who: self
                    .logged_in_identity
                    .as_ref()
                    .map(|identity| identity.name.clone())
                    .unwrap_or_else(|| "someone".into()),
            },
            rows,
            blocked,
        }
    }

    /// A name typed into a card: renamed in Notion straight away.
    fn commit_name(&mut self, page_id: &str) {
        let Some(card) = self.sort.card(page_id).cloned() else {
            return;
        };
        let Some(state) = self.sort.names.get_mut(page_id) else {
            return;
        };
        state.editing = false;
        let text = state.text.trim().to_string();
        let every = self.every_card_name();
        let named: Vec<sorting::slug::NamedCard> = every
            .iter()
            .map(|(page_id, title, to_do, kind)| sorting::slug::NamedCard {
                page_id,
                title,
                to_do: *to_do,
                kind,
            })
            .collect();
        if text == sorting::slug::suggested_slug(&card.title) || text == card.title {
            // Unchanged: leave it to the sort.
            self.sort.names.remove(page_id);
            return;
        }
        let guarded = self.check_rename_guard(card.asset_type, Some(page_id), &text);
        match sorting::slug::check(&text, page_id, &named) {
            _ if guarded.is_err() => {
                let state = self.sort.names.get_mut(page_id).unwrap();
                state.error = guarded.err();
                state.editing = true;
            }
            Ok(()) => {
                let state = self.sort.names.get_mut(page_id).unwrap();
                state.error = None;
                state.committed = true;
                state.text = text.clone();
                let key = super::RowKey {
                    asset_type: card.asset_type,
                    slug: card.title.clone(),
                };
                super::start_title_rename(self, &key, page_id, &text);
            }
            Err(problem) => {
                let state = self.sort.names.get_mut(page_id).unwrap();
                state.error = Some(problem.message());
                state.editing = true;
            }
        }
    }
}

/// Keep the in-memory card lists in step with a rename Notion has accepted.
fn rename_in_lists(lists: &mut HashMap<AssetType, AssetListState>, page_id: &str, title: &str) {
    for state in lists.values_mut() {
        if let AssetListState::Loaded(list) = state {
            if let Some(asset) = list.assets.iter_mut().find(|asset| asset.page_id == page_id) {
                asset.slug = title.to_string();
            }
        }
    }
}

// ── Drawing ──────────────────────────────────────────────────────────────────────────────

/// A row's geometry in its column, in content coordinates, so off-screen sockets still
/// know where they are.
struct Row {
    top: f32,
    height: f32,
    kind: RowKind,
}

enum RowKind {
    Day(String),
    Node {
        key: NodeKey,
        session: usize,
        /// Index of the set within its session, for set rows.
        set: Option<usize>,
    },
    /// The strip between two sets that merges them.
    Merge { upper: NodeKey, lower: NodeKey },
    Ignored,
    Card(usize),
    Older(usize),
}

fn squares_per_line(width: f32) -> usize {
    (((width + layout::SORT_SQUARE_GAP) / (layout::SORT_SQUARE + layout::SORT_SQUARE_GAP)).floor() as usize).max(1)
}

/// The representative frame of a bracket: its middle exposure.
fn middle_frame(files: &[SortFile], bracket: &Bracket) -> usize {
    let mut shots: Vec<usize> = bracket.shots.iter().map(|shot| shot[0]).collect();
    shots.sort_by(|a, b| {
        let ea = files[*a].shot.exposure_time.unwrap_or(0.0);
        let eb = files[*b].shot.exposure_time.unwrap_or(0.0);
        ea.total_cmp(&eb)
    });
    shots[shots.len() / 2]
}

/// Brackets of a node: all of a session's, or one set's.
fn node_brackets(tree: &Tree, session: usize, set: Option<usize>) -> Vec<(usize, &Bracket)> {
    let session = &tree.sessions[session];
    match set {
        Some(set) => session.sets[set].brackets.iter().map(|b| (set, b)).collect(),
        None => session
            .sets
            .iter()
            .enumerate()
            .flat_map(|(index, set)| set.brackets.iter().map(move |b| (index, b)))
            .collect(),
    }
}

/// Where each thumbnail of an expanded node goes: one per bracket (one per frame for
/// fixed exposures), spaced by how long the camera paused between them.
fn thumb_layout(files: &[SortFile], tree: &Tree, brackets: &[(usize, &Bracket)], width: f32) -> (Vec<(egui::Rect, usize)>, f32) {
    let mut out = Vec::new();
    let (mut x, mut y) = (0.0f32, 0.0f32);
    let mut previous_end: Option<f64> = None;
    let mut line_height = 0.0f32;
    let thumb = layout::SORT_THUMB_MAX;
    for (index, (_, bracket)) in brackets.iter().enumerate() {
        let start = tree.times[bracket.first_file()];
        let pause = previous_end.map(|end| (start - end).max(0.0)).unwrap_or(0.0);
        let extra = if previous_end.is_some() {
            ((1.0 + pause / 10.0).log2() as f32 * layout::SORT_PAUSE_SPACING).clamp(0.0, layout::SORT_PAUSE_SPACING_MAX)
        } else {
            0.0
        };
        let rep = middle_frame(files, bracket);
        let _ = rep;
        let size = egui::vec2(thumb, thumb * 0.67);
        let step = if x > 0.0 { layout::SORT_THUMB_GAP + extra } else { 0.0 };
        if x > 0.0 && x + step + size.x > width {
            x = 0.0;
            y += line_height + layout::SORT_THUMB_GAP;
            line_height = 0.0;
        } else {
            x += step;
        }
        out.push((egui::Rect::from_min_size(egui::pos2(x, y), size), index));
        x += size.x;
        line_height = line_height.max(size.y);
        previous_end = Some(
            bracket
                .files()
                .map(|i| tree.times[i] + files[i].shot.exposure_time.unwrap_or(0.0))
                .fold(f64::MIN, f64::max),
        );
    }
    (out, if brackets.is_empty() { 0.0 } else { y + line_height })
}

fn node_height(sort: &SortScreen, key: &NodeKey, session: usize, set: Option<usize>, width: f32) -> f32 {
    let count = match set {
        Some(set) => sort.tree.sessions[session].sets[set].file_count(),
        None => sort.tree.sessions[session].file_count(),
    };
    let lines = count.div_ceil(squares_per_line(width));
    let squares = lines as f32 * (layout::SORT_SQUARE + layout::SORT_SQUARE_GAP);
    let mut height = layout::SORT_ROW_PADDING * 2.0 + layout::SORT_ROW_TITLE_HEIGHT + squares;
    if sort.expanded.contains(key) {
        let brackets = node_brackets(&sort.tree, session, set);
        let (_, thumbs) = thumb_layout(&sort.files, &sort.tree, &brackets, width);
        height += thumbs + layout::SORT_ROW_PADDING;
    }
    height
}

fn tree_rows(sort: &SortScreen, width: f32) -> Vec<Row> {
    let mut rows = Vec::new();
    let mut y = 0.0;
    let mut day = String::new();
    for (index, session) in sort.tree.sessions.iter().enumerate() {
        let local = session.t0 as i64 + session.zone as i64;
        let this_day = sorting::fmt_day(local);
        if this_day != day {
            rows.push(Row {
                top: y,
                height: layout::SORT_DAY_HEADER_HEIGHT,
                kind: RowKind::Day(this_day.clone()),
            });
            y += layout::SORT_DAY_HEADER_HEIGHT;
            day = this_day;
        }
        // Two sessions of one camera with nothing between them can be joined back up: a
        // long wait (bystanders, the light, darkness) splits a shoot as well as a move does.
        if index > 0 && sort.tree.sessions[index - 1].body == session.body {
            rows.push(Row {
                top: y - layout::SORT_ROW_GAP,
                height: layout::SORT_ROW_GAP + 4.0,
                kind: RowKind::Merge {
                    upper: sort.tree.sessions[index - 1].key.clone(),
                    lower: session.key.clone(),
                },
            });
        }
        let height = node_height(sort, &session.key, index, None, width - layout::SORT_ROW_PADDING * 2.0);
        rows.push(Row {
            top: y,
            height,
            kind: RowKind::Node {
                key: session.key.clone(),
                session: index,
                set: None,
            },
        });
        y += height + layout::SORT_ROW_GAP;
        if session.sets.len() > 1 {
            for (set_index, set) in session.sets.iter().enumerate() {
                if set_index > 0 {
                    rows.push(Row {
                        top: y - layout::SORT_ROW_GAP,
                        height: layout::SORT_ROW_GAP + 4.0,
                        kind: RowKind::Merge {
                            upper: session.sets[set_index - 1].key.clone(),
                            lower: set.key.clone(),
                        },
                    });
                }
                let inner = width - layout::SORT_SET_INDENT - layout::SORT_ROW_PADDING * 2.0;
                let height = node_height(sort, &set.key, index, Some(set_index), inner);
                rows.push(Row {
                    top: y,
                    height,
                    kind: RowKind::Node {
                        key: set.key.clone(),
                        session: index,
                        set: Some(set_index),
                    },
                });
                y += height + layout::SORT_ROW_GAP;
            }
        }
    }
    if !sort.session.ignored.is_empty() {
        rows.push(Row {
            top: y + layout::SORT_ROW_GAP,
            height: layout::SORT_DAY_HEADER_HEIGHT,
            kind: RowKind::Ignored,
        });
    }
    rows
}

fn card_visible(sort: &SortScreen, card: &Card) -> bool {
    let type_index = if card.asset_type == AssetType::Textures { 1 } else { 0 };
    if sort.hidden_types[type_index] {
        return false;
    }
    if sort.hide_connected && sort.counts.contains_key(&card.page_id) {
        return false;
    }
    let name = sort.name_of(card);
    super::slug_matches_search(&name, &sort.filter) || super::slug_matches_search(&card.title, &sort.filter)
}

/// Cards made long before anything on these cards was shot have nothing here.
fn older_cutoff(sort: &SortScreen) -> Option<i64> {
    sort.tree
        .sessions
        .iter()
        .map(|s| s.t0 as i64)
        .min()
        .map(|t| t - 30 * 86_400)
}

fn card_rows(sort: &SortScreen) -> Vec<Row> {
    let cutoff = older_cutoff(sort);
    let is_older = |card: &Card| match (card.created, cutoff) {
        (Some(created), Some(cutoff)) => created < cutoff,
        (None, _) => true,
        _ => false,
    };
    let mut rows = Vec::new();
    let mut y = 0.0;
    let older: Vec<usize> = (0..sort.cards.len())
        .filter(|i| is_older(&sort.cards[*i]) && card_visible(sort, &sort.cards[*i]))
        .collect();
    if !older.is_empty() {
        rows.push(Row {
            top: y,
            height: layout::SORT_DAY_HEADER_HEIGHT,
            kind: RowKind::Older(older.len()),
        });
        y += layout::SORT_DAY_HEADER_HEIGHT;
        if sort.show_older {
            for index in older {
                rows.push(Row {
                    top: y,
                    height: layout::SORT_CARD_ROW_HEIGHT,
                    kind: RowKind::Card(index),
                });
                y += layout::SORT_CARD_ROW_HEIGHT + layout::SORT_ROW_GAP;
            }
        }
    }
    let mut day = String::new();
    for (index, card) in sort.cards.iter().enumerate() {
        if is_older(card) || !card_visible(sort, card) {
            continue;
        }
        let local = card.created.unwrap_or(0) + sorting::local_utc_offset_secs() as i64;
        let this_day = sorting::fmt_day(local);
        if this_day != day {
            rows.push(Row {
                top: y,
                height: layout::SORT_DAY_HEADER_HEIGHT,
                kind: RowKind::Day(this_day.clone()),
            });
            y += layout::SORT_DAY_HEADER_HEIGHT;
            day = this_day;
        }
        rows.push(Row {
            top: y,
            height: layout::SORT_CARD_ROW_HEIGHT,
            kind: RowKind::Card(index),
        });
        y += layout::SORT_CARD_ROW_HEIGHT + layout::SORT_ROW_GAP;
    }
    rows
}

fn rows_height(rows: &[Row]) -> f32 {
    rows.last().map(|row| row.top + row.height).unwrap_or(0.0) + layout::SORT_COLUMN_PADDING
}

fn text(painter: &egui::Painter, pos: egui::Pos2, align: egui::Align2, text: &str, size: f32, color: egui::Color32) -> egui::Rect {
    painter.text(pos, align, text, egui::FontId::proportional(size), color)
}

fn chip(painter: &egui::Painter, left: egui::Pos2, label: &str, color: egui::Color32) -> f32 {
    let font = egui::FontId::proportional(layout::SORT_DETAIL_SIZE - 1.0);
    let galley = painter.layout_no_wrap(label.to_string(), font, color);
    let rect = egui::Rect::from_min_size(
        egui::pos2(left.x, left.y - layout::SORT_CHIP_HEIGHT / 2.0),
        egui::vec2(galley.size().x + layout::SORT_CHIP_PADDING_X * 2.0, layout::SORT_CHIP_HEIGHT),
    );
    painter.rect_filled(rect, rect.height() / 2.0, colors::colored_background(color));
    painter.galley(
        egui::pos2(rect.left() + layout::SORT_CHIP_PADDING_X, rect.center().y - galley.size().y / 2.0),
        galley,
        color,
    );
    rect.width()
}

fn plural(count: usize, noun: &str) -> String {
    if count == 1 {
        format!("1 {noun}")
    } else {
        format!("{} {noun}s", fmt_count(count))
    }
}

pub fn fmt_thousands(count: usize) -> String {
    fmt_count(count)
}

fn fmt_count(count: usize) -> String {
    let digits = count.to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

fn socket_color(connected: bool, origin: Option<Origin>) -> egui::Color32 {
    match (connected, origin) {
        (true, Some(Origin::Human)) => colors::NOODLE_HUMAN,
        (true, _) => colors::NOODLE_AUTO,
        _ => colors::SOCKET,
    }
}

fn draw_socket(painter: &egui::Painter, center: egui::Pos2, connected: bool, color: egui::Color32, hot: bool) {
    let radius = layout::SORT_SOCKET_RADIUS + if hot { 2.0 } else { 0.0 };
    if connected {
        painter.circle_filled(center, radius, color);
    } else {
        painter.circle_filled(center, radius, egui::Color32::from_gray(24));
    }
    painter.circle_stroke(center, radius, egui::Stroke::new(1.5, if hot { colors::HOVER } else { color }));
}

/// Per frame: every socket's position on screen, clamped into its column when scrolled out.
#[derive(Default)]
struct Sockets {
    at: HashMap<Socket, (egui::Pos2, bool)>,
}

pub fn draw(state: &mut AppState, ui: &mut egui::Ui) {
    let ctx = ui.ctx().clone();
    if let Load::Loading { progress, .. } = &state.sort.load {
        let read = progress.read.load(Ordering::Relaxed);
        let total = progress.total.load(Ordering::Relaxed);
        ui.centered_and_justified(|ui| {
            ui.label(
                egui::RichText::new(if total == 0 {
                    "Looking for ingested cards...".to_string()
                } else {
                    format!("Reading capture details... {} / {}", fmt_count(read), fmt_count(total))
                })
                .color(colors::TEXT_SECONDARY),
            );
        });
        ctx.request_repaint_after(std::time::Duration::from_millis(100));
        return;
    }
    if state.sort.all_files.is_empty() {
        ui.centered_and_justified(|ui| {
            ui.label(
                egui::RichText::new(match &state.sort.result {
                    Some(result) => format!("{result}. Nothing else is waiting to be sorted."),
                    None => "Nothing is waiting to be sorted.".to_string(),
                })
                .color(colors::TEXT_SECONDARY),
            );
        });
        return;
    }

    handle_keys(state, &ctx);

    let full = ui.available_rect_before_wrap();
    let tree_width = ((full.width() - layout::SORT_GUTTER) * layout::SORT_TREE_SHARE).floor();
    let left_rect = egui::Rect::from_min_size(full.min, egui::vec2(tree_width, full.height()));
    let right_rect = egui::Rect::from_min_max(egui::pos2(left_rect.right() + layout::SORT_GUTTER, full.top()), full.max);

    let mut sockets = Sockets::default();
    state.sort.geometry.columns = vec![left_rect, right_rect];
    let pointer = ctx.pointer_latest_pos();
    let origins: HashMap<(NodeKey, String), Origin> = state
        .sort
        .session
        .connections
        .iter()
        .map(|c| ((c.node.clone(), c.page_id.clone()), c.origin))
        .collect();

    let mut actions: Vec<Action> = Vec::new();
    draw_tree(state, ui, left_rect, &mut sockets, &mut actions, &origins);
    draw_cards(state, ui, right_rect, &mut sockets, &mut actions, &origins);
    state.sort.geometry.sockets = sockets.at.iter().filter(|(_, (_, shown))| *shown).map(|(s, (p, _))| (s.clone(), *p)).collect();
    draw_noodles(state, ui, full, &sockets, &mut actions, &origins, pointer);
    handle_drag(state, ui, &sockets, left_rect, right_rect, &mut actions, pointer);

    for action in actions {
        apply(state, action);
    }
    draw_dialogs(state, &ctx);
}

/// Everything the drawing code wants done, applied after drawing so no borrow of the
/// screen is held while it changes.
enum Action {
    Toggle(NodeKey),
    StartDrag(Socket, bool),
    Drop(Socket),
    CancelDrag,
    Disconnect(NodeKey, String),
    AskSplit(NodeKey, FileId, usize, usize),
    Merge(NodeKey, NodeKey),
    Ignore(NodeKey),
    RestoreAll,
    ToggleOlder,
    EditName(String),
    CommitName(String),
    Reveal(PathBuf),
    ClockShift(String, i64),
}

fn apply(state: &mut AppState, action: Action) {
    let sort = &mut state.sort;
    match action {
        Action::Toggle(key) => {
            if !sort.expanded.remove(&key) {
                sort.expanded.insert(key);
            }
        }
        Action::StartDrag(from, pick) => {
            let links = sort.links();
            let mut picked = None;
            if pick {
                picked = match &from {
                    Socket::Node(node) => sort.session.connections.iter().rev().find(|c| &c.node == node).map(|c| (c.node.clone(), c.page_id.clone())),
                    Socket::Card(page) => sort.session.connections.iter().rev().find(|c| &c.page_id == page).map(|c| (c.node.clone(), c.page_id.clone())),
                };
            }
            // A picked-up noodle drags from its other end, as in Blender.
            let from = match (&picked, &from) {
                (Some((_, page)), Socket::Node(_)) => Socket::Card(page.clone()),
                (Some((node, _)), Socket::Card(_)) => Socket::Node(node.clone()),
                _ => from,
            };
            let fits = match &from {
                Socket::Node(node) => matcher::rank_cards(&sort.nodes, &sort.cards, &links, node)
                    .into_iter()
                    .map(|(page, score)| (Socket::Card(page), score))
                    .collect(),
                Socket::Card(page) => matcher::rank_nodes(&sort.nodes, &sort.cards, &links, page)
                    .into_iter()
                    .map(|(node, score)| (Socket::Node(node), score))
                    .collect(),
            };
            sort.drag = Some(Drag { from, picked, fits });
        }
        Action::Drop(target) => {
            let Some(drag) = sort.drag.take() else {
                return;
            };
            let pair = match (&drag.from, &target) {
                (Socket::Node(node), Socket::Card(page)) | (Socket::Card(page), Socket::Node(node)) => Some((node.clone(), page.clone())),
                _ => None,
            };
            let Some((node, page)) = pair else {
                return;
            };
            if drag.picked.as_ref() == Some(&(node.clone(), page.clone())) {
                return;
            }
            if let Some((old_node, old_page)) = &drag.picked {
                sort.checkpoint();
                sort.session.disconnect(old_node, old_page);
                sort.session.dismissed.remove(&(old_node.clone(), old_page.clone()));
                sort.session.connect(node, page, Origin::Human);
                sort.recount();
                sort.persist();
                sort.suggest();
            } else {
                sort.connect(node, page);
            }
        }
        Action::CancelDrag => {
            if let Some(drag) = sort.drag.take() {
                if let Some((node, page)) = drag.picked {
                    sort.disconnect(&node, &page);
                }
            }
        }
        Action::Disconnect(node, page) => sort.disconnect(&node, &page),
        Action::AskSplit(node, cut_at, before, after) => {
            sort.split_confirm = Some(SplitConfirm { node, cut_at, before, after });
        }
        Action::Merge(upper, lower) => sort.merge(&upper, &lower),
        Action::Ignore(node) => sort.ignore(&node),
        Action::RestoreAll => {
            let all: Vec<FileId> = sort.session.ignored.iter().cloned().collect();
            sort.restore(&all);
        }
        Action::ToggleOlder => sort.show_older = !sort.show_older,
        Action::EditName(page) => {
            let text = sort
                .card(&page)
                .map(|card| sort.name_of(card))
                .unwrap_or_default();
            let entry = sort.names.entry(page).or_default();
            entry.text = text;
            entry.editing = true;
        }
        Action::CommitName(page) => state.commit_name(&page),
        Action::Reveal(path) => {
            let _ = std::process::Command::new("explorer").arg(format!("/select,{}", path.display())).spawn();
        }
        Action::ClockShift(body, seconds) => {
            sort.checkpoint();
            *sort.session.overrides.clock.entry(body).or_default() += seconds;
            sort.rebuild();
            sort.persist();
        }
    }
}

fn handle_keys(state: &mut AppState, ctx: &egui::Context) {
    if ctx.wants_keyboard_input() {
        return;
    }
    let (redo, undo, escape) = ctx.input_mut(|input| {
        let redo = input.consume_key(egui::Modifiers::COMMAND | egui::Modifiers::SHIFT, egui::Key::Z)
            || input.consume_key(egui::Modifiers::COMMAND, egui::Key::Y);
        let undo = input.consume_key(egui::Modifiers::COMMAND, egui::Key::Z);
        let escape = input.consume_key(egui::Modifiers::NONE, egui::Key::Escape);
        (redo, undo, escape)
    });
    if redo {
        state.sort.redo();
    } else if undo {
        state.sort.undo();
    }
    if escape {
        if state.sort.drag.is_some() {
            state.sort.drag = None;
        } else if state.sort.split_confirm.is_some() {
            state.sort.split_confirm = None;
        }
    }
}

/// Scroll a column while a noodle is dragged near its top or bottom edge.
fn autoscroll(ctx: &egui::Context, column: egui::Rect, pointer: egui::Pos2, current: f32) -> Option<f32> {
    if pointer.x < column.left() - layout::SORT_GUTTER / 2.0 || pointer.x > column.right() + layout::SORT_GUTTER / 2.0 {
        return None;
    }
    let zone = layout::SORT_AUTOSCROLL_ZONE;
    let dt = ctx.input(|i| i.stable_dt).min(0.1);
    let depth = if pointer.y < column.top() + zone {
        -((column.top() + zone - pointer.y) / zone).min(1.5)
    } else if pointer.y > column.bottom() - zone {
        ((pointer.y - (column.bottom() - zone)) / zone).min(1.5)
    } else {
        return None;
    };
    Some((current + depth * layout::SORT_AUTOSCROLL_SPEED * dt).max(0.0))
}

fn handle_drag(
    state: &mut AppState,
    ui: &egui::Ui,
    sockets: &Sockets,
    left: egui::Rect,
    right: egui::Rect,
    actions: &mut Vec<Action>,
    pointer: Option<egui::Pos2>,
) {
    let Some(drag) = &state.sort.drag else {
        return;
    };
    let ctx = ui.ctx();
    ctx.request_repaint();
    ctx.set_cursor_icon(egui::CursorIcon::Grabbing);
    let Some(pointer) = pointer else {
        return;
    };
    for (index, column) in [left, right].into_iter().enumerate() {
        if let Some(offset) = autoscroll(ctx, column, pointer, state.sort.scroll[index]) {
            state.sort.scroll_to[index] = Some(offset);
        }
    }
    let released = ctx.input(|i| i.pointer.any_released() || !i.pointer.any_down());
    if !released {
        return;
    }
    let target = nearest_target(sockets, &drag.from, pointer);
    actions.push(match target {
        Some(target) => Action::Drop(target),
        None => Action::CancelDrag,
    });
}

fn nearest_target(sockets: &Sockets, from: &Socket, pointer: egui::Pos2) -> Option<Socket> {
    sockets
        .at
        .iter()
        .filter(|(socket, (_, visible))| {
            *visible && matches!((from, socket), (Socket::Node(_), Socket::Card(_)) | (Socket::Card(_), Socket::Node(_)))
        })
        .map(|(socket, (pos, _))| (socket, pos.distance(pointer)))
        .filter(|(_, distance)| *distance <= layout::SORT_SOCKET_SNAP)
        .min_by(|a, b| a.1.total_cmp(&b.1))
        .map(|(socket, _)| socket.clone())
}

fn draw_tree(
    state: &mut AppState,
    ui: &mut egui::Ui,
    rect: egui::Rect,
    sockets: &mut Sockets,
    actions: &mut Vec<Action>,
    origins: &HashMap<(NodeKey, String), Origin>,
) {
    let width = rect.width() - layout::SORT_COLUMN_PADDING * 2.0 - layout::SORT_SOCKET_RADIUS * 2.0;
    let rows = tree_rows(&state.sort, width);
    let total = rows_height(&rows);
    let mut area = egui::ScrollArea::vertical()
        .id_source("sort_tree")
        .auto_shrink([false; 2])
        .drag_to_scroll(false);
    if let Some(offset) = state.sort.scroll_to[0].take() {
        area = area.vertical_scroll_offset(offset);
    }
    if let Some(key) = state.sort.reveal.take() {
        let top = rows.iter().find_map(|row| match &row.kind {
            RowKind::Node { key: row_key, .. } if *row_key == key => Some(row.top),
            _ => None,
        });
        if let Some(top) = top {
            area = area.vertical_scroll_offset((top - layout::SORT_REVEAL_MARGIN).max(0.0));
        }
    }
    let mut child = ui.child_ui(rect, egui::Layout::top_down(egui::Align::Min));
    let output = area.show_viewport(&mut child, |ui, viewport| {
        ui.set_height(total);
        let origin = ui.max_rect().min + egui::vec2(layout::SORT_COLUMN_PADDING, 0.0);
        let clip = ui.clip_rect();
        let dragging = state.sort.drag.is_some();
        // Merge handles go last, over the rows they straddle, so they win the pointer there.
        let mut merges = Vec::new();
        for row in &rows {
            let visible = row.top + row.height >= viewport.top() - 200.0 && row.top <= viewport.bottom() + 200.0;
            let row_rect = egui::Rect::from_min_size(origin + egui::vec2(0.0, row.top), egui::vec2(width, row.height));
            match &row.kind {
                RowKind::Day(day) if visible => {
                    text(ui.painter(), row_rect.left_center() + egui::vec2(2.0, 4.0), egui::Align2::LEFT_CENTER, day, layout::SORT_TITLE_SIZE, colors::TEXT_SECONDARY);
                }
                RowKind::Node { key, session, set } => {
                    let indent = if set.is_some() { layout::SORT_SET_INDENT } else { 0.0 };
                    let node_rect = egui::Rect::from_min_max(row_rect.min + egui::vec2(indent, 0.0), row_rect.max);
                    // The socket sits on the column's right edge, so noodles leave cleanly.
                    let socket = egui::pos2(row_rect.right() + layout::SORT_SOCKET_RADIUS + 2.0, node_rect.top() + layout::SORT_ROW_PADDING + layout::SORT_ROW_TITLE_HEIGHT / 2.0);
                    let shown = clip.contains(socket);
                    let clamped = egui::pos2(socket.x, socket.y.clamp(clip.top() + 6.0, clip.bottom() - 6.0));
                    sockets.at.insert(Socket::Node(key.clone()), (clamped, shown));
                    if visible {
                        draw_node(state, ui, node_rect, socket, key, *session, *set, actions, origins, dragging);
                    }
                }
                RowKind::Merge { upper, lower } if visible => {
                    merges.push((row_rect, upper, lower));
                }
                RowKind::Ignored if visible => {
                    let count = state.sort.session.ignored.len();
                    let response = ui.interact(row_rect, ui.id().with("sort_ignored"), egui::Sense::click());
                    let color = if response.hovered() { colors::HOVER } else { colors::TEXT_SECONDARY };
                    text(ui.painter(), row_rect.left_center(), egui::Align2::LEFT_CENTER, &format!("{} set aside · click to put them back", plural(count, "file")), layout::SORT_DETAIL_SIZE, color);
                    if response.on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
                        actions.push(Action::RestoreAll);
                    }
                }
                _ => {}
            }
        }
        for (rect, upper, lower) in merges {
            draw_merge_handle(ui, &mut state.sort.geometry, rect, upper, lower, actions);
        }
    });
    state.sort.scroll[0] = output.state.offset.y;
}

fn draw_merge_handle(ui: &mut egui::Ui, geometry: &mut Geometry, rect: egui::Rect, upper: &NodeKey, lower: &NodeKey, actions: &mut Vec<Action>) {
    let zone = rect.expand2(egui::vec2(0.0, 2.0));
    if ui.is_rect_visible(zone) {
        geometry.merges.push((lower.clone(), zone));
    }
    let response = ui.interact(zone, ui.id().with(("sort_merge", lower)), egui::Sense::click());
    if !response.hovered() {
        return;
    }
    let painter = ui.painter();
    let (label, indent) = match lower {
        NodeKey::Session(_) => ("Merge with the session above", 0.0),
        NodeKey::Set(_) => ("Merge with the set above", layout::SORT_SET_INDENT),
    };
    let galley = painter.layout_no_wrap(label.into(), egui::FontId::proportional(layout::SORT_DETAIL_SIZE), colors::HOVER);
    let size = galley.size() + egui::vec2(34.0, 6.0);
    let pill = egui::Rect::from_min_size(egui::pos2(rect.left() + indent + 8.0, rect.center().y - size.y / 2.0), size);
    painter.rect_filled(pill, pill.height() / 2.0, egui::Color32::from_gray(30));
    painter.rect_stroke(pill, pill.height() / 2.0, egui::Stroke::new(1.0, colors::HOVER));
    small_icon(painter, SmallIcon::Merge, egui::pos2(pill.left() + 13.0, pill.center().y), 11.0, colors::HOVER);
    painter.galley(egui::pos2(pill.left() + 24.0, pill.center().y - galley.size().y / 2.0), galley, colors::HOVER);
    if response.on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
        actions.push(Action::Merge(upper.clone(), lower.clone()));
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_node(
    state: &mut AppState,
    ui: &mut egui::Ui,
    rect: egui::Rect,
    socket: egui::Pos2,
    key: &NodeKey,
    session_index: usize,
    set: Option<usize>,
    actions: &mut Vec<Action>,
    origins: &HashMap<(NodeKey, String), Origin>,
    dragging: bool,
) {
    let sort = &mut state.sort;
    let session = &sort.tree.sessions[session_index];
    let body = &sort.tree.bodies[session.body];
    let (t0, t1, files): (f64, f64, Vec<usize>) = match set {
        Some(set) => {
            let set = &session.sets[set];
            (set.t0, set.t1, set.files().collect())
        }
        None => (session.t0, session.t1, session.files().collect()),
    };
    let brackets = node_brackets(&sort.tree, session_index, set);
    let summary = group::summarize(brackets.iter().map(|(_, b)| *b));
    let zone = session.zone as i64;
    let cards = sort.session.cards_for(&sort.tree, key);
    let own: Vec<&String> = sort.session.connections.iter().filter(|c| &c.node == key).map(|c| &c.page_id).collect();
    let connected = !own.is_empty();
    let inherited = !connected && !cards.is_empty();
    let origin = own.first().and_then(|page| origins.get(&(key.clone(), (*page).clone())).copied());

    // Everything but the socket stays inside the row, however narrow the column gets.
    let socket_painter = ui.painter().clone();
    let painter = socket_painter.with_clip_rect(rect.expand(1.0).intersect(socket_painter.clip_rect()));
    sort.geometry.nodes.insert(key.clone(), rect);
    let response = ui.interact(rect, ui.id().with(("sort_node", key)), egui::Sense::click());
    let fit = sort.drag.as_ref().and_then(|drag| drag.fits.get(&Socket::Node(key.clone())).copied());
    let background = if response.hovered() && !dragging {
        egui::Color32::from_black_alpha(90)
    } else {
        colors::ROW_BACKGROUND
    };
    painter.rect_filled(rect, layout::SORT_ROW_ROUNDING, background);
    if let Some(fit) = fit {
        light_up(&painter, rect, fit);
    }

    // Title line.
    let title_y = rect.top() + layout::SORT_ROW_PADDING + layout::SORT_ROW_TITLE_HEIGHT / 2.0;
    let expanded = sort.expanded.contains(key);
    let chevron = if expanded { SmallIcon::ChevronDown } else { SmallIcon::ChevronRight };
    let mut x = rect.left() + layout::SORT_ROW_PADDING;
    small_icon(&painter, chevron, egui::pos2(x + 5.0, title_y), 10.0, colors::TEXT_SECONDARY);
    x += 16.0;
    let when = format!(
        "{}-{}",
        sorting::fmt_clock(t0 as i64 + zone),
        sorting::fmt_clock(t1 as i64 + zone)
    );
    let title = if set.is_some() {
        format!("{when}  ·  {}", plural(files.len(), "file"))
    } else {
        format!("{when}  ·  {}  ·  {}", body.name, plural(files.len(), "file"))
    };
    let title_rect = text(&painter, egui::pos2(x, title_y), egui::Align2::LEFT_CENTER, &title, layout::SORT_TITLE_SIZE, colors::TEXT_PRIMARY);
    x = title_rect.right() + 8.0;
    let kind = if summary.bracketed {
        format!("{}×{}", summary.brackets, summary.bracket_size)
    } else {
        "fixed exposure".to_string()
    };
    x += chip(&painter, egui::pos2(x, title_y), &kind, if summary.bracketed { colors::ASSET_TYPE_HDRIS } else { colors::ASSET_TYPE_TEXTURES }) + 5.0;
    if body.aerial && set.is_none() {
        x += chip(&painter, egui::pos2(x, title_y), "aerial", colors::PULL) + 5.0;
    }
    // Where it is going, at the right end of the title line.
    let destinations: Vec<String> = cards
        .iter()
        .filter_map(|page| sort.card(page).map(|card| sort.name_of(card)))
        .collect();
    if !destinations.is_empty() {
        let label = if inherited {
            format!("with its session: {}", destinations.join(", "))
        } else {
            destinations.join(", ")
        };
        let right = rect.right() - layout::SORT_ROW_PADDING;
        // In its noodle's colour.
        let by_hand = sort.session.connections.iter().any(|c| &c.node == key && matches!(c.origin, Origin::Human));
        let color = if inherited {
            colors::TEXT_SECONDARY
        } else if by_hand {
            colors::NOODLE_HUMAN
        } else {
            colors::NOODLE_AUTO
        };
        let galley = painter.layout_no_wrap(label, egui::FontId::proportional(layout::SORT_DETAIL_SIZE), color);
        if galley.size().x + 16.0 < right - x - 8.0 {
            let left = right - galley.size().x;
            if !inherited {
                small_icon(&painter, SmallIcon::ArrowRight, egui::pos2(left - 8.0, title_y), 14.0, color);
            }
            painter.galley(egui::pos2(left, title_y - galley.size().y / 2.0), galley, color);
        }
    }

    // Squares, one per file, a little apart between sets.
    let squares_top = rect.top() + layout::SORT_ROW_PADDING + layout::SORT_ROW_TITLE_HEIGHT;
    let inner_left = rect.left() + layout::SORT_ROW_PADDING;
    let per_line = squares_per_line(rect.width() - layout::SORT_ROW_PADDING * 2.0);
    let color = if connected || inherited {
        if origin == Some(Origin::Human) || inherited { egui::Color32::from_gray(170) } else { colors::NOODLE_AUTO }
    } else {
        colors::SQUARE_IDLE
    };
    let step = layout::SORT_SQUARE + layout::SORT_SQUARE_GAP;
    let square_at = |index: usize| {
        egui::Rect::from_min_size(
            egui::pos2(inner_left + (index % per_line) as f32 * step, squares_top + (index / per_line) as f32 * step),
            egui::vec2(layout::SORT_SQUARE, layout::SORT_SQUARE),
        )
    };
    // A set's own connection shows in its squares even within a session row.
    let set_colors: Vec<egui::Color32> = if set.is_none() && session.sets.len() > 1 {
        session
            .sets
            .iter()
            .flat_map(|s| {
                let own = sort.session.connections.iter().any(|c| c.node == s.key);
                let c = if own { colors::NOODLE_AUTO } else { color };
                std::iter::repeat_n(c, s.file_count())
            })
            .collect()
    } else {
        vec![color; files.len()]
    };
    let pointer = ui.ctx().pointer_hover_pos();
    sort.geometry.squares.insert(key.clone(), square_at(0));
    let mut hovered_file = None;
    for (index, file) in files.iter().enumerate() {
        let square = square_at(index);
        if !ui.is_rect_visible(square) {
            continue;
        }
        painter.rect_filled(square, 1.0, set_colors[index]);
        if pointer.is_some_and(|p| square.expand(1.0).contains(p)) && !dragging {
            hovered_file = Some(*file);
            painter.rect_stroke(square.expand(1.0), 1.0, egui::Stroke::new(1.0, colors::HOVER));
        }
    }
    if let Some(index) = hovered_file {
        let file = sort.files[index].clone();
        let texture = file.thumb.as_ref().and_then(|thumb| sort.thumbs.get(thumb).cloned());
        egui::show_tooltip_at_pointer(ui.ctx(), ui.id().with(("sort_square", &file.id)), |ui| {
            if let Some(texture) = texture {
                ui.image(egui::load::SizedTexture::new(texture.id(), texture.size_vec2()));
            }
            ui.label(egui::RichText::new(file.name()).size(layout::SORT_DETAIL_SIZE));
            if let Some(exposure) = file.shot.exposure_time {
                ui.label(egui::RichText::new(sorting::fmt_shutter(exposure)).size(layout::SORT_DETAIL_SIZE).color(colors::TEXT_SECONDARY));
            }
        });
    }

    // Thumbnails, when expanded.
    if expanded {
        let lines = files.len().div_ceil(per_line) as f32;
        let thumbs_top = squares_top + lines * step + layout::SORT_ROW_PADDING;
        let width = rect.width() - layout::SORT_ROW_PADDING * 2.0;
        let (placed, _) = thumb_layout(&sort.files, &sort.tree, &brackets, width);
        let offset = egui::vec2(inner_left, thumbs_top);
        let bracketed = summary.bracketed;
        let mut hovered_bracket = None;
        for (local, index) in &placed {
            let rect = local.translate(offset);
            if !ui.is_rect_visible(rect) {
                continue;
            }
            let bracket = brackets[*index].1;
            sort.geometry.thumbs.push((key.clone(), *index, rect));
            let rep = middle_frame(&sort.files, bracket);
            match sort.files[rep].thumb.clone().and_then(|t| sort.thumbs.get(&t).cloned()) {
                Some(texture) => {
                    let size = texture.size_vec2();
                    let scale = (rect.width() / size.x).min(rect.height() / size.y).min(1.0);
                    let image_rect = egui::Rect::from_center_size(rect.center(), size * scale);
                    painter.image(texture.id(), image_rect, egui::Rect::from_min_max(egui::Pos2::ZERO, egui::pos2(1.0, 1.0)), egui::Color32::WHITE);
                }
                None => {
                    painter.rect_filled(rect, 2.0, egui::Color32::from_gray(35));
                }
            }
            if bracketed && pointer.is_some_and(|p| rect.contains(p)) && !dragging {
                hovered_bracket = Some(*index);
                painter.rect_stroke(rect.expand(1.0), 2.0, egui::Stroke::new(1.0, colors::HOVER));
            }
        }
        // The gaps between thumbnails are where a split can go.
        let can_split = |index: usize| index > 0;
        for pair in placed.windows(2) {
            let (a, _) = pair[0];
            let (b, index) = pair[1];
            let (a, b) = (a.translate(offset), b.translate(offset));
            if (a.top() - b.top()).abs() > 1.0 || !can_split(index) {
                continue;
            }
            let gap = egui::Rect::from_min_max(egui::pos2(a.right(), a.top()), egui::pos2(b.left(), b.bottom()));
            let (set_of_b, bracket_b) = brackets[index];
            let (set_of_a, _) = brackets[index - 1];
            let marked = set.is_some_and(|s| sort.tree.sessions[session_index].sets[s].cut_points.contains(&bracket_index_in_set(&sort.tree, session_index, set_of_b, bracket_b)))
                || set.is_none() && set_of_a == set_of_b && sort.tree.sessions[session_index].sets[set_of_b].cut_points.contains(&bracket_index_in_set(&sort.tree, session_index, set_of_b, bracket_b));
            if marked {
                let x = gap.center().x;
                dashed_line(&painter, egui::pos2(x, gap.top()), egui::pos2(x, gap.bottom()), egui::Color32::from_gray(90));
            }
            if set_of_a != set_of_b {
                continue;
            }
            let split_node = if sort.tree.sessions[session_index].sets.len() > 1 {
                sort.tree.sessions[session_index].sets[set_of_b].key.clone()
            } else {
                sort.tree.sessions[session_index].key.clone()
            };
            sort.geometry.gaps.push((split_node, gap));
            let hover = pointer.is_some_and(|p| gap.expand2(egui::vec2(2.0, 0.0)).contains(p)) && !dragging;
            if hover {
                let x = gap.center().x;
                dashed_line(&painter, egui::pos2(x, gap.top() - 3.0), egui::pos2(x, gap.bottom() + 3.0), colors::HOVER);
                small_icon(&painter, SmallIcon::Scissors, egui::pos2(x, gap.top() - 9.0), 12.0, colors::HOVER);
                ui.ctx().set_cursor_icon(egui::CursorIcon::ResizeColumn);
                if ui.input(|i| i.pointer.primary_clicked()) {
                    let cut_at = sort.files[bracket_b.first_file()].id.clone();
                    let before: usize = brackets[..index].iter().map(|(_, b)| b.files().count()).sum();
                    let after: usize = brackets[index..].iter().map(|(_, b)| b.files().count()).sum();
                    // The split belongs to the set holding this bracket.
                    let node = if sort.tree.sessions[session_index].sets.len() > 1 {
                        sort.tree.sessions[session_index].sets[set_of_b].key.clone()
                    } else {
                        sort.tree.sessions[session_index].key.clone()
                    };
                    actions.push(Action::AskSplit(node, cut_at, before, after));
                }
            }
        }
        if let Some(index) = hovered_bracket {
            let bracket = brackets[index].1.clone();
            let frames: Vec<SortFile> = bracket.shots.iter().map(|shot| sort.files[shot[0]].clone()).collect();
            let textures: Vec<Option<egui::TextureHandle>> = frames
                .iter()
                .map(|f| f.thumb.as_ref().and_then(|t| sort.thumbs.get(t).cloned()))
                .collect();
            egui::show_tooltip_at_pointer(ui.ctx(), ui.id().with(("sort_bracket", key, index)), |ui| {
                ui.horizontal(|ui| {
                    for (frame, texture) in frames.iter().zip(textures) {
                        ui.vertical(|ui| {
                            match texture {
                                Some(texture) => {
                                    ui.image(egui::load::SizedTexture::new(texture.id(), texture.size_vec2()));
                                }
                                None => {
                                    ui.allocate_space(egui::vec2(layout::SORT_THUMB_MAX, layout::SORT_THUMB_MAX * 0.67));
                                }
                            }
                            let shutter = frame.shot.exposure_time.map(sorting::fmt_shutter).unwrap_or_else(|| "?".into());
                            ui.label(egui::RichText::new(shutter).size(layout::SORT_DETAIL_SIZE).color(colors::TEXT_SECONDARY));
                        });
                    }
                });
            });
        }
    }

    // The socket, and the drag that starts from it.
    let hot = sort.drag.as_ref().is_some_and(|d| matches!(d.from, Socket::Card(_))) && pointer.is_some_and(|p| p.distance(socket) <= layout::SORT_SOCKET_SNAP);
    draw_socket(&socket_painter, socket, connected, socket_color(connected, origin), hot);
    let socket_rect = egui::Rect::from_center_size(socket, egui::vec2(layout::SORT_SOCKET_SNAP, layout::SORT_SOCKET_SNAP));
    let socket_response = ui.interact(socket_rect, ui.id().with(("sort_socket", key)), egui::Sense::click_and_drag());
    if socket_response.hovered() && !dragging {
        ui.ctx().set_cursor_icon(egui::CursorIcon::Grab);
    }
    if socket_response.drag_started() {
        let pick = ui.input(|i| i.modifiers.command) && connected;
        actions.push(Action::StartDrag(Socket::Node(key.clone()), pick));
    }

    if response.clicked() && !dragging {
        actions.push(Action::Toggle(key.clone()));
    }
    let body_key = body.key.clone();
    response.context_menu(|ui| {
        if ui.button("Set aside").on_hover_text("Leave these in the ingest folder and stop listing them").clicked() {
            actions.push(Action::Ignore(key.clone()));
            ui.close_menu();
        }
        if let Some(first) = files.first() {
            if ui.button("Show in Explorer").clicked() {
                actions.push(Action::Reveal(sort.files[*first].abs.clone()));
                ui.close_menu();
            }
        }
        ui.separator();
        ui.label(egui::RichText::new("This camera's clock").color(colors::TEXT_SECONDARY));
        ui.horizontal(|ui| {
            for (label, seconds) in [("-1 h", -3600), ("+1 h", 3600), ("-1 min", -60), ("+1 min", 60)] {
                if ui.small_button(label).clicked() {
                    actions.push(Action::ClockShift(body_key.clone(), seconds));
                }
            }
        });
    });
}

fn bracket_index_in_set(tree: &Tree, session: usize, set: usize, bracket: &Bracket) -> usize {
    tree.sessions[session].sets[set]
        .brackets
        .iter()
        .position(|b| b.first_file() == bracket.first_file())
        .unwrap_or(0)
}

fn dashed_line(painter: &egui::Painter, from: egui::Pos2, to: egui::Pos2, color: egui::Color32) {
    let length = from.distance(to);
    let dash = 3.0;
    let mut t = 0.0;
    while t < length {
        let a = from + (to - from) * (t / length);
        let b = from + (to - from) * ((t + dash).min(length) / length);
        painter.line_segment([a, b], egui::Stroke::new(1.0, color));
        t += dash * 2.0;
    }
}

fn draw_cards(
    state: &mut AppState,
    ui: &mut egui::Ui,
    rect: egui::Rect,
    sockets: &mut Sockets,
    actions: &mut Vec<Action>,
    origins: &HashMap<(NodeKey, String), Origin>,
) {
    let _ = origins;
    // Filter bar: one line, or the filter above its toggles when the column is too narrow
    // for both.
    let narrow = rect.width() < layout::SORT_CARD_TOOLBAR_WRAP_WIDTH;
    let line = layout::SORT_CARD_TOOLBAR_HEIGHT;
    let bar = egui::Rect::from_min_size(rect.min, egui::vec2(rect.width(), if narrow { line * 2.0 - 8.0 } else { line }));
    let inner = bar.shrink2(egui::vec2(layout::SORT_COLUMN_PADDING, 4.0));
    let (first, second) = if narrow {
        let (top, bottom) = inner.split_top_bottom_at_fraction(0.5);
        (top, bottom)
    } else {
        (inner, inner)
    };
    let bar_layout = egui::Layout::left_to_right(egui::Align::Center);
    let mut bar_ui = ui.child_ui(first, bar_layout);
    bar_ui.set_clip_rect(bar.intersect(ui.clip_rect()));
    bar_ui.add(
        egui::TextEdit::singleline(&mut state.sort.filter)
            .hint_text(egui::RichText::new("Filter cards...").italics().color(colors::TEXT_SECONDARY))
            .desired_width(if narrow { first.width() } else { (bar.width() * 0.45).min(220.0) }),
    );
    if narrow {
        bar_ui = ui.child_ui(second, bar_layout);
        bar_ui.set_clip_rect(bar.intersect(ui.clip_rect()));
    }
    for (index, label) in ["HDRIs", "Textures"].iter().enumerate() {
        let on = !state.sort.hidden_types[index];
        if bar_ui.selectable_label(on, *label).clicked() {
            state.sort.hidden_types[index] = on;
        }
    }
    if bar_ui.selectable_label(state.sort.hide_connected, "Hide connected").clicked() {
        state.sort.hide_connected = !state.sort.hide_connected;
    }

    let list = egui::Rect::from_min_max(egui::pos2(rect.left(), bar.bottom()), rect.max);
    let rows = card_rows(&state.sort);
    let total = rows_height(&rows);
    let mut area = egui::ScrollArea::vertical()
        .id_source("sort_cards")
        .auto_shrink([false; 2])
        .drag_to_scroll(false);
    if let Some(offset) = state.sort.scroll_to[1].take() {
        area = area.vertical_scroll_offset(offset);
    }
    let mut child = ui.child_ui(list, egui::Layout::top_down(egui::Align::Min));
    let dragging = state.sort.drag.is_some();
    let output = area.show_viewport(&mut child, |ui, viewport| {
        ui.set_height(total);
        let origin = ui.max_rect().min + egui::vec2(layout::SORT_COLUMN_PADDING + layout::SORT_SOCKET_RADIUS * 2.0 + 4.0, 0.0);
        let width = list.width() - layout::SORT_COLUMN_PADDING * 2.0 - layout::SORT_SOCKET_RADIUS * 2.0 - 16.0;
        let clip = ui.clip_rect();
        for row in &rows {
            let visible = row.top + row.height >= viewport.top() - 100.0 && row.top <= viewport.bottom() + 100.0;
            let row_rect = egui::Rect::from_min_size(origin + egui::vec2(0.0, row.top), egui::vec2(width, row.height));
            match &row.kind {
                RowKind::Day(day) if visible => {
                    text(ui.painter(), row_rect.left_center() + egui::vec2(2.0, 4.0), egui::Align2::LEFT_CENTER, &format!("Cards made {day}"), layout::SORT_TITLE_SIZE, colors::TEXT_SECONDARY);
                }
                RowKind::Older(count) if visible => {
                    let response = ui.interact(row_rect, ui.id().with("sort_older"), egui::Sense::click());
                    let color = if response.hovered() { colors::HOVER } else { colors::TEXT_SECONDARY };
                    let chevron = if state.sort.show_older { SmallIcon::ChevronDown } else { SmallIcon::ChevronRight };
                    small_icon(ui.painter(), chevron, row_rect.left_center() + egui::vec2(7.0, 4.0), 10.0, color);
                    text(ui.painter(), row_rect.left_center() + egui::vec2(18.0, 4.0), egui::Align2::LEFT_CENTER, &format!("{} made before these photos", plural(*count, "older card")), layout::SORT_TITLE_SIZE, color);
                    if response.on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
                        actions.push(Action::ToggleOlder);
                    }
                }
                RowKind::Card(index) => {
                    let card = state.sort.cards[*index].clone();
                    let socket = egui::pos2(row_rect.left() - layout::SORT_SOCKET_RADIUS - 4.0, row_rect.top() + 14.0);
                    let shown = clip.contains(socket);
                    let clamped = egui::pos2(socket.x, socket.y.clamp(clip.top() + 6.0, clip.bottom() - 6.0));
                    sockets.at.insert(Socket::Card(card.page_id.clone()), (clamped, shown));
                    if visible {
                        draw_card(state, ui, row_rect, socket, &card, actions, dragging);
                    }
                }
                _ => {}
            }
        }
    });
    state.sort.scroll[1] = output.state.offset.y;
}

fn draw_card(state: &mut AppState, ui: &mut egui::Ui, rect: egui::Rect, socket: egui::Pos2, card: &Card, actions: &mut Vec<Action>, dragging: bool) {
    let sort = &mut state.sort;
    // Everything but the socket stays inside the row, however narrow the column gets.
    let socket_painter = ui.painter().clone();
    let painter = socket_painter.with_clip_rect(rect.expand(1.0).intersect(socket_painter.clip_rect()));
    let count = sort.counts.get(&card.page_id).copied().unwrap_or(0);
    let connected = count > 0;
    let origin = sort
        .session
        .connections
        .iter()
        .find(|c| c.page_id == card.page_id)
        .map(|c| c.origin);
    let fit = sort.drag.as_ref().and_then(|drag| drag.fits.get(&Socket::Card(card.page_id.clone())).copied());
    let response = ui.interact(rect, ui.id().with(("sort_card", &card.page_id)), egui::Sense::hover());
    sort.geometry.cards.insert(card.page_id.clone(), rect);
    painter.rect_filled(rect, layout::SORT_ROW_ROUNDING, colors::ROW_BACKGROUND);
    if let Some(fit) = fit {
        light_up(&painter, rect, fit);
    }

    let name_y = rect.top() + 14.0;
    let left = rect.left() + layout::SORT_ROW_PADDING;
    let editing = sort.names.get(&card.page_id).is_some_and(|n| n.editing);
    let name = sort.name_of(card);
    // Where the name ends, so the note at the right end of its line never runs into it.
    let name_right;
    if editing {
        let entry = sort.names.get_mut(&card.page_id).unwrap();
        let edit_rect = egui::Rect::from_min_size(egui::pos2(left - 2.0, name_y - 10.0), egui::vec2((rect.width() * 0.6).max(160.0), 20.0));
        let edit = ui.put(
            edit_rect,
            egui::TextEdit::singleline(&mut entry.text)
                .font(egui::FontId::proportional(layout::SORT_TITLE_SIZE))
                .margin(egui::vec2(2.0, 1.0)),
        );
        name_right = edit.rect.right();
        if !edit.has_focus() && !edit.lost_focus() {
            edit.request_focus();
        }
        if edit.lost_focus() {
            actions.push(Action::CommitName(card.page_id.clone()));
        }
    } else {
        let galley = painter.layout_no_wrap(name.clone(), egui::FontId::proportional(layout::SORT_TITLE_SIZE), colors::TEXT_PRIMARY);
        let name_rect = egui::Rect::from_min_size(egui::pos2(left, name_y - galley.size().y / 2.0), galley.size());
        let name_response = ui.interact(name_rect.expand(2.0), ui.id().with(("sort_name", &card.page_id)), egui::Sense::click());
        sort.geometry.names.insert(card.page_id.clone(), name_rect);
        name_right = name_rect.right();
        let color = if name_response.hovered() && !dragging { colors::HOVER } else { colors::TEXT_PRIMARY };
        painter.galley(name_rect.min, galley, color);
        let pending = state.title_renames.keys().any(|key| key.slug == card.title);
        let hint = if pending {
            "Renaming in Notion..."
        } else if name != card.title {
            "Click to change. Notion's title is fixed to this when it is sorted."
        } else {
            "Click to change the name"
        };
        if name_response.on_hover_text(hint).on_hover_cursor(egui::CursorIcon::Text).clicked() && !dragging {
            actions.push(Action::EditName(card.page_id.clone()));
        }
    }
    let note = if let Some(error) = sort.names.get(&card.page_id).and_then(|n| n.error.clone()) {
        Some((error, colors::MSG_ERROR))
    } else if connected {
        Some((plural(count, "file"), colors::NOODLE_AUTO))
    } else {
        fit.filter(|f| *f >= 2.0).map(|fit| (format!("fits {:.0}", fit), colors::SORT))
    };
    if let Some((note, color)) = note {
        let galley = painter.layout_no_wrap(note, egui::FontId::proportional(layout::SORT_DETAIL_SIZE), color);
        let left = rect.right() - 8.0 - galley.size().x;
        if left > name_right + 8.0 {
            painter.galley(egui::pos2(left, name_y - galley.size().y / 2.0), galley, color);
        }
    }

    // Detail line.
    let detail_y = rect.top() + 33.0;
    let mut x = left;
    let (label, color) = match card.asset_type {
        AssetType::Textures => ("Texture", colors::ASSET_TYPE_TEXTURES),
        _ => ("HDRI", colors::ASSET_TYPE_HDRIS),
    };
    x += chip(&painter, egui::pos2(x, detail_y), label, color) + 5.0;
    if card.aerial {
        x += chip(&painter, egui::pos2(x, detail_y), "aerial", colors::PULL) + 5.0;
    }
    let mut detail = Vec::new();
    if let Some(created) = card.created {
        detail.push(format!("made {}", sorting::fmt_clock(created + sorting::local_utc_offset_secs() as i64)));
    }
    if card.gps.is_some() {
        detail.push("GPS".into());
    }
    if !card.author.is_empty() {
        detail.push(card.author.clone());
    }
    text(&painter, egui::pos2(x + 2.0, detail_y), egui::Align2::LEFT_CENTER, &detail.join("  ·  "), layout::SORT_DETAIL_SIZE, colors::TEXT_SECONDARY);
    let _ = response;

    let hot = sort.drag.as_ref().is_some_and(|d| matches!(d.from, Socket::Node(_))) && ui.ctx().pointer_hover_pos().is_some_and(|p| p.distance(socket) <= layout::SORT_SOCKET_SNAP);
    draw_socket(&socket_painter, socket, connected, socket_color(connected, origin), hot);
    let socket_rect = egui::Rect::from_center_size(socket, egui::vec2(layout::SORT_SOCKET_SNAP, layout::SORT_SOCKET_SNAP));
    let socket_response = ui.interact(socket_rect, ui.id().with(("sort_card_socket", &card.page_id)), egui::Sense::click_and_drag());
    if socket_response.hovered() && !dragging {
        ui.ctx().set_cursor_icon(egui::CursorIcon::Grab);
    }
    if socket_response.drag_started() {
        let pick = ui.input(|i| i.modifiers.command) && connected;
        actions.push(Action::StartDrag(Socket::Card(card.page_id.clone()), pick));
    }
}

/// Tint a row by how well it fits the noodle being dragged. Kept faint, with an outline doing
/// most of the work, so the row's chips and text stay readable underneath.
fn light_up(painter: &egui::Painter, rect: egui::Rect, fit: f64) {
    if fit < 2.0 {
        return;
    }
    let strength = (fit / 8.0).clamp(0.0, 1.0) as f32;
    let tint = |alpha: f32| egui::Color32::from_rgba_unmultiplied(colors::SORT.r(), colors::SORT.g(), colors::SORT.b(), alpha as u8);
    painter.rect_filled(rect, layout::SORT_ROW_ROUNDING, tint(6.0 + 18.0 * strength));
    painter.rect_stroke(rect.shrink(0.5), layout::SORT_ROW_ROUNDING, egui::Stroke::new(1.0, tint(90.0 + 165.0 * strength)));
}

fn bezier(from: egui::Pos2, to: egui::Pos2) -> [egui::Pos2; 4] {
    let pull = ((to.x - from.x).abs() * 0.5).max(40.0);
    [from, from + egui::vec2(pull, 0.0), to - egui::vec2(pull, 0.0), to]
}

fn bezier_point(points: &[egui::Pos2; 4], t: f32) -> egui::Pos2 {
    let u = 1.0 - t;
    let p = points;
    egui::pos2(
        u * u * u * p[0].x + 3.0 * u * u * t * p[1].x + 3.0 * u * t * t * p[2].x + t * t * t * p[3].x,
        u * u * u * p[0].y + 3.0 * u * u * t * p[1].y + 3.0 * u * t * t * p[2].y + t * t * t * p[3].y,
    )
}

fn draw_noodles(
    state: &mut AppState,
    ui: &mut egui::Ui,
    area: egui::Rect,
    sockets: &Sockets,
    actions: &mut Vec<Action>,
    origins: &HashMap<(NodeKey, String), Origin>,
    pointer: Option<egui::Pos2>,
) {
    let painter = ui.painter().with_clip_rect(area);
    let dragging = state.sort.drag.is_some();
    let picked = state.sort.drag.as_ref().and_then(|d| d.picked.clone());
    let mut hovered: Option<(NodeKey, String, egui::Pos2)> = None;
    for connection in &state.sort.session.connections {
        if picked.as_ref() == Some(&(connection.node.clone(), connection.page_id.clone())) {
            continue;
        }
        let (Some((from, from_shown)), Some((to, to_shown))) = (
            sockets.at.get(&Socket::Node(connection.node.clone())),
            sockets.at.get(&Socket::Card(connection.page_id.clone())),
        ) else {
            continue;
        };
        // Both ends out of view: it would only be a line along the edge.
        if !*from_shown && !*to_shown {
            continue;
        }
        let points = bezier(*from, *to);
        let color = match origins.get(&(connection.node.clone(), connection.page_id.clone())) {
            Some(Origin::Human) => colors::NOODLE_HUMAN,
            _ => colors::NOODLE_AUTO,
        };
        let near = !dragging
            && pointer.is_some_and(|p| (0..=24).any(|i| bezier_point(&points, i as f32 / 24.0).distance(p) < 6.0));
        let width = if near { layout::SORT_NOODLE_WIDTH + 1.5 } else { layout::SORT_NOODLE_WIDTH };
        let alpha = if *from_shown && *to_shown { 255 } else { 140 };
        let stroke_color = egui::Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), alpha);
        painter.add(egui::epaint::CubicBezierShape::from_points_stroke(points, false, egui::Color32::TRANSPARENT, egui::Stroke::new(width, stroke_color)));
        // An end scrolled out of view points the way to it.
        for (point, shown) in [(*from, *from_shown), (*to, *to_shown)] {
            if !shown {
                let up = point.y < area.center().y;
                let caret = if up { SmallIcon::CaretUp } else { SmallIcon::CaretDown };
                small_icon(&painter, caret, point, 10.0, stroke_color);
            }
        }
        if near && hovered.is_none() {
            hovered = Some((connection.node.clone(), connection.page_id.clone(), bezier_point(&points, 0.5)));
        }
    }
    if let Some((node, page, middle)) = hovered {
        let button = egui::Rect::from_center_size(middle, egui::vec2(18.0, 18.0));
        painter.circle_filled(middle, 9.0, egui::Color32::from_gray(24));
        small_icon(&painter, SmallIcon::XCircle, middle, 16.0, colors::MSG_ERROR);
        let response = ui.interact(button, ui.id().with("sort_noodle_delete"), egui::Sense::click());
        let why = matcher::explain(&state.sort.nodes, &state.sort.cards, &state.sort.links(), &node, &page)
            .map(|scored| scored.reasons.join(" · "))
            .filter(|reasons| !reasons.is_empty())
            .unwrap_or_else(|| "Connected by hand".into());
        if response.on_hover_text(format!("Remove this connection\n{why}")).on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
            actions.push(Action::Disconnect(node, page));
        }
    }

    // The noodle being dragged.
    if let (Some(drag), Some(pointer)) = (&state.sort.drag, pointer) {
        if let Some((start, _)) = sockets.at.get(&drag.from) {
            let target = nearest_target(sockets, &drag.from, pointer).and_then(|t| sockets.at.get(&t).map(|(p, _)| *p));
            let end = target.unwrap_or(pointer);
            let points = match drag.from {
                Socket::Node(_) => bezier(*start, end),
                Socket::Card(_) => bezier(end, *start),
            };
            painter.add(egui::epaint::CubicBezierShape::from_points_stroke(points, false, egui::Color32::TRANSPARENT, egui::Stroke::new(layout::SORT_NOODLE_WIDTH, colors::HOVER)));
        }
    }
}

/// A dialog's list scrolls within this, leaving room for its text and buttons even in the
/// smallest window.
fn dialog_list_height(ctx: &egui::Context) -> f32 {
    layout::SORT_DIALOG_SCROLL_HEIGHT.min(ctx.screen_rect().height() - layout::SORT_DIALOG_CHROME_HEIGHT).max(80.0)
}

fn draw_dialogs(state: &mut AppState, ctx: &egui::Context) {
    let mut buttons: Vec<(&'static str, egui::Rect)> = Vec::new();
    // Split confirmation.
    let mut split_choice = None;
    if let Some(confirm) = &state.sort.split_confirm {
        egui::Window::new("Split this set?")
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .show(ctx, |ui| {
                ui.label(format!(
                    "Split {} into {} and {}, so each can go to its own card?",
                    plural(confirm.before + confirm.after, "file"),
                    confirm.before,
                    confirm.after
                ));
                ui.add_space(layout::DIALOG_SECTION_SPACING_SMALL);
                ui.label(egui::RichText::new("Ctrl+Z undoes it.").color(colors::TEXT_SECONDARY));
                ui.add_space(layout::DIALOG_SECTION_SPACING_MEDIUM);
                ui.horizontal(|ui| {
                    let split = ui.button("Split");
                    let cancel = ui.button("Cancel");
                    buttons.push(("split_split", split.rect));
                    buttons.push(("split_cancel", cancel.rect));
                    if split.clicked() {
                        split_choice = Some(true);
                    }
                    if cancel.clicked() {
                        split_choice = Some(false);
                    }
                });
            });
    }
    if let Some(choice) = split_choice {
        let confirm = state.sort.split_confirm.take().unwrap();
        if choice {
            state.sort.split(&confirm.node, confirm.cut_at);
        }
    }

    // Suggestions.
    let mut suggestion_choice = None;
    if let Some(suggestions) = state.sort.suggestions.as_mut() {
        let cards = state.sort.cards.clone();
        let names: HashMap<String, String> = cards.iter().map(|c| (c.page_id.clone(), state.sort.names.get(&c.page_id).filter(|n| n.committed).map(|n| n.text.clone()).unwrap_or_else(|| sorting::slug::suggested_slug(&c.title)))).collect();
        let tree = &state.sort.tree;
        let describe = |key: &NodeKey| -> String {
            let members = tree.node_files(key);
            match (members.first(), tree.session_of(key)) {
                (Some(_), Some(session)) => {
                    let t = tree.times[members[0]] as i64 + session.zone as i64;
                    format!("{} {} · {} · {}", sorting::fmt_day(t), sorting::fmt_clock(t), tree.bodies[session.body].name, plural(members.len(), "file"))
                }
                _ => "?".into(),
            }
        };
        let count = suggestions.items.iter().filter(|(_, ticked)| *ticked).count();
        egui::Window::new("Suggested connections")
            .collapsible(false)
            .resizable(false)
            .default_width(layout::SORT_DIALOG_WIDTH)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .show(ctx, |ui| {
                ui.label("These now look clear. Untick any that are wrong.");
                ui.add_space(layout::DIALOG_SECTION_SPACING_SMALL);
                // egui's default floating bar is invisible until hovered, so nothing would
                // say the list goes on.
                ui.spacing_mut().scroll = egui::style::ScrollStyle::solid();
                egui::ScrollArea::vertical()
                    .max_height(dialog_list_height(ctx))
                    .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::VisibleWhenNeeded)
                    .show(ui, |ui| {
                        for (item, ticked) in suggestions.items.iter_mut() {
                            ui.horizontal(|ui| {
                                ui.checkbox(ticked, "");
                                ui.vertical(|ui| match item {
                                    Suggestion::Connect(p) => {
                                        ui.label(format!("{} to {}", describe(&p.node), names.get(&p.page_id).cloned().unwrap_or_default()));
                                        ui.label(egui::RichText::new(p.reasons.join(" · ")).size(layout::SORT_DETAIL_SIZE).color(colors::TEXT_SECONDARY));
                                    }
                                    Suggestion::Split(s) => {
                                        ui.label(format!(
                                            "Split {} in two, to {} and {}",
                                            describe(&s.set),
                                            names.get(&s.left.page_id).cloned().unwrap_or_default(),
                                            names.get(&s.right.page_id).cloned().unwrap_or_default()
                                        ));
                                        let mut reasons = s.left.reasons.clone();
                                        reasons.extend(s.right.reasons.iter().cloned());
                                        ui.label(egui::RichText::new(reasons.join(" · ")).size(layout::SORT_DETAIL_SIZE).color(colors::TEXT_SECONDARY));
                                    }
                                });
                            });
                            ui.add_space(4.0);
                        }
                    });
                ui.add_space(layout::DIALOG_SECTION_SPACING_MEDIUM);
                ui.horizontal(|ui| {
                    // With everything unticked it says so, and still records them as wrong.
                    let label = if count > 0 { format!("Connect {count}") } else { "None of these".to_string() };
                    let connect = ui.button(label);
                    let later = ui.button("Not now");
                    buttons.push(("suggest_connect", connect.rect));
                    buttons.push(("suggest_later", later.rect));
                    if connect.clicked() {
                        suggestion_choice = Some(true);
                    }
                    if later.clicked() {
                        suggestion_choice = Some(false);
                    }
                });
            });
    }
    match suggestion_choice {
        Some(true) => state.sort.accept(),
        Some(false) => state.sort.snooze(),
        None => {}
    }

    // Sort confirmation.
    let mut sort_choice = None;
    if let Some(confirm) = &state.sort.confirm {
        let total_files = confirm.plan.files.len();
        egui::Window::new("Sort files")
            .collapsible(false)
            .resizable(false)
            .default_width(layout::SORT_DIALOG_WIDTH)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .show(ctx, |ui| {
                ui.label(format!(
                    "Move {} into {}:",
                    plural(total_files, "file"),
                    plural(confirm.rows.len(), "asset")
                ));
                ui.add_space(layout::DIALOG_SECTION_SPACING_SMALL);
                // egui's default floating bar is invisible until hovered, so nothing would
                // say the list goes on.
                ui.spacing_mut().scroll = egui::style::ScrollStyle::solid();
                egui::ScrollArea::vertical()
                    .max_height(dialog_list_height(ctx))
                    .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::VisibleWhenNeeded)
                    .show(ui, |ui| {
                        for (name, dest, count, notes) in &confirm.rows {
                            ui.horizontal(|ui| {
                                ui.label(egui::RichText::new(name).strong());
                                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                    ui.label(egui::RichText::new(plural(*count, "file")).color(colors::TEXT_SECONDARY));
                                });
                            });
                            ui.label(egui::RichText::new(dest).monospace().size(layout::SORT_DETAIL_SIZE).color(colors::TEXT_SECONDARY));
                            for note in notes {
                                ui.label(egui::RichText::new(note).size(layout::SORT_DETAIL_SIZE).color(colors::MSG_WARNING));
                            }
                            ui.add_space(4.0);
                        }
                    });
                if !confirm.blocked.is_empty() {
                    ui.add_space(layout::DIALOG_SECTION_SPACING_SMALL);
                    ui.label(egui::RichText::new("Not sorted:").color(colors::MSG_ERROR));
                    for note in &confirm.blocked {
                        ui.label(egui::RichText::new(note).size(layout::SORT_DETAIL_SIZE).color(colors::MSG_ERROR));
                    }
                }
                if !confirm.plan.ignores.is_empty() {
                    ui.label(egui::RichText::new(format!("{} set aside stay where they are.", plural(confirm.plan.ignores.len(), "file"))).color(colors::TEXT_SECONDARY));
                }
                let copied = confirm.plan.bytes_copied();
                if copied > 0 {
                    ui.label(egui::RichText::new(format!("{} of copies go over the network; the rest are instant moves.", super::table::fmt_bytes(copied))).color(colors::TEXT_SECONDARY));
                }
                ui.add_space(layout::DIALOG_SECTION_SPACING_MEDIUM);
                ui.horizontal(|ui| {
                    let can = total_files > 0 || !confirm.plan.ignores.is_empty();
                    let sort = ui.add_enabled(can, egui::Button::new("Sort"));
                    let cancel = ui.button("Cancel");
                    buttons.push(("sort_sort", sort.rect));
                    buttons.push(("sort_cancel", cancel.rect));
                    if sort.clicked() {
                        sort_choice = Some(true);
                    }
                    if cancel.clicked() {
                        sort_choice = Some(false);
                    }
                });
            });
    }
    if let Some(choice) = sort_choice {
        let confirm = state.sort.confirm.take().unwrap();
        if choice {
            state.start_sort_job(confirm.plan);
        }
    }
    state.sort.geometry.buttons.extend(buttons);
}

/// The header's Sort files button was pressed.
pub fn request_sort(state: &mut AppState) {
    if state.sort.job.is_some() {
        return;
    }
    state.sort.confirm = Some(state.build_sort_plan());
}

/// Leave the sort screen.
pub fn back(state: &mut AppState) {
    state.sort.drag = None;
    state.screen = Screen::Main;
}

/// Stop the running sort after the file in hand.
pub fn cancel_job(state: &mut AppState) {
    if let Some(job) = &state.sort.job {
        job.cancel.store(true, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn thumbnails_are_lifted_but_never_darkened() {
        let mut dark = image::RgbaImage::from_pixel(8, 8, image::Rgba([4, 4, 4, 255]));
        lift(&mut dark);
        assert!(dark.get_pixel(0, 0)[0] > 100);
        let mut bright = image::RgbaImage::from_pixel(8, 8, image::Rgba([240, 240, 240, 255]));
        lift(&mut bright);
        assert_eq!(bright.get_pixel(0, 0)[0], 240);
    }

    #[test]
    fn counts_read_like_numbers() {
        assert_eq!(fmt_count(9_964), "9,964");
        assert_eq!(fmt_count(125), "125");
        assert_eq!(fmt_count(1_000_000), "1,000,000");
    }
}
