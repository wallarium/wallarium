use super::*;

fn at(x: u16, y: u16) -> Position {
    Position::from_units(x, y).expect("units in range")
}

#[test]
fn worker_arguments_only_for_non_defaults() {
    let cases: [(Fit, Position, &[&str]); 5] = [
        (Fit::Cover, Position::CENTER, &[]),
        (Fit::Contain, Position::CENTER, &["--fit", "contain"]),
        (Fit::Stretch, Position::CENTER, &["--fit", "stretch"]),
        (Fit::Cover, at(0, 10_000), &["--position", "0,1"]),
        (Fit::Cover, at(2500, 3333), &["--position", "0.25,0.3333"]),
    ];
    for (fit, position, expected) in cases {
        assert_eq!(
            worker_arguments(&fit, position),
            expected,
            "fit {fit} position {position}"
        );
    }
}

#[test]
fn scene_and_video_take_every_placement_web_only_the_default() {
    for kind in [ProjectKind::Scene, ProjectKind::Video] {
        for fit in Fit::ALL {
            assert_eq!(
                check(&fit, Position::CENTER, kind),
                Ok(()),
                "{kind:?} {fit}"
            );
        }
        assert_eq!(check(&Fit::Cover, at(0, 0), kind), Ok(()), "{kind:?}");
        assert_eq!(
            support(kind),
            FitSupport::Supported {
                modes: vec![Fit::Cover, Fit::Contain, Fit::Stretch]
            }
        );
    }
    assert_eq!(
        check(&Fit::Cover, Position::CENTER, ProjectKind::Web),
        Ok(())
    );
    for (fit, position) in [
        (Fit::Contain, Position::CENTER),
        (Fit::Stretch, Position::CENTER),
        (Fit::Cover, at(0, 0)),
    ] {
        let error = check(&fit, position, ProjectKind::Web).expect_err("Web refuses");
        assert!(error.to_string().contains("web-unsupported"), "{error}");
    }
    assert!(matches!(
        support(ProjectKind::Web),
        FitSupport::Unsupported { code, .. } if code == "web-unsupported"
    ));
}

/// What inspect lists in `capabilities.fit.modes` is exactly what the
/// manager accepts: a mode outside the list is refused, never dropped.
#[test]
fn check_accepts_exactly_the_inspected_modes() {
    for kind in [ProjectKind::Scene, ProjectKind::Video, ProjectKind::Web] {
        let modes = match support(kind) {
            FitSupport::Supported { modes } => modes,
            FitSupport::Unsupported { .. } => vec![Fit::Cover],
        };
        for fit in Fit::ALL {
            assert_eq!(
                check(&fit, Position::CENTER, kind).is_ok(),
                modes.contains(&fit),
                "{kind:?} {fit}"
            );
        }
    }
}
