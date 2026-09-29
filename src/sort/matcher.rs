//! Matching groups of photos to the To-do cards they belong to.
//!
//! Every piece of evidence is a separate term with its own weight and its own sentence of
//! explanation, so the person can see *why* a pair was proposed. Weights and thresholds
//! were set by replaying the first trip against the photographers' own pre-sort.
//!
//! What was measured:
//!
//! - **Creation time is the strongest signal.** About a third of the cards were made on
//!   the spot, within minutes of the last frame. The rest were made in evening batches,
//!   and inside a batch the cards follow one camera's shooting order.
//! - **Everything else is supporting:** whether the camera flies, whether the set is
//!   bracketed, GPS where both sides have it, and whether a "sunrise" in the name matches
//!   where the sun actually was.
//!
//! A pair is only proposed when it is clearly the best for *both* the node and the card.
//! The algorithm never changes a connection someone made: it only fills gaps.

use std::collections::{BTreeSet, HashMap};

use super::group::{summarize, NodeKey, Tree};
use super::solar::{self, TimeWord};
use super::SortFile;
use crate::notion::AssetList;
use crate::ui::AssetType;

/// Below this total a pair is never proposed.
pub const PROPOSE_SCORE: f64 = 5.0;
/// ...and it must beat the next best, on both sides, by this much.
pub const PROPOSE_MARGIN: f64 = 2.5;

/// Cards made within this long of each other were made in one sitting.
pub const BATCH_GAP: i64 = 15 * 60;

/// A ground set this short, shot during a flight, is the sun (or lamp) for that flight.
pub const SUN_SHOT_MAX_BRACKETS: usize = 6;
/// ...where "during" allows this much either side.
pub const SUN_SHOT_WINDOW: f64 = 10.0 * 60.0;

/// A To-do card, reduced to what matching looks at.
#[derive(Debug, Clone)]
pub struct Card {
    pub page_id: String,
    pub title: String,
    pub asset_type: AssetType,
    /// UTC seconds.
    pub created: Option<i64>,
    pub gps: Option<(f64, f64)>,
    pub aerial: bool,
    pub words: Vec<TimeWord>,
    pub author: String,
}

impl Card {
    pub fn from_asset(asset: &crate::notion::Asset, asset_type: AssetType) -> Self {
        let lower = asset.slug.to_lowercase();
        let tokens: Vec<&str> = lower
            .split(|c: char| !c.is_ascii_alphanumeric())
            .filter(|token| !token.is_empty())
            .collect();
        let aerial = tokens.iter().any(|token| matches!(*token, "drone" | "aerial"))
            || asset.vault().is_some_and(|vault| vault.to_lowercase().contains("aerial"));
        Card {
            page_id: asset.page_id.clone(),
            title: asset.slug.clone(),
            asset_type,
            created: asset.created_time.as_deref().and_then(super::parse_iso_utc),
            gps: asset
                .properties
                .get("GPS")
                .and_then(|value| value.as_str())
                .and_then(parse_gps),
            aerial,
            words: tokens.iter().filter_map(|token| TimeWord::parse(token)).collect(),
            author: crate::ui::asset_author_source(asset),
        }
    }
}

/// The cards sorting offers: To-do HDRIs and textures, less pure skies (which are not
/// shot as ingestable datasets; Notion's own "Pureskies" view filters the same way).
pub fn to_do_cards(lists: &[(AssetType, &AssetList)]) -> Vec<Card> {
    let mut cards: Vec<Card> = lists
        .iter()
        .filter(|(asset_type, _)| matches!(asset_type, AssetType::Hdris | AssetType::Textures))
        .flat_map(|(asset_type, list)| {
            list.assets
                .iter()
                .filter(|asset| {
                    asset
                        .status
                        .as_ref()
                        .is_some_and(|status| status.group == crate::notion::StatusGroup::ToDo)
                })
                .filter(|asset| !asset.slug.to_lowercase().ends_with("_puresky"))
                .map(move |asset| Card::from_asset(asset, *asset_type))
        })
        .collect();
    cards.sort_by(|a, b| a.created.cmp(&b.created).then_with(|| a.title.cmp(&b.title)));
    cards
}

/// `-32.3516, 18.9885`, or `32°20′46.42″S 19°00′48.11″E`, as people type them into Notion.
pub fn parse_gps(text: &str) -> Option<(f64, f64)> {
    let numbers: Vec<f64> = text
        .split(|c: char| !(c.is_ascii_digit() || c == '.' || c == '-'))
        .filter(|part| !part.is_empty() && *part != "-" && *part != ".")
        .filter_map(|part| part.parse().ok())
        .collect();
    let upper = text.to_uppercase();
    let (lat, lon) = if text.contains('°') && numbers.len() >= 6 {
        let degrees = |d: f64, m: f64, s: f64| d.abs() + m / 60.0 + s / 3600.0;
        let mut lat = degrees(numbers[0], numbers[1], numbers[2]);
        let mut lon = degrees(numbers[3], numbers[4], numbers[5]);
        // The hemisphere letters follow each coordinate.
        let letters: Vec<char> = upper.chars().filter(|c| matches!(c, 'N' | 'S' | 'E' | 'W')).collect();
        if letters.first() == Some(&'S') {
            lat = -lat;
        }
        if letters.get(1) == Some(&'W') {
            lon = -lon;
        }
        (lat, lon)
    } else if numbers.len() >= 2 {
        (numbers[0], numbers[1])
    } else {
        return None;
    };
    (lat.abs() <= 90.0 && lon.abs() <= 180.0).then_some((lat, lon))
}

fn distance_m(a: (f64, f64), b: (f64, f64)) -> f64 {
    let (la1, lo1, la2, lo2) = (a.0.to_radians(), a.1.to_radians(), b.0.to_radians(), b.1.to_radians());
    let h = ((la2 - la1) / 2.0).sin().powi(2) + la1.cos() * la2.cos() * ((lo2 - lo1) / 2.0).sin().powi(2);
    2.0 * 6_371_000.0 * h.sqrt().min(1.0).asin()
}

/// A connectable group, reduced to what matching looks at.
#[derive(Debug, Clone)]
pub struct NodeInfo {
    pub key: NodeKey,
    pub parent: Option<NodeKey>,
    pub body: usize,
    pub aerial: bool,
    pub t0: f64,
    pub t1: f64,
    pub zone: i32,
    pub files: usize,
    pub brackets: usize,
    pub bracketed: bool,
    pub gps: Option<(f64, f64)>,
    /// GPS from any camera near this time, for placing the sun when this one has none.
    pub nearby_gps: Option<(f64, f64)>,
}

fn median_gps<'a>(files: &[SortFile], members: impl Iterator<Item = &'a usize>) -> Option<(f64, f64)> {
    let mut lats = Vec::new();
    let mut lons = Vec::new();
    for index in members {
        let shot = &files[*index].shot;
        if let (Some(lat), Some(lon)) = (shot.latitude, shot.longitude) {
            lats.push(lat);
            lons.push(lon);
        }
    }
    if lats.len() < 3 {
        return None;
    }
    lats.sort_by(f64::total_cmp);
    lons.sort_by(f64::total_cmp);
    Some((lats[lats.len() / 2], lons[lons.len() / 2]))
}

/// Every connectable node of the tree.
pub fn nodes_of(tree: &Tree, files: &[SortFile]) -> Vec<NodeInfo> {
    let mut out = Vec::new();
    for session in &tree.sessions {
        let aerial = tree.bodies[session.body].aerial;
        let members: Vec<usize> = session.files().collect();
        let summary = summarize(session.brackets());
        out.push(NodeInfo {
            key: session.key.clone(),
            parent: None,
            body: session.body,
            aerial,
            t0: session.t0,
            t1: session.t1,
            zone: session.zone,
            files: summary.files,
            brackets: summary.brackets,
            bracketed: summary.bracketed,
            gps: median_gps(files, members.iter()),
            nearby_gps: None,
        });
        if session.sets.len() > 1 {
            for set in &session.sets {
                let members: Vec<usize> = set.files().collect();
                let summary = summarize(set.brackets.iter());
                out.push(NodeInfo {
                    key: set.key.clone(),
                    parent: Some(session.key.clone()),
                    body: session.body,
                    aerial,
                    t0: set.t0,
                    t1: set.t1,
                    zone: session.zone,
                    files: summary.files,
                    brackets: summary.brackets,
                    bracketed: summary.bracketed,
                    gps: median_gps(files, members.iter()),
                    nearby_gps: None,
                });
            }
        }
    }
    // Where the sun was needs a place; a drone flying the same morning knows it.
    let fixes: Vec<(f64, (f64, f64))> = out.iter().filter_map(|n| n.gps.map(|g| ((n.t0 + n.t1) / 2.0, g))).collect();
    for node in &mut out {
        let middle = (node.t0 + node.t1) / 2.0;
        node.nearby_gps = node.gps.or_else(|| {
            fixes
                .iter()
                .filter(|(t, _)| (t - middle).abs() < 12.0 * 3600.0)
                .min_by(|a, b| (a.0 - middle).abs().total_cmp(&(b.0 - middle).abs()))
                .map(|(_, g)| *g)
        });
    }
    out
}

/// One connection, as matching sees it.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Link {
    pub node: NodeKey,
    pub page_id: String,
}

/// A pair's total and the reasons behind it.
#[derive(Debug, Clone, PartialEq)]
pub struct Scored {
    pub score: f64,
    pub reasons: Vec<String>,
}

fn fmt_delay(minutes: f64) -> String {
    if minutes < 90.0 {
        format!("{} min", minutes.round().max(0.0) as i64)
    } else if minutes < 48.0 * 60.0 {
        format!("{} h", (minutes / 60.0).round() as i64)
    } else {
        format!("{} days", (minutes / 1440.0).round() as i64)
    }
}

/// The evidence for one pair, before anything learned from other connections. `None`
/// when the pair is ruled out outright.
pub fn base_score(node: &NodeInfo, card: &Card) -> Option<Scored> {
    let mut score = 0.0;
    let mut reasons = Vec::new();

    // A drone card needs drone photos, and a ground card ground ones. The exception is a
    // short ground set, which may be the sun shot taken for a flight.
    let sun_shot_sized = !node.aerial && node.brackets <= SUN_SHOT_MAX_BRACKETS;
    if card.aerial && !node.aerial && !sun_shot_sized {
        return None;
    }
    if !card.aerial && node.aerial {
        return None;
    }

    if card.asset_type == AssetType::Textures && node.bracketed {
        score -= 4.0;
        reasons.push("bracketed, for a texture".into());
    }
    if card.asset_type == AssetType::Hdris && !node.bracketed && node.files > 40 {
        score -= 3.0;
        reasons.push("fixed exposure, for an HDRI".into());
    }

    if let Some(created) = card.created {
        let created = created as f64;
        let before_start = (node.t0 - created) / 60.0;
        let after_end = (created - node.t1) / 60.0;
        if before_start > 15.0 {
            score -= 6.0;
            reasons.push(format!("card made {} before the first frame", fmt_delay(before_start)));
        } else if before_start > 0.0 {
            // Made while setting up. It happens, but a card for the previous shoot made
            // late is the likelier reading, so it counts for much less.
            score += 2.0 * (1.0 - before_start / 15.0);
            reasons.push(format!("card made {} before the first frame", fmt_delay(before_start)));
        } else {
            let on_the_spot = 5.0 * (-after_end.max(0.0) / 20.0).exp();
            score += on_the_spot;
            if after_end <= 0.0 {
                reasons.push("card made during the shoot".into());
            } else if on_the_spot >= 1.0 {
                reasons.push(format!("card made {} after", fmt_delay(after_end)));
            }
            if after_end > 0.0 && after_end < 48.0 * 60.0 {
                score += 1.0;
            } else if after_end < 5.0 * 24.0 * 60.0 {
                score += 0.5;
            } else {
                score -= 1.0;
            }
        }
    }

    if let (Some(a), Some(b)) = (card.gps, node.gps) {
        let d = distance_m(a, b);
        if d < 1000.0 {
            score += 4.0;
            reasons.push(format!("GPS {} m away", d.round()));
        } else if d < 3000.0 {
            score += 2.0;
            reasons.push(format!("GPS {:.1} km away", d / 1000.0));
        } else if d > 30_000.0 {
            score -= 4.0;
            reasons.push(format!("GPS {} km away", (d / 1000.0).round()));
        }
    }

    if !card.words.is_empty() {
        let place = node.nearby_gps.or(card.gps);
        let moments = [node.t0, (node.t0 + node.t1) / 2.0, node.t1];
        let fits = card.words.iter().any(|word| {
            moments.iter().any(|t| match place {
                Some((lat, lon)) => {
                    let (elevation, rising) = solar::position(lat, lon, *t);
                    word.fits(elevation, rising)
                }
                None => solar::fits_wall_clock(*word, (t + node.zone as f64) / 3600.0),
            })
        });
        if fits {
            score += 2.0;
            reasons.push("time of day fits".into());
        } else {
            score -= 3.0;
            reasons.push("time of day doesn't fit".into());
        }
    }

    Some(Scored { score, reasons })
}

/// Everything matching knows about the current connections.
pub struct Context<'a> {
    nodes: &'a [NodeInfo],
    cards: &'a [Card],
    by_key: HashMap<&'a NodeKey, usize>,
    by_page: HashMap<&'a str, usize>,
    /// Cards in creation order, and each card's place in it.
    created_order: Vec<usize>,
    order_index: HashMap<usize, usize>,
    /// Each body's finest nodes in capture order: sets where a session has them.
    leaves: HashMap<usize, Vec<usize>>,
    links: Vec<(usize, usize)>,
    taken_nodes: BTreeSet<usize>,
    taken_cards: BTreeSet<usize>,
}

impl<'a> Context<'a> {
    pub fn new(nodes: &'a [NodeInfo], cards: &'a [Card], links: &[Link]) -> Self {
        let by_key: HashMap<&NodeKey, usize> = nodes.iter().enumerate().map(|(i, n)| (&n.key, i)).collect();
        let by_page: HashMap<&str, usize> = cards.iter().enumerate().map(|(i, c)| (c.page_id.as_str(), i)).collect();
        let mut created_order: Vec<usize> = (0..cards.len()).filter(|i| cards[*i].created.is_some()).collect();
        created_order.sort_by_key(|i| (cards[*i].created, *i));
        let order_index = created_order.iter().enumerate().map(|(pos, card)| (*card, pos)).collect();
        let mut leaves: HashMap<usize, Vec<usize>> = HashMap::new();
        for (index, node) in nodes.iter().enumerate() {
            let has_children = nodes.iter().any(|other| other.parent.as_ref() == Some(&node.key));
            if !has_children {
                leaves.entry(node.body).or_default().push(index);
            }
        }
        for list in leaves.values_mut() {
            list.sort_by(|a, b| nodes[*a].t0.total_cmp(&nodes[*b].t0));
        }
        let mut context = Context {
            nodes,
            cards,
            by_key,
            by_page,
            created_order,
            order_index,
            leaves,
            links: Vec::new(),
            taken_nodes: BTreeSet::new(),
            taken_cards: BTreeSet::new(),
        };
        for link in links {
            context.add(link);
        }
        context
    }

    fn add(&mut self, link: &Link) {
        let (Some(node), Some(card)) = (self.by_key.get(&link.node).copied(), self.by_page.get(link.page_id.as_str()).copied()) else {
            return;
        };
        self.links.push((node, card));
        self.taken_cards.insert(card);
        self.taken_nodes.insert(node);
    }

    /// A node is spoken for when it, its session or one of its sets is connected.
    fn taken(&self, node: usize) -> bool {
        let key = &self.nodes[node].key;
        let parent = self.nodes[node].parent.as_ref();
        self.taken_nodes.iter().any(|other| {
            let other_node = &self.nodes[*other];
            *other == node || Some(&other_node.key) == parent || other_node.parent.as_ref() == Some(key)
        })
    }

    fn overlaps(&self, a: usize, b: usize) -> bool {
        let (na, nb) = (&self.nodes[a], &self.nodes[b]);
        a == b || nb.parent.as_ref() == Some(&na.key) || na.parent.as_ref() == Some(&nb.key)
    }

    /// Consistency with connections already made on the same camera: a batch of cards is
    /// made in shooting order, so a card made after another should hold later photos.
    fn order_term(&self, node: usize, card: usize) -> (f64, Option<String>) {
        let Some(created) = self.cards[card].created else {
            return (0.0, None);
        };
        let n = &self.nodes[node];
        let same: Vec<&(usize, usize)> = self
            .links
            .iter()
            .filter(|(other, other_card)| self.nodes[*other].body == n.body && self.cards[*other_card].created.is_some())
            .collect();
        if same.is_empty() {
            return (0.0, None);
        }
        let mut conflicts = 0;
        let (mut before, mut after) = (false, false);
        for (other, other_card) in same {
            let other_created = self.cards[*other_card].created.unwrap();
            let card_earlier = other_created < created;
            let photos_earlier = self.nodes[*other].t0 < n.t0;
            if card_earlier != photos_earlier {
                conflicts += 1;
            }
            before |= card_earlier;
            after |= !card_earlier;
        }
        match conflicts {
            0 if before && after => (2.0, Some("fits this camera's order".into())),
            0 => (0.5, None),
            n => (-1.5 * n.min(4) as f64, Some(format!("{n} out of order"))),
        }
    }

    /// The card made just before or after this one, in the same sitting, is connected to
    /// this camera, and this is that camera's next free node.
    fn batch_term(&self, node: usize, card: usize) -> (f64, Option<String>) {
        let Some(&position) = self.order_index.get(&card) else {
            return (0.0, None);
        };
        let created = self.cards[card].created.unwrap_or(0);
        let body = self.nodes[node].body;
        let Some(leaves) = self.leaves.get(&body) else {
            return (0.0, None);
        };
        let linked: HashMap<usize, usize> = self.links.iter().map(|(n, c)| (*c, *n)).collect();
        let mut score = 0.0;
        let mut reason = None;
        for step in [-1i64, 1] {
            let Some(mate_position) = position.checked_add_signed(step as isize) else {
                continue;
            };
            let Some(&mate) = self.created_order.get(mate_position) else {
                continue;
            };
            let mate_created = self.cards[mate].created.unwrap_or(0);
            if (mate_created - created).abs() > BATCH_GAP {
                continue;
            }
            let Some(&mate_node) = linked.get(&mate) else {
                continue;
            };
            if self.nodes[mate_node].body != body {
                continue;
            }
            // Where the mate's photos sit in this camera's order.
            let places: Vec<usize> = leaves
                .iter()
                .enumerate()
                .filter(|(_, leaf)| **leaf == mate_node || self.nodes[**leaf].parent.as_ref() == Some(&self.nodes[mate_node].key))
                .map(|(place, _)| place)
                .collect();
            let (Some(&first), Some(&last)) = (places.first(), places.last()) else {
                continue;
            };
            let next = if step == -1 {
                leaves[last + 1..].iter().copied().find(|leaf| !self.taken(*leaf))
            } else {
                leaves[..first].iter().rev().copied().find(|leaf| !self.taken(*leaf))
            };
            let Some(next) = next else {
                continue;
            };
            let matches = next == node || self.nodes[next].parent.as_ref() == Some(&self.nodes[node].key);
            if matches {
                score += 3.0;
                // By the name the screen shows, not the title Notion still has.
                let mate_title = super::slug::suggested_slug(&self.cards[mate].title);
                reason = Some(if step == -1 {
                    format!("next on this camera after {mate_title}")
                } else {
                    format!("just before {mate_title} on this camera")
                });
            }
        }
        (score, reason)
    }

    /// The full evidence for a pair, including what the existing connections imply.
    pub fn score(&self, node: usize, card: usize) -> Option<Scored> {
        let mut scored = base_score(&self.nodes[node], &self.cards[card])?;
        for (score, reason) in [self.order_term(node, card), self.batch_term(node, card)] {
            scored.score += score;
            scored.reasons.extend(reason);
        }
        Some(scored)
    }

    pub fn node_index(&self, key: &NodeKey) -> Option<usize> {
        self.by_key.get(key).copied()
    }

    pub fn card_index(&self, page_id: &str) -> Option<usize> {
        self.by_page.get(page_id).copied()
    }
}

/// Something the matcher wants to do.
#[derive(Debug, Clone, PartialEq)]
pub struct Proposal {
    pub node: NodeKey,
    pub page_id: String,
    pub score: f64,
    pub reasons: Vec<String>,
}

/// Every pair matching is confident about, given the connections already made.
///
/// Runs to a fixed point: each accepted pair is new evidence (the next card in a batch,
/// a flight's sun shot), so one confident connection can make its neighbours confident.
pub fn propose(nodes: &[NodeInfo], cards: &[Card], links: &[Link]) -> Vec<Proposal> {
    let mut context = Context::new(nodes, cards, links);
    let mut proposals = Vec::new();
    loop {
        let mut round: Vec<(f64, usize, usize, Vec<String>)> = Vec::new();
        let free_nodes: Vec<usize> = (0..nodes.len()).filter(|n| !context.taken(*n)).collect();
        let free_cards: Vec<usize> = (0..cards.len()).filter(|c| !context.taken_cards.contains(c)).collect();
        let mut table: HashMap<(usize, usize), Scored> = HashMap::new();
        for &node in &free_nodes {
            for &card in &free_cards {
                if let Some(scored) = context.score(node, card) {
                    table.insert((node, card), scored);
                }
            }
        }
        for &card in &free_cards {
            let mut candidates: Vec<(f64, usize)> = free_nodes
                .iter()
                .filter_map(|n| table.get(&(*n, card)).map(|s| (s.score, *n)))
                .collect();
            candidates.sort_by(|a, b| b.0.total_cmp(&a.0));
            let Some(&(best, mut chosen)) = candidates.first() else {
                continue;
            };
            // A session and its own set scoring the same: the session is the dataset.
            for &(score, node) in &candidates {
                if score >= best - 0.5 && context.overlaps(node, chosen) && nodes[node].files > nodes[chosen].files {
                    chosen = node;
                }
            }
            let chosen_score = table[&(chosen, card)].score;
            let rival_node = candidates
                .iter()
                .find(|(_, node)| !context.overlaps(*node, chosen))
                .map(|(score, _)| *score)
                .unwrap_or(f64::MIN);
            let rival_card = free_cards
                .iter()
                .filter(|other| **other != card)
                .filter_map(|other| table.get(&(chosen, *other)).map(|s| s.score))
                .fold(f64::MIN, f64::max);
            if chosen_score >= PROPOSE_SCORE
                && chosen_score - rival_node >= PROPOSE_MARGIN
                && chosen_score - rival_card >= PROPOSE_MARGIN
            {
                round.push((chosen_score, chosen, card, table[&(chosen, card)].reasons.clone()));
            }
        }

        // Sun shots for flights already connected.
        let flights: Vec<(usize, usize)> = context
            .links
            .iter()
            .copied()
            .filter(|(node, _)| nodes[*node].aerial)
            .collect();
        for (flight, card) in flights {
            let (from, to) = (nodes[flight].t0 - SUN_SHOT_WINDOW, nodes[flight].t1 + SUN_SHOT_WINDOW);
            for &node in &free_nodes {
                let n = &nodes[node];
                let short = n.brackets <= SUN_SHOT_MAX_BRACKETS && n.parent.is_none();
                if !n.aerial && short && n.t0 <= to && n.t1 >= from {
                    round.push((
                        PROPOSE_SCORE,
                        node,
                        card,
                        vec![format!("shot from the ground during this flight")],
                    ));
                }
            }
        }

        round.sort_by(|a, b| b.0.total_cmp(&a.0));
        let mut added = false;
        for (score, node, card, reasons) in round {
            let sun_shot = reasons.iter().any(|r| r.contains("during this flight"));
            if context.taken(node) || (!sun_shot && context.taken_cards.contains(&card)) {
                continue;
            }
            let link = Link {
                node: nodes[node].key.clone(),
                page_id: cards[card].page_id.clone(),
            };
            context.add(&link);
            proposals.push(Proposal {
                node: link.node,
                page_id: link.page_id,
                score,
                reasons,
            });
            added = true;
        }
        if !added {
            return proposals;
        }
    }
}

/// Cards ranked for one node, best first, for lighting up while someone drags a noodle.
pub fn rank_cards(nodes: &[NodeInfo], cards: &[Card], links: &[Link], node: &NodeKey) -> Vec<(String, f64)> {
    let context = Context::new(nodes, cards, links);
    let Some(node) = context.node_index(node) else {
        return Vec::new();
    };
    let mut ranked: Vec<(String, f64)> = (0..cards.len())
        .filter_map(|card| context.score(node, card).map(|s| (cards[card].page_id.clone(), s.score)))
        .collect();
    ranked.sort_by(|a, b| b.1.total_cmp(&a.1));
    ranked
}

/// Nodes ranked for one card, best first.
pub fn rank_nodes(nodes: &[NodeInfo], cards: &[Card], links: &[Link], page_id: &str) -> Vec<(NodeKey, f64)> {
    let context = Context::new(nodes, cards, links);
    let Some(card) = context.card_index(page_id) else {
        return Vec::new();
    };
    let mut ranked: Vec<(NodeKey, f64)> = (0..nodes.len())
        .filter_map(|node| context.score(node, card).map(|s| (nodes[node].key.clone(), s.score)))
        .collect();
    ranked.sort_by(|a, b| b.1.total_cmp(&a.1));
    ranked
}

/// The reasons behind one existing pair, for a tooltip on its noodle.
pub fn explain(nodes: &[NodeInfo], cards: &[Card], links: &[Link], node: &NodeKey, page_id: &str) -> Option<Scored> {
    let others: Vec<Link> = links
        .iter()
        .filter(|link| !(link.node == *node && link.page_id == page_id))
        .cloned()
        .collect();
    let context = Context::new(nodes, cards, &others);
    context.score(context.node_index(node)?, context.card_index(page_id)?)
}

/// A set that looks like two datasets shot back to back with the same settings.
#[derive(Debug, Clone, PartialEq)]
pub struct SplitProposal {
    pub set: NodeKey,
    /// The first file of the second half.
    pub cut_at: super::FileId,
    pub left: Proposal,
    pub right: Proposal,
}

/// A split is proposed when two cards fit a set about equally well and one of its marked
/// pauses divides it into a part that clearly belongs to each: the signature of two
/// datasets shot back to back with the same settings, each with its card made on the spot.
pub const SPLIT_HALF_SCORE: f64 = 4.0;
pub const SPLIT_HALF_MARGIN: f64 = 2.0;

/// Look for sets that are two datasets shot back to back with the same settings.
pub fn propose_splits(tree: &Tree, files: &[SortFile], nodes: &[NodeInfo], cards: &[Card], links: &[Link]) -> Vec<SplitProposal> {
    let context = Context::new(nodes, cards, links);
    let free_cards: Vec<usize> = (0..cards.len()).filter(|c| !context.taken_cards.contains(c)).collect();
    let ranked = |node: &NodeInfo| -> Vec<(f64, usize, Vec<String>)> {
        let mut ranked: Vec<(f64, usize, Vec<String>)> = free_cards
            .iter()
            .filter_map(|card| base_score(node, &cards[*card]).map(|s| (s.score, *card, s.reasons)))
            .collect();
        ranked.sort_by(|a, b| b.0.total_cmp(&a.0));
        ranked
    };
    let mut out = Vec::new();
    for session in &tree.sessions {
        for set in &session.sets {
            if set.cut_points.is_empty() {
                continue;
            }
            // The set as a node: itself when the session has several, else the session.
            let key = if session.sets.len() > 1 { &set.key } else { &session.key };
            let Some(index) = context.node_index(key) else {
                continue;
            };
            if context.taken(index) {
                continue;
            }
            // Only worth it where the set as a whole cannot decide between two cards.
            let whole = ranked(&nodes[index]);
            let (Some(first), Some(second)) = (whole.first(), whole.get(1)) else {
                continue;
            };
            if first.0 - second.0 >= PROPOSE_MARGIN || second.0 < SPLIT_HALF_SCORE - PROPOSE_MARGIN {
                continue;
            }
            let contenders = [first.1, second.1];

            let mut best: Option<(f64, SplitProposal)> = None;
            for &cut in &set.cut_points {
                let half = |brackets: &[super::group::Bracket]| -> NodeInfo {
                    let members: Vec<usize> = brackets.iter().flat_map(|b| b.files()).collect();
                    let summary = summarize(brackets.iter());
                    let t0 = members.iter().map(|i| tree.times[*i]).fold(f64::MAX, f64::min);
                    let t1 = members
                        .iter()
                        .map(|i| tree.times[*i] + files[*i].shot.exposure_time.unwrap_or(0.0))
                        .fold(f64::MIN, f64::max);
                    NodeInfo {
                        key: NodeKey::Set(files[members[0]].id.clone()),
                        parent: None,
                        t0,
                        t1,
                        files: summary.files,
                        brackets: summary.brackets,
                        bracketed: summary.bracketed,
                        gps: median_gps(files, members.iter()),
                        ..nodes[index].clone()
                    }
                };
                let halves = [half(&set.brackets[..cut]), half(&set.brackets[cut..])];
                let picks: Vec<(f64, usize, Vec<String>)> = halves
                    .iter()
                    .filter_map(|half| {
                        let ranked = ranked(half);
                        let top = ranked.first()?.clone();
                        let runner_up = ranked.get(1).map(|r| r.0).unwrap_or(f64::MIN);
                        (top.0 >= SPLIT_HALF_SCORE && top.0 - runner_up >= SPLIT_HALF_MARGIN).then_some(top)
                    })
                    .collect();
                if picks.len() != 2 || picks[0].1 == picks[1].1 {
                    continue;
                }
                // Each half has to go to one of the two cards the whole was torn between.
                if !picks.iter().all(|pick| contenders.contains(&pick.1)) {
                    continue;
                }
                let total = picks[0].0 + picks[1].0;
                let proposal = SplitProposal {
                    set: key.clone(),
                    cut_at: files[set.brackets[cut].first_file()].id.clone(),
                    left: Proposal {
                        node: halves[0].key.clone(),
                        page_id: cards[picks[0].1].page_id.clone(),
                        score: picks[0].0,
                        reasons: picks[0].2.clone(),
                    },
                    right: Proposal {
                        node: halves[1].key.clone(),
                        page_id: cards[picks[1].1].page_id.clone(),
                        score: picks[1].0,
                        reasons: picks[1].2.clone(),
                    },
                };
                if best.as_ref().is_none_or(|(score, _)| total > *score) {
                    best = Some((total, proposal));
                }
            }
            out.extend(best.map(|(_, proposal)| proposal));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sort::group::tests::{Camera, T0};
    use crate::sort::group::{build, Overrides};

    fn card(page_id: &str, title: &str, created: f64) -> Card {
        let lower = title.to_lowercase();
        let tokens: Vec<&str> = lower.split('_').collect();
        Card {
            page_id: page_id.into(),
            title: title.into(),
            asset_type: AssetType::Hdris,
            created: Some((T0 + created) as i64),
            gps: None,
            aerial: tokens.iter().any(|t| *t == "drone" || *t == "aerial"),
            words: tokens.iter().filter_map(|t| TimeWord::parse(t)).collect(),
            author: String::new(),
        }
    }

    fn setup(cameras: &[&Camera]) -> (Vec<SortFile>, Tree, Vec<NodeInfo>) {
        let files: Vec<SortFile> = cameras.iter().flat_map(|c| c.files.clone()).collect();
        let tree = build(&files, &Overrides::default());
        let nodes = nodes_of(&tree, &files);
        (files, tree, nodes)
    }

    #[test]
    fn a_card_made_just_after_a_shoot_is_connected_to_it() {
        // Two panos an hour apart; each card made a couple of minutes after its own.
        let mut nikon = Camera::nikon("A");
        nikon.pano(0.0, 30, 4.5).pano(3600.0, 30, 4.5);
        let (_, _, nodes) = setup(&[&nikon]);
        let cards = vec![card("one", "Road_overpass", 30.0 * 4.5 + 120.0), card("two", "Onze_rust", 3600.0 + 30.0 * 4.5 + 90.0)];
        let proposals = propose(&nodes, &cards, &[]);
        assert_eq!(proposals.len(), 2);
        assert!(proposals.iter().any(|p| p.page_id == "one" && p.node == nodes[0].key));
        assert!(proposals.iter().any(|p| p.page_id == "two" && p.node == nodes[1].key));
        assert!(proposals[0].reasons.iter().any(|r| r.starts_with("card made")));
    }

    #[test]
    fn nothing_is_proposed_when_two_cards_fit_equally_well() {
        let mut nikon = Camera::nikon("A");
        nikon.pano(0.0, 30, 4.5);
        let (_, _, nodes) = setup(&[&nikon]);
        let cards = vec![card("one", "Camp", 200.0), card("two", "Clubhouse", 200.0)];
        assert!(propose(&nodes, &cards, &[]).is_empty());
    }

    #[test]
    fn a_card_made_before_the_shoot_is_ruled_down() {
        let mut nikon = Camera::nikon("A");
        nikon.pano(3600.0, 30, 4.5);
        let (_, _, nodes) = setup(&[&nikon]);
        let early = base_score(&nodes[0], &card("early", "Early", 0.0)).unwrap();
        assert!(early.score < 0.0);
    }

    #[test]
    fn drone_cards_only_take_drone_photos_but_may_take_a_sun_shot() {
        let mut nikon = Camera::nikon("A");
        nikon.pano(0.0, 30, 4.5);
        nikon.bracket(7200.0);
        let (_, _, nodes) = setup(&[&nikon]);
        let drone_card = card("d", "Tankwa_sunrise_drone", 7300.0);
        assert!(base_score(&nodes[0], &drone_card).is_none(), "a 30-bracket ground pano is not a drone HDRI");
        assert!(base_score(&nodes[1], &drone_card).is_some(), "a lone ground bracket may be its sun shot");
    }

    #[test]
    fn a_connected_flight_brings_its_sun_shot_along() {
        let mut drone = Camera::nikon("D");
        drone.make = "DJI";
        drone.model = "FCA188";
        drone.serial = Some("DRONE");
        for i in 0..20 {
            drone.frame(i as f64 * 10.0, 1.0 / 500.0 * (1 + i % 4) as f64);
        }
        let mut nikon = Camera::nikon("N");
        nikon.bracket(60.0);
        let (_, _, nodes) = setup(&[&drone, &nikon]);
        let flight = nodes.iter().find(|n| n.aerial).unwrap().key.clone();
        let sun = nodes.iter().find(|n| !n.aerial).unwrap().key.clone();
        let cards = vec![card("d", "Skoorsteenberg_daybreak_drone", 100_000.0)];
        let links = vec![Link { node: flight, page_id: "d".into() }];
        let proposals = propose(&nodes, &cards, &links);
        assert_eq!(proposals.len(), 1);
        assert_eq!(proposals[0].node, sun);
        assert_eq!(proposals[0].page_id, "d");
    }

    #[test]
    fn a_batch_made_that_evening_follows_the_first_connection_down_the_camera() {
        // Flights at four, five and six; three cards made in one sitting that night, each
        // named for its light but otherwise unremarkable.
        let mut drone = Camera::nikon("D");
        drone.make = "DJI";
        drone.model = "FC3582";
        drone.serial = Some("DRONE");
        for flight in 0..3 {
            for i in 0..20 {
                drone.frame(FOUR_PM + flight as f64 * 3600.0 + i as f64 * 3.0, 1.0 / 30.0 / (1 + i % 4) as f64);
            }
        }
        let (_, _, nodes) = setup(&[&drone]);
        let night = FOUR_PM + 8.0 * 3600.0;
        let cards = vec![
            card("a", "Farm_afternoon_drone", night),
            card("b", "Field_afternoon_drone", night + 60.0),
            card("c", "Farm_sunset_drone", night + 120.0),
        ];
        // Alone, a card made hours later says little.
        assert!(propose(&nodes, &cards, &[]).is_empty());
        // Connect the first by hand, and the rest follow in order.
        let links = vec![Link { node: nodes[0].key.clone(), page_id: "a".into() }];
        let proposals = propose(&nodes, &cards, &links);
        assert_eq!(proposals.len(), 2);
        assert!(proposals.iter().any(|p| p.page_id == "b" && p.node == nodes[1].key));
        assert!(proposals.iter().any(|p| p.page_id == "c" && p.node == nodes[2].key));
    }

    /// Seconds after [`T0`] (16:53 UTC) that put a shoot at 16:00 SAST.
    const FOUR_PM: f64 = -10_380.0;

    #[test]
    fn a_word_that_contradicts_the_sun_counts_against() {
        let mut nikon = Camera::nikon("A");
        nikon.pano(FOUR_PM, 10, 4.5);
        let (_, _, nodes) = setup(&[&nikon]);
        let mut sunrise = card("s", "Farm_sunrise", FOUR_PM + 300.0);
        sunrise.gps = Some((-30.6, 25.9));
        let mut afternoon = card("a", "Farm_afternoon", FOUR_PM + 300.0);
        afternoon.gps = Some((-30.6, 25.9));
        let s = base_score(&nodes[0], &sunrise).unwrap();
        let a = base_score(&nodes[0], &afternoon).unwrap();
        assert!(a.score > s.score);
        assert!(s.reasons.iter().any(|r| r == "time of day doesn't fit"));
    }

    #[test]
    fn a_card_made_in_the_middle_of_a_set_proposes_splitting_it() {
        // Farm overcast, then the empty reservoir seven minutes later with the same settings;
        // each card made on the spot.
        let mut nikon = Camera::nikon("A");
        nikon.pano(0.0, 23, 4.5);
        let second = 23.0 * 4.5 + 420.0;
        nikon.pano(second, 28, 4.5);
        let (files, tree, nodes) = setup(&[&nikon]);
        assert_eq!(tree.sessions[0].sets.len(), 1, "one configuration, one set");
        let cards = vec![card("farm", "Farm_overcast", 23.0 * 4.5 + 60.0), card("res", "Empty_reservoir", second + 28.0 * 4.5 + 300.0)];
        let splits = propose_splits(&tree, &files, &nodes, &cards, &[]);
        assert_eq!(splits.len(), 1);
        assert_eq!(splits[0].left.page_id, "farm");
        assert_eq!(splits[0].right.page_id, "res");
        assert_eq!(splits[0].cut_at, files[23 * 5].id);
    }

    #[test]
    fn gps_is_read_in_both_notations() {
        assert_eq!(parse_gps("-32.351622, 18.98845"), Some((-32.351622, 18.98845)));
        let (lat, lon) = parse_gps("32°20′46.42″S 19°00′48.11″E").unwrap();
        assert!((lat + 32.346228).abs() < 1e-5);
        assert!((lon - 19.013364).abs() < 1e-5);
        assert_eq!(parse_gps(""), None);
        assert_eq!(parse_gps("somewhere nice"), None);
    }

    #[test]
    fn pure_skies_and_other_statuses_are_not_offered() {
        use crate::notion::{Asset, AssetStatus, StatusGroup};
        let asset = |slug: &str, group: StatusGroup| Asset {
            page_id: slug.into(),
            slug: slug.into(),
            author: String::new(),
            authors: Vec::new(),
            author_profiles: Vec::new(),
            url: String::new(),
            status: Some(AssetStatus {
                id: String::new(),
                name: String::new(),
                color: String::new(),
                group,
                sort_order: 0,
            }),
            properties: Default::default(),
            created_time: Some("2026-09-08T04:31:00.000Z".into()),
        };
        let list = AssetList {
            assets: vec![
                asset("unnamed_road_overpass_dawn", StatusGroup::ToDo),
                asset("farm_road_puresky", StatusGroup::ToDo),
                asset("aarfontein_broken_dam", StatusGroup::Complete),
            ],
            statuses: Vec::new(),
        };
        let cards = to_do_cards(&[(AssetType::Hdris, &list)]);
        assert_eq!(cards.len(), 1);
        assert_eq!(cards[0].title, "unnamed_road_overpass_dawn");
        assert_eq!(cards[0].words, vec![TimeWord::Dawn]);
        assert!(cards[0].created.is_some());
    }
}
