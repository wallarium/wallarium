//! Which objects of a scene take part in it: the one rule of the loader, its prefetch and the
//! static analyses (pointer, sound spectrum).
//!
//! An object is hidden by its own `visible` with the user properties resolved or by a hidden ancestor;
//! a composition group that is not drawn is an ancestor of its members. The loader never reads the files of a hidden object,
//! unless a shown one samples its output or a script can show it later.
use serde_json::Value;

use super::{
    Assets, ScriptLoad, array, boolean, diagnose_scene_animations, graph::LayerGraph,
    groups::CompositionGroups, hierarchy::WorldObjects, integer, invalid, is_timeline_image,
    planned_prefix_read, read_scene, shape,
};
use crate::{ContentError, ResolvedProject, SceneScriptPlan};

/// What the loader does with one object.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Presence {
    /// Loaded: it is drawn, or a drawn object samples its output.
    Shown,
    /// Hidden now, but a script can show it: prepared after the rest, a failure is a warning.
    Deferred,
    /// Hidden for as long as this scene runs; its files are not read.
    Absent,
}

/// The objects of a scene JSON with their placement, groups and cross-layer reads.
pub(super) struct PlannedObjects<'a> {
    pub(super) objects: &'a [Value],
    pub(super) graph: LayerGraph,
    pub(super) world: WorldObjects,
    pub(super) groups: CompositionGroups,
    /// Scripts run, so objects can be shown and hidden later.
    pub(super) scripted: bool,
}

/// The authored canvas size of a scene.
pub(super) fn canvas(data: &Value, name: &str) -> Result<[u32; 2], ContentError> {
    let projection = &data["general"]["orthogonalprojection"];
    let size = [
        integer(projection, "width", name)?,
        integer(projection, "height", name)?,
    ];
    if size.iter().any(|&side| side == 0 || side > 16_384) {
        return Err(invalid(name, "orthographic dimensions outside 1..16384"));
    }
    Ok(size)
}

/// The `objects` of a scene, within the loader's bound.
pub(super) fn objects<'a>(data: &'a Value, name: &str) -> Result<&'a [Value], ContentError> {
    let objects = array(data, "objects", name)?;
    if objects.len() > 4096 {
        return Err(invalid(name, "more than 4096 objects"));
    }
    Ok(objects)
}

impl<'a> PlannedObjects<'a> {
    pub(super) fn plan(
        assets: &Assets,
        data: &'a Value,
        size: [u32; 2],
        props: &Value,
        name: &str,
        scripted: bool,
    ) -> Result<Self, ContentError> {
        let objects = objects(data, name)?;
        // Producers of cross-layer reads load before their consumers; draws keep
        // source order. Without such reads the sequence is the source order.
        let planning_objects = shape::planning_objects(objects);
        let graph = (!scripted)
            .then(|| LayerGraph::plan(&planning_objects, props, name))
            .transpose()?;
        // Live visibility is known before deciding which placements to prepare.
        let world = if scripted {
            WorldObjects::plan_live(objects, props, name)?
        } else {
            WorldObjects::resolve(objects, size, props, name)?
        };
        let plan_groups = || {
            CompositionGroups::plan(world.group_objects(objects), name, |object| {
                planned_prefix_read(assets, object, props, name)
            })
        };
        let groups = if scripted {
            crate::warning::with_speculative(plan_groups)?
        } else {
            plan_groups()?
        };
        let graph = match graph {
            Some(graph) => graph,
            None => {
                let visible = crate::warning::with_speculative(|| {
                    (0..objects.len())
                        .map(|index| visible(&world, objects, index, props, name))
                        .collect::<Result<Vec<_>, ContentError>>()
                })?;
                let graph = LayerGraph::plan_with_visibility(
                    &planning_objects,
                    props,
                    name,
                    Some(&visible),
                )?;
                diagnose_scene_animations(data, name, |index, object| {
                    visible[index]
                        || graph.offscreen(index)
                        || !(is_timeline_image(object) || shape::is_object(object))
                });
                graph
            }
        };
        Ok(Self {
            objects,
            graph,
            world,
            groups,
            scripted,
        })
    }

    /// What the loader does with object `index`.
    ///
    /// # Errors
    /// The visibility of the object cannot be resolved.
    pub(super) fn presence(
        &self,
        index: usize,
        props: &Value,
        name: &str,
    ) -> Result<Presence, ContentError> {
        if self.graph.offscreen(index) || visible(&self.world, self.objects, index, props, name)? {
            return Ok(Presence::Shown);
        }
        let object = &self.objects[index];
        let image = object.get("image").and_then(Value::as_str).is_some();
        Ok(if self.scripted && (image || shape::is_object(object)) {
            Presence::Deferred
        } else {
            Presence::Absent
        })
    }
}

fn visible(
    world: &WorldObjects,
    objects: &[Value],
    index: usize,
    props: &Value,
    name: &str,
) -> Result<bool, ContentError> {
    let object = world.get(objects, index);
    boolean(object.get("visible"), true, props, name)
}

/// Which objects a scene shows before any script runs, for the readers that need nothing else of it
/// (sounds, text scripts). A script that drives `visible` of an ancestor counts with its authored
/// value; on the object itself these readers do not support one.
pub(crate) struct ShownAtLoad<'a> {
    objects: &'a [Value],
    world: WorldObjects,
}

impl<'a> ShownAtLoad<'a> {
    /// # Errors
    /// Invalid parent links, or an unreadable `visible` of an object that has children.
    pub(crate) fn plan(
        objects: &'a [Value],
        props: &Value,
        name: &str,
    ) -> Result<Self, ContentError> {
        let mut authored = objects.to_vec();
        for object in &mut authored {
            if let Some(visible) = object.get_mut("visible").and_then(Value::as_object_mut) {
                visible.remove("script");
            }
        }
        // The loader reports the same defects when it reads the scene.
        let world =
            crate::warning::with_speculative(|| WorldObjects::plan_live(&authored, props, name))?;
        Ok(Self { objects, world })
    }

    /// Whether object `index` and all its ancestors are visible.
    ///
    /// # Errors
    /// The visibility of the object cannot be resolved.
    pub(crate) fn shows(
        &self,
        index: usize,
        props: &Value,
        name: &str,
    ) -> Result<bool, ContentError> {
        let own = boolean(self.objects[index].get("visible"), true, props, name)?;
        Ok(own
            && (!self.world.linked(index)
                || visible(&self.world, self.objects, index, props, name)?))
    }
}

/// A part of a scene that a static analysis reads.
pub(crate) enum ScenePart<'a> {
    /// The object itself: its image or its particles.
    Object(&'a Value),
    /// One effect of an object.
    Effect(&'a Value),
}

/// Looks for something in the files of a scene, part by part, without loading or running it: `read`
/// gets the parts that [`PlannedObjects::presence`] keeps.
///
/// Before the scripts run it is not known what they show, so in a scripted scene the hidden parts
/// are read too; one whose files cannot be read cannot be shown either, and counts as nothing.
///
/// # Errors
/// The scene cannot be planned, or `read` failed on a shown part and found nothing in the others.
pub(crate) fn find_in_scene<T>(
    resolved: &ResolvedProject,
    assets: &Assets,
    scripts: Option<&SceneScriptPlan>,
    mut read: impl FnMut(ScenePart<'_>) -> Result<Option<T>, ContentError>,
) -> Result<Option<T>, ContentError> {
    let metadata = resolved.project();
    let (props, name) = (metadata.properties(), metadata.file());
    let applied = scripts
        .map(|plan| plan.apply_indexed(&plan.authored_outcome(), |_| true))
        .transpose()?;
    let script = applied.as_ref().map(|applied| ScriptLoad {
        applied,
        validate_hidden: None,
        pool: None,
    });
    // The loader reports the same defects when it reads the scene.
    crate::warning::with_speculative(|| {
        let (assets, data, _) = read_scene(
            assets,
            metadata,
            crate::SceneCpuBudget::default(),
            None,
            script,
        )?;
        let size = canvas(&data, name)?;
        let planned = PlannedObjects::plan(&assets, &data, size, props, name, script.is_some())?;
        let mut failure = None;
        let mut visit = |part, shown: bool| match read(part) {
            Ok(found) => found,
            Err(error) => {
                if shown {
                    failure.get_or_insert(error);
                }
                None
            }
        };
        for (index, object) in planned.objects.iter().enumerate() {
            let shown = planned.presence(index, props, name)? == Presence::Shown;
            if !shown && !planned.scripted {
                continue;
            }
            if let Some(found) = visit(ScenePart::Object(object), shown) {
                return Ok(Some(found));
            }
            let effects = object.get("effects").and_then(Value::as_array);
            for effect in effects.into_iter().flatten() {
                let effect_shown = boolean(effect.get("visible"), true, props, name)?;
                if !effect_shown && !planned.scripted {
                    continue;
                }
                if let Some(found) = visit(ScenePart::Effect(effect), shown && effect_shown) {
                    return Ok(Some(found));
                }
            }
        }
        failure.map_or(Ok(None), Err)
    })
}
