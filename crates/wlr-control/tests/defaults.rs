//! Protocol defaults and limits: what an absent key means and which values
//! are accepted. The manager applies the same (wlr-app `config::power` tests).
use wlr_control::protocol::{
    FPS_RANGE, IdlePolicy, MAX_FPS, MAX_OUTPUT_NAME_BYTES, MAX_OUTPUTS, ManagerPower, OutputPower,
    PowerMode, PowerPolicy, WallpaperAudio, WallpaperSettings, valid_output_name,
};

#[test]
fn absent_policies_read_as_their_defaults() {
    let manager = ManagerPower::default();
    let idle = manager.idle_or_default();
    assert_eq!(idle.mode, PowerMode::Pause);
    assert_eq!(idle.after_s_or_default(), 600);
    assert_eq!(manager.locked_or_default().mode, PowerMode::Pause);
    assert_eq!(manager.battery_or_default().mode, PowerMode::Off);

    let output = OutputPower::default();
    assert_eq!(output.occluded_or_default(), PowerPolicy::reduce(15));
    assert_eq!(output.fullscreen_or_default().mode, PowerMode::Pause);

    assert!(WallpaperAudio::default().analysis_or_default());
}

/// Wallpaper audio (decision `audio/sound-belongs-to-wallpaper`): an explicit
/// default equals the omitted one; other values stay; idempotent.
#[test]
fn wallpaper_audio_canonical_form() {
    for explicit in [
        WallpaperAudio {
            volume: Some(0),
            ..WallpaperAudio::default()
        },
        WallpaperAudio {
            mute: Some(false),
            ..WallpaperAudio::default()
        },
        WallpaperAudio {
            analysis: Some(WallpaperAudio::DEFAULT_ANALYSIS),
            ..WallpaperAudio::default()
        },
    ] {
        assert_ne!(explicit, WallpaperAudio::default());
        assert_eq!(explicit.canonical(), WallpaperAudio::default());
    }
    let kept = WallpaperAudio {
        volume: Some(40),
        mute: Some(true),
        sink: Some("sink".into()),
        analysis: Some(false),
        source: Some("monitor".into()),
    };
    assert_eq!(kept.clone().canonical(), kept);
    assert_eq!(kept.clone().canonical().canonical(), kept);
    let settings = WallpaperSettings {
        audio: WallpaperAudio {
            volume: Some(0),
            sink: Some("sink".into()),
            ..WallpaperAudio::default()
        },
    };
    assert_eq!(
        settings.canonical().audio,
        WallpaperAudio {
            sink: Some("sink".into()),
            ..WallpaperAudio::default()
        }
    );
}

#[test]
fn present_policies_win_and_partial_ones_fill_their_defaults() {
    let manager = ManagerPower {
        idle: Some(IdlePolicy {
            mode: PowerMode::Reduce,
            fps: None,
            after_s: None,
        }),
        locked: Some(PowerPolicy::OFF),
        battery: Some(PowerPolicy::PAUSE),
    };
    let idle = manager.idle_or_default();
    assert_eq!(idle.after_s_or_default(), IdlePolicy::DEFAULT_AFTER_S);
    assert_eq!(
        idle.policy().reduce_fps(),
        Some(PowerPolicy::DEFAULT_REDUCE_FPS)
    );
    assert_eq!(manager.locked_or_default(), PowerPolicy::OFF);
    assert_eq!(manager.battery_or_default(), PowerPolicy::PAUSE);
    assert_eq!(PowerPolicy::PAUSE.reduce_fps(), None);
}

#[test]
fn limits_are_derived() {
    assert_eq!(FPS_RANGE, 1..=MAX_FPS);
    assert_eq!(MAX_OUTPUTS, 32);
    assert!(IdlePolicy::AFTER_S_RANGE.contains(&IdlePolicy::DEFAULT_AFTER_S));
    assert!(FPS_RANGE.contains(&PowerPolicy::DEFAULT_REDUCE_FPS));
}

#[test]
fn output_names() {
    assert!(valid_output_name("DP-1"));
    assert!(valid_output_name("HDMI-A-1:x_y.z"));
    assert!(valid_output_name(&"a".repeat(MAX_OUTPUT_NAME_BYTES)));
    assert!(!valid_output_name(&"a".repeat(MAX_OUTPUT_NAME_BYTES + 1)));
    assert!(!valid_output_name(""));
    assert!(!valid_output_name("DP 1"));
}

mod canonical {
    //! `Assignment::canonical`: one form for a default written out and the
    //! omitted one (decision `protocol/assignment-precondition`).
    use wlr_control::protocol::{
        Assignment, OutputPower, PlaybackRate, PowerMode, PowerPolicy, PresentationMode,
        WebRendererPolicy, WebSettings,
    };

    fn base() -> Assignment {
        Assignment::new("DP-1", "/w/project")
    }

    /// Each field with its default written out next to the omitted one.
    fn explicit_defaults() -> Vec<(&'static str, Assignment)> {
        let with = |name, change: fn(&mut Assignment)| {
            let mut assignment = base();
            change(&mut assignment);
            (name, assignment)
        };
        vec![
            with("fps", |a| a.fps = Some(Assignment::DEFAULT_FPS)),
            with("pointer", |a| a.pointer = Some(Assignment::DEFAULT_POINTER)),
            with("presentation_mode", |a| {
                a.presentation_mode = Some(PresentationMode::Source);
            }),
            with("playback_rate", |a| {
                a.playback_rate = Some(PlaybackRate::NORMAL)
            }),
            with("power {}", |a| a.power = Some(OutputPower::default())),
            with("power.occluded", |a| {
                a.power = Some(OutputPower {
                    occluded: Some(OutputPower::DEFAULT_OCCLUDED),
                    fullscreen: None,
                });
            }),
            with("power.occluded without fps", |a| {
                a.power = Some(OutputPower {
                    occluded: Some(PowerPolicy {
                        mode: PowerMode::Reduce,
                        fps: None,
                    }),
                    fullscreen: None,
                });
            }),
            with("power.fullscreen", |a| {
                a.power = Some(OutputPower {
                    occluded: None,
                    fullscreen: Some(OutputPower::DEFAULT_FULLSCREEN),
                });
            }),
        ]
    }

    #[test]
    fn an_explicit_default_equals_the_omitted_one() {
        let omitted = base().canonical();
        assert_eq!(omitted, base(), "the minimal assignment is canonical");
        for (field, explicit) in explicit_defaults() {
            assert_ne!(explicit, base(), "{field}: the case writes a value");
            assert_eq!(explicit.canonical(), omitted, "{field}");
        }
        // Inside a present `web`, the default renderer is left out; the
        // section itself stays (the manager treats `web: {}` as present).
        let mut web = base();
        web.web = Some(WebSettings {
            timezone: None,
            renderer_policy: Some(WebRendererPolicy::Hardware),
        });
        assert_eq!(web.canonical().web, Some(WebSettings::default()));
    }

    #[test]
    fn values_other_than_the_default_stay() {
        let mut assignment = base();
        assignment.fps = Some(45);
        assignment.presentation_mode = Some(PresentationMode::Fixed);
        assignment.playback_rate = PlaybackRate::from_hundredths(150);
        assignment.power = Some(OutputPower {
            occluded: Some(PowerPolicy::reduce(20)),
            fullscreen: Some(PowerPolicy::reduce(PowerPolicy::DEFAULT_REDUCE_FPS)),
        });
        assignment.pointer = Some(false);
        let canonical = assignment.clone().canonical();
        let mut expected = assignment;
        // `reduce` 15 for fullscreen is not its default, but 15 is the
        // default cap of `reduce`.
        expected.power.as_mut().unwrap().fullscreen = Some(PowerPolicy {
            mode: PowerMode::Reduce,
            fps: None,
        });
        assert_eq!(canonical, expected);
    }

    #[test]
    fn invalid_policy_values_are_kept() {
        let mut assignment = base();
        // A cap beside pause is invalid and stays distinct from a valid pause.
        assignment.power = Some(OutputPower {
            occluded: None,
            fullscreen: Some(PowerPolicy {
                mode: PowerMode::Pause,
                fps: Some(10),
            }),
        });
        assert_eq!(assignment.clone().canonical(), assignment);
    }

    /// Canonicalization is idempotent when merging defaults and explicit values.
    #[test]
    fn canonical_is_idempotent() {
        let mut fields: Vec<Assignment> = explicit_defaults()
            .into_iter()
            .map(|(_, assignment)| assignment)
            .collect();
        let mut other = base();
        other.fps = Some(1);
        other.power = Some(OutputPower {
            occluded: Some(PowerPolicy::PAUSE),
            fullscreen: Some(PowerPolicy {
                mode: PowerMode::Pause,
                fps: Some(15),
            }),
        });
        fields.push(other);
        // Pairs of field cases merged over each other.
        let merge = |a: &Assignment, b: &Assignment| {
            let mut merged = a.clone();
            merged.fps = b.fps.or(a.fps);
            merged.presentation_mode = b.presentation_mode.clone().or(a.presentation_mode.clone());
            merged.playback_rate = b.playback_rate.or(a.playback_rate);
            merged.power = b.power.clone().or(a.power.clone());
            merged
        };
        for a in &fields {
            for b in &fields {
                let assignment = merge(a, b);
                let once = assignment.clone().canonical();
                assert_eq!(once.clone().canonical(), once, "{assignment:?}");
            }
        }
    }
}
