//! Orders of actions of a client and of the person with random pauses between them:
//! in the end the file, the wish of the service and the screens agree, and the last
//! action counts.

use super::*;

/// Orders that once ended wrong.
const KNOWN: [u64; 7] = [1001, 1026, 2010, 3008, 3038, 4026, 5032];

struct Random(u64);

impl Random {
    fn below(&mut self, limit: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 11) % limit
    }

    fn index(&mut self, limit: u64) -> usize {
        usize::try_from(self.below(limit)).unwrap()
    }

    fn rate(&mut self, from: u32) -> u32 {
        from + u32::try_from(self.below(20)).unwrap()
    }
}

/// What the file may say about one monitor.
struct Expected {
    output: &'static str,
    /// Since the last time everything agreed; the last one is the last wish.
    wallpapers: Vec<String>,
    rates: Vec<u32>,
    stopped: bool,
    /// The last choice of a client was the bad one.
    bad_choice: bool,
}

impl Expected {
    fn now(story: &Story, output: &'static str) -> Self {
        let (wallpaper, rate) = story.in_file(output);
        Self {
            output,
            wallpapers: vec![wallpaper],
            rates: vec![rate],
            stopped: !story.runs(output),
            bad_choice: false,
        }
    }
}

fn saved(story: &Story) -> bool {
    story.state() == ConfigState::Saved {}
}

/// Plays the order `seed`; returns what is wrong in the end.
fn play(seed: u64) -> Vec<String> {
    let mut random = Random(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
    let shared = random.below(2) == 0;
    let mut story = Story::new(|world| {
        let second = &world.good[usize::from(!shared)];
        let (first, second) = (place(&world.good[0]), place(second));
        format!(
            "[monitor.A]\nwallpaper = \"{first}\"\nfps = 30\n\
             [monitor.B]\nwallpaper = \"{second}\"\nfps = 30\n"
        )
    });
    let world = &mut story.world;
    let names = [&world.good[0], &world.good[1], &world.broken].map(place);
    world.start_up.set(1 + random.index(40));
    world.lingers = random.index(12);
    let mut expected = ["A", "B"].map(|output| Expected::now(&story, output));
    // Something may have been undone: the last wish need not be the one that acts.
    let mut undone = false;
    let mut trace = vec![format!("seed {seed}, shared {shared}")];
    for _ in 0..3 + random.below(6) {
        let one = random.index(2);
        let which = if random.below(4) == 0 {
            vec![0, 1]
        } else {
            vec![one]
        };
        let on: Vec<_> = which.iter().map(|&index| expected[index].output).collect();
        match random.below(10) {
            0..=3 => {
                let name = random.index(5).min(2);
                let name = if name == 2 && random.below(2) == 0 {
                    0
                } else {
                    name
                };
                trace.push(format!("client {on:?} wallpaper {name}"));
                if let Err(error) = story.try_change(choice(&on, &names[name])) {
                    trace.push(format!("refused: {error:#}"));
                }
                undone |= name == 2;
                for &index in &which {
                    let monitor = &mut expected[index];
                    monitor.stopped = false;
                    monitor.bad_choice = name == 2;
                    if name != 2 {
                        monitor.wallpapers.push(names[name].clone());
                    }
                }
            }
            4 | 5 => {
                let value = random.rate(40);
                trace.push(format!("client {on:?} fps {value}"));
                if let Err(error) = story.try_change(rate(&on, value)) {
                    trace.push(format!("refused: {error:#}"));
                }
                for &index in &which {
                    expected[index].rates.push(value);
                }
            }
            6 => {
                let name = random.index(3);
                let monitor = &mut expected[one];
                trace.push(format!("person {} wallpaper {name}", monitor.output));
                if story.in_file(monitor.output).0 != names[name] {
                    story.save(&[wallpaper(monitor.output, &names[name])]);
                    monitor.wallpapers.push(names[name].clone());
                    monitor.stopped = false;
                    monitor.bad_choice = false;
                    undone = true;
                }
            }
            7 => {
                let value = random.rate(70);
                let monitor = &mut expected[one];
                trace.push(format!("person {} fps {value}", monitor.output));
                if story.in_file(monitor.output).1 != value {
                    story.save(&[fps(monitor.output, value)]);
                    monitor.rates.push(value);
                    undone = true;
                }
            }
            8 => {
                let monitor = &mut expected[one];
                trace.push(format!("stop {}", monitor.output));
                match story.world.stop(&[monitor.output]) {
                    Ok(()) => {
                        monitor.stopped = true;
                        if monitor.bad_choice {
                            // Nobody has seen yet that it is bad.
                            monitor.wallpapers.push(names[2].clone());
                        }
                    }
                    Err(error) => trace.push(format!("refused: {error:#}")),
                }
                story.world.note_launches();
            }
            _ => {
                trace.push("rest".into());
                story.run(250);
                if saved(&story) {
                    let stopped = expected.each_ref().map(|monitor| monitor.stopped);
                    expected = ["A", "B"].map(|output| Expected::now(&story, output));
                    for (monitor, stopped) in expected.iter_mut().zip(stopped) {
                        monitor.stopped = stopped;
                    }
                    undone = false;
                }
            }
        }
        let passes = random.index(60);
        trace.push(format!("  {passes} passes"));
        story.run(passes);
    }
    let mut wrong = settle(&mut story);
    for monitor in &expected {
        wrong.extend(disagreements(&story, monitor, undone, &names[2]));
    }
    if fs::read_to_string(&story.copy).unwrap_or_default() != story.text() {
        wrong.push("the copy is not the file".into());
    }
    if !wrong.is_empty() {
        wrong.extend(trace);
    }
    wrong
}

/// Lets everything come to rest, also what waits for minutes.
fn settle(story: &mut Story) -> Vec<String> {
    for _ in 0..40 {
        story.run(60);
        if saved(story) {
            break;
        }
    }
    story.run(300);
    for minutes in 1..4 {
        if saved(story) {
            break;
        }
        story.world.waits_are_over();
        story.run(100);
        let later = Instant::now() + Duration::from_mins(minutes);
        let _ = story.world.server().poll_owned_recovery_at(later);
        story.world.note_launches();
        story.world.server().settle_transactions_at(later);
        story.run(300);
    }
    if saved(story) {
        Vec::new()
    } else {
        let status = crate::manager_runtime::control::initial_snapshot(&story.world.fixture.server);
        let outputs = status.outputs.iter().map(|output| {
            let (name, stage) = (&output.name, output.stage);
            let (recovery, failure) = (&output.recovery, &output.last_failure);
            format!("{name}: {stage:?}, {recovery:?}, {failure:?}")
        });
        let mut wrong = vec![format!("not saved: {:?}", story.state())];
        wrong.extend(outputs);
        wrong
    }
}

fn disagreements(story: &Story, monitor: &Expected, undone: bool, broken: &str) -> Vec<String> {
    let output = monitor.output;
    let (wallpaper, rate) = story.in_file(output);
    let mut wrong = Vec::new();
    let wallpaper_fits = if undone {
        monitor.wallpapers.contains(&wallpaper)
    } else {
        monitor.wallpapers.last() == Some(&wallpaper)
    };
    let rate_fits = if undone {
        monitor.rates.contains(&rate)
    } else {
        monitor.rates.last() == Some(&rate)
    };
    if !wallpaper_fits || !rate_fits {
        wrong.push(format!("{output}: the file says {wallpaper}, {rate}"));
    }
    let wanted = place(&story.world.fixture.server.desired[output]);
    if wallpaper != broken && wanted != wallpaper {
        wrong.push(format!("{output}: {wanted} is wanted, not {wallpaper}"));
    }
    if story.fps(output) != rate {
        wrong.push(format!("{output}: {} fps, not {rate}", story.fps(output)));
    }
    if monitor.stopped && story.runs(output) {
        wrong.push(format!("{output}: stopped last, and runs"));
    }
    if story.runs(output) && !story.shows(output, &wanted) {
        wrong.push(format!("{output}: shows {:?}", story.world.shows(output)));
    }
    wrong
}

fn all_agree(seeds: impl IntoIterator<Item = u64>) {
    let wrong: Vec<_> = seeds
        .into_iter()
        .map(play)
        .filter(|wrong| !wrong.is_empty())
        .collect();
    assert!(wrong.is_empty(), "{wrong:#?}");
}

#[test]
fn the_known_orders_agree() {
    all_agree(KNOWN);
}

/// `WLR_ORDERS=1000,40` plays forty orders from this one.
#[test]
#[ignore = "a long search for orders that end wrong"]
fn many_orders_agree() {
    let orders = std::env::var("WLR_ORDERS").unwrap();
    let (from, count) = orders.split_once(',').unwrap();
    let from: u64 = from.parse().unwrap();
    all_agree(from..from + count.parse::<u64>().unwrap());
}
