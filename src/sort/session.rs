//! What the person has done on the sort screen, and the undo history of it.
//!
//! Connections, splits and merges, set-asides and clock corrections are all remembered by
//! file identity, so they survive closing PHASE (the whole point: an afternoon of sorting
//! must not be lost to a restart) and survive the tree being rebuilt around them.

use std::collections::BTreeSet;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use super::group::{NodeKey, Overrides, Tree};
use super::{FileId, SortFile};

/// Who made a connection, which decides how it is drawn and whether anything may undo it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Origin {
    /// Drawn by a person.
    Human,
    /// Made by the matcher when the screen opened, before anyone looked.
    Auto,
    /// Proposed by the matcher and accepted in the suggestions dialog.
    Accepted,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Connection {
    pub node: NodeKey,
    pub page_id: String,
    pub origin: Origin,
    /// The node's last file, kept up to date by [`SortSession::reconcile`]. A node is known
    /// by its first file, so when a sort is interrupted after moving the first few, this is
    /// how the connection finds the files still waiting.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last: Option<FileId>,
}

/// Everything undoable.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SortSession {
    #[serde(default)]
    pub connections: Vec<Connection>,
    #[serde(default)]
    pub overrides: Overrides,
    /// Files set aside: shown apart, and marked as not needing sorting when a sort runs.
    #[serde(default)]
    pub ignored: BTreeSet<FileId>,
    /// Pairs someone removed. The matcher does not offer them again, or a rerun would
    /// keep putting back a connection the person just took away.
    #[serde(default)]
    pub dismissed: BTreeSet<(NodeKey, String)>,
    /// Proposed splits someone unticked, by where the cut would go.
    #[serde(default)]
    pub declined_splits: BTreeSet<FileId>,
}

impl SortSession {
    pub fn connected(&self, node: &NodeKey, page_id: &str) -> bool {
        self.connections.iter().any(|c| &c.node == node && c.page_id == page_id)
    }

    pub fn connect(&mut self, node: NodeKey, page_id: String, origin: Origin) {
        if !self.connected(&node, &page_id) {
            self.dismissed.remove(&(node.clone(), page_id.clone()));
            self.connections.push(Connection {
                node,
                page_id,
                origin,
                last: None,
            });
        }
    }

    pub fn disconnect(&mut self, node: &NodeKey, page_id: &str) {
        let before = self.connections.len();
        self.connections.retain(|c| !(&c.node == node && c.page_id == page_id));
        if self.connections.len() != before {
            self.dismissed.insert((node.clone(), page_id.to_string()));
        }
    }

    /// The cards a node's files are going to: its own connections, or its session's when
    /// it has none (a set's connections override its session's for its own files).
    pub fn cards_for(&self, tree: &Tree, node: &NodeKey) -> Vec<String> {
        let own: Vec<String> = self
            .connections
            .iter()
            .filter(|c| &c.node == node)
            .map(|c| c.page_id.clone())
            .collect();
        if !own.is_empty() {
            return own;
        }
        match (node, tree.session_of(node)) {
            (NodeKey::Set(_), Some(session)) => self
                .connections
                .iter()
                .filter(|c| c.node == session.key)
                .map(|c| c.page_id.clone())
                .collect(),
            _ => Vec::new(),
        }
    }

    /// After the tree has been rebuilt from `files`: keep each connection on the node that
    /// now holds its files. A set that became the only set of its session is now the
    /// session (and the other way round). A node whose first files have left, because a
    /// sort was interrupted part way through it, is followed to the rest by its last file.
    /// Anything else that no longer exists (a set merged into another) is dropped.
    pub fn reconcile(&mut self, tree: &Tree, files: &[SortFile]) {
        let mut kept = Vec::new();
        for connection in self.connections.drain(..) {
            let first = connection.node.first().clone();
            let node = if tree.contains(&connection.node) {
                Some(connection.node.clone())
            } else if let Some(node) = [NodeKey::Session(first.clone()), NodeKey::Set(first.clone())]
                .into_iter()
                .find(|candidate| tree.contains(candidate))
            {
                Some(node)
            } else if !files.iter().any(|file| file.id == first) {
                connection.last.as_ref().and_then(|last| node_holding(tree, files, &connection.node, last))
            } else {
                None
            };
            if let Some(node) = node {
                if !kept.iter().any(|c: &Connection| c.node == node && c.page_id == connection.page_id) {
                    let last = tree.node_files(&node).last().map(|&index| files[index].id.clone());
                    kept.push(Connection { node, last, ..connection });
                }
            }
        }
        self.connections = kept;
    }
}

/// The node of the same kind as `was` that holds `file`: its session, or its set (which is
/// the session when that has only one).
fn node_holding(tree: &Tree, files: &[SortFile], was: &NodeKey, file: &FileId) -> Option<NodeKey> {
    let index = files.iter().position(|f| &f.id == file)?;
    for session in &tree.sessions {
        for set in &session.sets {
            if set.files().any(|i| i == index) {
                return Some(match was {
                    NodeKey::Set(_) if session.sets.len() > 1 => set.key.clone(),
                    _ => session.key.clone(),
                });
            }
        }
    }
    None
}

/// How many steps back Ctrl+Z can go.
const HISTORY_LIMIT: usize = 200;

/// Undo and redo, as whole snapshots: a session is a few kilobytes, and snapshots cannot
/// get out of step with the thing they restore the way inverse operations can.
#[derive(Debug, Default)]
pub struct History {
    undo: Vec<SortSession>,
    redo: Vec<SortSession>,
}

impl History {
    /// Call before changing `current`, with its state as it was.
    pub fn record(&mut self, before: &SortSession) {
        self.undo.push(before.clone());
        if self.undo.len() > HISTORY_LIMIT {
            self.undo.remove(0);
        }
        self.redo.clear();
    }

    pub fn can_undo(&self) -> bool {
        !self.undo.is_empty()
    }

    pub fn can_redo(&self) -> bool {
        !self.redo.is_empty()
    }

    pub fn undo(&mut self, current: &mut SortSession) -> bool {
        let Some(previous) = self.undo.pop() else {
            return false;
        };
        self.redo.push(std::mem::replace(current, previous));
        true
    }

    pub fn redo(&mut self, current: &mut SortSession) -> bool {
        let Some(next) = self.redo.pop() else {
            return false;
        };
        self.undo.push(std::mem::replace(current, next));
        true
    }
}

/// Where the session is kept: this PC only. Sorting is one person's afternoon; sharing a
/// half-made set of connections across the team would only cause surprises.
pub fn session_path() -> Option<PathBuf> {
    // Tests never touch the real one; a test that wants persistence names its own file.
    if cfg!(test) {
        return std::env::var_os("PHASE_SORT_SESSION_FILE").map(PathBuf::from);
    }
    let name = if crate::playground::dir().is_some() {
        "sort_session.playground.json"
    } else {
        "sort_session.json"
    };
    crate::config::app_dir().ok().map(|dir| dir.join(name))
}

pub fn load() -> SortSession {
    session_path()
        .and_then(|path| std::fs::read_to_string(path).ok())
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default()
}

pub fn save(session: &SortSession) {
    let Some(path) = session_path() else {
        return;
    };
    match serde_json::to_string(session) {
        Ok(text) => {
            if let Err(err) = crate::config::save_text_atomically(&path, &text) {
                log::warn!("Could not save the sort session: {err}");
            }
        }
        Err(err) => log::warn!("Could not serialise the sort session: {err}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sort::group::build;
    use crate::sort::group::tests::Camera;

    fn key(rel: &str) -> NodeKey {
        NodeKey::Session(FileId {
            card: "A".into(),
            rel: rel.into(),
        })
    }

    #[test]
    fn undo_and_redo_walk_back_and_forth() {
        let mut session = SortSession::default();
        let mut history = History::default();
        history.record(&session);
        session.connect(key("a"), "card".into(), Origin::Human);
        history.record(&session);
        session.connect(key("b"), "card".into(), Origin::Human);

        assert!(history.undo(&mut session));
        assert_eq!(session.connections.len(), 1);
        assert!(history.undo(&mut session));
        assert!(session.connections.is_empty());
        assert!(!history.undo(&mut session));
        assert!(history.redo(&mut session));
        assert!(history.redo(&mut session));
        assert_eq!(session.connections.len(), 2);
        assert!(!history.can_redo());
    }

    #[test]
    fn a_new_change_after_undoing_drops_the_redo_trail() {
        let mut session = SortSession::default();
        let mut history = History::default();
        history.record(&session);
        session.connect(key("a"), "card".into(), Origin::Human);
        history.undo(&mut session);
        history.record(&session);
        session.connect(key("b"), "card".into(), Origin::Human);
        assert!(!history.can_redo());
    }

    #[test]
    fn a_removed_auto_connection_is_remembered_as_dismissed() {
        let mut session = SortSession::default();
        session.connect(key("a"), "card".into(), Origin::Auto);
        session.disconnect(&key("a"), "card");
        assert!(session.dismissed.contains(&(key("a"), "card".into())));
        // Reconnecting by hand clears it again.
        session.connect(key("a"), "card".into(), Origin::Human);
        assert!(session.dismissed.is_empty());
    }

    #[test]
    fn connections_follow_their_files_through_a_rebuild() {
        let mut nikon = Camera::nikon("A");
        nikon.pano(0.0, 20, 4.5);
        let files = nikon.files.clone();
        let plain = build(&files, &Overrides::default());
        let session_key = plain.sessions[0].key.clone();

        // Connected as a session, then split: the session still exists and keeps it.
        let mut session = SortSession::default();
        session.connect(session_key.clone(), "card".into(), Origin::Human);
        let mut overrides = Overrides::default();
        overrides.cuts.insert(files[50].id.clone());
        let split = build(&files, &overrides);
        session.reconcile(&split, &files);
        assert_eq!(session.connections[0].node, session_key);

        // A connection made to the first of two sets becomes the session's once the split
        // is undone and that set is the only one again.
        let first_set = split.sessions[0].sets[0].key.clone();
        let mut on_set = SortSession::default();
        on_set.connect(first_set, "card".into(), Origin::Human);
        on_set.reconcile(&plain, &files);
        assert_eq!(on_set.connections[0].node, session_key);

        // A connection to the second set is dropped with it.
        let second_set = split.sessions[0].sets[1].key.clone();
        let mut gone = SortSession::default();
        gone.connect(second_set, "card".into(), Origin::Human);
        gone.reconcile(&plain, &files);
        assert!(gone.connections.is_empty());
    }

    #[test]
    fn a_connection_follows_the_files_an_interrupted_sort_left_behind() {
        let mut nikon = Camera::nikon("A");
        nikon.pano(0.0, 20, 4.5);
        let files = nikon.files.clone();
        let tree = build(&files, &Overrides::default());
        let mut session = SortSession::default();
        session.connect(tree.sessions[0].key.clone(), "card".into(), Origin::Human);
        session.reconcile(&tree, &files);

        // The first 30 files were moved before the run was killed.
        let left = files[30..].to_vec();
        let rest = build(&left, &Overrides::default());
        session.reconcile(&rest, &left);
        assert_eq!(session.connections.len(), 1);
        assert_eq!(session.connections[0].node, rest.sessions[0].key);
        assert_eq!(session.connections[0].last, Some(files[99].id.clone()));
    }

    #[test]
    fn a_set_without_its_own_connection_goes_where_its_session_goes() {
        let mut nikon = Camera::nikon("A");
        nikon.pano(0.0, 20, 4.5);
        let files = nikon.files.clone();
        let mut overrides = Overrides::default();
        overrides.cuts.insert(files[50].id.clone());
        let tree = build(&files, &overrides);
        let (whole, first, second) = (
            tree.sessions[0].key.clone(),
            tree.sessions[0].sets[0].key.clone(),
            tree.sessions[0].sets[1].key.clone(),
        );
        let mut session = SortSession::default();
        session.connect(whole, "camp".into(), Origin::Human);
        session.connect(second.clone(), "clubhouse".into(), Origin::Human);
        assert_eq!(session.cards_for(&tree, &first), vec!["camp".to_string()]);
        assert_eq!(session.cards_for(&tree, &second), vec!["clubhouse".to_string()]);
    }
}
