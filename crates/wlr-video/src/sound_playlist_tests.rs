use super::*;

/// Full schedule `(track, segment)` from an independent replay of `step`.
fn schedule(playlist: &Playlist, count: usize) -> Vec<(usize, Segment)> {
    let mut cursor = playlist.origin;
    (0..count)
        .map(|_| {
            let (track, segment, next) = playlist.step(cursor);
            cursor = next;
            (track, segment)
        })
        .collect()
}

#[test]
fn same_seed_same_schedule_and_seed_changes_order() {
    let lengths = vec![48_000, 96_000, 24_000];
    let a = Playlist::new(lengths.clone(), [1., 5.], 7).unwrap();
    let b = Playlist::new(lengths.clone(), [1., 5.], 7).unwrap();
    let c = Playlist::new(lengths, [1., 5.], 8).unwrap();
    assert_eq!(schedule(&a, 64), schedule(&b, 64));
    assert_ne!(schedule(&a, 64), schedule(&c, 64));
}

#[test]
fn no_track_repeats_back_to_back_and_every_track_plays() {
    let playlist = Playlist::new(vec![1000, 2000, 3000], [0., 0.], 42).unwrap();
    let plays = schedule(&playlist, 300);
    assert_eq!(plays[0].1.start, 0, "first track starts immediately");
    for pair in plays.windows(2) {
        assert_ne!(pair[0].0, pair[1].0, "back-to-back repeat");
    }
    for track in 0..3 {
        assert!(plays.iter().any(|(chosen, _)| *chosen == track));
    }
}

#[test]
fn delay_is_within_authored_bounds_and_single_track_repeats_after_it() {
    let playlist = Playlist::new(vec![10_000], [1., 5.], 3).unwrap();
    let plays = schedule(&playlist, 200);
    let mut gaps = Vec::new();
    for pair in plays.windows(2) {
        assert_eq!(pair[0].1.end - pair[0].1.start, 10_000);
        let gap = pair[1].1.start - pair[0].1.end;
        assert!((48_000..=240_000).contains(&gap), "gap {gap}");
        gaps.push(gap);
    }
    assert!(
        gaps.iter().any(|gap| *gap != gaps[0]),
        "delay is randomized"
    );
}

#[test]
fn queries_match_the_schedule_forward_backward_and_inside_a_play() {
    let mut playlist = Playlist::new(vec![5000, 7000, 3000], [0.5, 1.], 99).unwrap();
    let plays = schedule(&playlist, 200);
    for (track, segment) in &plays[..100] {
        // Inside its own play: the same segment, whatever happened before.
        let middle = segment.start + (segment.end - segment.start) / 2;
        assert_eq!(playlist.next_for(*track, middle), Next::Play(*segment));
    }
    // Backward seek restarts from the origin and stays consistent.
    let (track, segment) = plays[3];
    assert_eq!(playlist.next_for(track, segment.start), Next::Play(segment));
    // From a gap, each track reports its next own play after the query.
    let gap_frame = plays[10].1.end;
    for track in 0..3 {
        let expected = plays
            .iter()
            .find(|(chosen, segment)| *chosen == track && segment.end > gap_frame)
            .map(|(_, segment)| *segment)
            .unwrap();
        assert_eq!(playlist.next_for(track, gap_frame), Next::Play(expected));
    }
}

#[test]
fn invalid_policy_is_refused() {
    assert!(Playlist::new(vec![], [0., 0.], 0).is_err());
    assert!(Playlist::new(vec![0], [0., 0.], 0).is_err());
    assert!(Playlist::new(vec![1; 9], [0., 0.], 0).is_err());
    assert!(Playlist::new(vec![1], [2., 1.], 0).is_err());
    assert!(Playlist::new(vec![1], [-1., 1.], 0).is_err());
    assert!(Playlist::new(vec![1], [0., f32::NAN], 0).is_err());
    assert!(Playlist::new(vec![1], [0., 86_401.], 0).is_err());
}
