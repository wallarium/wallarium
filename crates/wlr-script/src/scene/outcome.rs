//! Typed scene runtime result. Produced by trusted bootstrap code that shares
//! the heap with untrusted modules, therefore validated field by field.
use wlr_script_protocol::{
    LayerOutcome, MAX_DIAGNOSTIC_BYTES, MAX_DIAGNOSTICS, MAX_LAYER_EFFECTS, MAX_SCENE_LAYERS,
    ProgramOutcome, SceneOutcome,
};

use super::{SceneError, check_name, check_numbers, check_text, validate_sound, validate_value};

const ALIGNMENTS: [&str; 9] = [
    "center",
    "left",
    "right",
    "top",
    "bottom",
    "topleft",
    "topright",
    "bottomleft",
    "bottomright",
];

/// Checks the whole outcome. The incremental path (`SceneState::apply`)
/// checks the same rules part by part.
pub(crate) fn validate_outcome(
    outcome: &SceneOutcome,
    authored: usize,
    programs: usize,
    sound_layers: Option<&[bool]>,
) -> Result<(), SceneError> {
    validate_counts(
        outcome.layers.len(),
        authored,
        outcome.programs.len(),
        programs,
    )?;
    for (index, layer) in outcome.layers.iter().enumerate() {
        validate_layer_outcome(index, layer, authored, sound_layers)?;
    }
    validate_order(&outcome.order, outcome.layers.len(), |id| {
        outcome.layers[id].destroyed
    })?;
    for program in &outcome.programs {
        validate_program(program)?;
    }
    validate_diagnostics(&outcome.diagnostics)
}

pub(crate) fn validate_counts(
    layers: usize,
    authored: usize,
    programs: usize,
    expected_programs: usize,
) -> Result<(), SceneError> {
    if layers < authored || layers > MAX_SCENE_LAYERS || programs != expected_programs {
        return Err(SceneError::Invalid("scene result counts"));
    }
    Ok(())
}

/// One layer at `index`; `sound_layers` is `None` on the host, whose merged
/// copy does not know layer kinds.
pub(crate) fn validate_layer_outcome(
    index: usize,
    layer: &LayerOutcome,
    authored: usize,
    sound_layers: Option<&[bool]>,
) -> Result<(), SceneError> {
    let invalid = SceneError::Invalid;
    match (&layer.created, index < authored) {
        (None, true) => {
            if layer.destroyed {
                return Err(invalid("authored layer destroyed"));
            }
        }
        (Some(created), false) => {
            match created.template {
                Some(template) if (template as usize) < authored => {
                    if !created.asset.is_empty() {
                        return Err(invalid("created layer template with asset"));
                    }
                }
                Some(_) => return Err(invalid("created layer template")),
                None => {
                    if created.asset.is_empty() {
                        return Err(invalid("created layer asset"));
                    }
                    check_name(&created.asset)?;
                }
            }
            if let Some(workshop) = &created.workshop
                && (workshop.is_empty()
                    || workshop.len() > 32
                    || !workshop.bytes().all(|b| b.is_ascii_digit()))
            {
                return Err(invalid("created layer workshop id"));
            }
        }
        _ => return Err(invalid("created layer identity")),
    }
    let changes = &layer.changes;
    for vector in [changes.origin, changes.scale, changes.angles, changes.color]
        .into_iter()
        .flatten()
    {
        check_numbers(&vector)?;
    }
    if let Some(depth) = changes.parallax_depth {
        check_numbers(&depth)?;
    }
    if let Some(alpha) = changes.alpha {
        check_numbers(&[alpha])?;
    }
    if let Some(position) = changes.texture_animation
        && !(position.is_finite() && (0.0..=86_400.0 * 512.0).contains(&position))
    {
        return Err(invalid("layer texture animation position"));
    }
    if let Some(text) = &changes.text {
        check_text(text)?;
    }
    if let Some(pointsize) = changes.pointsize
        && (!pointsize.is_finite() || pointsize <= 0.0)
    {
        return Err(invalid("layer pointsize"));
    }
    if let Some(sound) = &changes.sound {
        // Only authored sound layers carry sound state. The host's
        // merged copy does not know layer kinds; it ignores sound
        // state of layers that are not its sound layers.
        if sound_layers.is_some_and(|kinds| !kinds.get(index).copied().unwrap_or(false)) {
            return Err(invalid("sound state on a non-sound layer"));
        }
        validate_sound(sound)?;
    }
    if let Some(alignment) = &changes.alignment
        && !ALIGNMENTS.contains(&alignment.as_str())
    {
        return Err(invalid("layer alignment"));
    }
    if changes.effects.len() > MAX_LAYER_EFFECTS
        || changes
            .effects
            .iter()
            .any(|e| e.index as usize >= MAX_LAYER_EFFECTS)
        || changes.effects.windows(2).any(|w| w[0].index >= w[1].index)
    {
        return Err(invalid("layer effect changes"));
    }
    Ok(())
}

/// Draw order over `layers` layers: every live layer once, no destroyed one.
pub(crate) fn validate_order(
    order: &[u32],
    layers: usize,
    destroyed: impl Fn(usize) -> bool,
) -> Result<(), SceneError> {
    let mut seen = vec![false; layers];
    for &id in order {
        let id = id as usize;
        if id >= layers || seen[id] || destroyed(id) {
            return Err(SceneError::Invalid("scene order"));
        }
        seen[id] = true;
    }
    if seen
        .iter()
        .enumerate()
        .any(|(id, seen)| !*seen && !destroyed(id))
    {
        return Err(SceneError::Invalid("scene order misses a live layer"));
    }
    Ok(())
}

pub(crate) fn validate_program(program: &ProgramOutcome) -> Result<(), SceneError> {
    match &program.value {
        Some(value) => validate_value(value),
        None => Ok(()),
    }
}

pub(crate) fn validate_diagnostics(diagnostics: &[String]) -> Result<(), SceneError> {
    if diagnostics.len() > MAX_DIAGNOSTICS
        || diagnostics
            .iter()
            .any(|line| line.len() > MAX_DIAGNOSTIC_BYTES * 4)
    {
        return Err(SceneError::Invalid("diagnostic bounds"));
    }
    Ok(())
}
