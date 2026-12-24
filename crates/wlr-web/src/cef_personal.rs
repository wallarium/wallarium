//! What a page is given of the person who uses the wallpaper, and when. The words of a
//! page are told while they cannot hold anything of that person; a page gets the first
//! personal value only after the browser process has stopped telling them.
use serde_json::Value;
use wlr_content::PropertyKind;

/// Proof that the words of the pages are told no more. Only a message of the browser
/// process brings it to a renderer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct WordsStopped(());

impl WordsStopped {
    /// What a message of the browser process says of the words.
    pub fn told(stopped: bool) -> Option<Self> {
        stopped.then_some(Self(()))
    }
}

/// What an argument for a function of the page holds. Every such call names it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Contents {
    /// Nothing a person entered or plays: values of the project and of the engine.
    Common,
    /// A value of the person. The page may put it into any word it says from now on.
    Personal(WordsStopped),
}

impl Contents {
    /// `None` when the value is personal and the words of the page are still told: the
    /// page must not get it yet.
    pub fn of(personal: bool, words: Option<WordsStopped>) -> Option<Self> {
        if personal {
            words.map(Self::Personal)
        } else {
            Some(Self::Common)
        }
    }
}

/// Whether the effective `value` of a property that `authored` defines may say something
/// of the person. A value of the project itself says nothing, and neither does a number,
/// a color or a choice among the author's options. A preset counts as the person: one can
/// be made at home.
pub(crate) fn is_personal(kind: &PropertyKind, authored: &Value, value: &Value) -> bool {
    let free = match kind {
        PropertyKind::Bool | PropertyKind::Slider | PropertyKind::Color => false,
        PropertyKind::Combo => !authored
            .get("options")
            .and_then(Value::as_array)
            .is_some_and(|options| options.iter().any(|it| it.get("value") == Some(value))),
        PropertyKind::TextInput
        | PropertyKind::File
        | PropertyKind::Directory
        | PropertyKind::SceneTexture
        | PropertyKind::Text
        | PropertyKind::Group
        | PropertyKind::Untyped
        | PropertyKind::Unknown(_) => true,
    };
    free && !value.is_null() && value.as_str() != Some("") && authored.get("value") != Some(value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn only_a_free_value_that_is_not_the_authors_is_personal() {
        let text = json!({"type": "textinput", "value": "London"});
        let of = |value| is_personal(&PropertyKind::TextInput, &text, &value);
        assert!(of(json!("KEY")) && of(json!("7")));
        assert!(!of(json!("London")) && !of(json!("")) && !of(json!(null)));
        let color = json!({"type": "color", "value": "1 0 0"});
        assert!(!is_personal(&PropertyKind::Color, &color, &json!("0 1 0")));
        let combo = json!({"type": "combo", "value": "a", "options": [{"value": "b"}]});
        let of = |value| is_personal(&PropertyKind::Combo, &combo, &value);
        assert!(!of(json!("a")) && !of(json!("b")) && of(json!("made at home")));
        let unknown = PropertyKind::Unknown("place".into());
        assert!(is_personal(&unknown, &json!({}), &json!([37.8, -122.4])));
    }

    #[test]
    fn a_personal_value_waits_until_the_words_are_stopped() {
        let stopped = WordsStopped::told(true);
        assert_eq!(Contents::of(false, None), Some(Contents::Common));
        assert_eq!(Contents::of(true, WordsStopped::told(false)), None);
        assert!(matches!(
            Contents::of(true, stopped),
            Some(Contents::Personal(_))
        ));
    }
}
