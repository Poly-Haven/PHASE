//! Drive the real UI headlessly and look at it.
//!
//! The same `pump` and `draw` the window runs, fed synthetic mouse and keyboard events, with
//! each frame's output tessellated by egui and rasterised here into a PNG. It shows exactly
//! what egui asked the GPU to draw (fonts, thumbnails, alpha and all) without taking over
//! anyone's screen or mouse, so it can run while the machine is in use.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use super::AppState;

/// A texture as egui uploaded it, premultiplied.
struct Texture {
    size: [usize; 2],
    pixels: Vec<egui::Color32>,
}

pub struct Harness {
    pub ctx: egui::Context,
    pub state: AppState,
    pub size: egui::Vec2,
    time: f64,
    pointer: egui::Pos2,
    modifiers: egui::Modifiers,
    events: Vec<egui::Event>,
    textures: HashMap<egui::TextureId, Texture>,
    last: Option<egui::FullOutput>,
    pub out_dir: PathBuf,
}

impl Harness {
    pub fn new(state: AppState, size: egui::Vec2, out_dir: PathBuf) -> Self {
        let ctx = egui::Context::default();
        ctx.set_visuals(egui::Visuals::dark());
        std::fs::create_dir_all(&out_dir).unwrap();
        Harness {
            ctx,
            state,
            size,
            time: 0.0,
            pointer: egui::pos2(-10.0, -10.0),
            modifiers: egui::Modifiers::NONE,
            events: Vec::new(),
            textures: HashMap::new(),
            last: None,
            out_dir,
        }
    }

    /// Run one frame, as the window would.
    pub fn frame(&mut self) {
        self.time += 1.0 / 60.0;
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, self.size)),
            time: Some(self.time),
            predicted_dt: 1.0 / 60.0,
            modifiers: self.modifiers,
            events: std::mem::take(&mut self.events),
            // Unfocused, so the main screen's refresh-on-focus does not reach for Notion.
            focused: false,
            ..Default::default()
        };
        let state = &mut self.state;
        let output = self.ctx.run(input, |ctx| {
            state.pump(ctx);
            super::draw(state, ctx);
        });
        for (id, delta) in &output.textures_delta.set {
            let (size, pixels): ([usize; 2], Vec<egui::Color32>) = match &delta.image {
                egui::ImageData::Color(image) => (image.size, image.pixels.clone()),
                egui::ImageData::Font(font) => (font.size, font.srgba_pixels(None).collect()),
            };
            match delta.pos {
                None => {
                    self.textures.insert(*id, Texture { size, pixels });
                }
                Some([x0, y0]) => {
                    if let Some(texture) = self.textures.get_mut(id) {
                        for y in 0..size[1] {
                            for x in 0..size[0] {
                                let (tx, ty) = (x0 + x, y0 + y);
                                if tx < texture.size[0] && ty < texture.size[1] {
                                    texture.pixels[ty * texture.size[0] + tx] = pixels[y * size[0] + x];
                                }
                            }
                        }
                    }
                }
            }
        }
        for id in &output.textures_delta.free {
            self.textures.remove(id);
        }
        self.last = Some(output);
    }

    /// Several frames, letting background work land in between.
    pub fn settle(&mut self, frames: usize) {
        for _ in 0..frames {
            self.frame();
            std::thread::sleep(std::time::Duration::from_millis(8));
        }
    }

    /// Frames until `done`, or give up after `seconds`.
    pub fn until(&mut self, seconds: f64, done: impl Fn(&AppState) -> bool) -> bool {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs_f64(seconds);
        while std::time::Instant::now() < deadline {
            self.frame();
            if done(&self.state) {
                return true;
            }
            std::thread::sleep(std::time::Duration::from_millis(15));
        }
        false
    }

    pub fn move_to(&mut self, pos: egui::Pos2) {
        self.pointer = pos;
        self.events.push(egui::Event::PointerMoved(pos));
        self.frame();
    }

    fn button(&mut self, button: egui::PointerButton, pressed: bool) {
        self.events.push(egui::Event::PointerButton {
            pos: self.pointer,
            button,
            pressed,
            modifiers: self.modifiers,
        });
        self.frame();
    }

    pub fn click(&mut self, pos: egui::Pos2) {
        self.move_to(pos);
        self.button(egui::PointerButton::Primary, true);
        self.button(egui::PointerButton::Primary, false);
        self.frame();
    }

    /// Start a drag and stop short of letting go, for a picture of it in flight.
    pub fn drag_hold(&mut self, from: egui::Pos2, to: egui::Pos2, steps: usize) {
        self.move_to(from);
        self.button(egui::PointerButton::Primary, true);
        for i in 1..=steps {
            let t = i as f32 / steps as f32;
            self.move_to(from + (to - from) * t);
        }
    }

    pub fn release(&mut self) {
        self.button(egui::PointerButton::Primary, false);
        self.frame();
    }

    pub fn key(&mut self, key: egui::Key, modifiers: egui::Modifiers) {
        self.modifiers = modifiers;
        for pressed in [true, false] {
            self.events.push(egui::Event::Key {
                key,
                physical_key: None,
                pressed,
                repeat: false,
                modifiers,
            });
        }
        self.frame();
        self.modifiers = egui::Modifiers::NONE;
        self.frame();
    }

    pub fn type_text(&mut self, text: &str) {
        self.events.push(egui::Event::Text(text.to_string()));
        self.frame();
    }

    /// Rasterise the last frame to `{out_dir}\{name}.png`.
    pub fn snapshot(&mut self, name: &str) -> PathBuf {
        // A frame with nothing new, so hover effects and tooltips from the last move show.
        self.frame();
        let output = self.last.take().expect("a frame first");
        let pixels_per_point = output.pixels_per_point;
        let primitives = self.ctx.tessellate(output.shapes.clone(), pixels_per_point);
        let (w, h) = ((self.size.x * pixels_per_point) as usize, (self.size.y * pixels_per_point) as usize);
        let mut canvas = vec![[27.0f32, 27.0, 27.0, 255.0]; w * h];
        for primitive in &primitives {
            let egui::epaint::Primitive::Mesh(mesh) = &primitive.primitive else {
                continue;
            };
            let Some(texture) = self.textures.get(&mesh.texture_id) else {
                continue;
            };
            let clip = primitive.clip_rect;
            let clip = (
                (clip.min.x * pixels_per_point).max(0.0) as i32,
                (clip.min.y * pixels_per_point).max(0.0) as i32,
                ((clip.max.x * pixels_per_point).ceil() as i32).min(w as i32),
                ((clip.max.y * pixels_per_point).ceil() as i32).min(h as i32),
            );
            for triangle in mesh.indices.chunks_exact(3) {
                let v = [
                    &mesh.vertices[triangle[0] as usize],
                    &mesh.vertices[triangle[1] as usize],
                    &mesh.vertices[triangle[2] as usize],
                ];
                raster_triangle(&mut canvas, w, clip, v, texture, pixels_per_point);
            }
        }
        let mut image = image::RgbaImage::new(w as u32, h as u32);
        for (pixel, value) in image.pixels_mut().zip(canvas) {
            *pixel = image::Rgba([value[0] as u8, value[1] as u8, value[2] as u8, 255]);
        }
        let path = self.out_dir.join(format!("{name}.png"));
        image.save(&path).unwrap();
        self.last = Some(output);
        path
    }
}

fn sample(texture: &Texture, uv: egui::Pos2) -> [f32; 4] {
    let (tw, th) = (texture.size[0] as f32, texture.size[1] as f32);
    let x = (uv.x * tw - 0.5).clamp(0.0, tw - 1.0);
    let y = (uv.y * th - 0.5).clamp(0.0, th - 1.0);
    let (x0, y0) = (x.floor() as usize, y.floor() as usize);
    let (x1, y1) = ((x0 + 1).min(texture.size[0] - 1), (y0 + 1).min(texture.size[1] - 1));
    let (fx, fy) = (x - x0 as f32, y - y0 as f32);
    let at = |x: usize, y: usize| {
        let c = texture.pixels[y * texture.size[0] + x];
        [c.r() as f32, c.g() as f32, c.b() as f32, c.a() as f32]
    };
    let (a, b, c, d) = (at(x0, y0), at(x1, y0), at(x0, y1), at(x1, y1));
    let mut out = [0.0; 4];
    for i in 0..4 {
        let top = a[i] + (b[i] - a[i]) * fx;
        let bottom = c[i] + (d[i] - c[i]) * fx;
        out[i] = top + (bottom - top) * fy;
    }
    out
}

fn raster_triangle(
    canvas: &mut [[f32; 4]],
    width: usize,
    clip: (i32, i32, i32, i32),
    v: [&egui::epaint::Vertex; 3],
    texture: &Texture,
    ppp: f32,
) {
    let p: Vec<egui::Pos2> = v.iter().map(|vertex| vertex.pos * ppp).collect();
    let area = (p[1].x - p[0].x) * (p[2].y - p[0].y) - (p[2].x - p[0].x) * (p[1].y - p[0].y);
    if area.abs() < 1e-6 {
        return;
    }
    let min_x = (p.iter().map(|q| q.x).fold(f32::MAX, f32::min).floor() as i32).max(clip.0);
    let max_x = (p.iter().map(|q| q.x).fold(f32::MIN, f32::max).ceil() as i32).min(clip.2);
    let min_y = (p.iter().map(|q| q.y).fold(f32::MAX, f32::min).floor() as i32).max(clip.1);
    let max_y = (p.iter().map(|q| q.y).fold(f32::MIN, f32::max).ceil() as i32).min(clip.3);
    // Weight of the vertex opposite the edge a→b, and whether a pixel centre lying exactly on
    // that edge belongs to this triangle. The GPU's top-left rule: without it, pixels on an
    // edge two triangles share are blended twice and show up as bright seams.
    let weight = |a: egui::Pos2, b: egui::Pos2, px: f32, py: f32| ((a.x - px) * (b.y - py) - (b.x - px) * (a.y - py)) / area;
    let owns = |a: egui::Pos2, b: egui::Pos2| {
        let (gx, gy) = ((a.y - b.y) / area, (b.x - a.x) / area);
        gx > 0.0 || (gx == 0.0 && gy > 0.0)
    };
    let edges = [(p[1], p[2]), (p[2], p[0]), (p[0], p[1])];
    let owned = edges.map(|(a, b)| owns(a, b));
    for y in min_y..max_y {
        for x in min_x..max_x {
            let (px, py) = (x as f32 + 0.5, y as f32 + 0.5);
            let w = edges.map(|(a, b)| weight(a, b, px, py));
            if (0..3).any(|i| w[i] < 0.0 || (w[i] == 0.0 && !owned[i])) {
                continue;
            }
            let (w0, w1, w2) = (w[0], w[1], w[2]);
            let uv = egui::pos2(
                w0 * v[0].uv.x + w1 * v[1].uv.x + w2 * v[2].uv.x,
                w0 * v[0].uv.y + w1 * v[1].uv.y + w2 * v[2].uv.y,
            );
            let texel = sample(texture, uv);
            let mut color = [0.0f32; 4];
            for (i, channel) in color.iter_mut().enumerate() {
                let vertex = w0 * v[0].color[i] as f32 + w1 * v[1].color[i] as f32 + w2 * v[2].color[i] as f32;
                *channel = vertex * texel[i] / 255.0;
            }
            // Premultiplied "over", in the gamma space egui blends in.
            let dst = &mut canvas[y as usize * width + x as usize];
            let keep = 1.0 - color[3] / 255.0;
            for i in 0..3 {
                dst[i] = (color[i] + dst[i] * keep).min(255.0);
            }
        }
    }
}

/// The sandbox the walkthrough runs against: a copy of real ingest metadata (manifests,
/// thumbnails, a shots cache) with placeholder files, and Notion fixtures. Built outside
/// the repo; `PHASE_VISUAL_SANDBOX` points at it.
fn sandbox() -> Option<PathBuf> {
    std::env::var_os("PHASE_VISUAL_SANDBOX").map(PathBuf::from)
}

fn fixture_lists(dir: &Path) -> HashMap<super::AssetType, super::AssetListState> {
    let mut out = HashMap::new();
    for asset_type in super::AssetType::all() {
        let path = dir.join("notion").join(format!("{}.json", asset_type.api_type()));
        if let Ok(text) = std::fs::read_to_string(path) {
            if let Ok(list) = serde_json::from_str(&text) {
                out.insert(*asset_type, super::AssetListState::Loaded(list));
            }
        }
    }
    out
}

/// A state pointed at the sandbox's files, with no network and no login prompt.
///
/// Everything the UI might write that is not the sandbox's own files is kept inside `out`:
/// PHASE's config and caches go to `out\appdata`, and the process runs as a playground over a
/// fresh copy of the sandbox's Notion fixtures in `out\playground`, so a rename lands there
/// rather than in Notion or in the sandbox's own fixtures.
pub fn sandbox_state(dir: &Path, out: &Path) -> AppState {
    let notion = out.join("playground").join("notion");
    let _ = std::fs::remove_dir_all(&notion);
    std::fs::create_dir_all(&notion).unwrap();
    for entry in std::fs::read_dir(dir.join("notion")).into_iter().flatten().flatten() {
        std::fs::copy(entry.path(), notion.join(entry.file_name())).unwrap();
    }
    resumed_sandbox_state(dir, out)
}

/// [`sandbox_state`] carrying on from an earlier one in `out`, as PHASE restarted would:
/// its Notion fixtures keep whatever the last run renamed.
pub fn resumed_sandbox_state(dir: &Path, out: &Path) -> AppState {
    crate::config::use_app_dir_for_tests(out.join("appdata"));
    let playground = out.join("playground");
    crate::playground::use_dir(playground.clone());
    let mut state = super::tests::test_state();
    // The playground's stand-in login, as `--playground` gives the real app.
    crate::playground::apply_roots(&mut state.config);
    state.auth_tokens = crate::auth::shared_tokens(&state.config);
    state.config.ingest_root = dir.join("_INGEST");
    state.config.prod_root = dir.join("Assets");
    state.config.local_root = dir.join("Local");
    state.config.archive_root = dir.join("Archive");
    state.assets_by_type = fixture_lists(&playground);
    state.token_prompt_open = false;
    state.logged_in_identity = Some(crate::auth::LoggedInIdentity {
        name: "Walkthrough".into(),
        user_id: "walkthrough".into(),
        role: "Admin".into(),
    });
    state
}

#[cfg(test)]
mod walkthrough {
    use super::*;
    use crate::ui::sort::Load;

    fn harness(size: egui::Vec2) -> Option<Harness> {
        let dir = sandbox()?;
        let out = std::env::var_os("PHASE_VISUAL_OUT")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target").join("visual"));
        Some(Harness::new(sandbox_state(&dir, &out), size, out))
    }

    fn open(h: &mut Harness) {
        h.state.start_sort_count();
        assert!(h.until(30.0, |s| s.sort.unsorted.is_some()), "the unsorted count never arrived");
        h.state.open_sort();
        assert!(h.until(120.0, |s| matches!(s.sort.load, Load::Ready)), "the sort screen never loaded");
        // Thumbnails load on workers; let the visible ones land.
        h.until(10.0, |s| s.sort.thumbs_idle());
        h.settle(5);
    }

    #[test]
    #[ignore = "renders the UI against a sandbox (PHASE_VISUAL_SANDBOX)"]
    fn first_look() {
        let Some(mut h) = harness(egui::vec2(1400.0, 860.0)) else {
            println!("set PHASE_VISUAL_SANDBOX");
            return;
        };
        h.state.start_sort_count();
        assert!(h.until(30.0, |s| s.sort.unsorted.is_some()));
        h.settle(3);
        println!("{}", h.snapshot("01_main").display());
        open(&mut h);
        println!("{}", h.snapshot("02_sort_open").display());
    }
}

#[cfg(test)]
mod walkthrough_steps {
    use super::*;
    use crate::sort::group::NodeKey;
    use crate::ui::sort::{Load, Socket};

    fn harness(size: egui::Vec2) -> Option<Harness> {
        let dir = sandbox()?;
        let out = std::env::var_os("PHASE_VISUAL_OUT")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target").join("visual"));
        Some(Harness::new(sandbox_state(&dir, &out), size, out))
    }

    fn open(h: &mut Harness) {
        let open = h.state.sort.geometry.buttons.get("sort_ingests").copied().expect("the SORT INGESTS button");
        h.click(open.center());
        assert!(h.until(180.0, |s| matches!(s.sort.load, Load::Ready)), "the sort screen never loaded");
        h.until(10.0, |s| s.sort.thumbs_idle());
        h.settle(3);
    }

    fn button(h: &Harness, name: &str) -> egui::Rect {
        *h.state.sort.geometry.buttons.get(name).unwrap_or_else(|| panic!("no {name} button on screen"))
    }

    fn shot(h: &mut Harness, name: &str) {
        println!("{}", h.snapshot(name).display());
    }

    fn dismiss_suggestions(h: &mut Harness) {
        if h.state.sort.suggestions.is_some() {
            let later = button(h, "suggest_later");
            h.click(later.center());
            h.settle(2);
        }
    }

    /// Scroll the tree until `key` is comfortably on screen, and return its row once egui's
    /// smooth scroll has come to rest there.
    fn reveal_node(h: &mut Harness, key: &NodeKey) -> egui::Rect {
        h.state.sort.reveal = Some(key.clone());
        let mut last: Option<egui::Rect> = None;
        for _ in 0..120 {
            h.frame();
            let now = h.state.sort.geometry.nodes.get(key).copied();
            if let (Some(now), Some(before)) = (now, last) {
                if (now.top() - before.top()).abs() < 0.01 {
                    return now;
                }
            }
            last = now;
        }
        last.unwrap_or_else(|| panic!("could not scroll {key:?} into view"))
    }

    #[test]
    #[ignore = "renders the UI against a sandbox (PHASE_VISUAL_SANDBOX)"]
    fn sort_screen_walkthrough() {
        let Some(mut h) = harness(egui::vec2(1400.0, 860.0)) else {
            println!("set PHASE_VISUAL_SANDBOX");
            return;
        };
        let session_file = h.out_dir.join("walkthrough_session.json");
        let _ = std::fs::remove_file(&session_file);
        std::env::set_var("PHASE_SORT_SESSION_FILE", &session_file);
        h.state.start_sort_count();
        assert!(h.until(30.0, |s| s.sort.unsorted.is_some()));
        h.settle(2);
        shot(&mut h, "01_main_screen");
        open(&mut h);
        shot(&mut h, "02_opened_with_split_proposal");

        // Accept the proposed split.
        if h.state.sort.suggestions.is_some() {
            let connect = button(&h, "suggest_connect");
            h.click(connect.center());
            h.settle(3);
        }
        if h.state.sort.suggestions.is_some() {
            shot(&mut h, "03_further_suggestions");
            dismiss_suggestions(&mut h);
        }
        shot(&mut h, "04_after_suggestions");

        // Hover one of a node's squares for its thumbnail.
        let first_node = h.state.sort.tree.sessions.iter().find(|s| s.file_count() > 100 && s.sets.len() == 1).unwrap().key.clone();
        reveal_node(&mut h, &first_node);
        h.settle(2);
        let square = *h.state.sort.geometry.squares.get(&first_node).unwrap();
        h.move_to(square.center() + egui::vec2(40.0, 0.0));

        h.until(3.0, |s| s.sort.thumbs_idle());
        h.move_to(square.center() + egui::vec2(41.0, 0.0));
        shot(&mut h, "05_square_tooltip");

        // Expand it for thumbnails, and hover a bracket for its frames.
        let row = *h.state.sort.geometry.nodes.get(&first_node).unwrap();
        h.click(row.left_top() + egui::vec2(12.0, 16.0));
        h.settle(3);
        h.until(5.0, |s| s.sort.thumbs_idle());
        h.settle(2);
        shot(&mut h, "06_expanded");
        let thumb = h.state.sort.geometry.thumbs.iter().find(|(k, i, _)| k == &first_node && *i == 3).map(|t| t.2);
        if let Some(thumb) = thumb {
            h.move_to(thumb.center());
            h.until(3.0, |s| s.sort.thumbs_idle());
            h.move_to(thumb.center() + egui::vec2(1.0, 0.0));
            shot(&mut h, "07_texture_no_popup");
        }

        // A bracketed HDRI: its thumbnails are one per bracket, and hovering one shows
        // every frame with its shutter speed.
        let hdri = h
            .state
            .sort
            .tree
            .sessions
            .iter()
            .flat_map(|session| {
                let single = session.sets.len() == 1;
                session.sets.iter().map(move |set| (if single { session.key.clone() } else { set.key.clone() }, set))
            })
            .find(|(_, set)| {
                let summary = crate::sort::group::summarize(set.brackets.iter());
                summary.bracketed && summary.brackets >= 8 && summary.bracket_size >= 5
            })
            .map(|(key, _)| key);
        if let Some(hdri) = hdri {
            let row = reveal_node(&mut h, &hdri);
            h.click(row.left_top() + egui::vec2(12.0, 16.0));
            h.settle(3);
            h.until(5.0, |s| s.sort.thumbs_idle());
            let row = reveal_node(&mut h, &hdri);
            h.settle(2);
            shot(&mut h, "07a_hdri_expanded");
            let thumb = h.state.sort.geometry.thumbs.iter().find(|(k, i, _)| k == &hdri && *i == 2).map(|t| t.2);
            if let Some(thumb) = thumb {
                h.move_to(thumb.center());
                h.until(3.0, |s| s.sort.thumbs_idle());
                h.move_to(thumb.center() + egui::vec2(1.0, 0.0));
                shot(&mut h, "07b_bracket_frames");
            }
            h.click(row.left_top() + egui::vec2(12.0, 16.0));
            h.settle(3);
            reveal_node(&mut h, &first_node);
            h.settle(2);
        }

        // Hover a gap for the scissors, click it, confirm the split.
        let gap = h.state.sort.geometry.gaps.iter().find(|(k, _)| k == &first_node).map(|g| g.1);
        if let Some(gap) = gap {
            h.move_to(gap.center());
            shot(&mut h, "08_split_hover");
            h.click(gap.center());
            h.settle(2);
            shot(&mut h, "09_split_confirm");
            let split = button(&h, "split_split");
            h.click(split.center());
            h.settle(3);
            dismiss_suggestions(&mut h);
            shot(&mut h, "10_after_split");

            // Undo from the keyboard, redo from the header.
            h.key(egui::Key::Z, egui::Modifiers::COMMAND);
            h.settle(2);
            shot(&mut h, "11_undone");
            let redo = button(&h, "redo");
            h.click(redo.center());
            h.settle(2);
            shot(&mut h, "12_redone");

            // Merge the two halves back with the handle between them.
            let column = h.state.sort.geometry.columns[0];
            let merge = h
                .state
                .sort
                .geometry
                .merges
                .iter()
                .find(|(lower, zone)| matches!(lower, NodeKey::Set(_)) && column.contains_rect(*zone))
                .map(|m| m.1);
            if let Some(zone) = merge {
                h.move_to(zone.center());
                h.settle(1);
                shot(&mut h, "13_merge_hover");
                h.click(zone.left_center() + egui::vec2(70.0, 0.0));
                h.settle(2);
                shot(&mut h, "14_merged");
            }
        }

        // Drag a free node's noodle to a card, via edge autoscroll down the card column.
        let free = h.state.sort.tree.nodes().into_iter().find(|key| {
            h.state.sort.geometry.sockets.contains_key(&Socket::Node(key.clone()))
                && h.state.sort.session.cards_for(&h.state.sort.tree, key).is_empty()
        });
        if let Some(free) = free {
            let from = *h.state.sort.geometry.sockets.get(&Socket::Node(free.clone())).unwrap();
            let cards = h.state.sort.geometry.columns[1];
            h.drag_hold(from, egui::pos2(cards.left() + 120.0, cards.center().y), 20);
            shot(&mut h, "15_dragging_lit_up");
            for i in 0..45 {
                h.move_to(egui::pos2(cards.left() + 120.0 + (i % 2) as f32, cards.bottom() - 10.0));
            }
            shot(&mut h, "16_dragging_autoscrolled");
            let target = h
                .state
                .sort
                .geometry
                .sockets
                .iter()
                .filter(|(s, p)| matches!(s, Socket::Card(_)) && p.y < cards.bottom() - 120.0 && p.y > cards.top() + 80.0)
                .map(|(_, p)| *p)
                .next();
            match target {
                Some(target) => {
                    for i in 1..=10 {
                        let at = egui::pos2(cards.left() + 120.0, cards.bottom() - 10.0);
                        h.move_to(at + (target - at) * (i as f32 / 10.0));
                    }
                    h.release();
                    h.settle(3);
                    if h.state.sort.suggestions.is_some() {
                        shot(&mut h, "17_suggestions_after_drag");
                        dismiss_suggestions(&mut h);
                    }
                    shot(&mut h, "18_connected_by_hand");
                }
                None => h.release(),
            }
        }

        // Rename a card.
        // The first unconnected card on screen, so every run renames the same one.
        let cards = h.state.sort.geometry.columns[1];
        let name = h
            .state
            .sort
            .geometry
            .names
            .iter()
            .filter(|(page, rect)| cards.contains_rect(**rect) && !h.state.sort.session.connections.iter().any(|c| &c.page_id == *page))
            .min_by(|a, b| a.1.top().total_cmp(&b.1.top()))
            .map(|(p, r)| (p.clone(), *r));
        if let Some((_, rect)) = name {
            h.click(rect.center());
            h.settle(2);
            h.key(egui::Key::End, egui::Modifiers::NONE);
            h.type_text("_2");
            shot(&mut h, "19_renaming");
            h.key(egui::Key::Enter, egui::Modifiers::NONE);
            h.settle(3);
            shot(&mut h, "20_renamed");
        }

        // The confirmation.
        let sort = button(&h, "sort_files");
        h.click(sort.center());
        h.settle(3);
        shot(&mut h, "21_sort_confirm");
        let cancel = button(&h, "sort_cancel");
        h.click(cancel.center());
        h.settle(2);

        // The smallest window PHASE allows, and a big one.
        h.size = egui::vec2(600.0, 400.0);
        h.settle(4);
        shot(&mut h, "22_minimum_size");
        h.size = egui::vec2(1920.0, 1080.0);
        h.settle(4);
        shot(&mut h, "23_large");
    }
}
