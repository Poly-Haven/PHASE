use egui::Color32;

// ── Interaction ───────────────────────────────────────────────────────────────
/// Tint / text color applied to any clickable element on hover.
pub const HOVER: Color32 = Color32::from_rgb(190, 111, 255);
pub const ACCENT: Color32 = Color32::from_rgb(225, 45, 91);

// ── Text ─────────────────────────────────────────────────────────────────────
/// Primary text, used for active rows and active selector options.
pub const TEXT_PRIMARY: Color32 = Color32::from_rgb(238, 238, 238);
/// Disabled text, used for unavailable rows and disabled actions.
pub const TEXT_DISABLED: Color32 = Color32::from_gray(80);
/// Secondary detail that still has to be read, on the darker rows of the sort screen,
/// where the disabled grey is too faint.
pub const TEXT_SECONDARY: Color32 = Color32::from_gray(150);

// ── Selector chrome ───────────────────────────────────────────────────────────
pub const PILL_OPTION_BG: Color32 = Color32::from_rgba_premultiplied(26, 26, 26, 26);
pub const PILL_OPTION_BG_HOVER: Color32 = Color32::from_rgba_premultiplied(36, 36, 36, 36);

// ── Row chrome ────────────────────────────────────────────────────────────────
pub const ROW_BACKGROUND: Color32 = Color32::from_black_alpha(60);

// ── Banners ───────────────────────────────────────────────────────────────────
/// Error banner text.
pub const ERROR_BANNER: Color32 = Color32::from_rgb(220, 80, 80);

// ── Action button colors ──────────────────────────────────────────────────────
pub const PUSH: Color32 = Color32::from_rgb(180, 100, 255);
/// Card ingest. A brighter green than STATUS_COMPLETE so the header button reads as an
/// invitation rather than as a "this is finished" badge.
pub const INGEST: egui::Color32 = egui::Color32::from_rgb(80, 220, 110);
pub const PULL: Color32 = Color32::from_rgb(70, 130, 220);

/// Sorting ingested photos. Blue, a step away from ingest's green, since the two buttons
/// sit side by side and ask for different things.
pub const SORT: Color32 = Color32::from_rgb(110, 165, 255);

// ── Sort screen ───────────────────────────────────────────────────────────────
/// A connection someone drew.
pub const NOODLE_HUMAN: Color32 = Color32::from_rgb(225, 225, 225);
/// A connection the matcher made or proposed and someone accepted.
pub const NOODLE_AUTO: Color32 = Color32::from_rgb(90, 205, 130);
pub const SOCKET: Color32 = Color32::from_gray(150);
/// A file square nothing is going to yet.
pub const SQUARE_IDLE: Color32 = Color32::from_gray(70);
/// The playground chip: loud on purpose, so nobody mistakes it for the real thing.
pub const PLAYGROUND: Color32 = Color32::from_rgb(230, 70, 70);

// ── Row message icons ─────────────────────────────────────────────────────────
pub const MSG_INFO: Color32 = Color32::from_rgb(70, 130, 220);
pub const MSG_ERROR: Color32 = Color32::from_rgb(210, 60, 60);
pub const MSG_WARNING: Color32 = Color32::from_rgb(210, 130, 30);
pub const MSG_QUESTION: Color32 = Color32::from_rgb(60, 175, 80);

// ── Asset types ───────────────────────────────────────────────────────────────
pub const ASSET_TYPE_HDRIS: Color32 = Color32::from_rgb(65, 187, 217);
pub const ASSET_TYPE_TEXTURES: Color32 = Color32::from_rgb(243, 130, 55);
pub const ASSET_TYPE_MODELS: Color32 = Color32::from_rgb(161, 208, 77);

// ── Status groups ─────────────────────────────────────────────────────────────
pub const STATUS_TODO: Color32 = ACCENT;
pub const STATUS_IN_PROGRESS: Color32 = Color32::from_rgb(70, 130, 220);
pub const STATUS_COMPLETE: Color32 = Color32::from_rgb(60, 175, 80);

pub fn colored_background(color: Color32) -> Color32 {
    Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), 51)
}

#[cfg(test)]
mod tests {
    #[test]
    fn colored_backgrounds_are_eighty_percent_transparent() {
        let bg = super::colored_background(super::ACCENT);

        assert_eq!(bg.a(), 51);
    }

    #[test]
    fn row_background_is_black_tint() {
        assert_eq!(super::ROW_BACKGROUND, egui::Color32::from_black_alpha(60));
    }
}
