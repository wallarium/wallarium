//! Applies one user property to a running Scene, Web or Video session.
//!
//! One call: name and typed value in, [`ApplyOutcome`] out. The value is
//! validated against the wallpaper schema first (rejection changes nothing).
//! Web gets it as a page event (`applyUserProperties`), a Scene image object
//! updates its color/alpha/visibility in place, Video has no consumer. Any
//! other Scene consumer answers `NeedsReprepare` without changing the session:
//! the manager's prepare/activate transaction then replaces it and keeps the
//! old session if preparation fails.

use std::collections::BTreeMap;

use crate::manager::WorkerControl;
use wlr_content::{
    ApplyOutcome, ImageLayerState, PropertyRejection, PropertySnapshot, PropertyValue,
    RejectionCode, ScenePropertyBindings, ScenePropertyPlan,
};

/// The running session a change is applied to.
pub(crate) enum LiveTarget<'a> {
    Scene {
        renderer: &'a mut wlr_render::SceneRenderer,
        gpu: &'a wlr_render::Gpu,
    },
    Web(&'a mut crate::web::WebPlayback),
    Video,
}

/// Scene objects that can change in place, with their current composite state.
#[derive(Debug, Clone)]
pub(crate) struct SceneTargets {
    bindings: ScenePropertyBindings,
    object_images: Vec<Option<usize>>,
    layers: BTreeMap<usize, ImageLayerState>,
}

impl SceneTargets {
    /// `object_images` is the image each scene object produced when `scene` was loaded.
    pub(crate) fn new(
        bindings: ScenePropertyBindings,
        object_images: Vec<Option<usize>>,
        scene: &wlr_content::Scene,
    ) -> Self {
        let layers = object_images
            .iter()
            .flatten()
            .filter_map(|&index| {
                let image = scene.images.get(index)?;
                Some((
                    index,
                    ImageLayerState {
                        origin: image.origin,
                        pivot: image.pivot,
                        size: image.size,
                        scale: image.scale,
                        angles: image.angles,
                        color: image.color,
                        visible: true,
                    },
                ))
            })
            .collect();
        Self {
            bindings,
            object_images,
            layers,
        }
    }
}

/// Effective values of one running session, updated by applied changes.
#[derive(Debug, Clone)]
pub(crate) struct LiveProperties {
    snapshot: PropertySnapshot,
    scene: Option<SceneTargets>,
}

impl LiveProperties {
    pub(crate) fn new(snapshot: PropertySnapshot, scene: Option<SceneTargets>) -> Self {
        Self { snapshot, scene }
    }

    /// Validates and applies one change. Rejected and `NeedsReprepare` leave
    /// the session and the stored values unchanged.
    pub(crate) fn apply(
        &mut self,
        target: LiveTarget<'_>,
        name: &str,
        value: &PropertyValue,
    ) -> ApplyOutcome {
        let authored = match self.snapshot.validate_user_value(name, value) {
            Ok(authored) => authored,
            Err(reason) => return ApplyOutcome::Rejected { reason },
        };
        let next = match self.snapshot.with_user_values([(&name.to_owned(), value)]) {
            Ok(next) => next,
            Err(reason) => return ApplyOutcome::Rejected { reason },
        };
        let outcome = match target {
            LiveTarget::Video => ApplyOutcome::no_consumer(),
            LiveTarget::Web(playback) => match playback.update_user_properties(&next) {
                Ok(()) => ApplyOutcome::applied(),
                Err(error) => ApplyOutcome::Rejected {
                    reason: PropertyRejection::new(
                        RejectionCode::NotSupported,
                        format!("{error:#}"),
                    ),
                },
            },
            LiveTarget::Scene { renderer, gpu } => match &mut self.scene {
                None => ApplyOutcome::NeedsReprepare,
                Some(scene) => apply_scene(scene, renderer, gpu, name, authored),
            },
        };
        if outcome.is_applied() {
            self.snapshot = next;
        }
        outcome
    }
}

fn apply_scene(
    scene: &mut SceneTargets,
    renderer: &mut wlr_render::SceneRenderer,
    gpu: &wlr_render::Gpu,
    name: &str,
    authored: serde_json::Value,
) -> ApplyOutcome {
    let plan = match scene.bindings.plan(name, &authored, &scene.object_images) {
        Ok(plan) => plan,
        // The loader would refuse this value at preparation as well.
        Err(error) => {
            return ApplyOutcome::Rejected {
                reason: PropertyRejection::new(RejectionCode::OutOfRange, error.to_string()),
            };
        }
    };
    let updates = match plan {
        ScenePropertyPlan::NoConsumer => {
            scene.bindings.commit(name, authored);
            return ApplyOutcome::no_consumer();
        }
        ScenePropertyPlan::Reprepare => return ApplyOutcome::NeedsReprepare,
        ScenePropertyPlan::Images(updates) => updates,
    };
    let mut applied: Vec<(usize, ImageLayerState)> = Vec::with_capacity(updates.len());
    for update in updates {
        let Some(previous) = scene.layers.get(&update.image).cloned() else {
            eprintln!(
                "property {name:?}: image {} has no layer state",
                update.image
            );
            return rollback(scene, renderer, gpu, applied);
        };
        let mut state = previous.clone();
        state.color = update.color;
        state.visible = update.visible;
        if let Err(error) = renderer.set_image_layer(gpu, update.image, &state) {
            eprintln!(
                "property {name:?}: image {} not updated in place: {error}",
                update.image
            );
            return rollback(scene, renderer, gpu, applied);
        }
        scene.layers.insert(update.image, state);
        applied.push((update.image, previous));
    }
    scene.bindings.commit(name, authored);
    ApplyOutcome::applied()
}

/// Restores already-written layers; the change then goes through preparation.
fn rollback(
    scene: &mut SceneTargets,
    renderer: &mut wlr_render::SceneRenderer,
    gpu: &wlr_render::Gpu,
    applied: Vec<(usize, ImageLayerState)>,
) -> ApplyOutcome {
    for (image, previous) in applied.into_iter().rev() {
        // Restoring a state this renderer accepted a moment ago cannot fail
        // for a new reason; a failure is still reported, not hidden.
        if let Err(error) = renderer.set_image_layer(gpu, image, &previous) {
            eprintln!("live property rollback of image {image} failed: {error}");
        }
        scene.layers.insert(image, previous);
    }
    ApplyOutcome::NeedsReprepare
}

/// One change sent by the manager (`set-property` worker command).
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct PropertyChange {
    pub revision: u64,
    pub name: String,
    pub value: PropertyValue,
}

impl PropertyChange {
    /// Worker command payload: `{"revision":N,"name":"..","value":{"type":..,"value":..}}`.
    pub(crate) fn command(&self) -> serde_json::Value {
        serde_json::json!({"revision":self.revision,"name":self.name,"value":self.value})
    }
}

/// Applies pending changes in order and reports each outcome to the manager.
/// An applied value is recorded in the inbox. Returns whether any was applied.
pub(crate) fn apply_property_changes(
    control: &WorkerControl,
    mut apply: impl FnMut(&PropertyChange) -> ApplyOutcome,
) -> bool {
    let mut applied = false;
    for change in control.take_property_changes() {
        let outcome = apply(&change);
        applied |= outcome.is_applied();
        control.property_outcome(&change, &outcome);
    }
    applied
}

/// Restores recorded values on a fresh session without consuming commands or
/// reporting outcomes to the manager. Returns whether any was applied.
pub(crate) fn replay_applied_properties(
    control: &WorkerControl,
    mut apply: impl FnMut(&str, &PropertyValue) -> ApplyOutcome,
) -> bool {
    let mut applied = false;
    for (name, value) in control.applied_properties() {
        let outcome = apply(&name, &value);
        if outcome.is_applied() {
            applied = true;
        } else {
            eprintln!("replayed property {name:?} not applied: {outcome:?}");
        }
    }
    applied
}

/// Bounded queue of pending changes plus the values applied in place.
#[derive(Debug, Default)]
pub(crate) struct PropertyInbox {
    pending: std::collections::VecDeque<PropertyChange>,
    applied: BTreeMap<String, PropertyValue>,
    revision: u64,
}

/// More pending changes than any interactive editor produces between frames.
const MAX_PENDING: usize = 64;

impl PropertyInbox {
    pub(crate) fn push(&mut self, payload: &serde_json::Value) -> anyhow::Result<()> {
        use anyhow::Context;
        let fields = payload
            .as_object()
            .filter(|fields| fields.len() == 3)
            .context("invalid property command")?;
        let revision = fields["revision"]
            .as_u64()
            .context("property revision missing")?;
        anyhow::ensure!(revision > self.revision, "stale property revision");
        let name = fields
            .get("name")
            .and_then(serde_json::Value::as_str)
            .filter(|name| !name.is_empty() && name.len() <= 1024)
            .context("property name missing")?;
        let value = serde_json::from_value(fields["value"].clone())
            .context("property value must be typed")?;
        anyhow::ensure!(
            self.pending.len() < MAX_PENDING,
            "too many pending property changes"
        );
        self.revision = revision;
        self.pending.push_back(PropertyChange {
            revision,
            name: name.to_owned(),
            value,
        });
        Ok(())
    }

    pub(crate) fn take(&mut self) -> Vec<PropertyChange> {
        self.pending.drain(..).collect()
    }

    pub(crate) fn record(&mut self, change: &PropertyChange, outcome: &ApplyOutcome) {
        if outcome.is_applied() {
            self.applied
                .insert(change.name.clone(), change.value.clone());
        }
    }

    pub(crate) fn applied(&self) -> Vec<(String, PropertyValue)> {
        self.applied
            .iter()
            .map(|(name, value)| (name.clone(), value.clone()))
            .collect()
    }
}

#[cfg(test)]
#[path = "../tests/live_properties/capture.rs"]
mod tests;
