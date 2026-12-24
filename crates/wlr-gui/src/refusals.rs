//! Settings the service did not accept, each beside its control.

use std::collections::BTreeMap;

use wlr_control::protocol::RefusedKey;

use crate::tr;

/// The last refusal, by the place of the control.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Refusals(BTreeMap<String, String>);

impl Refusals {
    /// What to say about `refused`.
    pub fn of(refused: &[RefusedKey]) -> Self {
        let said = refused
            .iter()
            .filter_map(|key| Some((place(&key.key)?, advice(&key.code)?)));
        Self(said.collect())
    }

    /// The text beside the control at `place`; empty: nothing was refused there.
    pub fn at(&self, place: &str) -> &str {
        self.0.get(place).map_or("", String::as_str)
    }

    /// Whether each of `refused` is said, and there is one.
    pub fn covers(&self, refused: &[RefusedKey]) -> bool {
        let said =
            |key: &RefusedKey| place(&key.key).is_some_and(|place| self.0.contains_key(&place));
        !refused.is_empty() && refused.iter().all(said)
    }
}

/// The control of a full key of the settings file: `monitor.fps` for
/// `monitor.DP-1.fps`, `wallpaper.volume` for `wallpaper."~/a.b".volume`,
/// `property.rays` for a wallpaper's own option.
fn place(key: &str) -> Option<String> {
    let parts = parts(key);
    let (last, rest) = parts.split_last()?;
    let section = rest.first()?;
    if rest.last().is_some_and(|part| part == "properties") {
        return Some(format!("property.{last}"));
    }
    Some(format!("{section}.{last}"))
}

/// The names in a dotted key; a dot in quotes separates nothing.
fn parts(key: &str) -> Vec<String> {
    let mut parts = vec![String::new()];
    let mut quote = None;
    let mut chars = key.chars();
    while let Some(char) = chars.next() {
        let part = parts.last_mut().expect("never empty");
        match (quote, char) {
            (Some(open), _) if char == open => quote = None,
            (Some('"'), '\\') => part.extend(chars.next()),
            (None, '"' | '\'') => quote = Some(char),
            (None, '.') => parts.push(String::new()),
            _ => part.push(char),
        }
    }
    parts
}

/// `None`: the control itself goes, so there is no place to say it.
fn advice(code: &str) -> Option<String> {
    let text = match code {
        "unknown-property" => return None,
        "wrong-value" | "wrong-property-value" => {
            tr!("The wallpaper service does not accept this value. Choose another one.")
        }
        _ => tr!(
            "The wallpaper service does not know this setting. Update the app and the engine to the same build."
        ),
    };
    Some(text.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_refusal_is_said_at_the_control_of_its_key() {
        let refused = |key: &str, code: &str| RefusedKey {
            key: key.into(),
            code: code.into(),
            similar: None,
        };
        let keys = [
            refused("monitor.DP-1.fps", "wrong-value"),
            refused(r#"wallpaper."~/a.b \"c\"".mouse"#, "unknown-key"),
            refused(
                "wallpaper.12.on.DP-1.properties.'my.rays'",
                "wrong-property-value",
            ),
            refused("power.idle_after", "wrong-value"),
        ];
        let refusals = Refusals::of(&keys);
        assert!(refusals.covers(&keys));
        for place in [
            "monitor.fps",
            "wallpaper.mouse",
            "property.my.rays",
            "power.idle_after",
        ] {
            assert!(!refusals.at(place).is_empty(), "{place}: {refusals:?}");
        }
        assert_eq!(refusals.at("input.mouse"), "", "another setting");
        assert_eq!(refusals.at("monitor.fps"), refusals.at("power.idle_after"));
        assert_ne!(refusals.at("monitor.fps"), refusals.at("wallpaper.mouse"));
        assert!(!Refusals::of(&[]).covers(&[]));
        // The row of a property that is gone goes too.
        let gone = [refused("wallpaper.12.properties.rays", "unknown-property")];
        assert!(!Refusals::of(&gone).covers(&gone));
    }
}
