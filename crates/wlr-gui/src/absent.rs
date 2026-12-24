//! The wallpaper the settings file names for a monitor and this computer cannot
//! show: a line on the monitor's card. The monitor keeps what it showed before.

use wlr_control::protocol::{AbsentCode, OutputStatus};

use crate::tr;

/// The line for `output`; empty when its wallpaper can be shown.
pub fn line(output: &OutputStatus) -> String {
    let (Some(absent), Some(name)) = (&output.absent, &output.wallpaper) else {
        return String::new();
    };
    let what = match (absent.code, &absent.base) {
        (AbsentCode::BaseNotFound, Some(base)) => tr!(
            "The settings file names the preset {}, and the wallpaper it is made for is not on this computer: {}",
            name,
            base
        ),
        (AbsentCode::NotFound | AbsentCode::BaseNotFound, _) => {
            tr!(
                "The wallpaper from the settings file is not on this computer: {}",
                name
            )
        }
        (AbsentCode::Unsupported, _) => tr!(
            "The settings file names a wallpaper of a kind that Wallarium does not run: {}",
            name
        ),
        (AbsentCode::Broken, _) => {
            tr!("The wallpaper from the settings file is damaged: {}", name)
        }
    };
    if output.desired.is_none() {
        return what;
    }
    format!("{what}\n{}", tr!("The previous wallpaper stays."))
}

#[cfg(test)]
mod tests {
    use wlr_control::protocol::{AbsentWallpaper, Assignment};

    use super::*;

    #[test]
    fn the_card_names_the_wallpaper_that_cannot_be_shown() {
        let mut output = OutputStatus {
            name: "DP-1".into(),
            wallpaper: Some("777".into()),
            ..OutputStatus::default()
        };
        assert_eq!(line(&output), "", "it is shown");
        for (code, base) in [
            (AbsentCode::NotFound, None),
            (AbsentCode::BaseNotFound, Some("12".to_owned())),
            (AbsentCode::Unsupported, None),
            (AbsentCode::Broken, None),
        ] {
            output.absent = Some(AbsentWallpaper {
                code,
                base: base.clone(),
                reason: None,
            });
            let said = line(&output);
            assert!(said.contains("777"), "{said}");
            assert!(base.is_none_or(|base| said.contains(&base)), "{said}");
            assert!(!said.contains('\n'), "nothing was there before: {said}");
        }
        output.desired = Some(Assignment::new("DP-1", "/w/old"));
        assert!(line(&output).ends_with("The previous wallpaper stays."));
    }
}
