//! A sandbox for trying the sort screen on real data without touching Prod or Notion.
//!
//! `phase.exe --playground E:\tmp\PHASE_playground` points every root at folders inside
//! that directory and reads Notion cards from JSON fixtures there instead of the API.
//! Every Notion write (a title rename, a status change) goes to those fixtures, never to
//! Notion. It uses its own config file, so the real roots and login are never saved over,
//! and card detection is off.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use anyhow::{anyhow, Context, Result};

use crate::notion::{AssetList, AssetStatus, StatusOption};

static DIR: OnceLock<Option<PathBuf>> = OnceLock::new();

/// Read `--playground <dir>` from the command line. Call once, before anything else.
pub fn init_from_args() {
    let mut args = std::env::args().skip(1);
    let mut dir = None;
    while let Some(arg) = args.next() {
        if arg == "--playground" {
            dir = args.next().map(PathBuf::from);
        } else if let Some(value) = arg.strip_prefix("--playground=") {
            dir = Some(PathBuf::from(value));
        }
    }
    let _ = DIR.set(dir);
}

/// Run this test process in a playground without the command line. The visual harness
/// uses it so the UI's Notion writes land in fixtures, never the API.
#[cfg(test)]
pub fn use_dir(dir: PathBuf) {
    let _ = DIR.set(Some(dir));
}

/// The playground directory, when PHASE is running in one.
pub fn dir() -> Option<&'static Path> {
    DIR.get().and_then(|dir| dir.as_deref())
}

/// Point every root at the playground.
pub fn apply_roots(config: &mut crate::config::Config) {
    let Some(dir) = dir() else {
        return;
    };
    config.ingest_root = dir.join("_INGEST");
    config.prod_root = dir.join("Assets");
    config.local_root = dir.join("Local");
    config.archive_root = dir.join("Archive");
    // Nothing here logs in, but the rest of PHASE wants a usable token to exist.
    config.auth_issuer = crate::auth::ISSUER.into();
    config.auth_access_token = "playground".into();
    config.auth_refresh_token = "playground".into();
    config.auth_expires_at = Some(u64::MAX / 2);
}

fn fixture_path(dir: &Path, asset_type: &str) -> PathBuf {
    dir.join("notion").join(format!("{asset_type}.json"))
}

pub fn load_fixture(asset_type: &str) -> Result<AssetList> {
    let dir = dir().ok_or_else(|| anyhow!("not in a playground"))?;
    let path = fixture_path(dir, asset_type);
    if !path.exists() {
        return Ok(AssetList {
            assets: Vec::new(),
            statuses: Vec::new(),
        });
    }
    let text = std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
    serde_json::from_str(&text).with_context(|| format!("parsing {}", path.display()))
}

/// The rename log admin would serve, from `<dir>\notion\renames.json` (same shape as
/// `GET api/phase/renames`). No file means no renames.
pub fn load_renames() -> Result<crate::rename::Response> {
    let dir = dir().ok_or_else(|| anyhow!("not in a playground"))?;
    let path = dir.join("notion").join("renames.json");
    if !path.exists() {
        return Ok(crate::rename::Response::default());
    }
    let text = std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
    serde_json::from_str(&text).with_context(|| format!("parsing {}", path.display()))
}

fn save_fixture(asset_type: &str, list: &AssetList) -> Result<()> {
    let dir = dir().ok_or_else(|| anyhow!("not in a playground"))?;
    let path = fixture_path(dir, asset_type);
    std::fs::create_dir_all(path.parent().unwrap())?;
    crate::config::save_text_atomically(&path, &serde_json::to_string_pretty(list)?)
}

/// Apply `change` to whichever fixture holds `page_id`.
fn edit_page(page_id: &str, change: impl Fn(&mut crate::notion::Asset, &[StatusOption])) -> Result<()> {
    for asset_type in ["hdris", "textures", "models"] {
        let mut list = load_fixture(asset_type)?;
        let statuses = list.statuses.clone();
        if let Some(asset) = list.assets.iter_mut().find(|asset| asset.page_id == page_id) {
            change(asset, &statuses);
            return save_fixture(asset_type, &list);
        }
    }
    Err(anyhow!("no playground card {page_id}"))
}

pub fn rename_page_title(page_id: &str, new_title: &str) -> Result<()> {
    log::info!("Playground: renaming {page_id} to {new_title}");
    edit_page(page_id, |asset, _| {
        asset.slug = new_title.to_string();
        asset
            .properties
            .insert("Name".into(), serde_json::Value::String(new_title.to_string()));
    })
}

pub fn update_page_status(page_id: &str, status: &StatusOption) -> Result<()> {
    log::info!("Playground: setting {page_id} to {}", status.name);
    edit_page(page_id, |asset, _| {
        asset.status = Some(AssetStatus {
            id: status.id.clone(),
            name: status.name.clone(),
            color: status.color.clone(),
            group: status.group,
            sort_order: status.sort_order,
        });
    })
}

/// Write the playground's Notion fixtures from PHASE's own read-only Notion cache, plus
/// the synthetic cards the playground exists to exercise, and the one pre-existing asset
/// folder. Re-running it resets the fixtures.
///
/// `cargo test --release seed_playground_fixtures -- --ignored --nocapture`, with
/// `PHASE_PLAYGROUND` pointing at the playground (default `E:\tmp\PHASE_playground`) and
/// optionally `PHASE_SORT_EVAL_CREATED` filling creation times the cache predates.
#[cfg(test)]
mod seed {
    use super::*;
    use crate::notion::{Asset, StatusGroup};

    fn synthetic(template: &Asset, page_id: &str, slug: &str, created: &str) -> Asset {
        Asset {
            page_id: page_id.into(),
            slug: slug.into(),
            url: String::new(),
            created_time: Some(created.into()),
            properties: Default::default(),
            ..template.clone()
        }
    }

    #[test]
    #[ignore = "writes the playground's fixtures"]
    fn seed_playground_fixtures() {
        let dir = std::env::var("PHASE_PLAYGROUND")
            .map(PathBuf::from)
            .unwrap_or_else(|_| PathBuf::from(r"E:\tmp\PHASE_playground"));
        let created: std::collections::HashMap<String, String> = std::env::var("PHASE_SORT_EVAL_CREATED")
            .ok()
            .and_then(|path| std::fs::read_to_string(path).ok())
            .and_then(|text| serde_json::from_str::<std::collections::HashMap<String, serde_json::Value>>(&text).ok())
            .map(|map| {
                map.into_iter()
                    .filter_map(|(id, value)| Some((id, value["created"].as_str()?.to_string())))
                    .collect()
            })
            .unwrap_or_default();
        std::fs::create_dir_all(dir.join("notion")).unwrap();
        for (name, cache) in [("hdris", "hdris"), ("textures", "textures"), ("models", "models")] {
            let mut list: AssetList = crate::cache::load(cache).unwrap_or(AssetList {
                assets: Vec::new(),
                statuses: Vec::new(),
            });
            for asset in &mut list.assets {
                if asset.created_time.is_none() {
                    asset.created_time = created.get(&asset.page_id).cloned();
                }
            }
            let template = list
                .assets
                .iter()
                .find(|asset| asset.status.as_ref().is_some_and(|s| s.group == StatusGroup::ToDo))
                .or(list.assets.first())
                .cloned();
            if let Some(template) = template {
                match name {
                    // A model with the slug an HDRI card fixes to: that sort must be blocked.
                    "models" => list.assets.push(synthetic(&template, "playground-model-clash", "commando_kelder", "2026-01-01T00:00:00.000Z")),
                    // Two To-do cards that fix to the same name.
                    "hdris" => list.assets.push(synthetic(&template, "playground-aerial-clash", "tankwa_sunrise_aerial", "2026-09-11T14:30:00.000Z")),
                    _ => {}
                }
            }
            let path = fixture_path(&dir, name);
            crate::config::save_text_atomically(&path, &serde_json::to_string_pretty(&list).unwrap()).unwrap();
            println!("wrote {} ({} cards)", path.display(), list.assets.len());
        }
        let existing = dir.join("Assets").join("HDRIs").join("onze_rust_sunrise").join("raw");
        std::fs::create_dir_all(&existing).unwrap();
        for name in ["EARLIER_1.NEF", "EARLIER_2.NEF", "EARLIER_3.NEF"] {
            std::fs::write(existing.join(name), b"placeholder from an earlier sort").unwrap();
        }
        for sub in ["staging", "work"] {
            std::fs::create_dir_all(existing.parent().unwrap().join(sub)).unwrap();
        }
        println!("wrote {}", existing.display());
    }
}
