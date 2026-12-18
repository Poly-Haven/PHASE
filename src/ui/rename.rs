//! PHASE follows asset renames; it does not perform them (see `crate::rename`).
//!
//! This is the UI side: the cached rename log, the guards that refuse writes, the
//! "update local copy" job, and the row messages.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::AtomicBool;
use std::sync::mpsc::{channel, Receiver, Sender};
use std::thread;

use super::table::{MsgKind, RowMsg, RowMsgAction};
use super::{AppState, AssetListState, AssetType, RowKey};
use crate::auth::{AuthTokens, SharedTokens};
use crate::rename::{Conflict, Outcome, Snapshot, StaleCopy};

/// How long a transfer waits for the rename log before refusing.
const FRESH_LOG_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// Marks a plan job's error as the rename guard's refusal, to be shown as it is.
pub const REFUSED: &str = "\u{1}refused: ";

/// Reads the log afresh and decides; see `AppState::prod_write_guard`.
pub type WriteGuard = Box<dyn FnOnce() -> Result<(), String> + Send>;

type Fetch = Result<(Snapshot, Option<AuthTokens>), String>;

pub struct RenameState {
    /// The log as of the last successful fetch.
    pub snapshot: Option<Snapshot>,
    /// Why the last fetch failed. While set, the log cannot be trusted and writes are refused.
    pub error: Option<String>,
    fetch_rx: Option<Receiver<Fetch>>,
    /// Local folders under an old name.
    pub stale: Vec<StaleCopy>,
    /// Local copies renamed but still carrying old file names.
    pub conflicts: Vec<Conflict>,
    /// Updates running, by page id.
    updates: HashMap<String, Receiver<Result<Outcome, String>>>,
    /// Background threads that refresh the login send the new credentials here, for
    /// `pump_renames` to save.
    token_tx: Sender<AuthTokens>,
    token_rx: Receiver<AuthTokens>,
}

impl Default for RenameState {
    fn default() -> Self {
        let (token_tx, token_rx) = channel();
        Self {
            snapshot: None,
            error: None,
            fetch_rx: None,
            stale: Vec::new(),
            conflicts: Vec::new(),
            updates: HashMap::new(),
            token_tx,
            token_rx,
        }
    }
}

/// An access token for a background thread. When that refreshes the login, the new
/// credentials go to `sink` so the UI thread saves them.
pub fn access_token(tokens: &SharedTokens, sink: &Sender<AuthTokens>) -> Result<String, String> {
    let (token, refreshed) =
        crate::auth::ensure_access_token_shared(tokens).map_err(|err| format!("{err:#}"))?;
    if let Some(refreshed) = refreshed {
        let _ = sink.send(refreshed);
    }
    Ok(token)
}

/// The rename log read afresh, for a guard on a background thread.
pub fn fresh_log(tokens: &SharedTokens, sink: &Sender<AuthTokens>) -> Result<Snapshot, String> {
    let token = access_token(tokens, sink)?;
    crate::rename::refresh_within(&token, None, FRESH_LOG_TIMEOUT).map_err(|err| format!("{err:#}"))
}

impl AppState {
    /// A sender for background threads' refreshed credentials.
    pub fn token_sink(&self) -> Sender<AuthTokens> {
        self.renames.token_tx.clone()
    }
}

impl RenameState {
    pub fn load() -> Self {
        Self {
            conflicts: crate::rename::conflicts_path()
                .map(|path| crate::rename::load_conflicts(&path))
                .unwrap_or_default(),
            ..Self::default()
        }
    }

    pub fn is_busy(&self) -> bool {
        self.fetch_rx.is_some() || !self.updates.is_empty()
    }
}

/// Where "Rename in admin" goes.
pub fn admin_url(key: &RowKey) -> String {
    format!(
        "https://admin.polyhaven.com/slugCheck?s={}&t={}",
        urlencoding::encode(&key.slug),
        key.asset_type.api_type()
    )
}

impl AppState {
    /// Renaming happens in admin, which only lets Editors and Admins do it. When PHASE does
    /// not know the role (the token carries none), the link is shown anyway and admin
    /// refuses.
    pub fn can_rename_in_admin(&self) -> bool {
        let Some(identity) = &self.logged_in_identity else {
            return true;
        };
        if identity.role == "Unknown" {
            return true;
        }
        identity.role.split([',', ';', '|']).any(|role| {
            matches!(
                role.trim().to_ascii_lowercase().as_str(),
                "admin" | "editor"
            )
        })
    }

    /// Fetch the rename log in the background. Called with every asset list refresh.
    pub fn refresh_renames(&mut self) {
        if self.renames.fetch_rx.is_some() {
            return;
        }
        let (tx, rx) = channel();
        let tokens = self.auth_tokens.clone();
        let previous = self.renames.snapshot.clone();
        thread::spawn(move || {
            let res = (|| {
                let (token, refreshed) = crate::auth::ensure_access_token_shared(&tokens)?;
                let snapshot = crate::rename::refresh(&token, previous.as_ref())?;
                Ok((snapshot, refreshed))
            })()
            .map_err(|e: anyhow::Error| e.to_string());
            let _ = tx.send(res);
        });
        self.renames.fetch_rx = Some(rx);
    }

    /// Work out which local folders are under an old name, and which markers still apply.
    pub fn rescan_renames(&mut self) {
        let Some(snapshot) = &self.renames.snapshot else {
            return;
        };
        let mut taken: HashSet<(AssetType, String)> = HashSet::new();
        for (asset_type, state) in &self.assets_by_type {
            if let AssetListState::Loaded(list) = state {
                taken.extend(
                    list.assets
                        .iter()
                        .map(|a| (*asset_type, a.slug.to_lowercase())),
                );
            }
        }
        match crate::rename::stale_copies(&self.config.local_root, snapshot, |kind, name| {
            taken.contains(&(kind, name.to_lowercase()))
        }) {
            Ok(stale) => self.renames.stale = stale,
            Err(err) => log::warn!("Looking for renamed local folders failed: {err}"),
        }
        self.prune_rename_conflicts();
    }

    fn prune_rename_conflicts(&mut self) {
        if let Ok(path) = crate::rename::conflicts_path() {
            self.renames.conflicts = crate::rename::prune_conflicts(&path, &self.config.local_root);
        }
    }

    pub(super) fn pump_renames(&mut self) {
        let mut refreshed = None;
        while let Ok(tokens) = self.renames.token_rx.try_recv() {
            refreshed = Some(tokens);
        }
        if let Some(tokens) = refreshed {
            self.store_tokens(&tokens);
            self.refresh_logged_in_identity();
            if let Err(err) = crate::config::save(&self.config) {
                self.error_banner = Some(format!("Failed to save refreshed login: {err}"));
            }
        }
        if let Some(res) = self
            .renames
            .fetch_rx
            .as_ref()
            .and_then(|rx| rx.try_recv().ok())
        {
            self.renames.fetch_rx = None;
            match res {
                Ok((snapshot, tokens)) => {
                    if let Some(tokens) = tokens {
                        self.store_tokens(&tokens);
                        self.refresh_logged_in_identity();
                        if let Err(err) = crate::config::save(&self.config) {
                            self.error_banner =
                                Some(format!("Failed to save refreshed login: {err}"));
                        }
                    }
                    self.renames.snapshot = Some(snapshot);
                    self.renames.error = None;
                    self.rescan_renames();
                }
                Err(msg) => {
                    if crate::auth::is_auth_required_error(&msg) {
                        self.require_login("fetching the rename log", &msg);
                    }
                    log::warn!("Fetching the rename log failed: {msg}");
                    self.renames.error = Some(msg);
                }
            }
        }
        let pages: Vec<String> = self.renames.updates.keys().cloned().collect();
        for page in pages {
            let Some(res) = self
                .renames
                .updates
                .get(&page)
                .and_then(|rx| rx.try_recv().ok())
            else {
                continue;
            };
            self.renames.updates.remove(&page);
            match res {
                Ok(Outcome::Updated { renamed, copied }) => {
                    log::info!("Updated the local copy of {page}: {renamed} files renamed, {copied} fetched from Prod");
                }
                Ok(Outcome::Conflict(conflict)) => {
                    log::info!(
                        "Local copy of {page} renamed, files kept under {:?}",
                        conflict.old_slugs
                    );
                }
                Err(msg) => {
                    log::warn!("Updating the local copy of {page} failed: {msg}");
                    self.error_banner = Some(format!("Could not update the local copy: {msg}"));
                }
            }
            self.rescan_renames();
            self.rebuild_prod_folder_cache();
            self.rebuild_local_folder_cache();
        }
    }

    fn page_id_of(&self, key: &RowKey) -> Option<String> {
        match self.assets_by_type.get(&key.asset_type) {
            Some(AssetListState::Loaded(list)) => list
                .assets
                .iter()
                .find(|asset| asset.slug == key.slug)
                .map(|asset| asset.page_id.clone()),
            _ => None,
        }
    }

    /// Whether PHASE may write for this asset: refused while a rename is pending, for an
    /// old name, and whenever the log could not be read.
    pub fn check_rename_guard(
        &self,
        asset_type: AssetType,
        page_id: Option<&str>,
        slug: &str,
    ) -> Result<(), String> {
        let log = match (&self.renames.snapshot, &self.renames.error) {
            (_, Some(why)) => Err(why.as_str()),
            (Some(snapshot), None) => Ok(snapshot),
            (None, None) => Err("it has not loaded yet"),
        };
        crate::rename::guard_write(log, asset_type, page_id, slug)
    }

    /// The guard for a write to Prod (Push, Archive, Unarchive).
    ///
    /// What can be checked on disk is checked now: for a push (`local_copy`), a local copy
    /// still carrying old names. The returned guard reads the rename log afresh, as Sort
    /// Ingests does, since a rename may have started since the lists loaded. It blocks on
    /// the network, so the caller runs it on the transfer's own background thread, before
    /// anything is planned. It fails closed, after `FRESH_LOG_TIMEOUT`.
    pub fn prod_write_guard(
        &mut self,
        key: &RowKey,
        local_copy: bool,
    ) -> Result<WriteGuard, String> {
        let page_id = self.page_id_of(key);
        if local_copy {
            // Markers that no longer apply are dropped for good on the next refresh.
            let local_root = self.config.local_root.clone();
            self.renames.conflicts.retain(|c| c.active(&local_root));
            let marker = self.renames.conflicts.iter().find(|c| {
                c.kind() == Some(key.asset_type)
                    && (page_id.as_deref() == Some(c.page_id.as_str())
                        || c.new_slug.eq_ignore_ascii_case(&key.slug))
            });
            if let Some(conflict) = marker {
                return Err(format!(
                    "Not pushed. {}",
                    conflict.describe(&self.config.local_root)
                ));
            }
        }
        let tokens = self.auth_tokens.clone();
        let sink = self.token_sink();
        let (asset_type, slug) = (key.asset_type, key.slug.clone());
        Ok(Box::new(move || {
            let log = fresh_log(&tokens, &sink);
            crate::rename::guard_write(
                log.as_ref().map_err(String::as_str),
                asset_type,
                page_id.as_deref(),
                &slug,
            )
        }))
    }

    /// Rename the folder (and, when nothing local differs from Prod, its files) to match.
    pub fn start_local_copy_update(&mut self, key: &RowKey) {
        let Some(stale) = self
            .renames
            .stale
            .iter()
            .find(|s| s.asset_type == key.asset_type && s.folder == key.slug)
            .cloned()
        else {
            return;
        };
        if self.renames.updates.contains_key(&stale.page_id) {
            return;
        }
        let busy = |k: &RowKey| {
            self.jobs.contains_key(k)
                || self.plan_jobs.contains_key(k)
                || self.archive_deletes.contains_key(k)
        };
        if busy(key)
            || busy(&RowKey {
                asset_type: key.asset_type,
                slug: stale.current.clone(),
            })
        {
            self.error_banner = Some(format!(
                "{} is being transferred; update it afterwards",
                key.slug
            ));
            return;
        }
        let Ok(conflicts) = crate::rename::conflicts_path() else {
            self.error_banner = Some("Cannot find PHASE's data folder".into());
            return;
        };
        let local_root = self.config.local_root.clone();
        let prod_root = self.config.prod_root.clone();
        let (tx, rx) = channel();
        let page = stale.page_id.clone();
        let tokens = self.auth_tokens.clone();
        let sink = self.token_sink();
        thread::spawn(move || {
            let cancel = AtomicBool::new(false);
            // The log is read afresh first: the cached one may be minutes old.
            let fresh = fresh_log(&tokens, &sink);
            if let Err(why) =
                crate::rename::guard_update(fresh.as_ref().map_err(String::as_str), &stale)
            {
                let _ = tx.send(Err(why));
                return;
            }
            let res = crate::rename::update_local_copy(
                &local_root,
                &prod_root,
                &stale,
                &conflicts,
                &cancel,
            )
            .map_err(|err| format!("{err:#}"));
            let _ = tx.send(res);
        });
        self.renames.updates.insert(page, rx);
    }

    /// The rename notices for a row: an old-named local folder, a local copy still on old
    /// names, a rename in flight. `page_id` is the card, when the row has one.
    pub fn rename_messages(&self, key: &RowKey, page_id: Option<&str>) -> Vec<RowMsg> {
        let mut messages = Vec::new();
        for stale in &self.renames.stale {
            if stale.asset_type != key.asset_type || !stale.folder.eq_ignore_ascii_case(&key.slug) {
                continue;
            }
            let running = self.renames.updates.contains_key(&stale.page_id);
            let (text, action) = match (&stale.blocked, running) {
                (_, true) => (
                    format!("{} · updating the local copy…", stale.notice()),
                    None,
                ),
                (Some(why), false) => (format!("{}. {why}", stale.notice()), None),
                (None, false) => (
                    format!("{} ·", stale.notice()),
                    Some(RowMsgAction::UpdateLocalCopy),
                ),
            };
            messages.push(RowMsg {
                kind: MsgKind::Warning,
                text,
                link: None,
                action,
                dismiss_key: None,
            });
        }
        for conflict in &self.renames.conflicts {
            let mine = conflict.kind() == Some(key.asset_type)
                && (page_id == Some(conflict.page_id.as_str())
                    || conflict.new_slug.eq_ignore_ascii_case(&key.slug));
            if mine {
                messages.push(RowMsg {
                    kind: MsgKind::Warning,
                    text: conflict.describe(&self.config.local_root),
                    link: None,
                    action: None,
                    dismiss_key: None,
                });
            }
        }
        if let Some(snapshot) = &self.renames.snapshot {
            let pending = page_id
                .and_then(|page| snapshot.pending_for(page))
                .or_else(|| snapshot.pending_for_slug(key.asset_type, &key.slug));
            if let Some(record) = pending {
                messages.push(RowMsg {
                    kind: MsgKind::Info,
                    text: format!(
                        "Being renamed in admin ({} to {}). Push and Sort Ingests wait until it finishes.",
                        record.old_slug, record.new_slug
                    ),
                    link: None,
                    action: None,
                    dismiss_key: None,
                });
            }
        }
        messages
    }
}
