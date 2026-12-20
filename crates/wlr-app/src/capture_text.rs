//! One fixed-clock authored text snapshot for the ordinary capture command.
use std::{
    path::Path,
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};
use wlr_content::{ResolvedProject, Scene, SceneCpuBudget, SceneFontAliases, SceneTextPlan};
use wlr_script::{
    ClockSnapshot, Retirement, TextProgram, TextTransaction, TextWorker, TextWorkerEvent,
};

use crate::trusted_worker::Executable;

/// Parses only trusted CLI input; a project cannot install aliases.
pub(crate) fn alias(aliases: &mut SceneFontAliases, value: &str) -> Result<()> {
    let (name, asset) = value
        .split_once('=')
        .context("font alias must be systemfont_NAME=ABSOLUTE_FONT")?;
    ensure!(
        Path::new(asset).is_absolute(),
        "text alias font must be an absolute operator-selected path"
    );
    ensure!(
        name.starts_with("systemfont_") && name.len() <= 128 && !asset.is_empty(),
        "invalid text font alias"
    );
    ensure!(
        aliases.len() < 8 && !aliases.contains_key(name),
        "duplicate or excessive text font aliases"
    );
    aliases.insert(name.to_owned(), asset.into());
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn load(
    resolved: &ResolvedProject,
    assets: Option<&Path>,
    executable: Option<&Path>,
    epoch: u64,
    aliases: &SceneFontAliases,
    budget: SceneCpuBudget,
    shader_worker: Option<crate::shader_host::ShaderWorker<'_>>,
    stop: &wlr_platform::StopToken,
) -> Result<Scene> {
    let load = |plan: &SceneTextPlan, values: &[String]| -> Result<Scene> {
        if let Some(worker) = shader_worker {
            crate::shader_host::prepare_scene(worker, stop, None, |options| {
                plan.load_with_options(resolved, assets, values, aliases, budget, Some(options))
            })?
            .context("text capture cancelled during shader preparation")
        } else {
            Ok(plan.load(resolved, assets, values, aliases, budget)?)
        }
    };
    let plan = SceneTextPlan::read(resolved, assets)?;
    if plan.programs().is_empty() {
        return load(&plan, &[]);
    }
    let executable = Executable::open(
        executable.context("authored text capture requires explicit --script-worker")?,
    )?;
    // The child owns its source serialization; this copy bridges the independent
    // content descriptor and VM crates and keeps the retained loader snapshot.
    let programs = plan
        .programs()
        .iter()
        .map(|program| TextProgram {
            properties: program
                .properties
                .iter()
                .map(|(name, value)| {
                    let value = match value {
                        wlr_content::SceneTextProperty::Checkbox(value) => {
                            wlr_script::TextProperty::Checkbox(*value)
                        }
                        wlr_content::SceneTextProperty::Text(value) => {
                            wlr_script::TextProperty::Text(value.clone())
                        }
                    };
                    (name.clone(), value)
                })
                .collect(),
            source: program.source.clone(),
            initial: program.initial.clone(),
        })
        .collect::<Vec<_>>();
    let transaction = TextTransaction {
        generation: 1,
        sequence: 1,
        base_revision: 0,
    };
    let clock = ClockSnapshot::new(epoch)?;
    let mut worker = TextWorker::spawn(executable.path(), &programs, transaction, clock)?;
    let result = (|| {
        let batch = loop {
            match worker.poll()? {
                Some(TextWorkerEvent::Candidate(batch)) => break batch,
                Some(TextWorkerEvent::Accepted) => {
                    bail!("unexpected text acceptance before candidate")
                }
                None => thread::sleep(Duration::from_millis(1)),
            }
        };
        ensure!(
            batch.transaction == transaction && batch.clock == clock,
            "wrong text snapshot identity"
        );
        println!(
            "text capture profile: effect-free transparent glyph source-over; copybackground does not add a framebuffer read; UTC fixed-clock snapshot"
        );
        let scene = load(&plan, &batch.values)?;
        // A capture has no active scene to mutate: ACK commits the complete CPU
        // snapshot, then retirement precedes GPU allocation and file publication.
        worker.accept(transaction, 1)?;
        loop {
            match worker.poll()? {
                Some(TextWorkerEvent::Accepted) => break,
                Some(TextWorkerEvent::Candidate(_)) => bail!("unexpected second text candidate"),
                None => thread::sleep(Duration::from_millis(1)),
            }
        }
        for (program, value) in plan.programs().iter().zip(&batch.values) {
            println!(
                "text snapshot {}",
                serde_json::json!({"object_index":program.object_index,"epoch_millis":epoch,"value":value,"timezone":"UTC"})
            );
        }
        for (alias, asset) in aliases {
            println!(
                "explicit text font alias {alias} -> {}; replacement metrics, no system-font parity",
                asset.display()
            );
        }
        Ok(scene)
    })();
    worker.stop();
    let until = Instant::now() + Duration::from_secs(2);
    while worker.poll_retirement() != Retirement::Reaped {
        if Instant::now() >= until {
            bail!("text child retirement unconfirmed; capture refused; primary={result:?}");
        }
        thread::sleep(Duration::from_millis(1));
    }
    println!("authored text snapshot child reaped before GPU preparation");
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn aliases_are_explicit_absolute_and_unique_host_inputs() {
        let mut aliases = SceneFontAliases::new();
        for value in [
            "systemfont_test=relative.ttf",
            "font=/tmp/font.ttf",
            "systemfont_test=",
            "missing_equals",
        ] {
            assert!(alias(&mut aliases, value).is_err(), "{value}");
        }
        alias(&mut aliases, "systemfont_test=/tmp/font.ttf").unwrap();
        assert_eq!(aliases["systemfont_test"], Path::new("/tmp/font.ttf"));
        assert!(alias(&mut aliases, "systemfont_test=/tmp/other.ttf").is_err());
    }
}
