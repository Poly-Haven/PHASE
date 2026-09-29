//! The names cards are sorted under.
//!
//! Most To-do titles are not valid folder names (`McDougall’s_bay_sunny`, `Winburg drone`),
//! and the folder name has to agree with Notion. So the sort screen never shows a bad
//! title: it shows the name it would fix it to, lets the person change that, and renames
//! the card in Notion to match.

use crate::slug::is_valid;

/// The valid slug a title should become.
///
/// [`crate::slug::fix`] (lowercase, spaces and hyphens to `_`, everything else dropped),
/// then runs of `_` collapsed and the ends trimmed. A trailing `drone` becomes `aerial`,
/// numeric suffix and all (`Tankwa_sunrise_drone_02` → `tankwa_sunrise_aerial_02`): the
/// naming convention changed mid-project, and this is corrected like any other slip.
pub fn suggested_slug(title: &str) -> String {
    let fixed = crate::slug::fix(title);
    let mut tokens: Vec<&str> = fixed.split('_').filter(|token| !token.is_empty()).collect();
    let numbered = tokens.last().is_some_and(|last| last.chars().all(|c| c.is_ascii_digit()));
    let drone_at = if numbered { tokens.len().checked_sub(2) } else { tokens.len().checked_sub(1) };
    if let Some(at) = drone_at {
        if tokens.get(at) == Some(&"drone") {
            tokens[at] = "aerial";
        }
    }
    tokens.join("_")
}

/// Why a proposed name cannot be used, if it cannot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NameProblem {
    Invalid,
    /// Another card already has, or would be fixed to, this name.
    Taken { by: String, kind: String },
}

impl NameProblem {
    pub fn message(&self) -> String {
        match self {
            NameProblem::Invalid => "Only lowercase letters, digits and _".into(),
            NameProblem::Taken { by, kind } => format!("Taken by the {kind} {by}"),
        }
    }
}

/// A card as far as naming is concerned.
pub struct NamedCard<'a> {
    pub page_id: &'a str,
    pub title: &'a str,
    /// A To-do card, whose title the sort screen would itself fix.
    pub to_do: bool,
    /// What it is, for messages: "HDRI", "texture", "model".
    pub kind: &'a str,
}

/// The name a card effectively has: its fix, for a card the sort screen would rename, or
/// its title as it stands for everything else.
fn effective(card: &NamedCard) -> String {
    if card.to_do {
        suggested_slug(card.title)
    } else {
        card.title.to_lowercase()
    }
}

/// Whether `name` can be used for the card `page_id`. Slugs are unique across every asset
/// type, so `cards` is every card PHASE knows of: HDRIs, textures and models.
pub fn check(name: &str, page_id: &str, cards: &[NamedCard]) -> Result<(), NameProblem> {
    if !is_valid(name) {
        return Err(NameProblem::Invalid);
    }
    for card in cards {
        if card.page_id == page_id {
            continue;
        }
        if card.title.eq_ignore_ascii_case(name) || effective(card) == name {
            return Err(NameProblem::Taken {
                by: effective(card),
                kind: card.kind.to_string(),
            });
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn titles_become_valid_slugs() {
        assert_eq!(suggested_slug("McDougall’s_bay_sunny"), "mcdougalls_bay_sunny");
        assert_eq!(suggested_slug("Leeuwberg Geust house night"), "leeuwberg_geust_house_night");
        assert_eq!(
            suggested_slug("McDougall’s_bay_sunset_high_cloudy__drone"),
            "mcdougalls_bay_sunset_high_cloudy_aerial"
        );
        assert_eq!(suggested_slug("Commando_kelder"), "commando_kelder");
        assert_eq!(suggested_slug("_leading_and_trailing_"), "leading_and_trailing");
        assert!(is_valid(&suggested_slug("Horn-koppe snow (v2)!")));
    }

    #[test]
    fn a_trailing_drone_becomes_aerial_even_before_a_number() {
        assert_eq!(suggested_slug("Winburg drone"), "winburg_aerial");
        assert_eq!(suggested_slug("Tankwa_sunrise_drone_02"), "tankwa_sunrise_aerial_02");
        // Only as the suffix: a drone in the middle of a name is something else.
        assert_eq!(suggested_slug("drone_field_sunset"), "drone_field_sunset");
        assert_eq!(suggested_slug("Pendoorn_drone_camp"), "pendoorn_drone_camp");
    }

    fn named<'a>(page_id: &'a str, title: &'a str, to_do: bool) -> NamedCard<'a> {
        let kind = if page_id.starts_with("model") { "model" } else { "HDRI" };
        NamedCard { page_id, title, to_do, kind }
    }

    #[test]
    fn a_name_must_be_valid_and_unused_across_every_type() {
        let cards = [
            named("hdri-1", "Commando_kelder", true),
            // A model that happens to have the same slug.
            named("model-1", "commando_kelder", false),
        ];
        assert_eq!(
            check("commando_kelder", "hdri-1", &cards),
            Err(NameProblem::Taken { by: "commando_kelder".into(), kind: "model".into() })
        );
        assert_eq!(check("Commando Kelder", "hdri-1", &cards), Err(NameProblem::Invalid));
        assert_eq!(check("commando_kelder_2", "hdri-1", &cards), Ok(()));
    }

    #[test]
    fn two_cards_that_would_fix_to_one_name_are_caught_before_either_is_renamed() {
        let cards = [
            named("a", "Tankwa_sunrise_drone", true),
            named("b", "tankwa_sunrise_aerial", true),
        ];
        assert!(check(&suggested_slug("Tankwa_sunrise_drone"), "a", &cards).is_err());
        assert!(check("tankwa_sunrise_aerial", "b", &cards).is_err());
    }

    #[test]
    fn a_card_never_clashes_with_itself() {
        let cards = [named("a", "Commando_kelder", true)];
        assert_eq!(check("commando_kelder", "a", &cards), Ok(()));
    }
}
