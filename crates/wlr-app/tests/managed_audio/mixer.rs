//! Pure mixer: voices fed by hand, rendered block by block, no threads.
use super::*;
use std::sync::mpsc::{self, Receiver};

const BLOCK: usize = 480;

struct Rig {
    mixer: Mixer,
    feeds: Vec<SyncSender<Chunk>>,
    rewinds: Receiver<Rewind>,
    _recycle: Receiver<Vec<f32>>,
}

fn rig(voices: &[(u64, f32, bool)]) -> Rig {
    let (rewind_sender, rewinds) = mpsc::sync_channel(16);
    let (recycle_sender, recycle) = mpsc::sync_channel(256);
    let mut feeds = Vec::new();
    let mut links = Vec::new();
    for &(id, volume, autoplay) in voices {
        let (sender, chunks) = mpsc::sync_channel(64);
        feeds.push(sender);
        links.push(VoiceLink {
            id: LayerId(id),
            volume,
            autoplay,
            chunks,
        });
    }
    Rig {
        mixer: Mixer::new(LayerSetup {
            voices: links,
            rewinds: rewind_sender,
            recycle: recycle_sender,
        }),
        feeds,
        rewinds,
        _recycle: recycle,
    }
}

fn pcm(generation: u32, frames: usize, value: f32) -> Chunk {
    Chunk::Pcm {
        generation,
        samples: vec![value; frames * 2],
    }
}

fn render(rig: &mut Rig) -> Vec<f32> {
    let mut out = vec![0.; BLOCK * 2];
    rig.mixer.render(&mut out, 1.);
    out
}

fn playing(mixer: &Mixer, id: u64) -> bool {
    mixer
        .states()
        .find(|(layer, _)| layer.0 == id)
        .expect("layer")
        .1
}

#[test]
fn two_voices_add_with_their_volumes_and_master_gain() {
    let mut rig = rig(&[(1, 1., true), (2, 0.5, true)]);
    rig.feeds[0].send(pcm(0, BLOCK, 0.25)).unwrap();
    rig.feeds[1].send(pcm(0, BLOCK, 0.5)).unwrap();
    let mut out = vec![0.1; BLOCK * 2];
    rig.mixer.render(&mut out, 0.5);
    for sample in out {
        assert!(
            (sample - (0.1 + 0.5 * (0.25 + 0.25))).abs() < 1e-6,
            "{sample}"
        );
    }
}

#[test]
fn sum_is_clamped_and_counted() {
    let mut rig = rig(&[(1, 4., true), (2, 4., true)]);
    rig.feeds[0].send(pcm(0, BLOCK, 0.5)).unwrap();
    rig.feeds[1].send(pcm(0, BLOCK, 0.5)).unwrap();
    let out = render(&mut rig);
    assert!(out.iter().all(|sample| *sample == 1.));
    assert_eq!(rig.mixer.stats().clipped_samples, (BLOCK * 2) as u64);
}

#[test]
fn stop_fades_out_rewinds_and_play_restarts_from_the_new_generation() {
    let mut rig = rig(&[(7, 1., true)]);
    rig.feeds[0].send(pcm(0, 4 * BLOCK, 0.5)).unwrap();
    assert!(render(&mut rig).iter().all(|sample| *sample == 0.5));
    rig.mixer.command(LayerCommand::Stop(LayerId(7)));
    assert!(!playing(&rig.mixer, 7), "isPlaying is false at once");
    assert!(rig.mixer.take_dirty());
    let fade = render(&mut rig);
    let ramp = RAMP_FRAMES as usize;
    assert!(fade[0] < 0.5 && fade[0] > 0.49);
    assert!(fade[(ramp - 1) * 2].abs() < 1e-5, "silent at the ramp end");
    assert!(fade[ramp * 2..].iter().all(|sample| *sample == 0.));
    let rewind = rig.rewinds.try_recv().expect("rewind requested");
    assert_eq!(
        rewind,
        Rewind {
            voice: 0,
            generation: 1,
            skip: 0,
        }
    );
    // Old-generation data still queued is discarded, never played.
    rig.feeds[0].send(pcm(0, BLOCK, 0.9)).unwrap();
    rig.feeds[0].send(pcm(1, 4 * BLOCK, 0.25)).unwrap();
    rig.mixer.service();
    assert!(render(&mut rig).iter().all(|sample| *sample == 0.), "idle");
    rig.mixer.command(LayerCommand::Play(LayerId(7)));
    assert!(playing(&rig.mixer, 7));
    let start = render(&mut rig);
    assert!(start[0] > 0. && start[0] < 0.01, "fade-in from silence");
    assert_eq!(start[ramp * 2], 0.25);
    // Play on a playing voice is a no-op: no restart, no fade.
    rig.mixer.command(LayerCommand::Play(LayerId(7)));
    assert!(render(&mut rig).iter().all(|sample| *sample == 0.25));
    assert!(rig.rewinds.try_recv().is_err());
}

#[test]
fn pause_keeps_the_position_and_play_resumes_it() {
    let mut rig = rig(&[(3, 1., true)]);
    let ramp = RAMP_FRAMES as usize;
    let samples: Vec<f32> = (0..8 * BLOCK)
        .flat_map(|frame| [frame as f32 / 8192., 0.])
        .collect();
    rig.feeds[0]
        .send(Chunk::Pcm {
            generation: 0,
            samples,
        })
        .unwrap();
    render(&mut rig);
    rig.mixer.command(LayerCommand::Pause(LayerId(3)));
    assert!(!playing(&rig.mixer, 3));
    render(&mut rig);
    // Paused after BLOCK + ramp frames: nothing consumed while paused.
    for _ in 0..3 {
        assert!(render(&mut rig).iter().all(|sample| *sample == 0.));
    }
    rig.mixer.command(LayerCommand::Play(LayerId(3)));
    let resumed = render(&mut rig);
    let expected = (BLOCK + ramp + ramp) as f32 / 8192.;
    assert!(
        (resumed[ramp * 2] - expected).abs() < 1e-6,
        "{}",
        resumed[ramp * 2]
    );
    assert!(rig.rewinds.try_recv().is_err(), "pause never rewinds");
}

#[test]
fn set_volume_is_a_linear_ramp_of_fixed_length() {
    let mut rig = rig(&[(1, 1., true)]);
    rig.feeds[0].send(pcm(0, 4 * BLOCK, 0.5)).unwrap();
    render(&mut rig);
    rig.mixer.command(LayerCommand::SetVolume(LayerId(1), 0.25));
    let out = render(&mut rig);
    let ramp = RAMP_FRAMES as usize;
    let step = 0.5 * 0.75 / RAMP_FRAMES as f32;
    for frame in 1..ramp {
        let delta = out[(frame - 1) * 2] - out[frame * 2];
        assert!((delta - step).abs() < 1e-6, "frame {frame}: {delta}");
    }
    assert!((out[(ramp - 1) * 2] - 0.125).abs() < 1e-6);
    assert!(
        out[ramp * 2..]
            .iter()
            .all(|sample| (sample - 0.125).abs() < 1e-6)
    );
    // NaN is ignored, out-of-range values are clamped to 0..4.
    rig.mixer
        .command(LayerCommand::SetVolume(LayerId(1), f32::NAN));
    rig.mixer.command(LayerCommand::SetVolume(LayerId(9), 1.));
    assert_eq!(rig.mixer.stats().ignored_commands, 2);
}

#[test]
fn single_end_stops_reports_the_play_and_rewinds() {
    let mut rig = rig(&[(5, 1., false)]);
    rig.feeds[0].send(pcm(0, 100, 0.5)).unwrap();
    rig.feeds[0].send(Chunk::End { generation: 0 }).unwrap();
    rig.mixer.apply_state(
        LayerId(5),
        &wlr_script::SoundState {
            state: wlr_script::SoundPlayState::Playing,
            volume: 1.,
            starts: 1,
        },
    );
    assert!(playing(&rig.mixer, 5));
    let out = render(&mut rig);
    assert!(
        out[..200]
            .iter()
            .all(|sample| *sample > 0. && *sample <= 0.5)
    );
    assert!(out[200..].iter().all(|sample| *sample == 0.));
    assert!(!playing(&rig.mixer, 5));
    assert_eq!(rig.mixer.last_ends().collect::<Vec<_>>(), [(LayerId(5), 1)]);
    assert_eq!(rig.rewinds.try_recv().unwrap().generation, 1);
}

#[test]
fn stop_then_play_in_one_update_restarts_after_the_fade() {
    let mut rig = rig(&[(2, 1., true)]);
    rig.feeds[0].send(pcm(0, 8 * BLOCK, 0.5)).unwrap();
    render(&mut rig);
    // Restart from the script: starts changed while playing → Stop + Play.
    rig.mixer.apply_state(
        LayerId(2),
        &wlr_script::SoundState {
            state: wlr_script::SoundPlayState::Playing,
            volume: 1.,
            starts: 1,
        },
    );
    assert!(playing(&rig.mixer, 2), "a restart keeps isPlaying");
    render(&mut rig);
    assert_eq!(rig.rewinds.try_recv().unwrap().generation, 1);
    rig.feeds[0].send(pcm(1, BLOCK, 0.125)).unwrap();
    let out = render(&mut rig);
    assert_eq!(out[RAMP_FRAMES as usize * 2], 0.125, "new generation plays");
    assert!(
        rig.mixer.last_ends().next().is_none(),
        "a restart is not an end"
    );
}

#[test]
fn a_starving_voice_is_silent_and_counted_without_blocking_the_mix() {
    let mut rig = rig(&[(1, 1., true), (2, 1., true)]);
    rig.feeds[0].send(pcm(0, BLOCK / 2, 0.25)).unwrap();
    rig.feeds[1].send(pcm(0, BLOCK, 0.5)).unwrap();
    let out = render(&mut rig);
    assert!(out[..BLOCK].iter().all(|sample| *sample == 0.75));
    assert!(out[BLOCK..].iter().all(|sample| *sample == 0.5));
    assert_eq!(rig.mixer.stats().starved_frames, (BLOCK / 2) as u64);
}
