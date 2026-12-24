//! Following asset renames that admin performs.
//!
//! PHASE does not rename assets. Admin renames the Notion page, the Prod/Archive files and
//! the slug inside the `.blend` in one operation, and keeps a log of every one
//! (`GET api/phase/renames`). PHASE reads that log to
//!
//! - refuse writes (Sort Ingests, Push) for an asset while a rename of it is in flight,
//!   while the folder is an old name, and whenever the log itself could not be read;
//! - bring a local copy that is still under an old name up to date ([`update_local_copy`]).

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64};
use std::sync::Mutex;
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};
use walkdir::WalkDir;

use crate::ui::AssetType;

/// One file the rename moved, relative to the asset folder, Prod only.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct FileMove {
    pub from: String,
    /// `None` is a delete (a Blender backup that rotated out).
    #[serde(default)]
    pub to: Option<String>,
}

/// A file whose contents admin rewrote (the `.blend`, `.export.blend`, glTF).
/// Entries imported from the old PHASE journal have no md5.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct Rewritten {
    pub from: String,
    pub to: String,
    #[serde(default)]
    pub old_md5: Option<String>,
    #[serde(default)]
    pub old_size: Option<u64>,
    #[allow(dead_code)]
    #[serde(default)]
    pub new_size: Option<u64>,
}

/// One row of admin's `asset_renames` table.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct Record {
    pub operation_id: String,
    #[serde(default)]
    pub page_id: Option<String>,
    pub asset_type: String,
    pub old_slug: String,
    pub new_slug: String,
    #[serde(default)]
    pub state: String,
    #[serde(default)]
    pub pending: bool,
    #[serde(default)]
    pub by: Option<String>,
    #[serde(default)]
    pub at_unix_ms: u64,
    /// An Admin marked this rename resolved by hand: admin's records of it cannot be trusted
    /// to describe what is on disk.
    #[serde(default)]
    pub resolved_by_hand: Option<bool>,
    /// `"phase-import"` for a row imported from the old PHASE journal.
    #[serde(default)]
    pub source: Option<String>,
    /// In the order admin applied the moves.
    #[serde(default)]
    pub files: Vec<FileMove>,
    #[serde(default)]
    pub rewritten: Vec<Rewritten>,
}

impl Record {
    /// The card this rename belongs to. A row without one (admin should not send that) is
    /// its own asset: it cannot be chained, but it still blocks and still names old slugs.
    pub fn page(&self) -> String {
        self.page_id
            .clone()
            .filter(|page| !page.is_empty())
            .unwrap_or_else(|| format!("op:{}", self.operation_id))
    }

    pub fn kind(&self) -> Option<AssetType> {
        AssetType::all()
            .iter()
            .copied()
            .find(|kind| kind.api_type() == self.asset_type)
    }

    /// Anything that is not finished, rolled back or failed-before-any-move is in flight
    /// or unresolved. Unknown states count: the guard fails closed.
    pub fn blocks(&self) -> bool {
        self.pending || !matches!(self.state.as_str(), "done" | "rolled_back" | "failed")
    }

    fn imported(&self) -> bool {
        self.source.as_deref() == Some("phase-import")
    }

    /// Whether this rename's own record cannot vouch for the local files: resolved by
    /// hand, or it moved a primary file (`.blend`, `.export.blend`, `.gltf`) that no
    /// `rewritten` entry accounts for. Imported journal rows only ever carry primary-file
    /// renames, and stay as they are.
    fn needs_hand_check(&self) -> bool {
        if self.imported() {
            return false;
        }
        if self.resolved_by_hand == Some(true) {
            return true;
        }
        [".blend", ".export.blend", ".gltf"].iter().any(|ext| {
            let primary = format!("staging/{}{ext}", self.old_slug);
            self.files.iter().any(|moved| moved.from == primary)
                && !self.rewritten.iter().any(|entry| entry.from == primary)
        })
    }

    /// The rename really happened.
    pub fn applied(&self) -> bool {
        self.state == "done" && !self.pending
    }
}

#[derive(Clone, Debug, Default)]
pub struct Response {
    pub cursor: u64,
    pub renames: Vec<Record>,
}

/// One row that does not parse is skipped with a warning; it must not take the rest of
/// the log down with it.
impl<'de> Deserialize<'de> for Response {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        struct Raw {
            #[serde(default)]
            cursor: u64,
            #[serde(default)]
            renames: Vec<serde_json::Value>,
        }
        let raw = Raw::deserialize(deserializer)?;
        let mut renames = Vec::new();
        for row in raw.renames {
            match serde_json::from_value::<Record>(row.clone()) {
                Ok(record) => renames.push(record),
                // A rename in flight that cannot be read is one the guards cannot see.
                Err(err) if row.get("pending").and_then(|p| p.as_bool()) == Some(true) => {
                    return Err(serde::de::Error::custom(format!(
                        "an unreadable pending row in the rename log ({err}): {row}"
                    )));
                }
                Err(err) => {
                    log::warn!("Skipping an unreadable row in the rename log ({err}): {row}");
                }
            }
        }
        Ok(Self {
            cursor: raw.cursor,
            renames,
        })
    }
}

/// Every rename PHASE has heard of, in the order admin gave them.
#[derive(Clone, Debug, Default)]
pub struct Snapshot {
    pub cursor: u64,
    records: Vec<Record>,
}

impl Snapshot {
    /// Fold in a response. A row seen before is replaced, since its state moves on
    /// (planned, in progress, done).
    pub fn merge(&mut self, response: Response) {
        self.cursor = self.cursor.max(response.cursor);
        for record in response.renames {
            match self
                .records
                .iter_mut()
                .find(|known| known.operation_id == record.operation_id)
            {
                Some(known) => *known = record,
                None => self.records.push(record),
            }
        }
    }

    pub fn has_pending(&self) -> bool {
        self.records.iter().any(Record::blocks)
    }

    pub fn pending_for(&self, page_id: &str) -> Option<&Record> {
        self.records
            .iter()
            .find(|record| record.blocks() && record.page() == page_id)
    }

    /// For a folder PHASE has no card for: any in-flight rename that involves the name.
    pub fn pending_for_slug(&self, asset_type: AssetType, slug: &str) -> Option<&Record> {
        self.records.iter().find(|record| {
            record.blocks()
                && record.kind().map_or(true, |kind| kind == asset_type)
                && (same(&record.old_slug, slug) || same(&record.new_slug, slug))
        })
    }

    /// The renames that happened to an asset, oldest first.
    pub fn chain(&self, page_id: &str) -> Vec<&Record> {
        self.records
            .iter()
            .filter(|record| record.applied() && record.page() == page_id)
            .collect()
    }

    pub fn current_for(&self, page_id: &str) -> Option<&str> {
        self.chain(page_id)
            .last()
            .map(|record| record.new_slug.as_str())
    }

    /// The latest rename that took `slug` away from an asset, unless that asset has the
    /// name again now.
    pub fn historical_owner(&self, asset_type: AssetType, slug: &str) -> Option<&Record> {
        self.records.iter().rev().find(|record| {
            record.applied()
                && record.kind() == Some(asset_type)
                && same(&record.old_slug, slug)
                && !self
                    .current_for(&record.page())
                    .is_some_and(|current| same(current, slug))
        })
    }

    fn page_ids(&self) -> Vec<String> {
        let mut seen = HashSet::new();
        self.records
            .iter()
            .filter(|record| record.applied())
            .map(Record::page)
            .filter(|page| seen.insert(page.clone()))
            .collect()
    }
}

fn same(a: &str, b: &str) -> bool {
    a.eq_ignore_ascii_case(b)
}

// ── Reading the log ────────────────────────────────────────────────────────────────────

/// `GET api/phase/renames?since=<cursor>`.
pub fn fetch(token: &str, since: u64, timeout: Duration) -> Result<Response> {
    if crate::playground::dir().is_some() {
        return crate::playground::load_renames();
    }
    let client = reqwest::blocking::Client::builder()
        .user_agent(concat!("PHVN-Phase/", env!("CARGO_PKG_VERSION")))
        .timeout(timeout)
        .build()
        .context("building HTTP client")?;
    let url = format!(
        "{}api/phase/renames?since={since}",
        crate::auth::phase_api_base_url()
    );
    let resp = client
        .get(url)
        .bearer_auth(token)
        .send()
        .context("HTTP request to PHASE rename log")?;
    if !resp.status().is_success() {
        let status = resp.status();
        let text = resp.text().unwrap_or_default();
        return Err(crate::auth::api_error("PHASE rename log", status, &text));
    }
    resp.json().context("parsing PHASE rename log")
}

/// Bring `previous` up to date. Only what is new is asked for, unless something was in
/// flight: a row's state changes without its place in the log, so those are fetched whole.
pub fn refresh(token: &str, previous: Option<&Snapshot>) -> Result<Snapshot> {
    refresh_within(token, previous, Duration::from_secs(30))
}

/// `refresh` with the request cut off after `timeout`.
pub fn refresh_within(
    token: &str,
    previous: Option<&Snapshot>,
    timeout: Duration,
) -> Result<Snapshot> {
    let since = previous
        .filter(|snapshot| !snapshot.has_pending())
        .map_or(0, |snapshot| snapshot.cursor);
    let mut snapshot = previous.cloned().unwrap_or_default();
    snapshot.merge(fetch(token, since, timeout)?);
    Ok(snapshot)
}

// ── Guards ─────────────────────────────────────────────────────────────────────────────

/// `YYYY-MM-DD`, UTC.
pub fn date(unix_ms: u64) -> String {
    let (year, month, day) = civil_from_days((unix_ms / 86_400_000) as i64);
    format!("{year:04}-{month:02}-{day:02}")
}

fn who(record: &Record) -> &str {
    record
        .by
        .as_deref()
        .filter(|by| !by.is_empty())
        .unwrap_or("someone")
}

/// Whether PHASE may write for this asset (Sort Ingests creating a folder or retitling a
/// card; Push). `page_id` is the card, when PHASE has one. Fails closed: with no log there
/// is no way to know.
pub fn guard_write(
    log: Result<&Snapshot, &str>,
    asset_type: AssetType,
    page_id: Option<&str>,
    slug: &str,
) -> Result<(), String> {
    let snapshot = log.map_err(|why| {
        format!("PHASE could not read the rename log from admin, so it cannot tell whether {slug} is being renamed ({why}). Try again in a moment.")
    })?;
    let pending = page_id
        .and_then(|page| snapshot.pending_for(page))
        .or_else(|| snapshot.pending_for_slug(asset_type, slug));
    if let Some(record) = pending {
        return Err(format!(
            "{slug} is being renamed in admin ({} to {}). Wait for it to finish, then refresh.",
            record.old_slug, record.new_slug
        ));
    }
    if let Some(record) = snapshot.historical_owner(asset_type, slug) {
        // Another card may have taken the name since.
        if page_id.map_or(true, |page| page == record.page()) {
            return Err(format!(
                "{slug} is an old name: it was renamed to {} by {} on {}. Update the local copy first.",
                snapshot.current_for(&record.page()).unwrap_or(&record.new_slug),
                who(record),
                date(record.at_unix_ms)
            ));
        }
    }
    Ok(())
}

/// Whether the local copy may be updated on the strength of a freshly read log: nothing in
/// flight for the asset, and nothing new since the log the update was planned from.
pub fn guard_update(log: Result<&Snapshot, &str>, stale: &StaleCopy) -> Result<(), String> {
    let snapshot = log.map_err(|why| {
        format!("PHASE could not read the rename log from admin, so it cannot update {} ({why}). Try again in a moment.", stale.folder)
    })?;
    if let Some(record) = snapshot.pending_for(&stale.page_id) {
        return Err(format!(
            "A rename of {} ({} to {}) is still in progress. Wait for it to finish, then refresh.",
            stale.folder, record.old_slug, record.new_slug
        ));
    }
    let latest = snapshot
        .chain(&stale.page_id)
        .last()
        .map(|record| record.operation_id.clone());
    if latest != stale.steps.last().map(|record| record.operation_id.clone()) {
        return Err(format!(
            "The rename log changed since {} was checked. Refresh, then update again.",
            stale.folder
        ));
    }
    Ok(())
}

// ── Names ──────────────────────────────────────────────────────────────────────────────

/// A file name belongs to a slug when it is the slug, `<slug>_…` or `<slug>.…`.
pub fn belongs_to(name: &str, slug: &str) -> bool {
    name.strip_prefix(slug)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('_') || rest.starts_with('.'))
}

/// The contract's predicate: a name equal to `<old>`, or starting with `<old>_` or `<old>.`
/// becomes the same name under `new`. Nothing else is exempt, so `rock` to `rock_01` turns
/// `rock_01_diff.png` into `rock_01_01_diff.png`, exactly as admin does.
pub fn renamed_name(name: &str, old: &str, new: &str) -> Option<String> {
    belongs_to(name, old).then(|| format!("{new}{}", &name[old.len()..]))
}

/// A Blender backup (`x.blend1`, `x.blend2`, `x.blend@`), whose contents never matter.
pub fn is_backup(name: &str) -> bool {
    let name = name.rsplit('/').next().unwrap_or(name);
    name.rfind(".blend").is_some_and(|at| {
        let rest = &name[at + 6..];
        rest == "@" || (!rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()))
    })
}

/// Admin renames only files directly in `staging/` and `staging/textures/`; PHASE's name
/// rule and the conflict marker look no further.
fn in_scope(rel: &str) -> bool {
    matches!(split(rel).0, "staging" | "staging/textures")
}

fn split(rel: &str) -> (&str, &str) {
    rel.rsplit_once('/').unwrap_or(("", rel))
}

fn join(dir: &str, name: &str) -> String {
    if dir.is_empty() {
        name.to_string()
    } else {
        format!("{dir}/{name}")
    }
}

/// A path under one step's rename: admin's own moves first, then the name rule for a
/// file only this computer has (backups keep to admin's list). `None` is a delete.
fn map_path(step: &Record, rel: &str) -> Option<String> {
    if let Some(moved) = step.files.iter().find(|moved| moved.from == rel) {
        return moved.to.clone();
    }
    let (dir, name) = split(rel);
    if is_backup(name) || !in_scope(rel) {
        return Some(rel.to_string());
    }
    match renamed_name(name, &step.old_slug, &step.new_slug) {
        Some(renamed) => Some(join(dir, &renamed)),
        None => Some(rel.to_string()),
    }
}

fn map_through(steps: &[Record], rel: &str) -> Option<String> {
    steps
        .iter()
        .try_fold(rel.to_string(), |path, step| map_path(step, &path))
}

// ── Moving files ───────────────────────────────────────────────────────────────────────

/// Windows `MoveFileW` does not replace an existing destination. `fs::rename` may.
pub fn move_no_replace(src: &Path, dst: &Path) -> Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        #[link(name = "kernel32")]
        extern "system" {
            fn MoveFileW(existing: *const u16, new: *const u16) -> i32;
        }
        let old: Vec<u16> = src.as_os_str().encode_wide().chain(Some(0)).collect();
        let new: Vec<u16> = dst.as_os_str().encode_wide().chain(Some(0)).collect();
        // A virus scanner or indexer can hold a freshly written folder for a moment.
        for attempt in 0..5 {
            if unsafe { MoveFileW(old.as_ptr(), new.as_ptr()) } != 0 {
                return Ok(());
            }
            let err = io::Error::last_os_error();
            let transient = matches!(err.raw_os_error(), Some(5 | 32));
            if !transient || attempt == 4 {
                return Err(err)
                    .with_context(|| format!("renaming {} to {}", src.display(), dst.display()));
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        unreachable!()
    }
    #[cfg(not(windows))]
    {
        if dst.exists() {
            bail!("{} already exists", dst.display());
        }
        fs::rename(src, dst)
            .with_context(|| format!("renaming {} to {}", src.display(), dst.display()))
    }
}

/// Whether `path` exists under exactly this spelling. Windows answers `exists` for any case.
fn exact_exists(path: &Path) -> Result<bool> {
    let parent = path.parent().ok_or_else(|| anyhow!("path has no parent"))?;
    let Some(name) = path.file_name() else {
        bail!("path has no file name");
    };
    match fs::read_dir(parent) {
        Ok(entries) => {
            for entry in entries {
                if entry?.file_name() == name {
                    return Ok(true);
                }
            }
            Ok(false)
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(err).with_context(|| format!("listing {}", parent.display())),
    }
}

fn case_only(old: &str, new: &str) -> bool {
    old != new && same(old, new)
}

/// Move without ever replacing; a change of case alone goes through a temporary name,
/// since the file system would call the destination the source.
fn move_name(src: &Path, dst: &Path) -> Result<()> {
    let old = src.file_name().and_then(|n| n.to_str()).unwrap_or_default();
    let new = dst.file_name().and_then(|n| n.to_str()).unwrap_or_default();
    if src.parent() == dst.parent() && case_only(old, new) {
        let temp = src.with_file_name(format!(".phase-rename-{:016x}", rand::random::<u64>()));
        move_no_replace(src, &temp)?;
        return move_no_replace(&temp, dst);
    }
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
    }
    move_no_replace(src, dst)
}

// ── Local copies ───────────────────────────────────────────────────────────────────────

/// A local folder that is still under an old name of an asset.
#[derive(Clone, Debug)]
pub struct StaleCopy {
    pub page_id: String,
    pub asset_type: AssetType,
    /// The folder as it is on disk.
    pub folder: String,
    /// What the asset is called now.
    pub current: String,
    /// The renames since `folder`, oldest first (chained A to B to C are combined).
    pub steps: Vec<Record>,
    /// Why the copy cannot be updated, when it cannot.
    pub blocked: Option<String>,
    /// An earlier update was interrupted here; it is undone first.
    pub interrupted: bool,
}

impl StaleCopy {
    pub fn notice(&self) -> String {
        let last = self.steps.last();
        format!(
            "{} was renamed to {} by {} on {}{}",
            self.folder,
            self.current,
            last.map_or("someone", who),
            last.map_or(String::new(), |record| date(record.at_unix_ms)),
            if self.interrupted {
                " (an earlier update was interrupted and is undone first)"
            } else {
                ""
            }
        )
    }
}

/// Local folders under an old name. `local_root` is the config's, with the type folders
/// below it. `is_current_name` says whether a card carries the name now: an old name
/// another asset has since taken is not stale.
pub fn stale_copies(
    local_root: &Path,
    snapshot: &Snapshot,
    is_current_name: impl Fn(AssetType, &str) -> bool,
) -> Result<Vec<StaleCopy>> {
    let mut stale = Vec::new();
    for page_id in snapshot.page_ids() {
        let chain = snapshot.chain(&page_id);
        let Some(last) = chain.last() else { continue };
        let Some(asset_type) = last.kind() else {
            continue;
        };
        let type_root = local_root.join(asset_type.folder());
        let current = last.new_slug.clone();
        let mut seen = HashSet::new();
        for record in &chain {
            let old = record.old_slug.as_str();
            if old == current || !seen.insert(old) || is_current_name(asset_type, old) {
                continue;
            }
            if !exact_exists(&type_root.join(old))? {
                continue;
            }
            // Its latest time as the name: the steps from there carry it to `current`.
            let from = chain.iter().rposition(|r| r.old_slug == old).unwrap_or(0);
            let blocked = if let Some(record) = snapshot.pending_for(&page_id) {
                Some(format!(
                    "A rename of it ({} to {}) is still in progress",
                    record.old_slug, record.new_slug
                ))
            } else if exact_exists(&type_root.join(&current))? {
                Some(format!(
                    "Both {old} and {current} exist locally; keep one of them and delete the other"
                ))
            } else {
                None
            };
            stale.push(StaleCopy {
                page_id: page_id.to_string(),
                asset_type,
                folder: old.to_string(),
                current: current.clone(),
                steps: chain[from..].iter().map(|r| (*r).clone()).collect(),
                blocked,
                interrupted: interrupted(&type_root.join(old)),
            });
        }
    }
    Ok(stale)
}

/// A local copy renamed to its new name whose files (and `.blend`) still use the old ones.
/// Kept on disk so it survives a restart; Push refuses the asset until it clears.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Conflict {
    pub page_id: String,
    /// `AssetType::api_type`.
    pub asset_type: String,
    /// The folder's name now.
    pub new_slug: String,
    /// Every name the files may still carry.
    pub old_slugs: Vec<String>,
}

impl Conflict {
    pub fn kind(&self) -> Option<AssetType> {
        AssetType::all()
            .iter()
            .copied()
            .find(|kind| kind.api_type() == self.asset_type)
    }

    pub fn message(&self) -> String {
        format!(
            "Your local .blend differs from Prod and still uses the old names. Open it and run HAT › Change Slug to `{}`, or discard it and re-pull.",
            self.new_slug
        )
    }

    /// A file that still carries an old name: one the rename predicate would change. A name
    /// that already belongs to a new slug extending the old one (`rock` to `rock_01`) is
    /// taken as new, or the marker could never clear. Blender backups are left out: they
    /// hold nothing a push would send.
    fn is_old_named(&self, name: &str) -> bool {
        !is_backup(name)
            && !self.is_extended_new(name)
            && self.old_slugs.iter().any(|old| {
                renamed_name(name, old, &self.new_slug).is_some_and(|renamed| renamed != name)
            })
    }

    fn is_extended_new(&self, name: &str) -> bool {
        belongs_to(name, &self.new_slug)
            && self
                .old_slugs
                .iter()
                .any(|old| belongs_to(&self.new_slug, old))
    }

    fn is_old_backup(&self, name: &str) -> bool {
        is_backup(name)
            && !self.is_extended_new(name)
            && self.old_slugs.iter().any(|old| belongs_to(name, old))
    }

    fn files(&self, local_root: &Path) -> Vec<String> {
        let Some(kind) = self.kind() else {
            return Vec::new();
        };
        let dir = local_root.join(kind.folder()).join(&self.new_slug);
        local_files(&dir)
            .into_iter()
            .filter(|rel| in_scope(rel))
            .map(|rel| split(&rel).1.to_string())
            .collect()
    }

    /// Whether any local file in the folder still belongs to an old slug.
    pub fn active(&self, local_root: &Path) -> bool {
        self.files(local_root)
            .iter()
            .any(|name| self.is_old_named(name))
    }

    /// `message`, plus a note on old-named Blender backups still in the folder. They do
    /// not block a push.
    pub fn describe(&self, local_root: &Path) -> String {
        let backups: Vec<String> = self
            .files(local_root)
            .into_iter()
            .filter(|name| self.is_old_backup(name))
            .collect();
        match backups.first() {
            None => self.message(),
            Some(first) => format!(
                "{} {} old-named Blender backup(s) also remain (such as {first}); they do not block pushing.",
                self.message(),
                backups.len()
            ),
        }
    }
}

/// Where the markers live: next to the config, in `%APPDATA%\phase`.
pub fn conflicts_path() -> Result<PathBuf> {
    let name = if crate::playground::dir().is_some() {
        "rename_conflicts.playground.json"
    } else {
        "rename_conflicts.json"
    };
    Ok(crate::config::app_dir()?.join(name))
}

static CONFLICTS: Mutex<()> = Mutex::new(());

pub fn load_conflicts(path: &Path) -> Vec<Conflict> {
    fs::read(path)
        .ok()
        .and_then(|data| serde_json::from_slice(&data).ok())
        .unwrap_or_default()
}

/// Change the markers under a lock, so two updates finishing together cannot lose each
/// other's.
fn edit_conflicts(path: &Path, change: impl FnOnce(&mut Vec<Conflict>)) -> Result<()> {
    let _guard = CONFLICTS.lock().unwrap_or_else(|e| e.into_inner());
    let mut list = load_conflicts(path);
    change(&mut list);
    crate::config::save_text_atomically(path, &serde_json::to_string_pretty(&list)?)
}

/// Drop the markers that no longer apply. Returns what is left.
pub fn prune_conflicts(path: &Path, local_root: &Path) -> Vec<Conflict> {
    let list = load_conflicts(path);
    if list.iter().all(|c| c.active(local_root)) {
        return list;
    }
    let _ = edit_conflicts(path, |list| list.retain(|c| c.active(local_root)));
    load_conflicts(path)
}

#[derive(Debug)]
pub enum Outcome {
    /// Folder and files renamed, the rewritten files copied fresh from Prod.
    Updated { renamed: usize, copied: usize },
    /// Only the folder moved; the files keep their old names. The marker is recorded.
    Conflict(Conflict),
}

fn local_files(dir: &Path) -> Vec<String> {
    WalkDir::new(dir)
        .into_iter()
        .filter_map(|entry| entry.ok())
        .filter(|entry| entry.file_type().is_file())
        .filter_map(|entry| {
            let rel = entry.path().strip_prefix(dir).ok()?;
            Some(
                rel.components()
                    .map(|c| c.as_os_str().to_string_lossy())
                    .collect::<Vec<_>>()
                    .join("/"),
            )
        })
        .collect()
}

fn md5_hex(path: &Path) -> io::Result<String> {
    let mut file = fs::File::open(path)?;
    let mut context = md5::Context::new();
    let mut buf = vec![0u8; 4 * 1024 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        context.consume(&buf[..n]);
    }
    Ok(format!("{:x}", context.compute()))
}

/// The rewritten files under their names after every step.
fn rewritten_finals(steps: &[Record]) -> Vec<String> {
    let mut finals: Vec<String> = Vec::new();
    for (index, step) in steps.iter().enumerate() {
        for entry in step.rewritten.iter().filter(|e| e.old_md5.is_some()) {
            if let Some(path) = map_through(&steps[index + 1..], &entry.to) {
                if !finals.contains(&path) {
                    finals.push(path);
                }
            }
        }
    }
    finals
}

const FRESH_SUFFIX: &str = ".phase-new";

/// What an update would do to the files of a stale folder.
struct Changes {
    /// Local path now, local path after.
    moves: Vec<(String, String)>,
    /// Local paths to remove: backups admin deleted, and old files the fresh copy replaces.
    removed: Vec<String>,
}

enum Planned {
    /// Something local is the artist's own: leave the files, move only the folder.
    Differs,
    Update(Changes),
}

/// Work out, without touching anything, where every local file ends up.
///
/// Each rename is applied to the evolving set of local names the way admin applied it:
/// its `files` in the order given (moves, and deletes with `to: null`), then the name rule
/// for local-only files. Each local file that a rewritten entry names is compared with
/// Prod's md5 from before that rename, at the earliest rename that lists it.
fn plan_changes(
    dir: &Path,
    files: &[String],
    steps: &[Record],
    finals: &[String],
) -> Result<Planned> {
    // Current name to the name on disk.
    let mut present: BTreeMap<String, String> =
        files.iter().map(|f| (f.clone(), f.clone())).collect();
    let mut decided: HashSet<String> = HashSet::new();
    let mut verified: HashSet<String> = HashSet::new();
    let mut deleted: Vec<String> = Vec::new();
    if steps.iter().any(Record::needs_hand_check) {
        return Ok(Planned::Differs);
    }
    for step in steps {
        for entry in step.rewritten.iter().filter(|e| e.old_md5.is_some()) {
            let Some(orig) = present.get(&entry.from) else {
                continue;
            };
            if !decided.insert(orig.clone()) {
                continue;
            }
            let local = dir.join(orig);
            let size = fs::metadata(&local)
                .with_context(|| format!("reading {}", local.display()))?
                .len();
            let expected = entry.old_md5.as_deref().unwrap_or_default();
            if entry.old_size.is_some_and(|old| old > 0 && old != size)
                || !md5_hex(&local)
                    .with_context(|| format!("reading {}", local.display()))?
                    .eq_ignore_ascii_case(expected)
            {
                return Ok(Planned::Differs);
            }
            verified.insert(orig.clone());
        }
        let mut produced: HashSet<String> = HashSet::new();
        for moved in &step.files {
            let Some(orig) = present.remove(&moved.from) else {
                continue;
            };
            match &moved.to {
                Some(to) => {
                    if present.contains_key(to) {
                        // On a name Prod's file is about to take, it is the artist's.
                        if finals.contains(to) {
                            return Ok(Planned::Differs);
                        }
                        bail!(
                            "{to} already exists locally, so {} cannot move there",
                            moved.from
                        );
                    }
                    produced.insert(to.clone());
                    present.insert(to.clone(), orig);
                }
                // Only a backup can go without anyone looking at it.
                None if is_backup(&moved.from) => deleted.push(orig),
                None => return Ok(Planned::Differs),
            }
        }
        let names: Vec<String> = present.keys().cloned().collect();
        for name in names {
            let (parent, base) = split(&name);
            if produced.contains(&name) || is_backup(base) || !in_scope(&name) {
                continue;
            }
            let Some(renamed) = renamed_name(base, &step.old_slug, &step.new_slug) else {
                continue;
            };
            let to = join(parent, &renamed);
            if to == name {
                continue;
            }
            if present.contains_key(&to) {
                if finals.contains(&to) {
                    return Ok(Planned::Differs);
                }
                bail!("{to} already exists locally, so {name} cannot be renamed to it");
            }
            if let Some(orig) = present.remove(&name) {
                present.insert(to, orig);
            }
        }
    }
    // Prod's rewritten files will be put in place. A local file already at one of those
    // names is the artist's (they ran HAT, or renamed by hand) unless it is the verified
    // old file arriving there, which the fresh copy replaces.
    let mut removed = deleted;
    let mut moves = Vec::new();
    for (name, orig) in &present {
        if finals.contains(name) {
            if verified.contains(orig) && name != orig {
                removed.push(orig.clone());
                continue;
            }
            return Ok(Planned::Differs);
        }
        if name != orig {
            moves.push((orig.clone(), name.clone()));
        }
    }
    Ok(Planned::Update(Changes { moves, removed }))
}

fn step_move(journal: &mut Vec<(PathBuf, PathBuf)>, from: &Path, to: &Path) -> Result<()> {
    move_name(from, to)?;
    journal.push((from.to_path_buf(), to.to_path_buf()));
    Ok(())
}

/// Where a file waits while the others move. The name is a function of the file's own, so
/// an interrupted update can be undone.
const ASIDE_SUFFIX: &str = ".phase-rename";
/// Written into the folder before an update moves anything: every move it will make.
const JOURNAL: &str = ".phase-rename-journal.json";

fn aside(rel: &str) -> String {
    format!("{rel}{ASIDE_SUFFIX}")
}

/// Whether an earlier update was interrupted in this folder.
pub fn interrupted(dir: &Path) -> bool {
    dir.join(JOURNAL).is_file()
}

/// Undo an update that was interrupted (a crash, the PC switched off): every move in its
/// journal that happened is reversed, newest first, so each file is back under its original
/// name. Where both names of a move exist it is not known which is right, and this stops
/// with an error rather than guess; a second run carries on from there.
pub fn recover_interrupted(dir: &Path) -> Result<bool> {
    let path = dir.join(JOURNAL);
    let data = match fs::read(&path) {
        Ok(data) => data,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(err).with_context(|| format!("reading {}", path.display())),
    };
    let pairs: Vec<(String, String)> = serde_json::from_slice(&data).with_context(|| {
        format!(
            "{} is unreadable; an earlier update was interrupted in this folder and must be put back by hand (look for *{ASIDE_SUFFIX} and *.phase-new files)",
            path.display()
        )
    })?;
    for (from, to) in pairs.iter().rev() {
        let (from_path, to_path) = (dir.join(from), dir.join(to));
        match (exact_exists(&from_path)?, exact_exists(&to_path)?) {
            (_, false) => {}
            (false, true) => move_name(&to_path, &from_path)?,
            (true, true) => bail!(
                "An earlier update was interrupted and both {from} and {to} exist in {}; keep the right one by hand and delete the other, then try again",
                dir.display()
            ),
        }
    }
    for (from, _) in &pairs {
        if from.ends_with(FRESH_SUFFIX) {
            let _ = fs::remove_file(dir.join(from));
        }
    }
    let _ = fs::remove_file(&path);
    Ok(true)
}

/// Bring a stale local folder up to date, or as far as it safely goes.
///
/// - Nothing local is the artist's work (every rewritten file that exists matches what Prod
///   had, and nothing already sits at a new name): the rewritten files are fetched from
///   Prod first, under temporary names. Then every file is moved aside, then to its new
///   name, the fresh files are put in place and the folder is renamed. Nothing is ever
///   replaced. If any step fails, everything is moved back and the folder keeps its
///   name; the error says so.
/// - Otherwise: only the folder is renamed, the files keep their old names so HAT's
///   Change Slug can do the whole job, and a marker is recorded (before the rename).
pub fn update_local_copy(
    local_root: &Path,
    prod_root: &Path,
    stale: &StaleCopy,
    conflicts: &Path,
    cancel: &AtomicBool,
) -> Result<Outcome> {
    if let Some(why) = &stale.blocked {
        bail!("{why}");
    }
    let type_root = local_root.join(stale.asset_type.folder());
    let old_dir = type_root.join(&stale.folder);
    let new_dir = type_root.join(&stale.current);
    if exact_exists(&new_dir)? {
        bail!("{} already exists", new_dir.display());
    }
    // An earlier update that was interrupted is undone before anything else.
    recover_interrupted(&old_dir)?;
    let files = local_files(&old_dir);

    let prior = load_conflicts(conflicts)
        .into_iter()
        .find(|c| c.page_id == stale.page_id);
    let mut old_slugs: Vec<String> = prior.iter().flat_map(|c| c.old_slugs.clone()).collect();
    for name in std::iter::once(&stale.folder).chain(stale.steps.iter().map(|s| &s.old_slug)) {
        if !old_slugs.contains(name) {
            old_slugs.push(name.clone());
        }
    }
    let marker = Conflict {
        page_id: stale.page_id.clone(),
        asset_type: stale.asset_type.api_type().into(),
        new_slug: stale.current.clone(),
        old_slugs,
    };

    let finals = rewritten_finals(&stale.steps);
    // A copy already carrying a marker has old names in it for certain.
    let planned = if prior.is_some() {
        Planned::Differs
    } else {
        plan_changes(&old_dir, &files, &stale.steps, &finals)?
    };
    let changes = match planned {
        Planned::Differs => {
            edit_conflicts(conflicts, |list| {
                list.retain(|c| c.page_id != marker.page_id);
                list.push(marker.clone());
            })?;
            move_name(&old_dir, &new_dir)?;
            return Ok(Outcome::Conflict(marker));
        }
        Planned::Update(changes) => changes,
    };

    // 1. Fresh copies of the rewritten files, beside their final names.
    let prod_dir = prod_root
        .join(stale.asset_type.folder())
        .join(&stale.current);
    let fresh_path = |rel: &String| {
        let mut name = old_dir.join(rel).into_os_string();
        name.push(FRESH_SUFFIX);
        PathBuf::from(name)
    };
    let copied = (|| -> Result<()> {
        for rel in &finals {
            let src = prod_dir.join(rel);
            crate::copy::engine::copy_one_file(&src, &fresh_path(rel), &AtomicU64::new(0), cancel)
                .map_err(|err| anyhow!("copying {} from Prod: {err}", src.display()))?;
        }
        Ok(())
    })();
    let drop_fresh = || {
        for rel in &finals {
            let _ = fs::remove_file(fresh_path(rel));
        }
    };
    if let Err(err) = copied {
        drop_fresh();
        return Err(err);
    }

    // 2. Move everything aside, then to its new place; every move is journaled so a
    //    failure can put it all back.
    let mut journal: Vec<(PathBuf, PathBuf)> = Vec::new();
    let mut trash: Vec<PathBuf> = Vec::new();
    // Every move, in order, written down first so a crash can be undone.
    let mut planned: Vec<(String, String)> = Vec::new();
    for (from, _) in &changes.moves {
        planned.push((from.clone(), aside(from)));
    }
    for rel in &changes.removed {
        planned.push((rel.clone(), aside(rel)));
    }
    for (from, to) in &changes.moves {
        planned.push((aside(from), to.clone()));
    }
    for rel in &finals {
        planned.push((format!("{rel}{FRESH_SUFFIX}"), rel.clone()));
    }
    let wrote = fs::write(old_dir.join(JOURNAL), serde_json::to_vec(&planned)?)
        .with_context(|| format!("writing the update journal in {}", old_dir.display()));
    if let Err(err) = wrote {
        drop_fresh();
        return Err(err);
    }
    let done = (|| -> Result<()> {
        for (from, _) in &changes.moves {
            let src = old_dir.join(from);
            step_move(&mut journal, &src, &old_dir.join(aside(from)))?;
        }
        for rel in &changes.removed {
            let src = old_dir.join(rel);
            let waiting = old_dir.join(aside(rel));
            step_move(&mut journal, &src, &waiting)?;
            trash.push(waiting);
        }
        for (from, to) in &changes.moves {
            step_move(&mut journal, &old_dir.join(aside(from)), &old_dir.join(to))?;
        }
        for rel in &finals {
            step_move(&mut journal, &fresh_path(rel), &old_dir.join(rel))?;
        }
        step_move(&mut journal, &old_dir, &new_dir)
    })();
    if let Err(err) = done {
        let mut stuck = Vec::new();
        for (from, to) in journal.iter().rev() {
            if let Err(undo) = move_name(to, from) {
                stuck.push(format!("{undo:#}"));
            }
        }
        drop_fresh();
        if stuck.is_empty() {
            let _ = fs::remove_file(old_dir.join(JOURNAL));
        }
        return Err(if stuck.is_empty() {
            err.context(format!(
                "Could not rename {}; every file was put back and the folder keeps its name",
                stale.folder
            ))
        } else {
            err.context(format!(
                "Could not rename {}, and putting it back also failed ({}); check the folder by hand",
                stale.folder,
                stuck.join("; ")
            ))
        });
    }
    for waiting in trash {
        if let Ok(rel) = waiting.strip_prefix(&old_dir) {
            let _ = fs::remove_file(new_dir.join(rel));
        }
    }
    let _ = fs::remove_file(new_dir.join(JOURNAL));
    Ok(Outcome::Updated {
        renamed: changes.moves.len(),
        copied: finals.len(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(op: &str, old: &str, new: &str) -> Record {
        Record {
            operation_id: op.into(),
            page_id: Some("page-1".into()),
            asset_type: "textures".into(),
            old_slug: old.into(),
            new_slug: new.into(),
            state: "done".into(),
            pending: false,
            by: Some("Greg".into()),
            at_unix_ms: 1_766_000_000_000,
            resolved_by_hand: None,
            source: None,
            files: vec![
                FileMove {
                    from: format!("staging/{old}.blend"),
                    to: Some(format!("staging/{new}.blend")),
                },
                FileMove {
                    from: format!("staging/textures/{old}_diff.png"),
                    to: Some(format!("staging/textures/{new}_diff.png")),
                },
            ],
            rewritten: Vec::new(),
        }
    }

    fn snapshot(records: Vec<Record>) -> Snapshot {
        let mut snapshot = Snapshot::default();
        snapshot.merge(Response {
            cursor: records.len() as u64,
            renames: records,
        });
        snapshot
    }

    fn md5_of(bytes: &[u8]) -> String {
        format!("{:x}", md5::compute(bytes))
    }

    fn write(root: &Path, rel: &str, bytes: &[u8]) {
        let path = root.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, bytes).unwrap();
    }

    fn read(root: &Path, rel: &str) -> Vec<u8> {
        fs::read(root.join(rel)).unwrap()
    }

    /// A rename with a rewritten blend, whose Prod side is set up under `prod`.
    fn with_blend(old: &str, new: &str, before: &[u8]) -> Record {
        let mut record = record(&format!("op-{old}"), old, new);
        record.rewritten = vec![Rewritten {
            from: format!("staging/{old}.blend"),
            to: format!("staging/{new}.blend"),
            old_md5: Some(md5_of(before)),
            old_size: Some(before.len() as u64),
            new_size: None,
        }];
        record
    }

    struct Roots {
        _temp: tempfile::TempDir,
        local: PathBuf,
        prod: PathBuf,
        conflicts: PathBuf,
    }

    fn roots() -> Roots {
        let temp = tempfile::tempdir().unwrap();
        let local = temp.path().join("Local");
        let prod = temp.path().join("Assets");
        fs::create_dir_all(&local).unwrap();
        fs::create_dir_all(&prod).unwrap();
        Roots {
            conflicts: temp.path().join("conflicts.json"),
            local,
            prod,
            _temp: temp,
        }
    }

    fn stale_one(roots: &Roots, snapshot: &Snapshot) -> StaleCopy {
        let mut found = stale_copies(&roots.local, snapshot, |_, _| false).unwrap();
        assert_eq!(found.len(), 1);
        found.remove(0)
    }

    #[test]
    fn the_name_rule_is_exact_slug_underscore_or_dot() {
        assert!(belongs_to("old", "old"));
        assert!(belongs_to("old_diff.png", "old"));
        assert!(belongs_to("old.blend1", "old"));
        assert!(!belongs_to("older.blend", "old"));
        assert!(!belongs_to("gold_diff.png", "old"));
        assert_eq!(
            renamed_name("old_diff.png", "old", "new").unwrap(),
            "new_diff.png"
        );
        // No exemption for names that also belong to the longer new slug.
        // The contract's rule has no exemption: admin does the same to these.
        assert_eq!(
            renamed_name("old_field_diff.png", "old", "old_field").unwrap(),
            "old_field_field_diff.png"
        );
        assert_eq!(
            renamed_name("old_diff.png", "old", "old_field").unwrap(),
            "old_field_diff.png"
        );
        assert_eq!(
            renamed_name("Old_diff.png", "Old", "old").unwrap(),
            "old_diff.png"
        );
    }

    #[test]
    fn merging_replaces_a_row_whose_state_moved_on() {
        let mut pending = record("op", "a", "b");
        pending.state = "in_progress".into();
        pending.pending = true;
        let mut snapshot = snapshot(vec![pending]);
        assert!(snapshot.has_pending());
        assert!(snapshot.chain("page-1").is_empty());
        snapshot.merge(Response {
            cursor: 2,
            renames: vec![record("op", "a", "b")],
        });
        assert!(!snapshot.has_pending());
        assert_eq!(snapshot.chain("page-1").len(), 1);
        assert_eq!(snapshot.cursor, 2);
    }

    #[test]
    fn response_decodes_the_contract_shape() {
        let response: Response = serde_json::from_value(serde_json::json!({
            "cursor": 17,
            "renames": [{
                "operation_id": "o", "page_id": "p", "asset_type": "textures",
                "old_slug": "old", "new_slug": "new", "state": "done", "pending": false,
                "by": "Greg", "at_unix_ms": 5,
                "files": [{"from": "staging/old.blend", "to": "staging/new.blend"}],
                "rewritten": [{"from": "staging/old.blend", "to": "staging/new.blend", "old_md5": "abc", "old_size": 3}]
            }, {
                "operation_id": "imported", "page_id": "q", "asset_type": "hdris",
                "old_slug": "x", "new_slug": "y", "state": "done", "pending": false,
                "by": "", "at_unix_ms": 1, "files": [], "rewritten": []
            }]
        }))
        .unwrap();
        assert_eq!(response.cursor, 17);
        assert_eq!(
            response.renames[0].rewritten[0].old_md5.as_deref(),
            Some("abc")
        );
        assert_eq!(response.renames[1].kind(), Some(AssetType::Hdris));
    }

    #[test]
    fn writes_are_refused_while_pending_for_an_old_name_and_without_a_log() {
        let mut pending = record("p", "c", "d");
        pending.page_id = Some("page-2".into());
        pending.state = "committed".into();
        pending.pending = true;
        let snapshot = snapshot(vec![record("o", "a", "b"), pending]);
        let ok = |page: Option<&str>, slug: &str| {
            guard_write(Ok(&snapshot), AssetType::Textures, page, slug)
        };
        assert!(ok(Some("page-1"), "b").is_ok());
        assert!(ok(Some("page-3"), "unrelated").is_ok());
        assert!(ok(Some("page-2"), "d")
            .unwrap_err()
            .contains("being renamed"));
        assert!(ok(Some("page-2"), "anything")
            .unwrap_err()
            .contains("being renamed"));
        // A folder PHASE has no card for, under either slug of the pending rename.
        assert!(ok(None, "c").unwrap_err().contains("being renamed"));
        // Old name of an asset: refused for it and for a folder with no card...
        assert!(ok(Some("page-1"), "a").unwrap_err().contains("old name"));
        assert!(ok(None, "a").unwrap_err().contains("old name"));
        assert!(ok(None, "A").unwrap_err().contains("old name"));
        // ...but a different card that has taken the name since is fine.
        assert!(ok(Some("page-9"), "a").is_ok());
        // Another type's asset is not affected.
        assert!(guard_write(Ok(&snapshot), AssetType::Hdris, None, "a").is_ok());
        let refused =
            guard_write(Err("offline"), AssetType::Textures, Some("page-1"), "b").unwrap_err();
        assert!(refused.contains("could not read the rename log") && refused.contains("offline"));
    }

    #[test]
    fn renaming_back_makes_the_name_current_again() {
        let snapshot = snapshot(vec![record("1", "a", "b"), record("2", "b", "a")]);
        assert!(guard_write(Ok(&snapshot), AssetType::Textures, Some("page-1"), "a").is_ok());
        assert!(guard_write(Ok(&snapshot), AssetType::Textures, Some("page-1"), "b").is_err());
    }

    #[test]
    fn failed_and_rolled_back_rows_change_nothing() {
        let mut failed = record("f", "a", "b");
        failed.state = "failed".into();
        let mut rolled_back = record("r", "a", "c");
        rolled_back.state = "rolled_back".into();
        let snapshot = snapshot(vec![failed, rolled_back]);
        assert!(!snapshot.has_pending());
        assert!(guard_write(Ok(&snapshot), AssetType::Textures, None, "a").is_ok());
        assert!(snapshot.current_for("page-1").is_none());
    }

    #[test]
    fn move_helpers_never_replace_and_handle_case_only() {
        let temp = tempfile::tempdir().unwrap();
        write(temp.path(), "one.txt", b"one");
        write(temp.path(), "two.txt", b"two");
        assert!(
            move_no_replace(&temp.path().join("one.txt"), &temp.path().join("two.txt")).is_err()
        );
        assert_eq!(read(temp.path(), "two.txt"), b"two");
        assert!(move_name(&temp.path().join("one.txt"), &temp.path().join("two.txt")).is_err());
        assert_eq!(read(temp.path(), "one.txt"), b"one");
        write(temp.path(), "Mixed_Case.txt", b"case");
        move_name(
            &temp.path().join("Mixed_Case.txt"),
            &temp.path().join("mixed_case.txt"),
        )
        .unwrap();
        assert!(exact_exists(&temp.path().join("mixed_case.txt")).unwrap());
        assert!(!exact_exists(&temp.path().join("Mixed_Case.txt")).unwrap());
        assert_eq!(read(temp.path(), "mixed_case.txt"), b"case");
    }

    #[test]
    fn an_unedited_copy_is_renamed_and_the_rewritten_blend_comes_from_prod() {
        let r = roots();
        let snapshot = snapshot(vec![with_blend("old", "new", b"old blend")]);
        write(&r.local, "Textures/old/staging/old.blend", b"old blend");
        write(&r.local, "Textures/old/staging/old.blend1", b"older blend");
        write(
            &r.local,
            "Textures/old/staging/textures/old_diff.png",
            b"diff",
        );
        write(
            &r.local,
            "Textures/old/staging/textures/old_only_here.png",
            b"mine",
        );
        write(&r.local, "Textures/old/staging/notes.txt", b"unrelated");
        write(&r.prod, "Textures/new/staging/new.blend", b"new blend");

        let stale = stale_one(&r, &snapshot);
        assert_eq!(
            (stale.folder.as_str(), stale.current.as_str()),
            ("old", "new")
        );
        assert_eq!(
            stale.notice(),
            format!(
                "old was renamed to new by Greg on {}",
                date(1_766_000_000_000)
            )
        );
        let outcome = update_local_copy(
            &r.local,
            &r.prod,
            &stale,
            &r.conflicts,
            &AtomicBool::new(false),
        )
        .unwrap();
        assert!(matches!(outcome, Outcome::Updated { copied: 1, .. }));

        let dir = r.local.join("Textures/new");
        assert!(!exact_exists(&r.local.join("Textures/old")).unwrap());
        assert_eq!(read(&dir, "staging/new.blend"), b"new blend");
        assert!(!dir.join("staging/old.blend").exists());
        // Backups follow admin's list, and it names none here.
        assert_eq!(read(&dir, "staging/old.blend1"), b"older blend");
        assert_eq!(read(&dir, "staging/textures/new_diff.png"), b"diff");
        // Not in the log's file map, but its name belongs to the old slug.
        assert_eq!(read(&dir, "staging/textures/new_only_here.png"), b"mine");
        assert_eq!(read(&dir, "staging/notes.txt"), b"unrelated");
        assert!(!dir.join("staging/new.blend.phase-new").exists());
        assert!(load_conflicts(&r.conflicts).is_empty());
        assert!(stale_copies(&r.local, &snapshot, |_, _| false)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn a_copy_with_no_rewritten_file_locally_still_gets_the_new_one() {
        let r = roots();
        let snapshot = snapshot(vec![with_blend("old", "new", b"old blend")]);
        write(
            &r.local,
            "Textures/old/staging/textures/old_diff.png",
            b"diff",
        );
        write(&r.prod, "Textures/new/staging/new.blend", b"new blend");
        let stale = stale_one(&r, &snapshot);
        update_local_copy(
            &r.local,
            &r.prod,
            &stale,
            &r.conflicts,
            &AtomicBool::new(false),
        )
        .unwrap();
        let dir = r.local.join("Textures/new");
        assert_eq!(read(&dir, "staging/new.blend"), b"new blend");
        assert_eq!(read(&dir, "staging/textures/new_diff.png"), b"diff");
    }

    #[test]
    fn an_edited_blend_moves_only_the_folder_and_leaves_a_marker_that_survives() {
        let r = roots();
        let snapshot = snapshot(vec![with_blend("old", "new", b"old blend")]);
        write(
            &r.local,
            "Textures/old/staging/old.blend",
            b"old blend, then edited",
        );
        write(
            &r.local,
            "Textures/old/staging/textures/old_diff.png",
            b"diff",
        );
        write(&r.prod, "Textures/new/staging/new.blend", b"new blend");
        let stale = stale_one(&r, &snapshot);
        let Outcome::Conflict(marker) = update_local_copy(
            &r.local,
            &r.prod,
            &stale,
            &r.conflicts,
            &AtomicBool::new(false),
        )
        .unwrap() else {
            panic!("an edited blend must not be replaced");
        };
        let dir = r.local.join("Textures/new");
        assert_eq!(read(&dir, "staging/old.blend"), b"old blend, then edited");
        assert_eq!(read(&dir, "staging/textures/old_diff.png"), b"diff");
        assert!(!dir.join("staging/new.blend").exists());
        assert!(marker.message().contains("HAT › Change Slug to `new`"));
        // On disk, so a restart still knows, and active while old-named files remain.
        let loaded = load_conflicts(&r.conflicts);
        assert_eq!(loaded, vec![marker.clone()]);
        assert!(marker.active(&r.local));
        assert_eq!(prune_conflicts(&r.conflicts, &r.local).len(), 1);
        // HAT's Change Slug renames the files: the marker clears.
        fs::rename(dir.join("staging/old.blend"), dir.join("staging/new.blend")).unwrap();
        fs::rename(
            dir.join("staging/textures/old_diff.png"),
            dir.join("staging/textures/new_diff.png"),
        )
        .unwrap();
        assert!(prune_conflicts(&r.conflicts, &r.local).is_empty());
        assert!(load_conflicts(&r.conflicts).is_empty());
    }

    #[test]
    fn discarding_the_copy_clears_the_marker() {
        let r = roots();
        let marker = Conflict {
            page_id: "page-1".into(),
            asset_type: "textures".into(),
            new_slug: "new".into(),
            old_slugs: vec!["old".into()],
        };
        edit_conflicts(&r.conflicts, |list| list.push(marker.clone())).unwrap();
        write(&r.local, "Textures/new/staging/old.blend", b"x");
        assert_eq!(prune_conflicts(&r.conflicts, &r.local).len(), 1);
        fs::remove_dir_all(r.local.join("Textures/new")).unwrap();
        assert!(prune_conflicts(&r.conflicts, &r.local).is_empty());
    }

    #[test]
    fn chained_renames_combine_and_the_earliest_md5_decides() {
        let r = roots();
        // Prod had `a blend` before a to b; the rename to c rewrote b's blend again.
        let first = with_blend("a", "b", b"a blend");
        let second = with_blend("b", "c", b"b blend");
        let snapshot = snapshot(vec![first, second]);
        write(&r.local, "Textures/a/staging/a.blend", b"a blend");
        write(&r.local, "Textures/a/staging/textures/a_diff.png", b"diff");
        write(&r.prod, "Textures/c/staging/c.blend", b"c blend");
        let stale = stale_one(&r, &snapshot);
        assert_eq!(stale.steps.len(), 2);
        assert_eq!(stale.current, "c");
        update_local_copy(
            &r.local,
            &r.prod,
            &stale,
            &r.conflicts,
            &AtomicBool::new(false),
        )
        .unwrap();
        let dir = r.local.join("Textures/c");
        assert_eq!(read(&dir, "staging/c.blend"), b"c blend");
        assert_eq!(read(&dir, "staging/textures/c_diff.png"), b"diff");
        assert_eq!(fs::read_dir(dir.join("staging")).unwrap().count(), 2);
    }

    #[test]
    fn a_blend_matching_only_the_second_rename_counts_as_edited() {
        let r = roots();
        let snapshot = snapshot(vec![
            with_blend("a", "b", b"a blend"),
            with_blend("b", "c", b"b blend"),
        ]);
        // Matches what Prod had before b to c, not before a to b: the earliest wins.
        write(&r.local, "Textures/a/staging/a.blend", b"b blend");
        let stale = stale_one(&r, &snapshot);
        let outcome = update_local_copy(
            &r.local,
            &r.prod,
            &stale,
            &r.conflicts,
            &AtomicBool::new(false),
        )
        .unwrap();
        assert!(matches!(outcome, Outcome::Conflict(_)));
    }

    #[test]
    fn imported_entries_without_md5s_rename_the_primary_file_only() {
        let r = roots();
        let mut imported = record("old-journal", "old", "new");
        imported.source = Some("phase-import".into());
        imported.files = vec![FileMove {
            from: "staging/old.blend".into(),
            to: Some("staging/new.blend".into()),
        }];
        let snapshot = snapshot(vec![imported]);
        write(
            &r.local,
            "Textures/old/staging/old.blend",
            b"whatever the artist has",
        );
        let stale = stale_one(&r, &snapshot);
        let outcome = update_local_copy(
            &r.local,
            &r.prod,
            &stale,
            &r.conflicts,
            &AtomicBool::new(false),
        )
        .unwrap();
        assert!(matches!(
            outcome,
            Outcome::Updated {
                copied: 0,
                renamed: 1
            }
        ));
        assert_eq!(
            read(&r.local.join("Textures/new"), "staging/new.blend"),
            b"whatever the artist has"
        );
    }

    #[test]
    fn a_failed_fetch_from_prod_changes_nothing() {
        let r = roots();
        let snapshot = snapshot(vec![with_blend("old", "new", b"old blend")]);
        write(&r.local, "Textures/old/staging/old.blend", b"old blend");
        // Prod has no new.blend.
        let stale = stale_one(&r, &snapshot);
        assert!(update_local_copy(
            &r.local,
            &r.prod,
            &stale,
            &r.conflicts,
            &AtomicBool::new(false)
        )
        .is_err());
        assert_eq!(
            read(&r.local.join("Textures/old"), "staging/old.blend"),
            b"old blend"
        );
        assert!(!r.local.join("Textures/new").exists());
        assert!(load_conflicts(&r.conflicts).is_empty());
    }

    #[test]
    fn an_existing_new_folder_is_never_merged_into() {
        let r = roots();
        let snapshot = snapshot(vec![record("op", "old", "new")]);
        write(&r.local, "Textures/old/staging/old.blend", b"x");
        write(&r.local, "Textures/new/sentinel", b"keep");
        let stale = stale_one(&r, &snapshot);
        assert!(stale
            .blocked
            .as_deref()
            .unwrap()
            .contains("Both old and new exist"));
        assert!(update_local_copy(
            &r.local,
            &r.prod,
            &stale,
            &r.conflicts,
            &AtomicBool::new(false)
        )
        .is_err());
        assert_eq!(read(&r.local.join("Textures/new"), "sentinel"), b"keep");
        assert!(r.local.join("Textures/old/staging/old.blend").exists());
    }

    #[test]
    fn a_pending_rename_blocks_the_update_and_a_reused_name_is_not_stale() {
        let r = roots();
        let mut again = record("2", "new", "newer");
        again.state = "in_progress".into();
        again.pending = true;
        let snapshot = snapshot(vec![record("1", "old", "new"), again]);
        write(&r.local, "Textures/old/staging/old.blend", b"x");
        assert!(stale_one(&r, &snapshot)
            .blocked
            .as_deref()
            .unwrap()
            .contains("in progress"));
        assert!(stale_copies(&r.local, &snapshot, |_, name| name == "old")
            .unwrap()
            .is_empty());
    }

    #[test]
    fn case_only_renames_move_the_folder_and_files_through_a_temporary_name() {
        let r = roots();
        let mut renamed = record("op", "Old_Name", "old_name");
        renamed.source = Some("phase-import".into());
        let snapshot = snapshot(vec![renamed]);
        write(
            &r.local,
            "Textures/Old_Name/staging/Old_Name.blend",
            b"blend",
        );
        write(
            &r.local,
            "Textures/Old_Name/staging/textures/Old_Name_diff.png",
            b"diff",
        );
        let stale = stale_one(&r, &snapshot);
        update_local_copy(
            &r.local,
            &r.prod,
            &stale,
            &r.conflicts,
            &AtomicBool::new(false),
        )
        .unwrap();
        assert!(exact_exists(&r.local.join("Textures/old_name")).unwrap());
        assert!(!exact_exists(&r.local.join("Textures/Old_Name")).unwrap());
        let dir = r.local.join("Textures/old_name/staging");
        assert!(exact_exists(&dir.join("old_name.blend")).unwrap());
        assert!(exact_exists(&dir.join("textures/old_name_diff.png")).unwrap());
    }

    fn fm(from: &str, to: Option<&str>) -> FileMove {
        FileMove {
            from: from.into(),
            to: to.map(str::to_string),
        }
    }

    #[test]
    fn the_contract_predicate_has_no_exemptions() {
        assert_eq!(
            renamed_name("rock_01_diff.png", "rock", "rock_01").unwrap(),
            "rock_01_01_diff.png"
        );
        assert_eq!(
            renamed_name("rock_01_diff.png", "rock_01", "rock").unwrap(),
            "rock_diff.png"
        );
        assert_eq!(
            renamed_name("rock.blend", "rock", "rock_01").unwrap(),
            "rock_01.blend"
        );
    }

    #[test]
    fn a_file_the_artist_already_has_at_a_new_name_is_never_replaced() {
        for local_old in [true, false] {
            let r = roots();
            let snapshot = snapshot(vec![with_blend("old", "new", b"old blend")]);
            if local_old {
                write(&r.local, "Textures/old/staging/old.blend", b"old blend");
            }
            // They ran HAT's Change Slug or renamed it by hand.
            write(&r.local, "Textures/old/staging/new.blend", b"my own work");
            write(&r.prod, "Textures/new/staging/new.blend", b"prod's");
            let stale = stale_one(&r, &snapshot);
            let outcome = update_local_copy(
                &r.local,
                &r.prod,
                &stale,
                &r.conflicts,
                &AtomicBool::new(false),
            )
            .unwrap();
            assert!(
                matches!(outcome, Outcome::Conflict(_)),
                "local_old={local_old}"
            );
            assert_eq!(
                read(&r.local.join("Textures/new"), "staging/new.blend"),
                b"my own work"
            );
        }
    }

    #[test]
    fn a_verified_file_mapping_onto_an_unverified_one_is_a_conflict_too() {
        let r = roots();
        // The edited old blend would land on the final name through the name rule.
        let mut step = with_blend("old", "new", b"old blend");
        step.files.clear();
        let snapshot = snapshot(vec![step]);
        write(&r.local, "Textures/old/staging/old.blend", b"old blend");
        write(&r.local, "Textures/old/staging/new.blend", b"theirs");
        let stale = stale_one(&r, &snapshot);
        let outcome = update_local_copy(
            &r.local,
            &r.prod,
            &stale,
            &r.conflicts,
            &AtomicBool::new(false),
        )
        .unwrap();
        assert!(matches!(outcome, Outcome::Conflict(_)));
        assert_eq!(
            read(&r.local.join("Textures/new"), "staging/new.blend"),
            b"theirs"
        );
    }

    #[test]
    fn nulls_and_bad_rows_in_the_log_do_not_fail_the_response() {
        let response: Response = serde_json::from_value(serde_json::json!({
            "cursor": 3,
            "renames": [
                {
                    "operation_id": "a", "page_id": null, "asset_type": "textures",
                    "old_slug": "x", "new_slug": "y", "state": "done", "by": null,
                    "files": [{"from": "staging/x.blend2", "to": null}],
                    "rewritten": [{"from": "staging/x.blend", "to": "staging/y.blend",
                                   "old_md5": null, "old_size": null, "new_size": null}]
                },
                {"operation_id": "broken", "asset_type": 5},
                {"operation_id": "b", "page_id": "p", "asset_type": "hdris",
                 "old_slug": "m", "new_slug": "n", "state": "done"}
            ]
        }))
        .unwrap();
        assert_eq!(response.renames.len(), 2);
        assert_eq!(response.cursor, 3);
        let first = &response.renames[0];
        assert!(first.page_id.is_none() && first.by.is_none());
        assert_eq!(first.files[0].to, None);
        assert_eq!(who(first), "someone");
        // Still usable: it can be an old name, and chained on its own.
        let snapshot = snapshot(response.renames);
        assert!(guard_write(Ok(&snapshot), AssetType::Textures, None, "x").is_err());
    }

    #[test]
    fn a_shrinking_rename_keeps_its_marker_until_the_old_files_are_renamed() {
        let r = roots();
        let marker = Conflict {
            page_id: "page-1".into(),
            asset_type: "textures".into(),
            new_slug: "rock".into(),
            old_slugs: vec!["rock_01".into()],
        };
        write(&r.local, "Textures/rock/staging/rock.blend", b"stale");
        write(
            &r.local,
            "Textures/rock/staging/textures/rock_01_diff.png",
            b"edited",
        );
        assert!(marker.active(&r.local), "rock_01* is still old-named");
        fs::rename(
            r.local
                .join("Textures/rock/staging/textures/rock_01_diff.png"),
            r.local.join("Textures/rock/staging/textures/rock_diff.png"),
        )
        .unwrap();
        assert!(!marker.active(&r.local));
        // The growing direction does not trap the marker on already-new names.
        let growing = Conflict {
            new_slug: "rock_01".into(),
            old_slugs: vec!["rock".into()],
            ..marker
        };
        write(
            &r.local,
            "Textures/rock_01/staging/rock_01_diff.png",
            b"new",
        );
        assert!(!growing.active(&r.local));
        write(&r.local, "Textures/rock_01/staging/rock_diff.png", b"old");
        assert!(growing.active(&r.local));
    }

    #[test]
    fn old_named_blender_backups_do_not_hold_a_marker_but_are_mentioned() {
        assert!(
            is_backup("staging/old.blend1")
                && is_backup("old.blend@")
                && is_backup("old.export.blend2")
        );
        assert!(
            !is_backup("old.blend") && !is_backup("old.blender") && !is_backup("old_blend1.png")
        );
        let r = roots();
        let marker = Conflict {
            page_id: "page-1".into(),
            asset_type: "textures".into(),
            new_slug: "new".into(),
            old_slugs: vec!["old".into()],
        };
        write(&r.local, "Textures/new/staging/new.blend", b"x");
        write(&r.local, "Textures/new/staging/old.blend1", b"backup");
        write(&r.local, "Textures/new/staging/old.blend@", b"backup");
        assert!(!marker.active(&r.local));
        let text = marker.describe(&r.local);
        assert!(text.contains("2 old-named Blender backup(s)"), "{text}");
        write(&r.local, "Textures/new/staging/old_diff.png", b"x");
        assert!(marker.active(&r.local));
        fs::remove_dir_all(r.local.join("Textures/new")).unwrap();
        write(&r.local, "Textures/new/staging/new.blend", b"x");
        assert_eq!(marker.describe(&r.local), marker.message());
    }

    #[test]
    fn admins_moves_apply_in_order_with_deletes_and_backups_rotate() {
        let r = roots();
        let mut step = with_blend("old", "new", b"old blend");
        // Admin: the oldest backup goes, the others shift up, the old blend becomes .blend1.
        step.files = vec![
            fm("staging/old.blend2", None),
            fm("staging/old.blend1", Some("staging/new.blend2")),
            fm("staging/old.blend", Some("staging/new.blend1")),
            fm(
                "staging/textures/old_diff.png",
                Some("staging/textures/new_diff.png"),
            ),
        ];
        let snapshot = snapshot(vec![step]);
        write(&r.local, "Textures/old/staging/old.blend", b"old blend");
        write(&r.local, "Textures/old/staging/old.blend1", b"backup one");
        write(&r.local, "Textures/old/staging/old.blend2", b"backup two");
        write(&r.local, "Textures/old/staging/old.blend3", b"untouched");
        write(
            &r.local,
            "Textures/old/staging/textures/old_diff.png",
            b"diff",
        );
        write(
            &r.local,
            "Textures/old/staging/textures/old_extra.png",
            b"mine",
        );
        write(&r.prod, "Textures/new/staging/new.blend", b"new blend");
        let stale = stale_one(&r, &snapshot);
        update_local_copy(
            &r.local,
            &r.prod,
            &stale,
            &r.conflicts,
            &AtomicBool::new(false),
        )
        .unwrap();
        let dir = r.local.join("Textures/new/staging");
        assert_eq!(read(&dir, "new.blend"), b"new blend");
        assert_eq!(read(&dir, "new.blend1"), b"old blend");
        assert_eq!(read(&dir, "new.blend2"), b"backup one");
        assert!(!dir.join("old.blend2").exists() && !dir.join("new.blend3").exists());
        assert_eq!(
            read(&dir, "old.blend3"),
            b"untouched",
            "Prod leaves .blend3 and up alone"
        );
        assert_eq!(read(&dir, "textures/new_diff.png"), b"diff");
        assert_eq!(read(&dir, "textures/new_extra.png"), b"mine");
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 5);
        assert!(!r.local.join("Textures/old").exists());
    }

    #[test]
    fn a_delete_of_anything_but_a_backup_is_left_alone_and_conflicts() {
        let r = roots();
        let mut step = record("op", "old", "new");
        step.files = vec![
            fm("staging/old.blend", Some("staging/new.blend")),
            fm("staging/old_notes.txt", None),
        ];
        let snapshot = snapshot(vec![step]);
        write(&r.local, "Textures/old/staging/old.blend", b"x");
        write(&r.local, "Textures/old/staging/old_notes.txt", b"my notes");
        let stale = stale_one(&r, &snapshot);
        let outcome = update_local_copy(
            &r.local,
            &r.prod,
            &stale,
            &r.conflicts,
            &AtomicBool::new(false),
        )
        .unwrap();
        assert!(matches!(outcome, Outcome::Conflict(_)));
        assert_eq!(
            read(&r.local.join("Textures/new"), "staging/old_notes.txt"),
            b"my notes"
        );
    }

    #[test]
    fn a_name_collision_changes_nothing() {
        let r = roots();
        // The name rule would take this onto a file that is already there.
        let mut step = record("op", "old", "new");
        step.files = vec![fm(
            "staging/textures/old_a.png",
            Some("staging/textures/new_b.png"),
        )];
        let snapshot2 = snapshot(vec![step]);
        write(&r.local, "Textures/old/staging/textures/old_a.png", b"a");
        write(&r.local, "Textures/old/staging/textures/new_b.png", b"b");
        let stale = stale_one(&r, &snapshot2);
        let err = update_local_copy(
            &r.local,
            &r.prod,
            &stale,
            &r.conflicts,
            &AtomicBool::new(false),
        )
        .unwrap_err();
        assert!(format!("{err:#}").contains("already exists"));
        assert_eq!(
            read(&r.local.join("Textures/old"), "staging/textures/new_b.png"),
            b"b"
        );
        assert_eq!(
            read(&r.local.join("Textures/old"), "staging/textures/old_a.png"),
            b"a"
        );
        assert!(load_conflicts(&r.conflicts).is_empty());
    }

    #[cfg(windows)]
    #[test]
    fn only_files_directly_in_staging_and_staging_textures_are_renamed_or_marked() {
        let r = roots();
        let snapshot = snapshot(vec![with_blend("old", "new", b"old blend")]);
        write(&r.local, "Textures/old/staging/old.blend", b"old blend");
        write(
            &r.local,
            "Textures/old/staging/textures/old_diff.png",
            b"diff",
        );
        write(&r.local, "Textures/old/work/old_notes.png", b"work");
        write(&r.local, "Textures/old/old_cover.png", b"root");
        write(&r.local, "Textures/old/staging/deeper/old_x.png", b"deep");
        write(&r.prod, "Textures/new/staging/new.blend", b"new blend");
        let stale = stale_one(&r, &snapshot);
        update_local_copy(
            &r.local,
            &r.prod,
            &stale,
            &r.conflicts,
            &AtomicBool::new(false),
        )
        .unwrap();
        let dir = r.local.join("Textures/new");
        assert_eq!(read(&dir, "staging/textures/new_diff.png"), b"diff");
        assert_eq!(read(&dir, "work/old_notes.png"), b"work");
        assert_eq!(read(&dir, "old_cover.png"), b"root");
        assert_eq!(read(&dir, "staging/deeper/old_x.png"), b"deep");
        // None of those hold a marker either.
        let marker = Conflict {
            page_id: "page-1".into(),
            asset_type: "textures".into(),
            new_slug: "new".into(),
            old_slugs: vec!["old".into()],
        };
        assert!(!marker.active(&r.local));
        write(&r.local, "Textures/new/staging/old_late.png", b"late");
        assert!(marker.active(&r.local));
    }

    #[test]
    fn a_rename_resolved_by_hand_or_moving_a_primary_file_unaccounted_for_is_a_conflict() {
        for variant in 0..3 {
            let r = roots();
            let mut rec = with_blend("old", "new", b"old blend");
            match variant {
                0 => rec.resolved_by_hand = Some(true),
                1 => rec.rewritten.clear(),
                _ => {
                    // Imported journal rows only carry primary renames and stay as they are.
                    rec.rewritten.clear();
                    rec.source = Some("phase-import".into());
                }
            }
            let snapshot = snapshot(vec![rec]);
            write(&r.local, "Textures/old/staging/old.blend", b"old blend");
            write(
                &r.local,
                "Textures/old/staging/textures/old_diff.png",
                b"diff",
            );
            write(&r.prod, "Textures/new/staging/new.blend", b"new blend");
            let stale = stale_one(&r, &snapshot);
            let outcome = update_local_copy(
                &r.local,
                &r.prod,
                &stale,
                &r.conflicts,
                &AtomicBool::new(false),
            )
            .unwrap();
            let dir = r.local.join("Textures/new");
            if variant < 2 {
                assert!(matches!(outcome, Outcome::Conflict(_)), "variant {variant}");
                assert!(dir.join("staging/old.blend").exists());
                assert!(dir.join("staging/textures/old_diff.png").exists());
            } else {
                assert!(
                    matches!(outcome, Outcome::Updated { .. }),
                    "variant {variant}"
                );
                assert!(dir.join("staging/new.blend").exists());
            }
        }
    }

    #[test]
    fn an_interrupted_update_is_put_back_before_the_next_one_and_ambiguity_stops() {
        let r = roots();
        let snapshot = snapshot(vec![with_blend("old", "new", b"old blend")]);
        let old = r.local.join("Textures/old");
        write(&r.local, "Textures/old/staging/old.blend", b"old blend");
        write(
            &r.local,
            "Textures/old/staging/textures/old_diff.png",
            b"diff",
        );
        write(&r.prod, "Textures/new/staging/new.blend", b"new blend");
        // As left by a crash after the first file was moved aside.
        let journal = serde_json::json!([
            ["staging/old.blend", "staging/old.blend.phase-rename"],
            [
                "staging/textures/old_diff.png",
                "staging/textures/old_diff.png.phase-rename"
            ]
        ]);
        fs::write(old.join(JOURNAL), journal.to_string()).unwrap();
        fs::rename(
            old.join("staging/old.blend"),
            old.join("staging/old.blend.phase-rename"),
        )
        .unwrap();
        let stale = stale_one(&r, &snapshot);
        assert!(stale.interrupted);

        // Both names of one move exist: ambiguous, so it stops and touches nothing.
        write(&r.local, "Textures/old/staging/old.blend", b"edited since");
        let err = update_local_copy(
            &r.local,
            &r.prod,
            &stale,
            &r.conflicts,
            &AtomicBool::new(false),
        )
        .unwrap_err();
        assert!(format!("{err:#}").contains("both"), "{err:#}");
        assert_eq!(
            read(&r.local, "Textures/old/staging/old.blend.phase-rename"),
            b"old blend"
        );
        fs::remove_file(old.join("staging/old.blend")).unwrap();

        let outcome = update_local_copy(
            &r.local,
            &r.prod,
            &stale,
            &r.conflicts,
            &AtomicBool::new(false),
        )
        .unwrap();
        assert!(matches!(outcome, Outcome::Updated { .. }));
        let dir = r.local.join("Textures/new");
        assert_eq!(read(&dir, "staging/new.blend"), b"new blend");
        assert!(!dir.join(JOURNAL).exists());
        assert!(!dir.join("staging/old.blend.phase-rename").exists());
    }

    #[test]
    fn a_fresh_log_gates_the_update() {
        let r = roots();
        let snapshot_then = snapshot(vec![record("op1", "old", "new")]);
        write(&r.local, "Textures/old/staging/old.blend", b"x");
        let stale = stale_one(&r, &snapshot_then);
        assert!(guard_update(Ok(&snapshot_then), &stale).is_ok());
        assert!(guard_update(Err("offline"), &stale)
            .unwrap_err()
            .contains("offline"));
        let mut pending = record("op2", "new", "newer");
        pending.state = "in_progress".into();
        pending.pending = true;
        let mut now = snapshot_then.clone();
        now.merge(Response {
            cursor: 2,
            renames: vec![pending],
        });
        assert!(guard_update(Ok(&now), &stale)
            .unwrap_err()
            .contains("in progress"));
        let mut later = snapshot_then.clone();
        later.merge(Response {
            cursor: 2,
            renames: vec![record("op2", "new", "newer")],
        });
        assert!(guard_update(Ok(&later), &stale)
            .unwrap_err()
            .contains("changed"));
    }

    #[test]
    fn an_unreadable_pending_row_fails_the_whole_response() {
        let bad = |pending: bool| {
            serde_json::from_value::<Response>(serde_json::json!({
                "cursor": 1,
                "renames": [{"operation_id": 5, "pending": pending}]
            }))
        };
        assert!(bad(true).is_err());
        assert!(bad(false).unwrap().renames.is_empty());
    }

    #[test]
    fn a_failure_part_way_puts_everything_back_under_the_old_names() {
        use std::os::windows::fs::OpenOptionsExt;
        let r = roots();
        let mut step = record("op", "old", "new");
        step.files = Vec::new();
        let snapshot = snapshot(vec![step]);
        for name in ["old_a.png", "old_b.png", "old_c.png"] {
            write(
                &r.local,
                &format!("Textures/old/staging/{name}"),
                name.as_bytes(),
            );
        }
        // Nothing may move a file that is held open exclusively.
        let held = fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(r.local.join("Textures/old/staging/old_b.png"))
            .unwrap();
        let stale = stale_one(&r, &snapshot);
        let err = update_local_copy(
            &r.local,
            &r.prod,
            &stale,
            &r.conflicts,
            &AtomicBool::new(false),
        )
        .unwrap_err();
        let text = format!("{err:#}");
        assert!(text.contains("every file was put back"), "{text}");
        assert!(!text.contains("HAT"));
        drop(held);
        let dir = r.local.join("Textures/old");
        for name in ["old_a.png", "old_b.png", "old_c.png"] {
            assert_eq!(read(&dir, &format!("staging/{name}")), name.as_bytes());
        }
        assert_eq!(
            fs::read_dir(dir.join("staging")).unwrap().count(),
            3,
            "no temporary names left"
        );
        assert!(!r.local.join("Textures/new").exists());
        assert!(load_conflicts(&r.conflicts).is_empty());
    }
}

/// `(year, month, day)` for a count of days since 1970-01-01 (Howard Hinnant's algorithm).
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let day_of_era = z - era * 146_097;
    let year_of_era = (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let mp = (5 * day_of_year + 2) / 153;
    let day = (day_of_year - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let year = year_of_era + era * 400 + if month <= 2 { 1 } else { 0 };
    (year, month, day)
}
