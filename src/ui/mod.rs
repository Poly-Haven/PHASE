mod asset_types;
mod authors;
mod changelog;
pub mod colors;
mod dialogs;
mod file_watcher;
mod focus_refresh;
mod group_selector;
mod ingest;
mod jobs;
pub mod layout;
mod loading_indicator;
mod menu;
mod scripts;
pub(crate) mod sort;
mod status_groups;
pub mod table;
mod rename;
mod textures;
mod thumbnails;
#[cfg(test)]
mod playground_run;
#[cfg(test)]
mod visual;

pub use textures::*;

pub use jobs::{
    create_prod_folder, execute_after_conflict, start_archive, start_job, start_status_update,
    start_gps_update, start_title_rename, start_unarchive,
};

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{channel, Receiver};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use crate::auth::{AuthTokens, BrowserLogin, LoggedInIdentity};
use crate::config::Config;
use crate::copy::job::{JobMsg, JobProgress, VerifyMsg};
use crate::copy::plan::{build_plan_with_pull_filter, Action, Direction, Plan, PullFilterMode};
use crate::ingest::job::{CardId, CardRun, Pools};
use crate::notion::{Asset, AssetList, AssetStatus, StatusOption};
use crate::removable_media::CardFingerprint;

const VERSION_NOTICE_DURATION: Duration = Duration::from_secs(10);

/// How often PHASE looks for a newer release. It also checks once on startup,
/// so a machine that is opened and closed all day still keeps up.
const UPDATE_CHECK_INTERVAL: Duration = Duration::from_secs(3600);

/// Debug builds run straight out of `target\debug`; installing a release
/// binary over that mid-development would be a nasty surprise.
const AUTO_UPDATE_ENABLED: bool = !cfg!(debug_assertions);

/// How often the asset lists are re-fetched in the background, so the table is
/// already up to date when the window is focused rather than refreshing then.
const NOTION_REFRESH_INTERVAL: Duration = Duration::from_secs(300);

/// Card detection queries the machine's real removable drives, which unit tests have no
/// business doing — several of them drive `pump()` in a loop, and polling a card reader
/// there is both a side effect and a source of flakiness.
const CARD_DETECTION_ENABLED: bool = !cfg!(test);

/// Card detection is also off in the playground, whose ingest root is not where a real
/// card should be copied to.
fn card_detection_enabled() -> bool {
    CARD_DETECTION_ENABLED && crate::playground::dir().is_none()
}

/// How often PHASE looks for inserted memory cards while the window has focus. Cheap
/// enough to be responsive: a bitmask syscall plus two volume queries per drive.
const CARD_SCAN_INTERVAL_ACTIVE: Duration = Duration::from_secs(2);

/// ...and while it does not. A card plugged in while PHASE sits in the background is
/// still noticed, just not instantly.
const CARD_SCAN_INTERVAL_IDLE: Duration = Duration::from_secs(15);

/// Manifest entries buffered before flushing to the NAS — a backstop for a destination
/// fast enough to finish twenty-five files inside [`MANIFEST_FLUSH_INTERVAL`].
const MANIFEST_FLUSH_EVERY: usize = 25;

/// How long a verified file may go unrecorded, whatever the count.
///
/// This, not the count, is what actually bounds the damage from a crash: anything the
/// manifest has not recorded is copied off the card again next run, however complete and
/// correct the copy sitting on the NAS is. At a realistic file a second, two seconds costs
/// a couple of files on an unclean exit.
///
/// The write is a whole-manifest rewrite, so it is not free — but at a few hundred KB
/// against a link moving 120 MB/s it rounds to nothing, and `flush_manifest` skips a card
/// that still has a write in flight, so a slow destination coalesces these by itself
/// instead of queueing them up.
const MANIFEST_FLUSH_INTERVAL: std::time::Duration = std::time::Duration::from_secs(2);

/// Which screen the window is showing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Screen {
    #[default]
    Main,
    Ingest,
    /// Sorting ingested photos into their To-do assets.
    Sort,
}

/// What the periodic Notion refresh should do this frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PeriodicRefresh {
    /// The interval hasn't elapsed yet.
    NotDue,
    /// Due, but a login is in flight or needed — wait another interval rather
    /// than firing a fetch that would only fail and re-open the prompt.
    BackOff,
    Refresh,
}

fn periodic_refresh_decision(
    now: Instant,
    next_at: Instant,
    login_in_flight: bool,
) -> PeriodicRefresh {
    if now < next_at {
        PeriodicRefresh::NotDue
    } else if login_in_flight {
        PeriodicRefresh::BackOff
    } else {
        PeriodicRefresh::Refresh
    }
}

struct VersionNotice {
    message: String,
    expires_at: Instant,
}

struct UpdateCheckJob {
    rx: Receiver<Result<Option<crate::updater::UpdateInfo>, String>>,
    /// The user asked for this check (rather than the hourly background one),
    /// so it should report back either way rather than working in silence.
    user_initiated: bool,
}

/// A newer PHASE already downloaded and written over our own executable. The
/// running process is unaffected; the new one takes over on the next start.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StagedUpdate {
    pub version: String,
    /// Worth telling the user about in the status bar. Patches are staged
    /// silently and simply turn up next time PHASE is opened.
    pub minor_or_major: bool,
}

/// What a finished update check means for the version we are already holding.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum UpdateCheckOutcome {
    /// Download and install it now.
    Install,
    /// We already installed exactly this version; wait for a restart.
    AlreadyStaged,
    /// Nothing newer than what is running.
    UpToDate,
}

fn update_check_outcome(
    found: Option<&crate::updater::UpdateInfo>,
    staged: Option<&StagedUpdate>,
) -> UpdateCheckOutcome {
    let Some(found) = found else {
        return UpdateCheckOutcome::UpToDate;
    };
    if staged.is_some_and(|staged| staged.version == found.version) {
        UpdateCheckOutcome::AlreadyStaged
    } else {
        UpdateCheckOutcome::Install
    }
}

#[derive(Copy, Clone, PartialEq, Eq, Hash, Debug)]
pub enum AssetType {
    Hdris,
    Textures,
    Models,
}

impl AssetType {
    pub fn all() -> &'static [Self] {
        &[Self::Hdris, Self::Textures, Self::Models]
    }
    pub fn order(self) -> usize {
        match self {
            Self::Hdris => 0,
            Self::Textures => 1,
            Self::Models => 2,
        }
    }
    pub fn label(self) -> &'static str {
        match self {
            Self::Hdris => "HDRIs",
            Self::Textures => "Textures",
            Self::Models => "Models",
        }
    }
    pub fn folder(self) -> &'static str {
        match self {
            Self::Hdris => "HDRIs",
            Self::Textures => "Textures",
            Self::Models => "Models",
        }
    }
    pub fn api_type(self) -> &'static str {
        match self {
            Self::Hdris => "hdris",
            Self::Textures => "textures",
            Self::Models => "models",
        }
    }
    pub fn cache_name(self) -> &'static str {
        match self {
            Self::Hdris => "hdris",
            Self::Textures => "textures",
            Self::Models => "models",
        }
    }
    pub fn selected_color(self) -> egui::Color32 {
        match self {
            Self::Hdris => colors::ASSET_TYPE_HDRIS,
            Self::Textures => colors::ASSET_TYPE_TEXTURES,
            Self::Models => colors::ASSET_TYPE_MODELS,
        }
    }
    /// The per-asset "source inputs" subfolder. HDRIs/Textures use `raw` (raw
    /// photos); Models use `source` (models aren't necessarily photo-based).
    /// The other subfolders (`staging`, `work`) are the same for all types.
    pub fn primary_subfolder(self) -> &'static str {
        match self {
            Self::Hdris | Self::Textures => "raw",
            Self::Models => "source",
        }
    }
    pub fn from_label(label: &str) -> Option<Self> {
        Self::all().iter().copied().find(|t| t.label() == label)
    }
}

pub enum AssetListState {
    Loading,
    Loaded(AssetList),
    Error(String),
}

#[derive(Hash, Eq, PartialEq, Clone, Debug)]
pub struct RowKey {
    pub asset_type: AssetType,
    pub slug: String,
}

/// What kind of transfer a copy job is. Archive (Prod -> archive) and Unarchive
/// (archive -> Prod) flow through the same plan/copy/verify pipeline as Push and
/// Pull; they differ only in their roots, progress colour/direction, and
/// post-copy steps (Archive deletes Prod afterwards).
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub enum TransferKind {
    Push,
    Pull,
    Archive,
    Unarchive,
}

impl TransferKind {
    /// Present-progressive verb for the in-flight row label / status bar.
    pub fn progressive(self) -> &'static str {
        match self {
            TransferKind::Push => "Pushing",
            TransferKind::Pull => "Pulling",
            TransferKind::Archive => "Archiving",
            TransferKind::Unarchive => "Unarchiving",
        }
    }

    /// Past-tense label for the success toast.
    pub fn done_label(self) -> &'static str {
        match self {
            TransferKind::Push => "Pushed to prod",
            TransferKind::Pull => "Pulled from prod",
            TransferKind::Archive => "Archived",
            TransferKind::Unarchive => "Unarchived",
        }
    }

    pub fn touches_archive(self) -> bool {
        matches!(self, TransferKind::Archive | TransferKind::Unarchive)
    }
}

pub struct RowJob {
    pub kind: TransferKind,
    pub plan: crate::copy::plan::Plan,
    pub progress: Arc<JobProgress>,
    pub rx: Receiver<JobMsg>,
    pub started_at: Instant,
    #[allow(dead_code)]
    pub message: Arc<Mutex<String>>,
}

pub struct VerificationJob {
    /// The kind whose copy produced this verification (drives the small
    /// verify-bar colour). Today only `Push` runs a separate verify pass.
    pub kind: TransferKind,
    pub progress: Arc<JobProgress>,
    pub rx: Receiver<VerifyMsg>,
}

/// After an Archive copy fully verifies (inline), the asset's Prod folder is
/// deleted on a background thread (guarded by a re-scan). This tracks that final
/// step so the success toast reflects the whole archive duration.
pub struct ArchiveDelete {
    pub started_at: Instant,
    pub rx: Receiver<Result<(), String>>,
}

pub struct PendingVerificationFailure {
    pub key: RowKey,
    pub rel_path: String,
    pub error: String,
}

pub struct TransferFileListDialog {
    pub key: RowKey,
    pub direction: Direction,
    pub ignore_raws_tiffs: bool,
    pub plan: Option<Plan>,
    pub error: Option<String>,
    pub loading: bool,
    pub rx: Option<Receiver<Result<Plan, String>>>,
}

pub struct RowToast {
    pub text: String,
    pub created_at: Instant,
}

/// An asset folder discovered on disk (Local/Prod/Archive) that has no matching
/// Notion card. We can still act on its files like any asset; it just carries no
/// Notion data. Its status group is derived from where it lives.
#[derive(Clone, Debug)]
pub struct OrphanAsset {
    pub slug: String,
    pub exists_local: bool,
    pub exists_prod: bool,
    pub exists_archive: bool,
}

impl OrphanAsset {
    /// Location-derived status group (checked in priority order: a folder that
    /// exists in several places takes the first match): Local → In progress,
    /// Prod → To do, Archive → Done.
    pub fn group(&self) -> crate::notion::StatusGroup {
        use crate::notion::StatusGroup;
        if self.exists_local {
            StatusGroup::InProgress
        } else if self.exists_prod {
            StatusGroup::ToDo
        } else {
            StatusGroup::Complete
        }
    }
}

pub struct ThumbnailPreview {
    #[cfg(test)]
    pub signature: thumbnails::ThumbnailSignature,
    pub texture: egui::TextureHandle,
}

pub struct PendingConflict {
    pub key: RowKey,
    pub kind: TransferKind,
    pub plan: crate::copy::plan::Plan,
}

pub struct StatusUpdateJob {
    pub rx: Receiver<Result<Option<AuthTokens>, String>>,
    pub previous: Option<AssetStatus>,
    #[allow(dead_code)]
    pub requested: StatusOption,
}

pub struct TitleRenameJob {
    pub rx: Receiver<Result<Option<AuthTokens>, String>>,
    /// The new title the rename was requested to set.
    pub new_title: String,
}

pub struct GpsUpdateJob {
    pub rx: Receiver<Result<Option<AuthTokens>, String>>,
    pub coordinates: String,
}

pub struct UpdateInstallJob {
    pub rx: Receiver<Result<(), String>>,
    pub version: String,
    pub minor_or_major: bool,
    /// Installing because the user clicked the version, so tell them how it went.
    pub user_initiated: bool,
}

pub struct ChangelogJob {
    pub rx: Receiver<Result<Vec<crate::updater::ReleaseNotes>, String>>,
}

pub struct ValidationJob {
    pub rx: Receiver<crate::validation::Msg>,
}

/// A background thread is building the copy plan for this asset.
pub struct PlanJob {
    pub kind: TransferKind,
    /// The rename log is being read first; nothing is planned until it allows the write.
    pub checking: bool,
    pub rx: Receiver<Result<Plan, String>>,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub enum TransferAction {
    PushAll,
    PushStagingOnly,
    PullDefault,
    PullStagingOnly,
    PullAll,
}

impl TransferAction {
    pub const fn default_push() -> Self {
        Self::PushAll
    }

    pub const fn default_pull() -> Self {
        Self::PullDefault
    }

    pub const fn all() -> [Self; 5] {
        [
            Self::PushAll,
            Self::PushStagingOnly,
            Self::PullDefault,
            Self::PullStagingOnly,
            Self::PullAll,
        ]
    }

    pub const fn direction(self) -> Direction {
        match self {
            Self::PushAll | Self::PushStagingOnly => Direction::Push,
            Self::PullDefault | Self::PullStagingOnly | Self::PullAll => Direction::Pull,
        }
    }

    pub const fn kind(self) -> TransferKind {
        match self {
            Self::PushAll | Self::PushStagingOnly => TransferKind::Push,
            Self::PullDefault | Self::PullStagingOnly | Self::PullAll => TransferKind::Pull,
        }
    }

    pub const fn menu_label(self) -> &'static str {
        match self {
            Self::PushAll => "Push all files",
            Self::PushStagingOnly => "Push staging only",
            Self::PullDefault => "Pull without raws/tiffs",
            Self::PullStagingOnly => "Pull staging only",
            Self::PullAll => "Pull all files",
        }
    }

    pub const fn default_suffix(self) -> &'static str {
        match self {
            Self::PushAll => " (default)",
            Self::PullDefault => " (default)",
            _ => "",
        }
    }

    pub const fn nothing_label(self) -> &'static str {
        match self.direction() {
            Direction::Push => "nothing to push",
            Direction::Pull => "nothing to pull",
        }
    }
}

/// Summary of an action plan: how many files will be copied and their total size.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ActionPreview {
    pub file_count: usize,
    pub bytes: u64,
}

pub struct TransferEstimateJob {
    pub rx: Receiver<Result<ActionPreview, String>>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TransferFileDisplayRow {
    pub path: String,
    pub reason: &'static str,
    pub color: egui::Color32,
}

pub enum AuthMsg {
    Started(BrowserLogin),
    Success(AuthTokens),
    Error(String),
}

pub(super) fn transfer_file_display_rows(plan: &Plan) -> Vec<TransferFileDisplayRow> {
    plan.files
        .iter()
        .filter_map(|file| {
            let (reason, color) = match file.action {
                crate::copy::plan::Action::New => ("New file", crate::ui::colors::STATUS_COMPLETE),
                crate::copy::plan::Action::Overwrite => {
                    ("File updated", crate::ui::colors::MSG_INFO)
                }
                crate::copy::plan::Action::Conflict { dest_newer: true } => {
                    ("Conflict, destination newer", crate::ui::colors::MSG_ERROR)
                }
                crate::copy::plan::Action::Conflict { dest_newer: false } => {
                    ("Conflict, source newer", crate::ui::colors::MSG_ERROR)
                }
                crate::copy::plan::Action::Identical => return None,
            };
            Some(TransferFileDisplayRow {
                path: file.rel_path.display().to_string(),
                reason,
                color,
            })
        })
        .collect()
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct VisibleValidationScope {
    pub keys: Vec<RowKey>,
    selected_types: Vec<AssetType>,
    selected_status_groups: Vec<crate::notion::StatusGroup>,
    author_filters: Vec<String>,
    search_query: String,
}

#[derive(Copy, Clone)]
pub enum ConflictChoice {
    OverwriteAll,
    CopyOnlyNew,
    Cancel,
}

/// Result of the background scan that refreshes the prod/archive existence
/// caches and discovers orphan folders, sent back over `prod_cache_rx`.
type ProdCacheScan = (
    HashMap<RowKey, bool>,
    HashMap<RowKey, bool>,
    HashMap<AssetType, Vec<OrphanAsset>>,
);

pub struct AppState {
    pub config: Config,
    pub current_type: AssetType,
    pub selected_types: Vec<AssetType>,
    pub selected_status_groups: Vec<crate::notion::StatusGroup>,
    pub author_filter: String,
    pub author_filters: Vec<String>,
    pub assets_by_type: HashMap<AssetType, AssetListState>,
    pub error_banner: Option<String>,
    pub jobs: HashMap<RowKey, RowJob>,
    pub plan_jobs: HashMap<RowKey, PlanJob>,
    pub verifications: HashMap<RowKey, VerificationJob>,
    /// In-flight post-archive Prod deletions (keyed by asset).
    pub archive_deletes: HashMap<RowKey, ArchiveDelete>,
    pub status_updates: HashMap<RowKey, StatusUpdateJob>,
    pub title_renames: HashMap<RowKey, TitleRenameJob>,
    /// Asset renames made in admin, which PHASE follows.
    pub renames: rename::RenameState,
    pub gps_updates: HashMap<RowKey, GpsUpdateJob>,
    pub notion_rx: HashMap<AssetType, Receiver<Result<(AssetList, Option<AuthTokens>), String>>>,
    pub pending_conflict: Option<PendingConflict>,
    pub pending_verification_failure: Option<PendingVerificationFailure>,
    pub transfer_file_list_dialog: Option<TransferFileListDialog>,
    pub pending_prod_folder_create: Option<RowKey>,
    pub pending_local_folder_delete: Option<RowKey>,
    /// Asset awaiting archive confirmation (set by the menu item / info message).
    pub pending_archive: Option<RowKey>,
    pub row_toasts: HashMap<RowKey, RowToast>,
    pub published_assets: crate::polyhaven::PublishedAssets,
    pub published_rx: Option<Receiver<Result<crate::polyhaven::PublishedAssets, String>>>,
    pub refreshing_published: bool,
    pub token_prompt_open: bool,
    pub token_input: String,
    pub auth_login: Option<BrowserLogin>,
    pub auth_rx: Option<Receiver<AuthMsg>>,
    /// Credentials shared with background workers. Every worker refreshes
    /// through this one lock, so concurrent fetches can't each fire their own
    /// refresh with the same refresh token.
    pub auth_tokens: crate::auth::SharedTokens,
    pub logged_in_identity: Option<LoggedInIdentity>,
    /// In-flight lookup of the signed-in user's display name.
    pub identity_rx: Option<Receiver<Result<LoggedInIdentity, anyhow::Error>>>,
    pub settings_open: bool,
    pub settings_local_root_input: String,
    pub settings_affinity_path_input: String,
    pub settings_open_notion_links_in_desktop_app: bool,
    /// Asset types whose background fetch is currently in flight.
    pub refreshing: HashSet<AssetType>,
    /// Asset API results buffered while the cursor is active in the table.
    pub pending_notion: HashMap<AssetType, AssetList>,
    /// Last time the pointer moved while inside the table area.
    pub cursor_moved_in_table_at: Option<Instant>,
    pub focus_refresh: focus_refresh::State,
    /// Cached result of `is_dir()` for each asset's prod folder.
    /// Rebuilt when asset API data loads, window gains focus, a job finishes,
    /// or a prod folder is created — never on every frame.
    pub prod_folder_cache: HashMap<RowKey, bool>,
    /// Cached result of `is_dir()` for each asset's archive folder. Rebuilt
    /// alongside `prod_folder_cache`. Used to suppress the "No prod folder"
    /// warning and to drive the "Published. Archive files?" message.
    pub archive_folder_cache: HashMap<RowKey, bool>,
    /// Discovered on-disk asset folders (per type) that have no Notion card.
    /// Rebuilt by the same background scan that refreshes the prod/archive
    /// caches. Not persisted (kept out of the Notion JSON cache).
    pub orphans_by_type: HashMap<AssetType, Vec<OrphanAsset>>,
    /// Receiver for an in-flight background rebuild of the prod + archive folder
    /// existence caches and the orphan scan (all on the same thread to avoid
    /// duplicate network round-trips).
    pub prod_cache_rx: Option<Receiver<ProdCacheScan>>,
    pub thumbnail_cache_root: PathBuf,
    pub thumbnail_revisions: HashMap<RowKey, Arc<AtomicU64>>,
    pub thumbnail_jobs: HashMap<RowKey, thumbnails::ThumbnailJob>,
    pub thumbnail_previews: HashMap<RowKey, ThumbnailPreview>,
    pub thumbnail_cleanup_rx: Option<Receiver<Result<usize, String>>>,
    pub author_avatar_textures: HashMap<String, egui::TextureHandle>,
    /// Cached result of `is_dir()` for each asset's local working folder.
    /// Rebuilt synchronously (local disk) on focus gain and after pulls.
    pub local_folder_cache: HashMap<RowKey, bool>,
    pub dismissed_warning_keys: HashSet<String>,
    pub validation_results: HashMap<RowKey, Vec<crate::validation::Finding>>,
    /// Each asset's measured pixel width, shown as a "16k"-style row label.
    pub asset_resolutions: HashMap<RowKey, u32>,
    pub validation_job: Option<ValidationJob>,
    pub visible_validation_scope: VisibleValidationScope,
    update_check: Option<UpdateCheckJob>,
    /// When the next hourly update check is due.
    pub next_update_check_at: Instant,
    version_notice: Option<VersionNotice>,
    pub update_install: Option<UpdateInstallJob>,
    /// A newer PHASE sitting on disk, waiting for a restart.
    pub staged_update: Option<StagedUpdate>,
    /// Set once the user asks to restart into the staged update; `draw` closes
    /// the window and `on_exit` starts the new process.
    pub restart_requested: bool,
    pub changelog_rx: Option<ChangelogJob>,
    /// Notes for versions installed since the user last ran PHASE.
    pub changelog: Option<changelog::Changelog>,
    pub transfer_estimates: HashMap<(RowKey, TransferAction), ActionPreview>,
    pub transfer_estimate_jobs: HashMap<(RowKey, TransferAction), TransferEstimateJob>,
    pub script_jobs: HashMap<scripts::ScriptKey, scripts::ScriptJob>,
    pub script_queue: VecDeque<scripts::QueuedScript>,
    pub script_results: HashMap<scripts::ScriptKey, scripts::ScriptRun>,
    pub script_output_dialog: Option<scripts::ScriptKey>,
    pub search_query: String,
    /// Filesystem watcher (lazily created once an egui Context is available).
    pub file_watcher: Option<file_watcher::FileWatcher>,
    /// Time of the last activity in the PHASE window (mouse move, key input, or
    /// focus change). Drives the activity-aware prod monitoring schedule.
    pub last_activity_at: Instant,
    /// Last observed window focus state, for detecting focus changes as activity.
    pub watcher_was_focused: bool,
    /// Mode selected on the previous frame, for detecting mode transitions.
    pub last_watch_mode: file_watcher::WatchMode,
    /// When the next poll tick is due (only meaningful in polling modes).
    pub next_poll_at: Instant,
    /// When the next background asset-list refresh is due.
    pub next_notion_refresh_at: Instant,
    /// Set true whenever the desired watch set may have changed; reconcile only
    /// touches the filesystem/network when this is set, then clears it.
    pub watch_dirty: bool,
    /// Pending debounced re-validations keyed by asset, with cache-update flags.
    pub watch_pending: HashMap<RowKey, PendingWatch>,
    /// Keys awaiting (re-)validation while a validation job is already running.
    pub pending_validation_keys: HashSet<RowKey>,

    /// Which screen is drawn in the central panel.
    pub screen: Screen,
    /// Removable cards currently plugged in, refreshed by a background poll.
    pub removable_cards: Vec<CardFingerprint>,
    /// In-flight card detection, so a slow reader cannot stack a thread every tick.
    pub card_scan_rx: Option<Receiver<Vec<CardFingerprint>>>,
    pub next_card_scan_at: Instant,
    /// Per-card ingest state, in the order the cards are drawn.
    pub ingest_runs: Vec<CardRun>,
    /// Background scans of card contents, keyed by card signature.
    pub ingest_scans: HashMap<String, ingest::ScanJob>,
    /// The shared copy/verify worker pools, started on the first ingest.
    pub ingest_pools: Option<Pools>,
    /// Manifest writes in flight, keyed by card id, so two never overlap.
    pub manifest_writes: HashMap<CardId, ingest::ManifestWrite>,
    /// Next id handed to a card run.
    pub next_card_id: CardId,
    /// The shell's taskbar button, for the ingest progress bar. `None` where the shell
    /// would not give us the interface, which is not worth telling anyone about.
    pub taskbar: Option<crate::taskbar::Taskbar>,
    /// Whether connecting to it has been attempted, so a refusal is not retried per frame.
    pub taskbar_tried: bool,
    /// Set when the last running card settles; consumed to flash the taskbar button.
    pub ingest_finished: bool,
    /// The sort screen, and the count of files waiting for it.
    pub sort: sort::SortScreen,
}

/// A debounced re-validation request accumulated from filesystem events.
pub struct PendingWatch {
    /// Fire once `now >= deadline` (extended by each new event).
    pub deadline: Instant,
    /// Hard cap so a constant stream of writes cannot postpone validation forever.
    pub hard_deadline: Instant,
    pub update_local: bool,
    pub update_prod: bool,
}

fn initial_author_filters(config: &Config, selected_types: &[AssetType]) -> Vec<String> {
    if !config.last_author_filters_by_type.is_empty() {
        return author_filters_for_types(config, selected_types);
    }
    let mut filters = if !config.last_author_filters.is_empty() {
        config.last_author_filters.clone()
    } else if !config.last_author_filter.is_empty() {
        vec![config.last_author_filter.clone()]
    } else {
        Vec::new()
    };
    normalize_author_filters(&mut filters);
    filters
}

fn author_filters_for_types(config: &Config, selected_types: &[AssetType]) -> Vec<String> {
    let mut filters = Vec::new();
    for asset_type in selected_types {
        if let Some(saved) = config.last_author_filters_by_type.get(asset_type.label()) {
            filters.extend(saved.iter().cloned());
        }
    }
    normalize_author_filters(&mut filters);
    filters
}

fn normalize_author_filters(filters: &mut Vec<String>) {
    filters.retain(|filter| !filter.is_empty());
    filters.sort();
    filters.dedup();
}

pub(crate) fn asset_author_source(asset: &Asset) -> String {
    if !asset.author_profiles.is_empty() {
        return asset
            .author_profiles
            .iter()
            .map(|author| author.name.as_str())
            .collect::<Vec<_>>()
            .join(", ");
    }

    if !asset.authors.is_empty() {
        return asset.authors.join(", ");
    }

    asset.author.clone()
}

/// Browser URL for the "Open Notion" link shown on orphan rows: a public
/// admin-server endpoint that 302-redirects to the correct Notion database for
/// the asset type (debug → localhost dev server, release → admin.polyhaven.com).
pub(super) fn notion_redirect_url(asset_type: AssetType) -> String {
    format!(
        "{}api/public/notion-redirect?type={}",
        crate::auth::phase_api_base_url(),
        asset_type.api_type()
    )
}

/// Enumerate asset folders under the three roots that aren't backed by a Notion
/// card. `known_lower` holds the type's Notion slugs, lowercased; folder names
/// are matched case-insensitively (Windows). Hidden/system dirs (`.`/`$`) and
/// non-directories are skipped, and unreadable/missing roots contribute nothing.
/// The result is sorted by lowercased slug for stable ordering.
fn discover_orphans(
    local_root: &std::path::Path,
    prod_root: &std::path::Path,
    archive_root: &std::path::Path,
    known_lower: &HashSet<String>,
) -> Vec<OrphanAsset> {
    use std::collections::BTreeMap;
    // Keyed by lowercased slug so a folder present in several roots (possibly with
    // different casing) collapses to a single orphan. Display slug comes from the
    // first root scanned that contains it (Local → Prod → Archive priority).
    let mut found: BTreeMap<String, OrphanAsset> = BTreeMap::new();
    for (root, location) in [(local_root, 0u8), (prod_root, 1u8), (archive_root, 2u8)] {
        let Ok(entries) = std::fs::read_dir(root) else {
            continue;
        };
        for entry in entries.flatten() {
            if !entry.file_type().map(|ft| ft.is_dir()).unwrap_or(false) {
                continue;
            }
            let name = entry.file_name().to_string_lossy().to_string();
            if name.starts_with('.') || name.starts_with('$') {
                continue;
            }
            let lower = name.to_lowercase();
            if known_lower.contains(&lower) {
                continue;
            }
            let orphan = found.entry(lower).or_insert_with(|| OrphanAsset {
                slug: name.clone(),
                exists_local: false,
                exists_prod: false,
                exists_archive: false,
            });
            match location {
                0 => orphan.exists_local = true,
                1 => orphan.exists_prod = true,
                _ => orphan.exists_archive = true,
            }
        }
    }
    found.into_values().collect()
}

fn thumbnail_cache_root() -> PathBuf {
    match crate::config::cache_dir() {
        Ok(dir) => dir.join("thumbnails"),
        Err(err) => {
            let fallback_root = dirs::data_local_dir()
                .or_else(|| std::env::current_dir().ok())
                .unwrap_or_else(|| PathBuf::from(r"C:\"));
            let path = fallback_root.join("phase").join("cache").join("thumbnails");
            log::warn!(
                "Using degraded thumbnail cache root {} after cache dir lookup failed: {err}",
                path.display()
            );
            path
        }
    }
}

impl AppState {
    pub fn new(config: Config) -> Self {
        let last_run_version = config.last_run_version.clone();
        let selected_types = if config.last_asset_types.is_empty() {
            asset_types::from_labels(&[config.last_tab.clone()])
        } else {
            asset_types::from_labels(&config.last_asset_types)
        };
        let selected_status_groups = if config.last_selected_status_groups.is_empty() {
            crate::notion::StatusGroup::default_filter()
        } else {
            config.last_selected_status_groups.clone()
        };
        let current_type = selected_types.first().copied().unwrap_or(AssetType::Hdris);
        let author_filters = initial_author_filters(&config, &selected_types);
        let author_filter = author_filters.first().cloned().unwrap_or_default();
        let auth_tokens = crate::auth::shared_tokens(&config);

        let mut s = Self {
            current_type,
            selected_types,
            selected_status_groups,
            author_filter,
            author_filters,
            config,
            assets_by_type: HashMap::new(),
            error_banner: None,
            jobs: HashMap::new(),
            plan_jobs: HashMap::new(),
            verifications: HashMap::new(),
            archive_deletes: HashMap::new(),
            status_updates: HashMap::new(),
            title_renames: HashMap::new(),
            renames: rename::RenameState::load(),
            gps_updates: HashMap::new(),
            notion_rx: HashMap::new(),
            pending_conflict: None,
            pending_verification_failure: None,
            transfer_file_list_dialog: None,
            pending_prod_folder_create: None,
            pending_local_folder_delete: None,
            pending_archive: None,
            row_toasts: HashMap::new(),
            published_assets: crate::cache::load(crate::polyhaven::cache_name())
                .unwrap_or_default(),
            published_rx: None,
            refreshing_published: false,
            token_prompt_open: false,
            token_input: String::new(),
            auth_login: None,
            auth_rx: None,
            auth_tokens,
            logged_in_identity: None,
            identity_rx: None,
            settings_open: false,
            settings_local_root_input: String::new(),
            settings_affinity_path_input: String::new(),
            settings_open_notion_links_in_desktop_app: false,
            refreshing: HashSet::new(),
            pending_notion: HashMap::new(),
            cursor_moved_in_table_at: None,
            focus_refresh: focus_refresh::State::default(),
            prod_folder_cache: HashMap::new(),
            archive_folder_cache: HashMap::new(),
            orphans_by_type: HashMap::new(),
            prod_cache_rx: None,
            thumbnail_cache_root: thumbnail_cache_root(),
            thumbnail_revisions: HashMap::new(),
            thumbnail_jobs: HashMap::new(),
            thumbnail_previews: HashMap::new(),
            thumbnail_cleanup_rx: None,
            author_avatar_textures: HashMap::new(),
            local_folder_cache: HashMap::new(),
            dismissed_warning_keys: crate::validation::load_dismissed_warning_keys()
                .unwrap_or_default(),
            validation_results: HashMap::new(),
            asset_resolutions: HashMap::new(),
            validation_job: None,
            visible_validation_scope: VisibleValidationScope::default(),
            update_check: None,
            next_update_check_at: Instant::now() + UPDATE_CHECK_INTERVAL,
            version_notice: None,
            update_install: None,
            staged_update: None,
            restart_requested: false,
            changelog_rx: None,
            changelog: None,
            transfer_estimates: HashMap::new(),
            transfer_estimate_jobs: HashMap::new(),
            script_jobs: HashMap::new(),
            script_queue: VecDeque::new(),
            script_results: HashMap::new(),
            script_output_dialog: None,
            search_query: String::new(),
            file_watcher: None,
            last_activity_at: Instant::now(),
            watcher_was_focused: false,
            last_watch_mode: file_watcher::WatchMode::RealTime,
            next_poll_at: Instant::now(),
            next_notion_refresh_at: Instant::now() + NOTION_REFRESH_INTERVAL,
            watch_dirty: true,
            watch_pending: HashMap::new(),
            pending_validation_keys: HashSet::new(),
            screen: Screen::Main,
            removable_cards: Vec::new(),
            card_scan_rx: None,
            next_card_scan_at: Instant::now(),
            ingest_runs: Vec::new(),
            ingest_scans: HashMap::new(),
            ingest_pools: None,
            manifest_writes: HashMap::new(),
            taskbar: None,
            taskbar_tried: false,
            ingest_finished: false,
            next_card_id: 1,
            sort: sort::SortScreen::default(),
        };
        s.token_prompt_open = !s.config.has_access_token() && !s.config.can_refresh_access_token();
        s.token_input.clear();
        s.settings_local_root_input = s.config.local_root.display().to_string();
        s.settings_affinity_path_input = s.config.affinity_path.display().to_string();
        s.settings_open_notion_links_in_desktop_app = s.config.open_notion_links_in_desktop_app;
        s.refresh_logged_in_identity();
        // Warm the UI from cache immediately, then refresh in the background.
        for t in [AssetType::Hdris, AssetType::Textures] {
            if let Some(cached) = crate::cache::load(t.cache_name()) {
                s.assets_by_type.insert(t, AssetListState::Loaded(cached));
            }
        }
        s.rebuild_prod_folder_cache();
        s.start_thumbnail_cleanup();
        s.start_update_check();
        s.start_changelog_fetch(last_run_version.as_deref());
        s.start_sort_count();
        s
    }

    pub fn apply_author_filters_for_selected_types(&mut self) {
        self.author_filters = author_filters_for_types(&self.config, &self.selected_types);
        self.author_filter = self.author_filters.first().cloned().unwrap_or_default();
    }

    pub fn persist_author_filters_for_selected_types(&mut self) {
        self.author_filter = self.author_filters.first().cloned().unwrap_or_default();
        self.config.last_author_filter = self.author_filter.clone();
        self.config.last_author_filters = self.author_filters.clone();
        for asset_type in &self.selected_types {
            let filters = self.author_filters_for_type(*asset_type);
            self.config
                .last_author_filters_by_type
                .insert(asset_type.label().to_string(), filters);
        }
    }

    fn author_filters_for_type(&self, asset_type: AssetType) -> Vec<String> {
        if self.author_filters.is_empty() {
            return Vec::new();
        }
        let Some(AssetListState::Loaded(list)) = self.assets_by_type.get(&asset_type) else {
            return self.author_filters.clone();
        };
        let available_sources: Vec<String> = list.assets.iter().map(asset_author_source).collect();
        let available =
            authors::filter_options(available_sources.iter().map(|source| source.as_str()));
        self.author_filters
            .iter()
            .filter(|filter| available.iter().any(|author| author == *filter))
            .cloned()
            .collect()
    }

    fn start_update_check_impl(&mut self, user_initiated: bool) {
        self.next_update_check_at = Instant::now() + UPDATE_CHECK_INTERVAL;
        if !AUTO_UPDATE_ENABLED {
            if user_initiated {
                self.set_version_notice("Updates are disabled in debug builds");
            }
            return;
        }
        // An install already covers the check that started it.
        if self.update_install.is_some() {
            return;
        }
        if let Some(job) = self.update_check.as_mut() {
            job.user_initiated |= user_initiated;
            return;
        }
        let (tx, rx) = channel();
        thread::spawn(move || {
            let res = crate::updater::check_for_update().map_err(|err| err.to_string());
            let _ = tx.send(res);
        });
        self.update_check = Some(UpdateCheckJob { rx, user_initiated });
    }

    fn start_update_check(&mut self) {
        self.start_update_check_impl(false);
    }

    /// Check for updates because the user asked (they clicked the version).
    pub fn start_update_check_force(&mut self) {
        self.start_update_check_impl(true);
    }

    /// Fetch and install `info` over our own executable. It takes effect the
    /// next time PHASE starts, so this never interrupts what is on screen.
    fn start_update_install(&mut self, info: crate::updater::UpdateInfo, user_initiated: bool) {
        if self.update_install.is_some() {
            return;
        }
        log::info!("Installing PHASE {} in the background", info.tag);
        let tag = info.tag.clone();
        let (tx, rx) = channel();
        thread::spawn(move || {
            let res = crate::updater::install_update(&tag).map_err(|err| err.to_string());
            let _ = tx.send(res);
        });
        self.update_install = Some(UpdateInstallJob {
            rx,
            version: info.version,
            minor_or_major: info.minor_or_major_update,
            user_initiated,
        });
    }

    /// Record a finished install. Kept separate from `pump` so tests can drive
    /// it without a network round-trip.
    fn stage_installed_update(&mut self, staged: StagedUpdate) {
        log::info!(
            "Installed PHASE v{}; it will be used the next time PHASE starts",
            staged.version
        );
        self.staged_update = Some(staged);
    }

    /// Restart into a staged update, unless that would abandon a transfer.
    pub fn request_restart(&mut self) {
        if self.transfers_in_flight() {
            self.set_version_notice("Transfers are running - restart when they finish");
            return;
        }
        self.restart_requested = true;
    }

    fn transfers_in_flight(&self) -> bool {
        !self.jobs.is_empty()
            || !self.plan_jobs.is_empty()
            || !self.verifications.is_empty()
            || !self.archive_deletes.is_empty()
    }

    /// Fetch the notes for every version installed since `last_run_version`.
    fn start_changelog_fetch(&mut self, last_run_version: Option<&str>) {
        if self.changelog_rx.is_some() || !crate::updater::changelog_is_due(last_run_version) {
            return;
        }
        let previous = last_run_version.map(str::to_string);
        let (tx, rx) = channel();
        thread::spawn(move || {
            let res =
                crate::updater::changelog_since(previous.as_deref()).map_err(|err| err.to_string());
            let _ = tx.send(res);
        });
        self.changelog_rx = Some(ChangelogJob { rx });
    }

    /// Show what changed and remember that we did, so it appears exactly once.
    /// Persisting is left to the caller so tests stay off disk.
    ///
    /// No releases at all means this version was never published — a local
    /// build — so nothing is recorded and the real release still gets to
    /// introduce itself.
    fn apply_changelog(&mut self, releases: Vec<crate::updater::ReleaseNotes>) {
        let changelog = changelog::Changelog::from_releases(releases);
        if changelog.entries.is_empty() {
            return;
        }
        self.config.last_run_version = Some(crate::updater::current_version().to_string());
        self.changelog = Some(changelog);
    }

    fn clear_expired_version_notice(&mut self, now: Instant) {
        if self
            .version_notice
            .as_ref()
            .is_some_and(|notice| notice.expires_at <= now)
        {
            self.version_notice = None;
        }
    }

    fn set_version_notice(&mut self, message: impl Into<String>) {
        self.version_notice = Some(VersionNotice {
            message: message.into(),
            expires_at: Instant::now() + VERSION_NOTICE_DURATION,
        });
    }

    pub(super) fn transfer_plan_roots(
        &self,
        key: &RowKey,
        action: TransferAction,
    ) -> (PathBuf, PathBuf, PullFilterMode) {
        let local_root = self.local_root_for(key.asset_type).join(&key.slug);
        let prod_root = self.prod_root_for(key.asset_type).join(&key.slug);
        let local_staging = local_root.join("staging");
        let prod_staging = prod_root.join("staging");
        match action {
            TransferAction::PushAll => (local_root, prod_root, PullFilterMode::None),
            TransferAction::PushStagingOnly => (local_staging, prod_staging, PullFilterMode::None),
            TransferAction::PullDefault => {
                (prod_root, local_root, PullFilterMode::AlwaysSkipRawAndTif)
            }
            TransferAction::PullStagingOnly => (prod_staging, local_staging, PullFilterMode::None),
            TransferAction::PullAll => (prod_root, local_root, PullFilterMode::None),
        }
    }

    pub(super) fn build_transfer_plan(
        direction: Direction,
        src_root: PathBuf,
        dst_root: PathBuf,
        pull_filter: PullFilterMode,
    ) -> Result<Plan, String> {
        if !src_root.is_dir() {
            return Ok(Plan {
                direction,
                src_root,
                dst_root,
                files: Vec::new(),
                total_bytes_to_copy: 0,
            });
        }
        build_plan_with_pull_filter(direction, &src_root, &dst_root, pull_filter)
            .map_err(|e| e.to_string())
    }

    fn transfer_file_list_roots(
        &self,
        key: &RowKey,
        direction: Direction,
        ignore_raws_tiffs: bool,
    ) -> (PathBuf, PathBuf, PullFilterMode) {
        match direction {
            Direction::Push => (
                self.local_root_for(key.asset_type).join(&key.slug),
                self.prod_root_for(key.asset_type).join(&key.slug),
                PullFilterMode::None,
            ),
            Direction::Pull => (
                self.prod_root_for(key.asset_type).join(&key.slug),
                self.local_root_for(key.asset_type).join(&key.slug),
                if ignore_raws_tiffs {
                    PullFilterMode::AlwaysSkipRawAndTif
                } else {
                    PullFilterMode::None
                },
            ),
        }
    }

    pub(super) fn reload_transfer_file_list(&mut self) {
        let Some(dialog) = self.transfer_file_list_dialog.as_ref() else {
            return;
        };
        let key = dialog.key.clone();
        let direction = dialog.direction;
        let ignore_raws_tiffs = dialog.ignore_raws_tiffs;
        let (src_root, dst_root, pull_filter) =
            self.transfer_file_list_roots(&key, direction, ignore_raws_tiffs);
        let (tx, rx) = channel();
        thread::spawn(move || {
            let result = Self::build_transfer_plan(direction, src_root, dst_root, pull_filter);
            let _ = tx.send(result);
        });
        let Some(dialog) = self.transfer_file_list_dialog.as_mut() else {
            return;
        };
        dialog.plan = None;
        dialog.error = None;
        dialog.loading = true;
        dialog.rx = Some(rx);
    }

    pub(super) fn open_transfer_file_list(&mut self, key: &RowKey, direction: Direction) {
        self.transfer_file_list_dialog = Some(TransferFileListDialog {
            key: key.clone(),
            direction,
            ignore_raws_tiffs: matches!(direction, Direction::Pull),
            plan: None,
            error: None,
            loading: false,
            rx: None,
        });
        self.reload_transfer_file_list();
    }

    pub fn start_transfer_estimate(&mut self, key: &RowKey, action: TransferAction, force: bool) {
        let estimate_key = (key.clone(), action);
        if (!force && self.transfer_estimates.contains_key(&estimate_key))
            || self.transfer_estimate_jobs.contains_key(&estimate_key)
            || self.plan_jobs.contains_key(key)
            || self.jobs.contains_key(key)
        {
            return;
        }
        let (src_root, dst_root, pull_filter) = self.transfer_plan_roots(key, action);
        let (tx, rx) = channel();
        thread::spawn(move || {
            let result =
                Self::build_transfer_plan(action.direction(), src_root, dst_root, pull_filter).map(
                    |plan| {
                        let file_count = plan
                            .files
                            .iter()
                            .filter(|f| {
                                matches!(
                                    f.action,
                                    crate::copy::plan::Action::New
                                        | crate::copy::plan::Action::Overwrite
                                )
                            })
                            .count();
                        ActionPreview {
                            file_count,
                            bytes: plan.total_bytes_to_copy,
                        }
                    },
                );
            let _ = tx.send(result);
        });
        self.transfer_estimate_jobs
            .insert(estimate_key, TransferEstimateJob { rx });
    }

    /// Starts transfer estimates for all currently visible assets and transfer variants.
    /// Called on focus gain and when the visible scope changes.
    pub fn start_transfer_estimates_for_visible(&mut self, force: bool) {
        let keys = self.visible_asset_keys();
        for key in keys {
            for action in TransferAction::all() {
                self.start_transfer_estimate(&key, action, force);
            }
        }
    }

    pub fn clear_transfer_estimates_for_key(&mut self, key: &RowKey) {
        self.transfer_estimates
            .retain(|(estimate_key, _), _| estimate_key != key);
        self.transfer_estimate_jobs
            .retain(|(estimate_key, _), _| estimate_key != key);
    }

    pub fn refresh(&mut self, t: AssetType) {
        if self.refreshing.contains(&t) {
            return;
        }
        if !self.config.has_access_token() && !self.config.can_refresh_access_token() {
            let message = "Authentication required: please log in".to_string();
            self.assets_by_type
                .insert(t, AssetListState::Error(message.clone()));
            self.require_login(
                &format!("no stored credentials for {}", t.label()),
                &message,
            );
            return;
        }
        // If we already have data, keep showing it while the background fetch runs.
        // Only show the "Loading…" placeholder when there's nothing to display yet.
        if !matches!(self.assets_by_type.get(&t), Some(AssetListState::Loaded(_))) {
            self.assets_by_type.insert(t, AssetListState::Loading);
        }
        self.refreshing.insert(t);
        self.refresh_renames();
        let (tx, rx) = channel();
        let tokens = self.auth_tokens.clone();
        let asset_type = t.api_type().to_string();
        thread::spawn(move || {
            let res = (|| {
                let (token, refreshed) = crate::auth::ensure_access_token_shared(&tokens)?;
                let list = crate::notion::fetch_assets(&token, &asset_type)?;
                Ok((list, refreshed))
            })()
            .map_err(|e: anyhow::Error| e.to_string());
            let _ = tx.send(res);
        });
        self.notion_rx.insert(t, rx);
    }

    pub fn refresh_all_asset_types(&mut self) {
        // Any full refresh (focus, login, periodic) restarts the background timer.
        self.next_notion_refresh_at = Instant::now() + NOTION_REFRESH_INTERVAL;
        self.refresh_published_assets();
        for t in AssetType::all() {
            self.refresh(*t);
        }
    }

    /// Re-fetch the asset lists on a timer so the table is already current when
    /// the window regains focus, instead of visibly refreshing at that point.
    fn pump_periodic_notion_refresh(&mut self) {
        let login_in_flight = self.token_prompt_open || self.auth_rx.is_some();
        match periodic_refresh_decision(
            Instant::now(),
            self.next_notion_refresh_at,
            login_in_flight,
        ) {
            PeriodicRefresh::NotDue => {}
            PeriodicRefresh::BackOff => {
                self.next_notion_refresh_at = Instant::now() + NOTION_REFRESH_INTERVAL;
            }
            // Resets the timer itself.
            PeriodicRefresh::Refresh => self.refresh_all_asset_types(),
        }
    }

    /// Kick off a background rebuild of the prod-folder and archive-folder
    /// existence caches, plus a scan for orphan folders (on disk but with no
    /// Notion card). All run on one thread to avoid duplicate network round-trips
    /// to Prod/Archive. When it finishes, `pump()` swaps the results in.
    pub fn rebuild_prod_folder_cache(&mut self) {
        let selected_types = self.selected_types.clone();
        if selected_types.is_empty() {
            self.prod_folder_cache.clear();
            self.archive_folder_cache.clear();
            self.orphans_by_type.clear();
            return;
        }
        // Existence checks for the known (Notion-backed) visible assets.
        let to_check: Vec<(RowKey, std::path::PathBuf, std::path::PathBuf)> = self
            .visible_asset_keys()
            .into_iter()
            .map(|key| {
                let prod = self.prod_root_for(key.asset_type).join(&key.slug);
                let archive = self.archive_root_for(key.asset_type).join(&key.slug);
                (key, prod, archive)
            })
            .collect();
        // Per-type roots + the lowercased Notion slugs to exclude from the orphan
        // scan (Windows paths are case-insensitive, so compare case-insensitively).
        let scan: Vec<(
            AssetType,
            std::path::PathBuf,
            std::path::PathBuf,
            std::path::PathBuf,
            HashSet<String>,
        )> = selected_types
            .iter()
            .map(|&t| {
                let known = match self.assets_by_type.get(&t) {
                    Some(AssetListState::Loaded(list)) => list
                        .assets
                        .iter()
                        .map(|a| a.slug.to_lowercase())
                        .collect(),
                    _ => HashSet::new(),
                };
                (
                    t,
                    self.local_root_for(t),
                    self.prod_root_for(t),
                    self.archive_root_for(t),
                    known,
                )
            })
            .collect();
        let (tx, rx) = channel();
        thread::spawn(move || {
            let mut prod = HashMap::with_capacity(to_check.len());
            let mut archive = HashMap::with_capacity(to_check.len());
            for (key, prod_path, archive_path) in to_check {
                prod.insert(key.clone(), prod_path.is_dir());
                archive.insert(key, archive_path.is_dir());
            }
            let mut orphans: HashMap<AssetType, Vec<OrphanAsset>> = HashMap::new();
            for (t, local_root, prod_root, archive_root, known) in scan {
                let found = discover_orphans(&local_root, &prod_root, &archive_root, &known);
                if !found.is_empty() {
                    orphans.insert(t, found);
                }
            }
            let _ = tx.send((prod, archive, orphans));
        });
        self.prod_cache_rx = Some(rx);
    }

    /// Synchronously rebuild the local-folder existence cache (local disk — fast).
    pub fn rebuild_local_folder_cache(&mut self) {
        self.local_folder_cache.clear();
        for key in self.visible_asset_keys() {
            let exists = self.local_root_for(key.asset_type).join(&key.slug).is_dir();
            self.local_folder_cache.insert(key, exists);
        }
    }

    pub fn start_thumbnail_cleanup(&mut self) {
        if self.thumbnail_cleanup_rx.is_some() {
            return;
        }
        let cache_root = self.thumbnail_cache_root.clone();
        let (tx, rx) = channel();
        thread::spawn(move || {
            let result = thumbnails::prune_thumbnail_cache(&cache_root);
            let _ = tx.send(result);
        });
        self.thumbnail_cleanup_rx = Some(rx);
    }

    fn thumbnail_revision_state(&mut self, key: &RowKey) -> Arc<AtomicU64> {
        self.thumbnail_revisions
            .entry(key.clone())
            .or_insert_with(|| Arc::new(AtomicU64::new(0)))
            .clone()
    }

    fn prune_thumbnail_revisions_to_visible_scope(&mut self) {
        let visible: HashSet<RowKey> = self.visible_asset_keys().into_iter().collect();
        self.thumbnail_revisions.retain(|key, _| {
            visible.contains(key)
                || self.thumbnail_jobs.contains_key(key)
                || self.thumbnail_previews.contains_key(key)
        });
    }

    fn spawn_thumbnail_job_for_key(&mut self, key: &RowKey) {
        if self.thumbnail_jobs.contains_key(key) {
            return;
        }
        let revision_state = self.thumbnail_revision_state(key);
        let revision = revision_state.load(Ordering::Acquire);
        if revision == 0 {
            return;
        }
        let check_archive = self.asset_is_complete(key);
        let job = thumbnails::spawn_thumbnail_job(
            self.thumbnail_cache_root.clone(),
            self.config.local_root.clone(),
            self.config.prod_root.clone(),
            self.config.archive_root.clone(),
            key.clone(),
            check_archive,
            revision,
            revision_state,
        );
        self.thumbnail_jobs.insert(key.clone(), job);
    }

    /// Re-check every visible row's thumbnail source (e.g. after regaining focus,
    /// when a render may have landed while the window was in the background).
    pub fn start_thumbnail_refresh_for_visible(&mut self) {
        let keys = self.visible_asset_keys();
        self.start_thumbnail_refresh_for_keys(keys);
    }

    pub fn start_thumbnail_refresh_for_keys<I>(&mut self, keys: I)
    where
        I: IntoIterator<Item = RowKey>,
    {
        let mut unique = HashSet::new();
        for key in keys {
            if !unique.insert(key.clone()) {
                continue;
            }
            let revision_state = self.thumbnail_revision_state(&key);
            revision_state.fetch_add(1, Ordering::AcqRel);
            self.spawn_thumbnail_job_for_key(&key);
        }
    }

    fn thumbnail_texture_name(key: &RowKey) -> String {
        format!("thumbnail:{}:{}", key.asset_type.order(), key.slug)
    }

    /// Update the local cache for a single asset after a pull finishes.
    pub fn update_local_folder_cache_for(&mut self, key: &RowKey) {
        let exists = self.local_root_for(key.asset_type).join(&key.slug).is_dir();
        self.local_folder_cache.insert(key.clone(), exists);
    }

    /// Update the cache for a single asset (after a job finishes or a folder is created).
    pub fn update_prod_folder_cache_for(&mut self, key: &RowKey) {
        let exists = self.prod_root_for(key.asset_type).join(&key.slug).is_dir();
        self.prod_folder_cache.insert(key.clone(), exists);
        self.watch_dirty = true;
    }

    /// Create the filesystem watcher once an egui Context is available. Called
    /// from the app update loop; tests construct `AppState` without a Context and
    /// therefore run without a watcher.
    pub fn ensure_file_watcher(&mut self, ctx: &egui::Context) {
        if self.file_watcher.is_none() {
            self.file_watcher = Some(file_watcher::FileWatcher::new(ctx.clone()));
            self.last_activity_at = Instant::now();
            self.watcher_was_focused = ctx.input(|i| i.focused);
            self.watch_dirty = true;
        }
    }

    /// Current activity-aware monitoring mode based on PHASE-window inactivity.
    fn watch_mode(&self) -> file_watcher::WatchMode {
        file_watcher::WatchMode::for_inactivity(self.last_activity_at.elapsed())
    }

    /// Visible asset keys that currently have a validation error and an existing
    /// prod slug folder — the set whose prod contents we monitor.
    fn error_keys_with_prod_folder(&self) -> Vec<RowKey> {
        let visible: HashSet<RowKey> = self.visible_asset_keys().into_iter().collect();
        self.validation_results
            .iter()
            .filter(|(key, findings)| {
                visible.contains(key)
                    && self.prod_folder_cache.get(*key) == Some(&true)
                    && findings
                        .iter()
                        .any(|finding| finding.severity == crate::validation::Severity::Error)
            })
            .map(|(key, _)| key.clone())
            .collect()
    }

    /// Map a filesystem path to the asset it belongs to, by stripping the
    /// matching (case-insensitive) type-root prefix and taking the next
    /// component as the slug.
    fn key_for_path(
        &self,
        path: &std::path::Path,
        source: file_watcher::WatchSource,
    ) -> Option<RowKey> {
        for &asset_type in &self.selected_types {
            let root = match source {
                file_watcher::WatchSource::Local => self.local_root_for(asset_type),
                file_watcher::WatchSource::Prod => self.prod_root_for(asset_type),
            };
            if let Some(slug) = slug_under_root(&root, path) {
                return Some(RowKey { asset_type, slug });
            }
        }
        None
    }

    /// Re-validate `keys`, coalescing with any validation already running so
    /// watcher churn never drops an in-flight job's results.
    fn queue_revalidation(&mut self, keys: Vec<RowKey>) {
        if keys.is_empty() {
            return;
        }
        self.pending_validation_keys.extend(keys);
        if self.validation_job.is_none() {
            let keys: Vec<RowKey> = self.pending_validation_keys.drain().collect();
            self.start_validation_for_keys(keys);
        }
    }

    /// Reconcile the watch set with the current mode and error set. Only touches
    /// the filesystem/network when `watch_dirty` is set.
    fn reconcile_file_watcher(&mut self) {
        if self.file_watcher.is_none() || !self.watch_dirty {
            return;
        }
        self.watch_dirty = false;

        let local_roots: Vec<PathBuf> = self
            .selected_types
            .iter()
            .map(|t| self.local_root_for(*t))
            .collect();

        let mode = self.watch_mode();
        let prod_paths: Vec<(PathBuf, notify::RecursiveMode)> = if mode.is_real_time() {
            let mut paths = Vec::new();
            for &asset_type in &self.selected_types {
                paths.push((
                    self.prod_root_for(asset_type),
                    notify::RecursiveMode::NonRecursive,
                ));
            }
            for key in self.error_keys_with_prod_folder() {
                let slug = self.prod_root_for(key.asset_type).join(&key.slug);
                let staging = slug.join("staging");
                paths.push((slug, notify::RecursiveMode::NonRecursive));
                if staging.is_dir() {
                    paths.push((staging, notify::RecursiveMode::Recursive));
                }
            }
            paths
        } else {
            Vec::new()
        };

        log::debug!(
            "watcher reconcile: mode={mode:?} local_roots={} prod_paths={}",
            local_roots.len(),
            prod_paths.len()
        );
        if let Some(watcher) = self.file_watcher.as_mut() {
            watcher.ensure_local(&local_roots);
            watcher.set_prod(&prod_paths);
        }
    }

    /// Drain watcher events, apply debounced re-validation, run poll ticks, and
    /// reconcile the watch set. Called at the end of `pump()`.
    fn pump_file_watcher(&mut self) {
        if self.file_watcher.is_none() {
            return;
        }

        // 1. Drain raw events into the debounce map.
        let events = self
            .file_watcher
            .as_ref()
            .map(|watcher| watcher.drain())
            .unwrap_or_default();
        let now = Instant::now();
        for event in events {
            for path in &event.paths {
                let Some(key) = self.key_for_path(path, event.source) else {
                    continue;
                };
                log::debug!(
                    "watcher event: {:?} {} -> {}/{}",
                    event.source,
                    path.display(),
                    key.asset_type.folder(),
                    key.slug
                );
                let entry = self.watch_pending.entry(key).or_insert(PendingWatch {
                    deadline: now,
                    hard_deadline: now + Duration::from_secs(8),
                    update_local: false,
                    update_prod: false,
                });
                entry.deadline = now + Duration::from_millis(1500);
                match event.source {
                    file_watcher::WatchSource::Local => entry.update_local = true,
                    file_watcher::WatchSource::Prod => entry.update_prod = true,
                }
            }
            // A prod event may have created/removed `staging`; re-evaluate watches.
            if event.source == file_watcher::WatchSource::Prod {
                self.watch_dirty = true;
            }
        }

        // 2. Fire debounced re-validations whose deadline (or hard cap) elapsed.
        let now = Instant::now();
        let due: Vec<RowKey> = self
            .watch_pending
            .iter()
            .filter(|(_, pending)| now >= pending.deadline || now >= pending.hard_deadline)
            .map(|(key, _)| key.clone())
            .collect();
        for key in &due {
            if let Some(pending) = self.watch_pending.remove(key) {
                if pending.update_local {
                    self.update_local_folder_cache_for(key);
                }
                if pending.update_prod {
                    self.update_prod_folder_cache_for(key);
                }
            }
        }
        let due_count = due.len();
        let thumbnail_due = due.clone();
        self.queue_revalidation(due);
        if due_count > 0 {
            self.start_thumbnail_refresh_for_keys(thumbnail_due);
        }
        if due_count > 0 {
            log::debug!("watcher re-validating {due_count} asset(s) after debounce");
        }

        // 3. Handle mode transitions and poll ticks.
        let mode = self.watch_mode();
        if mode != self.last_watch_mode {
            log::debug!(
                "watcher mode change: {:?} -> {:?}",
                self.last_watch_mode,
                mode
            );
            self.last_watch_mode = mode;
            self.watch_dirty = true;
            if let Some(interval) = mode.poll_interval() {
                self.next_poll_at = Instant::now() + interval;
            }
        }
        if let Some(interval) = mode.poll_interval() {
            if Instant::now() >= self.next_poll_at {
                log::debug!("watcher poll tick ({mode:?})");
                self.poll_prod_error_assets();
                self.next_poll_at = Instant::now() + interval;
            }
        }

        // 4. Apply any watch-set changes.
        self.reconcile_file_watcher();
    }

    /// One activity-aware poll tick: refresh prod folder existence for visible
    /// assets and re-validate any assets that currently have errors, so external
    /// prod changes are picked up while the window is unfocused.
    fn poll_prod_error_assets(&mut self) {
        self.rebuild_prod_folder_cache();
        let keys = self.error_keys_with_prod_folder();
        self.queue_revalidation(keys);
    }

    /// Schedule the next repaint needed to keep watcher debouncing, polling, and
    /// mode transitions alive — including while the window is unfocused. Returns
    /// the chosen delay, if any.
    fn watcher_repaint_after(&self) -> Option<Duration> {
        if self.file_watcher.is_none() {
            return None;
        }
        let now = Instant::now();
        let mut candidates: Vec<Duration> = Vec::new();
        for pending in self.watch_pending.values() {
            candidates.push(pending.deadline.saturating_duration_since(now));
        }
        let mode = self.watch_mode();
        if mode.poll_interval().is_some() {
            candidates.push(self.next_poll_at.saturating_duration_since(now));
        }
        if let Some(boundary) =
            file_watcher::WatchMode::boundary_after(self.last_activity_at.elapsed())
        {
            candidates.push(boundary);
        }
        candidates.into_iter().min()
    }

    pub fn refresh_published_assets(&mut self) {
        if self.refreshing_published {
            return;
        }
        self.refreshing_published = true;
        let (tx, rx) = channel();
        thread::spawn(move || {
            let res = crate::polyhaven::fetch_published_assets().map_err(|e| e.to_string());
            let _ = tx.send(res);
        });
        self.published_rx = Some(rx);
    }

    pub fn start_auth_login(&mut self) {
        if self.auth_rx.is_some() {
            return;
        }
        self.auth_login = None;
        let (tx, rx) = channel();
        thread::spawn(move || {
            let res = crate::auth::login_with_pkce(|login| {
                let _ = tx.send(AuthMsg::Started(login.clone()));
                if let Err(err) = open::that(&login.auth_url) {
                    log::warn!("Opening browser for Auth0 login failed: {err}");
                }
            });
            match res {
                Ok(tokens) => {
                    let _ = tx.send(AuthMsg::Success(tokens));
                }
                Err(err) => {
                    let _ = tx.send(AuthMsg::Error(format!("Login failed: {err}")));
                }
            }
        });
        self.auth_rx = Some(rx);
    }

    pub fn visible_validation_scope_snapshot(&self) -> VisibleValidationScope {
        let keys = self.visible_asset_keys();
        VisibleValidationScope {
            keys,
            selected_types: self.selected_types.clone(),
            selected_status_groups: self.selected_status_groups.clone(),
            author_filters: self.author_filters.clone(),
            search_query: self.search_query.clone(),
        }
    }

    fn visible_asset_keys(&self) -> Vec<RowKey> {
        let mut keys = Vec::new();
        for &asset_type in &self.selected_types {
            if let Some(AssetListState::Loaded(list)) = self.assets_by_type.get(&asset_type) {
                keys.extend(
                    list.assets
                        .iter()
                        .filter(|asset| {
                            table::asset_matches_filters(
                                asset,
                                &self.author_filters,
                                &self.selected_status_groups,
                            ) && slug_matches_search(&asset.slug, &self.search_query)
                        })
                        .map(|asset| RowKey {
                            asset_type,
                            slug: asset.slug.clone(),
                        }),
                );
            }
            if let Some(orphans) = self.orphans_by_type.get(&asset_type) {
                keys.extend(
                    orphans
                        .iter()
                        .filter(|orphan| {
                            table::orphan_matches_filters(
                                orphan,
                                &self.author_filters,
                                &self.selected_status_groups,
                                &self.search_query,
                            )
                        })
                        .map(|orphan| RowKey {
                            asset_type,
                            slug: orphan.slug.clone(),
                        }),
                );
            }
        }
        keys
    }

    pub fn start_validation_for_visible_assets(&mut self) {
        let scope = self.visible_validation_scope_snapshot();
        self.visible_validation_scope = scope.clone();
        self.start_validation_for_keys(scope.keys);
    }

    pub fn start_validation_if_visible_scope_changed(&mut self) {
        let scope = self.visible_validation_scope_snapshot();
        if scope == self.visible_validation_scope {
            return;
        }
        self.visible_validation_scope = scope.clone();
        self.rebuild_prod_folder_cache();
        self.rebuild_local_folder_cache();
        self.watch_dirty = true;
        self.start_validation_for_keys(scope.keys.clone());
        self.start_thumbnail_refresh_for_keys(scope.keys.clone());
        self.prune_thumbnail_revisions_to_visible_scope();
        for key in &scope.keys {
            for action in TransferAction::all() {
                self.start_transfer_estimate(key, action, false);
            }
        }
    }

    pub fn start_validation_for_keys(&mut self, keys: Vec<RowKey>) {
        let requests = self.validation_requests_for_keys(&keys);
        if requests.is_empty() {
            return;
        }
        let (tx, rx) = channel();
        crate::validation::spawn(requests, tx);
        self.validation_job = Some(ValidationJob { rx });
    }

    pub fn dismiss_warning(&mut self, dismiss_key: String) {
        self.dismissed_warning_keys.insert(dismiss_key);
        if let Err(err) =
            crate::validation::save_dismissed_warning_keys(&self.dismissed_warning_keys)
        {
            self.error_banner = Some(format!("Failed to save dismissed warnings: {err}"));
        }
    }

    fn validation_requests_for_keys(&self, keys: &[RowKey]) -> Vec<crate::validation::Request> {
        let mut assets_by_key = HashMap::new();
        let mut status_options_by_type = HashMap::new();
        let mut seen_types = HashSet::new();
        for asset_type in keys.iter().map(|key| key.asset_type) {
            if !seen_types.insert(asset_type) {
                continue;
            }
            let Some(AssetListState::Loaded(list)) = self.assets_by_type.get(&asset_type) else {
                continue;
            };
            for asset in &list.assets {
                assets_by_key.insert((asset_type, asset.slug.as_str()), asset);
            }
            status_options_by_type.insert(asset_type, list.statuses.clone());
        }

        let mut requests = Vec::new();
        for key in keys {
            if self.jobs.contains_key(key) || self.plan_jobs.contains_key(key) {
                continue; // skip while a copy or plan is in progress
            }
            let Some(asset) = assets_by_key.get(&(key.asset_type, key.slug.as_str())) else {
                continue;
            };
            let status_options = status_options_by_type
                .get(&key.asset_type)
                .cloned()
                .unwrap_or_default();
            requests.push(crate::validation::Request {
                key: key.clone(),
                status: asset.status.clone(),
                status_options,
                notion_gps: asset.properties.get("GPS").and_then(|value| value.as_str()).map(str::to_owned),
                local_root: self.local_root_for(key.asset_type).join(&key.slug),
                prod_root: self.prod_root_for(key.asset_type).join(&key.slug),
                archive_root: Some(self.archive_root_for(key.asset_type).join(&key.slug)),
            });
        }
        requests
    }

    /// Drain asset API + job channels each frame.
    pub fn pump(&mut self, ctx: &egui::Context) {
        if let Some(res) = self
            .thumbnail_cleanup_rx
            .as_ref()
            .and_then(|rx| rx.try_recv().ok())
        {
            self.thumbnail_cleanup_rx = None;
            if let Err(err) = res {
                log::warn!("Thumbnail cache cleanup failed: {err}");
            }
        }

        while let Some(msg) = self.auth_rx.as_ref().and_then(|rx| rx.try_recv().ok()) {
            match msg {
                AuthMsg::Started(login) => {
                    self.auth_login = Some(login);
                }
                AuthMsg::Success(tokens) => {
                    self.store_tokens(&tokens);
                    self.refresh_logged_in_identity();
                    if let Err(err) = crate::config::save(&self.config) {
                        self.error_banner = Some(format!("Failed to save login: {err}"));
                    }
                    self.auth_rx = None;
                    self.auth_login = None;
                    self.token_prompt_open = false;
                    // Drop any in-flight refreshes that used stale tokens. Their
                    // pending results (which would re-open the login prompt) are
                    // discarded by clearing the channels before notion_rx is drained
                    // later in this same pump() call.
                    self.notion_rx.clear();
                    self.refreshing.clear();
                    self.refresh_all_asset_types();
                    break;
                }
                AuthMsg::Error(message) => {
                    self.auth_rx = None;
                    self.error_banner = Some(message);
                    break;
                }
            }
        }

        if Instant::now() >= self.next_update_check_at {
            self.start_update_check();
        }

        if let Some((user_initiated, res)) = self
            .update_check
            .as_ref()
            .and_then(|job| job.rx.try_recv().ok().map(|res| (job.user_initiated, res)))
        {
            self.update_check = None;
            match res {
                Ok(found) => {
                    // Updates install themselves; the only question is whether
                    // this is one we are already holding.
                    let outcome = update_check_outcome(found.as_ref(), self.staged_update.as_ref());
                    match outcome {
                        UpdateCheckOutcome::Install => {
                            if let Some(info) = found {
                                self.start_update_install(info, user_initiated);
                            }
                        }
                        UpdateCheckOutcome::AlreadyStaged => {
                            if user_initiated {
                                self.set_version_notice("Update ready - restart to apply it");
                            }
                        }
                        UpdateCheckOutcome::UpToDate => {
                            if user_initiated {
                                self.set_version_notice("You already have the latest version");
                            }
                        }
                    }
                }
                Err(msg) => {
                    log::warn!("Update check failed: {msg}");
                    if user_initiated {
                        self.set_version_notice("Could not check for updates");
                    }
                }
            }
        }

        let installed = self.update_install.as_ref().and_then(|job| {
            job.rx.try_recv().ok().map(|res| {
                let staged = StagedUpdate {
                    version: job.version.clone(),
                    minor_or_major: job.minor_or_major,
                };
                (staged, job.user_initiated, res)
            })
        });
        if let Some((staged, user_initiated, res)) = installed {
            self.update_install = None;
            match res {
                Ok(()) => {
                    if user_initiated {
                        self.set_version_notice(format!(
                            "Updated to v{} - restart to apply",
                            staged.version
                        ));
                    }
                    self.stage_installed_update(staged);
                }
                Err(msg) => {
                    // Nobody asked for this, so a failed background install is
                    // a log line rather than a banner across the window.
                    log::warn!("Installing PHASE v{} failed: {msg}", staged.version);
                    if user_initiated {
                        self.set_version_notice("Update failed - see phase.log");
                    }
                }
            }
        }

        if let Some(res) = self
            .changelog_rx
            .as_ref()
            .and_then(|job| job.rx.try_recv().ok())
        {
            self.changelog_rx = None;
            match res {
                Ok(releases) => {
                    self.apply_changelog(releases);
                    // Recorded only now, so an offline start tries again later
                    // rather than swallowing the notes.
                    if let Err(err) = crate::config::save(&self.config) {
                        log::warn!("Failed to record the version last run: {err}");
                    }
                }
                Err(msg) => log::warn!("Could not fetch release notes: {msg}"),
            }
        }

        let estimate_keys: Vec<_> = self.transfer_estimate_jobs.keys().cloned().collect();
        for key in estimate_keys {
            let result = self
                .transfer_estimate_jobs
                .get(&key)
                .and_then(|job| job.rx.try_recv().ok());
            if let Some(result) = result {
                self.transfer_estimate_jobs.remove(&key);
                if let Ok(preview) = result {
                    self.transfer_estimates.insert(key, preview);
                }
            }
        }

        if let Some(dialog) = self.transfer_file_list_dialog.as_mut() {
            if let Some(result) = dialog.rx.as_ref().and_then(|rx| rx.try_recv().ok()) {
                dialog.rx = None;
                dialog.loading = false;
                match result {
                    Ok(plan) => {
                        dialog.plan = Some(plan);
                        dialog.error = None;
                    }
                    Err(err) => {
                        dialog.plan = None;
                        dialog.error = Some(err);
                    }
                }
            }
        }

        let cursor_guard = self
            .cursor_moved_in_table_at
            .map(|t| t.elapsed().as_secs_f32() < 2.0)
            .unwrap_or(false);

        let types: Vec<_> = self.notion_rx.keys().copied().collect();
        for t in types {
            let res_opt = self.notion_rx.get(&t).and_then(|rx| rx.try_recv().ok());
            if let Some(res) = res_opt {
                self.notion_rx.remove(&t);
                self.refreshing.remove(&t);
                match res {
                    Ok((list, tokens)) => {
                        if let Some(tokens) = tokens {
                            self.store_tokens(&tokens);
                            self.refresh_logged_in_identity();
                            if let Err(err) = crate::config::save(&self.config) {
                                self.error_banner =
                                    Some(format!("Failed to save refreshed login: {err}"));
                            }
                        }
                        self.sort.cards_stale = true;
                        if cursor_guard {
                            // Buffer — apply once the cursor has been idle for 2s.
                            self.pending_notion.insert(t, list);
                        } else {
                            let _ = crate::cache::save(t.cache_name(), &list);
                            self.assets_by_type.insert(t, AssetListState::Loaded(list));
                            self.rebuild_prod_folder_cache();
                            self.rebuild_local_folder_cache();
                            self.rescan_renames();
                            self.start_validation_for_visible_assets();
                        }
                    }
                    Err(msg) => {
                        if crate::auth::is_auth_required_error(&msg) {
                            self.require_login(&format!("fetching {}", t.label()), &msg);
                        } else {
                            log::warn!("Fetching {} failed: {msg}", t.label());
                        }
                        self.assets_by_type.insert(t, AssetListState::Error(msg));
                    }
                }
            }
        }

        // Flush buffered updates once the cursor has been still for 2s.
        if !cursor_guard && !self.pending_notion.is_empty() {
            let pending: Vec<_> = self.pending_notion.drain().collect();
            for (t, list) in pending {
                let _ = crate::cache::save(t.cache_name(), &list);
                self.assets_by_type.insert(t, AssetListState::Loaded(list));
            }
            self.rebuild_prod_folder_cache();
            self.rebuild_local_folder_cache();
            self.rescan_renames();
            self.start_validation_for_visible_assets();

            if let Some(res) = self.published_rx.as_ref().and_then(|rx| rx.try_recv().ok()) {
                self.published_rx = None;
                self.refreshing_published = false;
                match res {
                    Ok(assets) => {
                        let _ = crate::cache::save(crate::polyhaven::cache_name(), &assets);
                        self.published_assets = assets;
                    }
                    Err(msg) => {
                        self.error_banner = Some(format!("Published asset refresh failed: {msg}"));
                    }
                }
            }
        }

        let status_keys: Vec<RowKey> = self.status_updates.keys().cloned().collect();
        for key in status_keys {
            let res_opt = self
                .status_updates
                .get(&key)
                .and_then(|job| job.rx.try_recv().ok());
            if let Some(res) = res_opt {
                let Some(job) = self.status_updates.remove(&key) else {
                    continue;
                };
                match res {
                    Ok(tokens) => {
                        if let Some(tokens) = tokens {
                            self.store_tokens(&tokens);
                            self.refresh_logged_in_identity();
                            if let Err(err) = crate::config::save(&self.config) {
                                self.error_banner =
                                    Some(format!("Failed to save refreshed login: {err}"));
                            }
                        }
                        if let Some(AssetListState::Loaded(list)) =
                            self.assets_by_type.get(&key.asset_type)
                        {
                            let _ = crate::cache::save(key.asset_type.cache_name(), list);
                        }
                    }
                    Err(msg) => {
                        if crate::auth::is_auth_required_error(&msg) {
                            self.require_login(&format!("status update for {}", key.slug), &msg);
                        }
                        jobs::set_asset_status(self, &key, job.previous);
                        self.start_validation_for_keys(vec![key.clone()]);
                        self.error_banner =
                            Some(format!("Status update failed for {}: {msg}", key.slug));
                    }
                }
            }
        }

        let title_rename_keys: Vec<RowKey> = self.title_renames.keys().cloned().collect();
        for key in title_rename_keys {
            let res_opt = self
                .title_renames
                .get(&key)
                .and_then(|job| job.rx.try_recv().ok());
            if let Some(res) = res_opt {
                let Some(job) = self.title_renames.remove(&key) else {
                    continue;
                };
                match res {
                    Ok(tokens) => {
                        if let Some(tokens) = tokens {
                            self.store_tokens(&tokens);
                            self.refresh_logged_in_identity();
                            if let Err(err) = crate::config::save(&self.config) {
                                self.error_banner =
                                    Some(format!("Failed to save refreshed login: {err}"));
                            }
                        }
                        self.sort.cards_stale = true;
                        // Update the slug in the asset list to match the renamed title.
                        if let Some(AssetListState::Loaded(list)) =
                            self.assets_by_type.get_mut(&key.asset_type)
                        {
                            if let Some(asset) = list.assets.iter_mut().find(|a| a.slug == key.slug)
                            {
                                asset.slug = job.new_title.clone();
                            }
                            let _ = crate::cache::save(key.asset_type.cache_name(), list);
                        }
                        // Re-validate with the new slug key.
                        let new_key = RowKey {
                            asset_type: key.asset_type,
                            slug: job.new_title,
                        };
                        self.start_validation_for_keys(vec![new_key]);
                    }
                    Err(msg) => {
                        if crate::auth::is_auth_required_error(&msg) {
                            self.require_login(&format!("title rename for {}", key.slug), &msg);
                        }
                        self.error_banner =
                            Some(format!("Title rename failed for {}: {msg}", key.slug));
                    }
                }
            }
        }

        let gps_update_keys: Vec<RowKey> = self.gps_updates.keys().cloned().collect();
        for key in gps_update_keys {
            let res = self.gps_updates.get(&key).and_then(|job| job.rx.try_recv().ok());
            let Some(res) = res else { continue };
            let Some(job) = self.gps_updates.remove(&key) else { continue };
            match res {
                Ok(tokens) => {
                    if let Some(tokens) = tokens {
                        self.store_tokens(&tokens);
                        self.refresh_logged_in_identity();
                        if let Err(err) = crate::config::save(&self.config) {
                            self.error_banner = Some(format!("Failed to save refreshed login: {err}"));
                        }
                    }
                    if let Some(AssetListState::Loaded(list)) = self.assets_by_type.get_mut(&key.asset_type) {
                        if let Some(asset) = list.assets.iter_mut().find(|asset| asset.slug == key.slug) {
                            asset.properties.insert("GPS".into(), serde_json::Value::String(job.coordinates));
                        }
                        let _ = crate::cache::save(key.asset_type.cache_name(), list);
                    }
                    self.sort.cards_stale = true;
                    self.queue_revalidation(vec![key]);
                }
                Err(msg) => {
                    if crate::auth::is_auth_required_error(&msg) {
                        self.require_login(&format!("GPS update for {}", key.slug), &msg);
                    }
                    self.error_banner = Some(format!("GPS update failed for {}: {msg}", key.slug));
                }
            }
        }

        let mut validation_finished = false;
        while let Some(msg) = self
            .validation_job
            .as_ref()
            .and_then(|job| job.rx.try_recv().ok())
        {
            match msg {
                crate::validation::Msg::RowValidated {
                    key,
                    findings,
                    resolution,
                } => {
                    match resolution {
                        Some((width, _)) => {
                            self.asset_resolutions.insert(key.clone(), width);
                        }
                        None => {
                            self.asset_resolutions.remove(&key);
                        }
                    }
                    self.validation_results.insert(key, findings);
                    // The error set may have changed; re-evaluate prod watches.
                    self.watch_dirty = true;
                }
                crate::validation::Msg::Finished => {
                    validation_finished = true;
                }
            }
        }
        if validation_finished {
            self.validation_job = None;
            // Start any re-validations that were coalesced while a job was running.
            if !self.pending_validation_keys.is_empty() {
                let keys: Vec<RowKey> = self.pending_validation_keys.drain().collect();
                self.start_validation_for_keys(keys);
            }
        }

        // Receive background prod/archive-folder cache rebuild + orphan scan.
        if let Some((prod, archive, orphans)) = self
            .prod_cache_rx
            .as_ref()
            .and_then(|rx| rx.try_recv().ok())
        {
            self.prod_folder_cache = prod;
            self.archive_folder_cache = archive;
            self.orphans_by_type = orphans;
            self.prod_cache_rx = None;
            self.watch_dirty = true;
        }

        let thumbnail_keys: Vec<RowKey> = self.thumbnail_jobs.keys().cloned().collect();
        for key in thumbnail_keys {
            let Some(job_revision) = self.thumbnail_jobs.get(&key).map(|job| job.revision) else {
                continue;
            };
            let revision_state = self.thumbnail_revisions.get(&key).cloned();
            let current_revision = revision_state
                .as_ref()
                .map(|revision| revision.load(Ordering::Acquire))
                .unwrap_or(job_revision);
            let result_opt = self
                .thumbnail_jobs
                .get(&key)
                .and_then(|job| job.rx.try_recv().ok());
            if let Some(result) = result_opt {
                self.thumbnail_jobs.remove(&key);
                match result {
                    Ok(result) => {
                        if result.revision != current_revision {
                            self.spawn_thumbnail_job_for_key(&key);
                            continue;
                        }
                        match thumbnails::load_thumbnail_texture(
                            ctx,
                            &result.cache_path,
                            &Self::thumbnail_texture_name(&key),
                        ) {
                            Ok(texture) => {
                                self.thumbnail_previews.insert(
                                    key,
                                    ThumbnailPreview {
                                        #[cfg(test)]
                                        signature: result.signature,
                                        texture,
                                    },
                                );
                            }
                            Err(err) => {
                                log::warn!(
                                    "Failed to load thumbnail texture for {}/{}: {err}",
                                    key.asset_type.folder(),
                                    key.slug
                                );
                            }
                        }
                    }
                    Err(err) => {
                        if err.contains("Missing thumbnail source") {
                            self.thumbnail_previews.remove(&key);
                            self.thumbnail_revisions.remove(&key);
                        } else if current_revision != job_revision {
                            self.spawn_thumbnail_job_for_key(&key);
                        } else {
                            log::warn!(
                                "Thumbnail generation failed for {}/{}: {err}",
                                key.asset_type.folder(),
                                key.slug
                            );
                        }
                    }
                }
            }
        }

        // Drain completed plan jobs and either open the conflict dialog or start copying.
        let plan_keys: Vec<RowKey> = self.plan_jobs.keys().cloned().collect();
        for k in plan_keys {
            let result_opt = self
                .plan_jobs
                .get(&k)
                .and_then(|job| job.rx.try_recv().ok());
            if let Some(result) = result_opt {
                let kind = self.plan_jobs.remove(&k).unwrap().kind;
                match result {
                    Err(e) => {
                        self.error_banner = Some(match e.strip_prefix(rename::REFUSED) {
                            Some(refusal) => refusal.to_string(),
                            None => format!("Plan failed for {}: {e}", k.slug),
                        });
                    }
                    Ok(mut plan) => {
                        if kind.touches_archive() {
                            // Archive/Unarchive: the source (Prod / archive) is
                            // authoritative — auto-resolve conflicts to overwrite
                            // and never show the conflict dialog.
                            for f in plan.files.iter_mut() {
                                if matches!(f.action, Action::Conflict { .. }) {
                                    f.action = Action::Overwrite;
                                    plan.total_bytes_to_copy += f.size;
                                }
                            }
                            jobs::spawn_copy_job(self, k, kind, plan);
                        } else if !plan.conflicts().is_empty() {
                            self.pending_conflict = Some(PendingConflict { key: k, kind, plan });
                        } else {
                            jobs::spawn_copy_job(self, k, kind, plan);
                        }
                    }
                }
            }
        }

        let keys: Vec<RowKey> = self.jobs.keys().cloned().collect();
        for k in keys {
            let mut done = false;
            let mut finished_successfully = false;
            let mut err_msg: Option<String> = None;
            if let Some(job) = self.jobs.get(&k) {
                while let Ok(msg) = job.rx.try_recv() {
                    match msg {
                        JobMsg::FileDone { .. } => {}
                        JobMsg::FileFailed { rel_path, error } => {
                            err_msg = Some(format!("{}: {rel_path} ({error})", k.slug));
                            done = true;
                        }
                        JobMsg::Finished => {
                            done = true;
                            finished_successfully = true;
                        }
                        JobMsg::Cancelled => {
                            done = true;
                        }
                    }
                }
            }
            if let Some(m) = err_msg {
                self.error_banner = Some(m);
            }
            if done {
                let finished_key = k.clone();
                if let Some(job) = self.jobs.remove(&k) {
                    if finished_successfully {
                        match job.kind {
                            TransferKind::Pull => {
                                self.update_prod_folder_cache_for(&k);
                                self.update_local_folder_cache_for(&k);
                            }
                            TransferKind::Push => {
                                self.update_prod_folder_cache_for(&k);
                                self.start_push_verification(k.clone(), job.plan.clone());
                            }
                            TransferKind::Unarchive => {
                                self.update_prod_folder_cache_for(&k);
                                self.update_archive_folder_cache_for(&k);
                            }
                            TransferKind::Archive => {
                                // Archive copy verified inline — now delete Prod.
                                self.update_archive_folder_cache_for(&k);
                                self.start_archive_delete(k.clone(), job.started_at, &job.plan);
                            }
                        }
                        // Archive toasts after its delete step completes.
                        if !matches!(job.kind, TransferKind::Archive) {
                            self.row_toasts.insert(
                                k.clone(),
                                RowToast {
                                    text: format!(
                                        "{} in {}",
                                        job.kind.done_label(),
                                        fmt_duration(job.started_at.elapsed())
                                    ),
                                    created_at: Instant::now(),
                                },
                            );
                        }
                    } else if job.kind.touches_archive() {
                        // Cancelled/failed archive or unarchive: a partial
                        // archive/Prod folder may exist — refresh both caches.
                        self.update_prod_folder_cache_for(&k);
                        self.update_archive_folder_cache_for(&k);
                    }
                }
                // Re-run validation now that the copy is no longer in progress.
                self.start_validation_for_keys(vec![finished_key.clone()]);
                // Clear and restart estimates for this key (file state has changed).
                self.clear_transfer_estimates_for_key(&finished_key);
                for action in TransferAction::all() {
                    self.start_transfer_estimate(&finished_key, action, true);
                }
            }
        }
        let verification_keys: Vec<RowKey> = self.verifications.keys().cloned().collect();
        for k in verification_keys {
            let mut done = false;
            let mut failure: Option<PendingVerificationFailure> = None;
            if let Some(job) = self.verifications.get(&k) {
                while let Ok(msg) = job.rx.try_recv() {
                    match msg {
                        VerifyMsg::FileDone { .. } => {}
                        VerifyMsg::Finished => {
                            done = true;
                        }
                        VerifyMsg::FileFailed { rel_path, error } => {
                            failure = Some(PendingVerificationFailure {
                                key: k.clone(),
                                rel_path,
                                error,
                            });
                            done = true;
                        }
                    }
                }
            }
            if done {
                self.verifications.remove(&k);
            }
            if failure.is_some() {
                self.pending_verification_failure = failure;
            }
        }
        self.pump_archive_deletes();
        self.row_toasts
            .retain(|_, toast| toast.created_at.elapsed() < Duration::from_secs(5));

        self.pump_logged_in_identity();
        self.pump_renames();
        self.pump_periodic_notion_refresh();
        self.pump_file_watcher();
        self.pump_card_detection();
        self.pump_ingest(ctx);
        self.pump_sort(ctx);
    }

    pub fn local_root_for(&self, t: AssetType) -> PathBuf {
        self.config.local_root.join(t.folder())
    }
    pub fn prod_root_for(&self, t: AssetType) -> PathBuf {
        self.config.prod_root.join(t.folder())
    }
    /// Root for an asset type's archived files, e.g. `A:\Textures`.
    pub fn archive_root_for(&self, t: AssetType) -> PathBuf {
        self.config.archive_root.join(t.folder())
    }

    /// Re-check whether the archive folder exists for a single asset.
    pub fn update_archive_folder_cache_for(&mut self, key: &RowKey) {
        let exists = self.archive_root_for(key.asset_type).join(&key.slug).is_dir();
        self.archive_folder_cache.insert(key.clone(), exists);
    }

    /// True when the asset's loaded status is in the Complete group ("Done").
    pub fn asset_is_complete(&self, key: &RowKey) -> bool {
        if matches!(
            self.assets_by_type.get(&key.asset_type),
            Some(AssetListState::Loaded(list))
                if list.assets.iter().any(|a| a.slug == key.slug
                    && a.status
                        .as_ref()
                        .map(|s| s.group == crate::notion::StatusGroup::Complete)
                        .unwrap_or(false))
        ) {
            return true;
        }
        // An archive-only orphan (Done by location) counts as complete so its
        // thumbnail can be sourced from the Archive drive.
        self.orphans_by_type
            .get(&key.asset_type)
            .is_some_and(|orphans| {
                orphans.iter().any(|orphan| {
                    orphan.slug == key.slug
                        && orphan.group() == crate::notion::StatusGroup::Complete
                })
            })
    }

    /// Request archiving an asset: opens the confirmation prompt. The actual
    /// copy/verify/delete only starts once the user confirms.
    pub fn request_archive(&mut self, key: &RowKey) {
        if self.plan_jobs.contains_key(key)
            || self.jobs.contains_key(key)
            || self.archive_deletes.contains_key(key)
        {
            return;
        }
        self.pending_archive = Some(key.clone());
    }

    pub fn open_settings(&mut self) {
        self.settings_local_root_input = self.config.local_root.display().to_string();
        self.settings_affinity_path_input = self.config.affinity_path.display().to_string();
        self.settings_open_notion_links_in_desktop_app =
            self.config.open_notion_links_in_desktop_app;
        self.settings_open = true;
    }

    /// Refresh who we show as signed in.
    ///
    /// The access token's own claims often lack a name (it is minted for the
    /// PHASE API audience), leaving only the raw `auth0|…` user id — so show
    /// that immediately, then ask Auth0's `/userinfo` for the real name on a
    /// background thread. That request used to run on the UI thread, which
    /// stalled the frame every time credentials were refreshed.
    pub fn refresh_logged_in_identity(&mut self) {
        if crate::playground::dir().is_some() {
            self.logged_in_identity = Some(LoggedInIdentity {
                name: "Playground".into(),
                user_id: "playground".into(),
                role: "Admin".into(),
            });
            self.identity_rx = None;
            return;
        }
        if !self.config.has_access_token() {
            self.logged_in_identity = None;
            self.identity_rx = None;
            return;
        }

        let access_token = self.config.auth_access_token.clone();
        self.logged_in_identity = crate::auth::logged_in_identity(&access_token);

        let (tx, rx) = channel();
        thread::spawn(move || {
            let _ = tx.send(crate::auth::fetch_logged_in_identity(&access_token));
        });
        self.identity_rx = Some(rx);
    }

    fn pump_logged_in_identity(&mut self) {
        let Some(result) = self.identity_rx.as_ref().and_then(|rx| rx.try_recv().ok()) else {
            return;
        };
        self.identity_rx = None;
        match result {
            Ok(identity) => self.logged_in_identity = Some(identity),
            // Keep the claims-derived identity we already showed.
            Err(err) => log::debug!("Could not fetch the display name from Auth0: {err}"),
        }
    }

    /// Persist refreshed credentials and share them with background workers.
    fn store_tokens(&mut self, tokens: &AuthTokens) {
        crate::auth::apply_tokens(&mut self.config, tokens);
        self.auth_tokens.set(tokens);
    }

    /// Open the login prompt, recording why. Without this the prompt appeared
    /// with no trace of what actually failed, which made re-auth loops
    /// impossible to diagnose.
    fn require_login(&mut self, context: &str, message: &str) {
        if !self.token_prompt_open {
            log::warn!("Login required ({context}): {message}");
        }
        self.token_prompt_open = true;
    }

    pub fn is_admin(&self) -> bool {
        self.logged_in_identity
            .as_ref()
            .map(|identity| {
                identity
                    .role
                    .split([',', ';', '|'])
                    .any(|role| role.trim().eq_ignore_ascii_case("admin"))
            })
            .unwrap_or(false)
    }

    fn start_push_verification(&mut self, key: RowKey, plan: crate::copy::plan::Plan) {
        let (tx, rx) = std::sync::mpsc::channel();
        let progress = Arc::new(JobProgress::default());
        crate::copy::job::spawn_verification(plan.files, progress.clone(), tx);
        self.verifications.insert(
            key,
            VerificationJob {
                kind: TransferKind::Push,
                progress,
                rx,
            },
        );
    }

    /// After an Archive copy fully succeeds (verified inline), delete the asset's
    /// Prod folder on a background thread, guarded by `delete_prod_after_archive`.
    fn start_archive_delete(&mut self, key: RowKey, started_at: Instant, plan: &Plan) {
        let src_root = self.prod_root_for(key.asset_type).join(&key.slug);
        // Every file accounted for in the archive: copied+verified this run, or
        // already present and unchanged (skipped during copy). The delete thread
        // refuses to delete Prod if it has gained any *other* (un-archived) file.
        let verified: std::collections::HashSet<PathBuf> =
            plan.files.iter().map(|f| f.rel_path.clone()).collect();
        let (tx, rx) = channel();
        thread::spawn(move || {
            let _ = tx.send(delete_prod_after_archive(&src_root, &verified));
        });
        self.archive_deletes
            .insert(key, ArchiveDelete { started_at, rx });
    }

    /// Drain completed post-archive Prod deletions.
    fn pump_archive_deletes(&mut self) {
        let keys: Vec<RowKey> = self.archive_deletes.keys().cloned().collect();
        for k in keys {
            let Some(result) = self
                .archive_deletes
                .get(&k)
                .and_then(|d| d.rx.try_recv().ok())
            else {
                continue;
            };
            let started_at = self.archive_deletes.remove(&k).map(|d| d.started_at);
            self.update_prod_folder_cache_for(&k);
            self.update_archive_folder_cache_for(&k);
            match result {
                Ok(()) => {
                    self.row_toasts.insert(
                        k.clone(),
                        RowToast {
                            text: format!(
                                "Archived in {}",
                                fmt_duration(started_at.map(|s| s.elapsed()).unwrap_or_default())
                            ),
                            created_at: Instant::now(),
                        },
                    );
                }
                Err(e) => {
                    self.error_banner = Some(format!(
                        "Archived {} but could not delete all Prod files: {e}",
                        k.slug
                    ));
                }
            }
            self.start_validation_for_keys(vec![k.clone()]);
            self.start_thumbnail_refresh_for_keys(vec![k]);
        }
    }
}

fn fmt_duration(duration: Duration) -> String {
    let secs = duration.as_secs().max(1);
    if secs < 60 {
        format!("{secs}s")
    } else {
        format!("{}m {}s", secs / 60, secs % 60)
    }
}

/// Delete an asset's Prod slug folder after its archive copy has been verified.
///
/// As a final safety gate against concurrent modification, this re-walks Prod
/// and refuses to delete if it contains any file that was neither archived (and
/// thus present in `verified`) nor an intentionally-discarded `work/*.tif`. Such
/// a file would have appeared after the archive plan was built and is therefore
/// not in the verified archive — deleting it would be silent data loss.
fn delete_prod_after_archive(
    src_root: &std::path::Path,
    verified: &std::collections::HashSet<PathBuf>,
) -> Result<(), String> {
    for entry in walkdir::WalkDir::new(src_root).follow_links(false) {
        let entry = entry.map_err(|e| e.to_string())?;
        if !entry.file_type().is_file() {
            continue;
        }
        let file_name = entry.file_name().to_string_lossy().to_string();
        if file_name.ends_with(".partial") {
            continue;
        }
        let abs = entry.path();
        let Ok(rel) = abs.strip_prefix(src_root) else {
            continue;
        };
        // Skipped during archiving (discarded) — safe to delete.
        if crate::copy::plan::is_work_tif(rel, &file_name) {
            continue;
        }
        // Archived and verified — safe to delete.
        if verified.contains(rel) {
            continue;
        }
        return Err(format!(
            "Prod gained an un-archived file since archiving started ({}); Prod was NOT deleted",
            rel.display()
        ));
    }
    match std::fs::remove_dir_all(src_root) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.to_string()),
    }
}

fn format_active_file_action(
    key: &RowKey,
    kind: TransferKind,
    current_file: Option<&str>,
) -> String {
    let target = match current_file {
        Some(file) if !file.is_empty() => abbreviate_status_path(file),
        _ => format!("{}/{}", key.asset_type.folder(), key.slug),
    };
    match kind {
        TransferKind::Push => format!("Uploading {target} to Prod"),
        TransferKind::Pull => format!("Downloading {target} from Prod"),
        TransferKind::Archive => format!("Archiving {target}"),
        TransferKind::Unarchive => format!("Unarchiving {target}"),
    }
}

fn abbreviate_status_path(path: &str) -> String {
    let parts = path
        .split(['/', '\\'])
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>();
    if parts.len() <= 3 {
        return parts.join("\\");
    }
    format!("...{}", parts[parts.len() - 3..].join("\\"))
}

fn active_file_action_status(state: &AppState) -> Option<String> {
    if let Some(status) = state
        .jobs
        .iter()
        .min_by(|(a, _), (b, _)| {
            a.asset_type
                .order()
                .cmp(&b.asset_type.order())
                .then_with(|| a.slug.cmp(&b.slug))
        })
        .map(|(key, job)| {
            let current_file = job
                .progress
                .current_file
                .lock()
                .ok()
                .and_then(|file| file.clone());
            format_active_file_action(key, job.kind, current_file.as_deref())
        })
    {
        return Some(status);
    }

    state
        .verifications
        .iter()
        .min_by(|(a, _), (b, _)| {
            a.asset_type
                .order()
                .cmp(&b.asset_type.order())
                .then_with(|| a.slug.cmp(&b.slug))
        })
        .map(|(key, job)| {
            let current_file = job
                .progress
                .current_file
                .lock()
                .ok()
                .and_then(|file| file.clone());
            let target = match current_file.as_deref() {
                Some(file) if !file.is_empty() => abbreviate_status_path(file),
                _ => format!("{}/{}", key.asset_type.folder(), key.slug),
            };
            format!("Verifying {target}")
        })
        .or_else(|| {
            state
                .archive_deletes
                .keys()
                .min_by(|a, b| {
                    a.asset_type
                        .order()
                        .cmp(&b.asset_type.order())
                        .then_with(|| a.slug.cmp(&b.slug))
                })
                .map(|key| {
                    format!("Removing Prod files {}/{}", key.asset_type.folder(), key.slug)
                })
        })
}

fn logged_in_status_text(state: &AppState) -> Option<String> {
    state
        .logged_in_identity
        .as_ref()
        .map(|identity| format!("Logged in as {} [{}]", identity.name, identity.role))
        .or_else(|| {
            state
                .config
                .has_access_token()
                .then(|| "Logged in as Unknown [Unknown]".to_string())
        })
}

fn draw_status_bar(state: &mut AppState, ctx: &egui::Context) {
    egui::TopBottomPanel::bottom("status_bar").show(ctx, |ui| {
        egui::Frame::none()
            .inner_margin(egui::Margin::symmetric(
                layout::STATUS_BAR_MARGIN_X,
                layout::STATUS_BAR_MARGIN_Y,
            ))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    draw_status_bar_primary(state, ui);
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        draw_version_status(state, ui);
                        if let Some(dir) = crate::playground::dir() {
                            draw_playground_chip(ui, dir);
                        }
                    });
                });
            });
    });
}

/// Impossible to miss, so nobody takes the playground for the real thing.
fn draw_playground_chip(ui: &mut egui::Ui, dir: &std::path::Path) {
    let font = egui::FontId::proportional(layout::INGEST_BUTTON_TEXT_SIZE);
    let label = "PLAYGROUND";
    let width = ui.fonts(|f| f.layout_no_wrap(label.into(), font.clone(), egui::Color32::WHITE).rect.width());
    let (rect, response) = ui.allocate_exact_size(
        egui::vec2(width + layout::INGEST_BUTTON_PADDING_X * 2.0, layout::STATUS_PILL_HEIGHT),
        egui::Sense::hover(),
    );
    ui.painter().rect_filled(rect, rect.height() / 2.0, colors::PLAYGROUND);
    ui.painter()
        .text(rect.center(), egui::Align2::CENTER_CENTER, label, font, egui::Color32::WHITE);
    response.on_hover_text(format!(
        "Everything here is in {}. Notion changes are written to its fixtures, not to Notion.",
        dir.display()
    ));
}

pub(super) fn slug_matches_search(slug: &str, query: &str) -> bool {
    if query.is_empty() {
        return true;
    }
    let slug_lower = slug.to_lowercase();
    query
        .split_whitespace()
        .all(|word| slug_lower.contains(&word.to_lowercase()))
}

/// If `path` lies under `root`, return the first path component below `root`
/// (the asset slug). Comparison is case-insensitive to tolerate Windows path
/// casing differences between the configured root and watcher event paths.
fn slug_under_root(root: &std::path::Path, path: &std::path::Path) -> Option<String> {
    let mut root_components = root.components();
    let mut path_components = path.components();
    loop {
        match root_components.next() {
            Some(root_part) => {
                let path_part = path_components.next()?;
                if !components_eq_ci(root_part, path_part) {
                    return None;
                }
            }
            None => break,
        }
    }
    let slug = path_components.next()?;
    let slug = slug.as_os_str().to_string_lossy().to_string();
    if slug.is_empty() {
        None
    } else {
        Some(slug)
    }
}

fn components_eq_ci(a: std::path::Component, b: std::path::Component) -> bool {
    a.as_os_str()
        .to_string_lossy()
        .eq_ignore_ascii_case(&b.as_os_str().to_string_lossy())
}

fn draw_status_bar_primary(state: &mut AppState, ui: &mut egui::Ui) {
    if let Some(err) = state.error_banner.clone() {
        ui.horizontal(|ui| {
            ui.colored_label(colors::ERROR_BANNER, err);
            let tex = x_icon_texture(ui.ctx());
            let resp = ui.add(
                egui::Image::new(egui::load::SizedTexture::new(
                    tex.id(),
                    egui::vec2(layout::STATUS_BAR_ICON_SIZE, layout::STATUS_BAR_ICON_SIZE),
                ))
                .tint(egui::Color32::WHITE)
                .sense(egui::Sense::click()),
            );
            if resp
                .on_hover_text("Dismiss")
                .on_hover_cursor(egui::CursorIcon::PointingHand)
                .clicked()
            {
                state.error_banner = None;
            }
        });
        return;
    }

    if let Some(status) = active_file_action_status(state) {
        ui.label(egui::RichText::new(status).color(colors::TEXT_DISABLED));
        return;
    }

    let refreshing = !state.refreshing.is_empty()
        && state
            .selected_types
            .iter()
            .any(|t| state.refreshing.contains(t));
    if refreshing {
        ui.label(egui::RichText::new("Updating Notion data...").color(colors::TEXT_DISABLED));
        return;
    }

    if let Some(status) = logged_in_status_text(state) {
        ui.label(egui::RichText::new(status).color(colors::TEXT_DISABLED));
    }
}

/// The status-bar version text. A staged update is only announced when it is a
/// minor or major release — patches install themselves and simply turn up the
/// next time PHASE is opened.
fn version_status_label(
    current: &str,
    notice: Option<&str>,
    staged: Option<&StagedUpdate>,
    installing: bool,
) -> String {
    if installing {
        "Installing update...".to_string()
    } else if let Some(notice) = notice {
        notice.to_string()
    } else if staged.is_some_and(|staged| staged.minor_or_major) {
        "A new version is available, click to restart".to_string()
    } else {
        current.to_string()
    }
}

fn draw_version_status(state: &mut AppState, ui: &mut egui::Ui) {
    state.clear_expired_version_notice(Instant::now());
    let current = format!("v{}", crate::updater::current_version());
    let label = version_status_label(
        &current,
        state.version_notice.as_ref().map(|n| n.message.as_str()),
        state.staged_update.as_ref(),
        state.update_install.is_some(),
    );
    if state.update_install.is_some() {
        ui.label(egui::RichText::new(label).color(colors::TEXT_DISABLED));
        return;
    }
    let hover = match state.staged_update.as_ref() {
        Some(staged) => format!("Restart to run PHASE v{}", staged.version),
        None => "Check for updates".to_string(),
    };
    let response = ui
        .add(
            egui::Label::new(egui::RichText::new(label).color(colors::TEXT_DISABLED))
                .sense(egui::Sense::click()),
        )
        .on_hover_text(hover)
        .on_hover_cursor(egui::CursorIcon::PointingHand);
    if response.clicked() {
        if state.staged_update.is_some() {
            state.request_restart();
        } else {
            state.start_update_check_force();
        }
    }
}

pub fn draw(state: &mut AppState, ctx: &egui::Context) {
    let gained_focus = ctx.input(|i| state.focus_refresh.update(i.focused, Instant::now()));

    // Track PHASE-window activity for the activity-aware prod watch schedule:
    // any mouse movement, keyboard/text input, or focus change counts as activity.
    let (focused_now, had_input) = ctx.input(|i| {
        let input = i.pointer.delta() != egui::Vec2::ZERO || !i.events.is_empty();
        (i.focused, input)
    });
    if had_input || focused_now != state.watcher_was_focused {
        state.last_activity_at = Instant::now();
    }
    state.watcher_was_focused = focused_now;

    // Skip the focus-triggered refresh if login is in progress — a fresh refresh
    // will be started by AuthMsg::Success once authentication completes.
    // Several of these walk prod over SMB on every alt-tab. During an ingest that is the
    // exact bandwidth the copy needs, so they wait until the main screen is showing again.
    if gained_focus
        && state.screen == Screen::Main
        && !state.token_prompt_open
        && state.auth_rx.is_none()
    {
        state.refresh_all_asset_types();
        state.rebuild_prod_folder_cache();
        state.rebuild_local_folder_cache();
        state.start_validation_for_visible_assets();
        // Pick up renders produced while we were away. Unchanged sources hit the
        // thumbnail cache, so this is cheap for rows that did not change.
        state.start_thumbnail_refresh_for_visible();
        // Restart estimates with force=true so new jobs run, but old values remain
        // visible until results arrive (avoids flickering preview text on focus gain).
        state.transfer_estimate_jobs.clear();
        state.start_transfer_estimates_for_visible(true);
    }

    egui::TopBottomPanel::top("menu").show(ctx, |ui| {
        egui::Frame::none()
            .inner_margin(egui::Margin::symmetric(
                0.0,
                layout::TOP_BAR_VERTICAL_PADDING,
            ))
            .show(ui, |ui| menu::draw(state, ui));
    });
    if state.screen == Screen::Main {
        state.start_validation_if_visible_scope_changed();
    }
    scripts::pump(state);
    dialogs::token_prompt(state, ctx);
    dialogs::settings(state, ctx);
    dialogs::draw(state, ctx);
    changelog::draw(state, ctx);
    draw_create_prod_folder_prompt(state, ctx);
    draw_delete_local_folder_prompt(state, ctx);
    draw_archive_prompt(state, ctx);
    draw_verification_failure_prompt(state, ctx);
    draw_status_bar(state, ctx);
    let central = egui::CentralPanel::default().show(ctx, |ui| match state.screen {
        Screen::Main => table::draw(state, ui),
        Screen::Ingest => ingest::draw(state, ui),
        Screen::Sort => sort::draw(state, ui),
    });

    // Track cursor movement inside the table panel for the 2s safety guard. The ingest
    // screen has no rows to guard, and must not be mistaken for the table.
    if state.screen == Screen::Main {
        let table_rect = central.response.rect;
        ctx.input(|i| {
            if let Some(pos) = i.pointer.latest_pos() {
                if table_rect.contains(pos) && i.pointer.delta() != egui::Vec2::ZERO {
                    state.cursor_moved_in_table_at = Some(Instant::now());
                }
            }
        });
    }

    // Keep repainting while a pending update is waiting to be flushed.
    if !state.pending_notion.is_empty()
        // Keep ticking while a browser login is in flight, and while the asset
        // fetch it triggers is running, so AuthMsg::Success is drained and the
        // post-login Notion refresh lands even if the window never lost and
        // regained focus (e.g. a cached Auth0 session redirects instantly).
        || state.auth_rx.is_some()
        || !state.notion_rx.is_empty()
        || !state.row_toasts.is_empty()
        || !state.jobs.is_empty()
        || !state.plan_jobs.is_empty()
        || state.prod_cache_rx.is_some()
        || state.identity_rx.is_some()
        || state.renames.is_busy()
        || !state.verifications.is_empty()
        || !state.archive_deletes.is_empty()
        || state.validation_job.is_some()
        || state.update_check.is_some()
        || state.update_install.is_some()
        || state.changelog_rx.is_some()
        || !state.transfer_estimate_jobs.is_empty()
        || !state.thumbnail_jobs.is_empty()
        || state.thumbnail_cleanup_rx.is_some()
        || !state.script_jobs.is_empty()
        || !state.script_queue.is_empty()
        || state.ingest_busy()
        || state.sort.count_rx.is_some()
    {
        ctx.request_repaint_after(std::time::Duration::from_millis(200));
    }

    // Keep the loop alive for watcher debouncing, polling, and mode transitions
    // (including while the window is unfocused).
    if let Some(delay) = state.watcher_repaint_after() {
        ctx.request_repaint_after(delay);
    }
    // ...and so the periodic Notion refresh and update check fire even while
    // unfocused, which is most of the time for a background update.
    let now = Instant::now();
    ctx.request_repaint_after(state.next_notion_refresh_at.saturating_duration_since(now));
    ctx.request_repaint_after(state.next_update_check_at.saturating_duration_since(now));
    // ...and so a card inserted while PHASE is idle is still noticed.
    ctx.request_repaint_after(state.card_scan_repaint_after());

    // Close the window so `on_exit` can save the layout and start the new
    // PHASE, which picks up the executable the update wrote.
    if state.restart_requested {
        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
    }
}

fn draw_verification_failure_prompt(state: &mut AppState, ctx: &egui::Context) {
    let Some(failure) = state.pending_verification_failure.as_ref() else {
        return;
    };
    let slug = failure.key.slug.clone();
    let rel_path = failure.rel_path.clone();
    let error = failure.error.clone();
    let key = failure.key.clone();
    let mut retry = false;
    let mut ignore = false;

    egui::Window::new(format!("Copy verification failed · {slug}"))
        .collapsible(false)
        .resizable(false)
        .default_width(layout::VERIFICATION_DIALOG_WIDTH)
        .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
        .show(ctx, |ui| {
            ui.label("The push finished, but post-copy verification found a mismatch.");
            ui.add_space(layout::DIALOG_SECTION_SPACING_SMALL);
            ui.label("Problem file:");
            ui.monospace(&rel_path);
            ui.add_space(layout::TOP_BAR_EDGE_PADDING);
            ui.label("Verification error:");
            ui.monospace(&error);
            ui.add_space(layout::DIALOG_SECTION_SPACING_MEDIUM);
            ui.horizontal(|ui| {
                if ui.button("Try again").clicked() {
                    retry = true;
                }
                if ui.button("Ignore").clicked() {
                    ignore = true;
                }
            });
        });

    if retry {
        state.pending_verification_failure = None;
        let failed_dst = state
            .prod_root_for(key.asset_type)
            .join(&key.slug)
            .join(&rel_path);
        if let Err(err) = std::fs::remove_file(&failed_dst) {
            if err.kind() != std::io::ErrorKind::NotFound {
                state.error_banner = Some(format!(
                    "Could not remove failed copy before retrying {}: {err}",
                    failed_dst.display()
                ));
                return;
            }
        }
        start_job(state, &key, TransferAction::default_push());
    } else if ignore {
        state.pending_verification_failure = None;
    }
}

fn draw_create_prod_folder_prompt(state: &mut AppState, ctx: &egui::Context) {
    let Some(key) = state.pending_prod_folder_create.clone() else {
        return;
    };
    egui::Window::new("Create Prod folder?")
        .collapsible(false)
        .resizable(false)
        .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
        .show(ctx, |ui| {
            ui.label(format!(
                "Do you want to create the folder for {}?",
                key.slug
            ));
            ui.horizontal(|ui| {
                if ui.button("Create").clicked() {
                    create_prod_folder(state, &key);
                    state.pending_prod_folder_create = None;
                }
                if ui.button("Cancel").clicked() {
                    state.pending_prod_folder_create = None;
                }
            });
        });
}

fn delete_local_folder(state: &mut AppState, key: &RowKey) {
    let local_folder = state.local_root_for(key.asset_type).join(&key.slug);
    match std::fs::remove_dir_all(&local_folder) {
        Ok(()) => {
            state.row_toasts.insert(
                key.clone(),
                RowToast {
                    text: "Deleted local files".into(),
                    created_at: Instant::now(),
                },
            );
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => {
            state.error_banner = Some(format!(
                "Could not delete local files for {}: {err}",
                key.slug
            ));
            return;
        }
    }
    state.rebuild_local_folder_cache();
    state.start_validation_for_visible_assets();
}

fn draw_archive_prompt(state: &mut AppState, ctx: &egui::Context) {
    let Some(key) = state.pending_archive.clone() else {
        return;
    };
    let mut confirm = false;
    let mut cancel = false;
    egui::Window::new("Archive asset?")
        .collapsible(false)
        .resizable(false)
        .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
        .show(ctx, |ui| {
            ui.label(format!(
                "Copy the Prod files for {} to the archive drive, then delete them from Prod?",
                key.slug
            ));
            ui.add_space(layout::DIALOG_SECTION_SPACING_SMALL);
            ui.colored_label(
                colors::MSG_WARNING,
                ".tif files in the work folder will be discarded, not archived.",
            );
            ui.add_space(layout::DIALOG_SECTION_SPACING_MEDIUM);
            ui.horizontal(|ui| {
                if ui.button("Archive").clicked() {
                    confirm = true;
                }
                if ui.button("Cancel").clicked() {
                    cancel = true;
                }
            });
        });
    if confirm {
        state.pending_archive = None;
        start_archive(state, &key);
    } else if cancel {
        state.pending_archive = None;
    }
}

fn draw_delete_local_folder_prompt(state: &mut AppState, ctx: &egui::Context) {
    let Some(key) = state.pending_local_folder_delete.clone() else {
        return;
    };
    egui::Window::new("Delete local files?")
        .collapsible(false)
        .resizable(false)
        .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
        .show(ctx, |ui| {
            ui.label(format!("Delete the local folder for {}?", key.slug));
            ui.horizontal(|ui| {
                if ui.button("Delete").clicked() {
                    delete_local_folder(state, &key);
                    state.pending_local_folder_delete = None;
                }
                if ui.button("Cancel").clicked() {
                    state.pending_local_folder_delete = None;
                }
            });
        });
}

#[cfg(test)]
mod tests;
