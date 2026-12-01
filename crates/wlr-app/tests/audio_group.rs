#![cfg(target_os = "linux")]

use anyhow::{Context, Result, ensure};
use std::{
    fs,
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

struct Preview {
    child: Child,
    log: PathBuf,
}
impl Preview {
    fn stop(&mut self) -> Result<()> {
        if self.child.try_wait()?.is_none() {
            self.child.kill()?;
        }
        self.child.wait()?;
        Ok(())
    }
}
impl Drop for Preview {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}
fn launch(
    root: &Path,
    sink: &str,
    directory: &Path,
    name: &str,
    duration: &str,
) -> Result<Preview> {
    let log = directory.join(name);
    let output = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&log)?;
    // Retain one owned log inode for the child's stdout and stderr.
    let error = output.try_clone()?;
    let child = Command::new(env!("CARGO_BIN_EXE_wallarium"))
        .arg("preview")
        .arg(root)
        .args([
            "--size",
            "320x180",
            "--fps",
            "10",
            "--duration",
            duration,
            "--audio-volume",
            "20",
            "--audio-sink",
            sink,
        ])
        .stdin(Stdio::null())
        .stdout(output)
        .stderr(error)
        .spawn()?;
    Ok(Preview { child, log })
}
fn own_inputs(sink: &str) -> Result<Vec<u32>> {
    let sinks = Command::new("/usr/bin/timeout")
        .args(["2s", "/usr/bin/pactl", "list", "short", "sinks"])
        .output()?;
    ensure!(sinks.status.success(), "pactl sink inventory failed");
    let text = std::str::from_utf8(&sinks.stdout)?;
    let index = text
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            Some((fields.next()?, fields.next()?))
        })
        .find_map(|(index, name)| (name == sink).then_some(index))
        .context("test-owned sink absent")?;
    let inputs = Command::new("/usr/bin/timeout")
        .args(["2s", "/usr/bin/pactl", "list", "short", "sink-inputs"])
        .output()?;
    ensure!(inputs.status.success(), "pactl sink-input inventory failed");
    std::str::from_utf8(&inputs.stdout)?
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let id = fields.next()?;
            (fields.next()? == index).then(|| id.parse::<u32>())
        })
        .collect::<std::result::Result<Vec<_>, _>>()
        .map_err(Into::into)
}
fn own_streams(sink: &str) -> Result<usize> {
    Ok(own_inputs(sink)?.len())
}

fn wait_streams(sink: &str, count: usize, timeout: Duration) -> Result<()> {
    let deadline = Instant::now() + timeout;
    loop {
        if own_streams(sink)? == count {
            return Ok(());
        }
        ensure!(
            Instant::now() < deadline,
            "owned sink did not reach {count} streams"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}
fn wait_normal(preview: &mut Preview, timeout: Duration) -> Result<String> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(status) = preview.child.try_wait()? {
            let log = fs::read_to_string(&preview.log)?;
            ensure!(status.success(), "preview failed: {log}");
            ensure!(
                log.contains("Deadline")
                    && log.contains(" frames in ")
                    && !log.contains("; 0 frames in "),
                "preview did not present normally: {log}"
            );
            return Ok(log);
        }
        ensure!(
            Instant::now() < deadline,
            "preview exceeded bounded lifetime"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
#[ignore = "requires explicit test-owned sink, real audio project and bounded Wayland previews"]
fn two_real_visual_clients_take_over_after_confirmed_owner_exit_without_duplicate_audio()
-> Result<()> {
    let sink = std::env::var("WLR_AUDIO_TEST_SINK").context("explicit test-owned sink required")?;
    ensure!(sink.starts_with("wlr_audio_test_"), "refuse non-test sink");
    let project =
        std::env::var_os("WLR_AUDIO_GROUP_PROJECT").context("WLR_AUDIO_GROUP_PROJECT required")?;
    let root = Path::new(&project).canonicalize()?;
    ensure!(
        own_streams(&sink)? == 0,
        "owned sink must be idle before proof"
    );
    let path = std::env::temp_dir().join(format!("wlr-audio-group-native-{}", std::process::id()));
    fs::DirBuilder::new().mode(0o700).create(&path)?;
    struct Logs(PathBuf);
    impl Drop for Logs {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    let logs = Logs(path);
    let mut primary = launch(&root, &sink, &logs.0, "primary.log", "8")?;
    let mut secondary = None;
    let result = (|| -> Result<()> {
        wait_streams(&sink, 1, Duration::from_secs(4))?;
        let original_input = own_inputs(&sink)?[0];
        secondary = Some(launch(&root, &sink, &logs.0, "secondary.log", "12")?);
        let secondary = secondary.as_mut().expect("launched secondary");
        std::thread::sleep(Duration::from_secs(2));
        ensure!(
            primary.child.try_wait()?.is_none() && secondary.child.try_wait()?.is_none(),
            "both clients must remain live"
        );
        ensure!(
            own_streams(&sink)? == 1,
            "duplicate client opened another playback stream"
        );
        let diagnostic = fs::read_to_string(&secondary.log)?;
        ensure!(
            diagnostic.contains("already has an owner")
                && diagnostic.contains("waiting for ownership"),
            "missing duplicate policy: {diagnostic}"
        );
        let primary_log = wait_normal(&mut primary, Duration::from_secs(10))?;
        ensure!(
            secondary.child.try_wait()?.is_none(),
            "secondary must outlive primary"
        );
        let takeover = Instant::now();
        let replacement_input = loop {
            let ids = own_inputs(&sink)?;
            ensure!(ids.len() <= 1, "duplicate playback during takeover");
            if let Some(id) = ids.first()
                && *id != original_input
            {
                break *id;
            }
            ensure!(
                takeover.elapsed() < Duration::from_secs(5),
                "secondary did not obtain a NEW native input within5s"
            );
            ensure!(
                secondary.child.try_wait()?.is_none(),
                "secondary exited before takeover"
            );
            std::thread::sleep(Duration::from_millis(50));
        };
        eprintln!(
            "secondary automatic takeover old_input={original_input} new_input={replacement_input} after owner exit within {:?}",
            takeover.elapsed()
        );
        let secondary_log = wait_normal(secondary, Duration::from_secs(8))?;
        ensure!(
            own_streams(&sink)? == 0,
            "native playback leaked after both clients exited"
        );
        eprintln!(
            "group-primary pid={} {primary_log}\ngroup-secondary pid={} {secondary_log}\nowned server streams:1 with two live clients,1 after automatic takeover,0 after both exits",
            primary.child.id(),
            secondary.child.id()
        );
        Ok(())
    })();
    let primary_cleanup = primary.stop();
    let secondary_cleanup = secondary.as_mut().map_or(Ok(()), Preview::stop);
    let cleanup = [primary_cleanup, secondary_cleanup]
        .into_iter()
        .filter_map(Result::err)
        .map(|error| format!("{error:#}"))
        .collect::<Vec<_>>();
    if cleanup.is_empty() {
        result
    } else {
        let message = format!("preview cleanup: {}", cleanup.join("; "));
        match result {
            Ok(()) => Err(anyhow::anyhow!(message)),
            Err(primary) => Err(primary.context(message)),
        }
    }
}
