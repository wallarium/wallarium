//! Parent links of scene objects (`"parent": <object id>`).
//!
//! A child's `origin`, `scale` and `angles` are local to its parent: the world
//! placement is the parent's world placement composed with the local one, and
//! a child is visible only while every ancestor is visible (decisions `scene/world-transform-composition`, `scene/visibility-inherited-only`, `scene/draw-order-source-order`).
//! Colour and alpha are not inherited. Draw order stays the source order.
//! Missing parents, cycles and chains deeper than [`MAX_DEPTH`] are explicit
//! errors (decision `scene/broken-refs-load-error`).

use std::borrow::Cow;
use std::cell::RefCell;

use serde_json::Value;

use crate::warning::{DeferredWarnings, with_speculative};
use crate::{ContentError, ContentWarning, invalid, unsupported};

/// Longest accepted chain of ancestors above an object (upstream bound).
pub(crate) const MAX_DEPTH: usize = 32;

/// Placement of one object: local as authored, or world after composition.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Placement {
    pub origin: [f32; 3],
    pub scale: [f32; 3],
    /// Euler angles in radians; only Z is composed by rotation.
    pub angles: [f32; 3],
    pub visible: bool,
}

impl Placement {
    /// World placement of `local` under this (already resolved) parent.
    ///
    /// The local origin is scaled by the parent scale and rotated by the parent
    /// Z angle about the parent origin; scales multiply, angles add (upstream
    /// `CImage::resolveTransform`, a0ddce58). X/Y angles are summed only so
    /// that the loader still refuses a 3D rotation inherited from a parent.
    #[must_use]
    pub(crate) fn compose(&self, local: &Placement) -> Placement {
        let (sin, cos) = self.angles[2].sin_cos();
        let x = local.origin[0] * self.scale[0];
        let y = local.origin[1] * self.scale[1];
        Placement {
            origin: [
                self.origin[0] + cos * x - sin * y,
                self.origin[1] + sin * x + cos * y,
                self.origin[2] + local.origin[2] * self.scale[2],
            ],
            scale: [
                local.scale[0] * self.scale[0],
                local.scale[1] * self.scale[1],
                local.scale[2] * self.scale[2],
            ],
            angles: [
                local.angles[0] + self.angles[0],
                local.angles[1] + self.angles[1],
                local.angles[2] + self.angles[2],
            ],
            visible: self.visible && local.visible,
        }
    }
}

/// Validated parent index of every object.
#[derive(Clone, Debug, Default)]
pub(crate) struct Links {
    parents: Vec<Option<usize>>,
    children: Vec<Vec<usize>>,
}

impl Links {
    /// Reads `parent` of every object and validates the forest.
    ///
    /// # Errors
    /// `parent` is not an object id, names no object or an ambiguous id,
    /// forms a cycle, or the chain is deeper than [`MAX_DEPTH`].
    pub(crate) fn parse(objects: &[Value], asset: &str) -> Result<Self, ContentError> {
        let mut parents = vec![None; objects.len()];
        if !objects.iter().any(has_parent) {
            return Ok(Self {
                parents,
                children: vec![Vec::new(); objects.len()],
            });
        }
        let ids: Vec<Option<u64>> = objects
            .iter()
            .map(|object| object.get("id").and_then(Value::as_u64))
            .collect();
        for (index, object) in objects.iter().enumerate() {
            let Some(value) = object.get("parent").filter(|v| !v.is_null()) else {
                continue;
            };
            let label = object_label(object, index);
            let id = value
                .as_u64()
                .ok_or_else(|| invalid(asset, format!("{label}: parent is not an object id")))?;
            let mut matches = ids
                .iter()
                .enumerate()
                .filter(|(_, candidate)| **candidate == Some(id));
            let Some((parent, _)) = matches.next() else {
                return Err(invalid(
                    asset,
                    format!("{label}: parent {id} names no object"),
                ));
            };
            if matches.next().is_some() {
                return Err(invalid(
                    asset,
                    format!("{label}: parent {id} names several objects"),
                ));
            }
            if is_particle(&objects[parent]) || is_particle(object) {
                // Particle placement composes full 3D bases; mixing it with the
                // 2D layer hierarchy is not modelled (not in the corpus).
                return Err(unsupported(asset, "parented particle object"));
            }
            parents[index] = Some(parent);
        }
        let mut children = vec![Vec::new(); objects.len()];
        for (child, parent) in parents.iter().enumerate() {
            if let Some(parent) = parent {
                children[*parent].push(child);
            }
        }
        let links = Self { parents, children };
        // Cycles first: an object leading into a cycle is reported by the cycle.
        for (index, object) in objects.iter().enumerate() {
            if links.on_cycle(index) {
                return Err(invalid(
                    asset,
                    format!("{}: parent cycle", object_label(object, index)),
                ));
            }
        }
        for (index, object) in objects.iter().enumerate() {
            if links.depth_exceeds(index) {
                return Err(invalid(
                    asset,
                    format!(
                        "{}: parent chain deeper than {MAX_DEPTH}",
                        object_label(object, index)
                    ),
                ));
            }
        }
        Ok(links)
    }

    /// Whether following parents from `index` returns to it. Every object of
    /// a cycle is on it, so checking each object finds every cycle.
    fn on_cycle(&self, index: usize) -> bool {
        let mut current = index;
        for _ in 0..self.parents.len() {
            match self.parents[current] {
                Some(parent) if parent == index => return true,
                Some(parent) => current = parent,
                None => return false,
            }
        }
        false
    }

    fn depth_exceeds(&self, index: usize) -> bool {
        let mut current = index;
        for _ in 0..MAX_DEPTH {
            match self.parents[current] {
                Some(parent) => current = parent,
                None => return false,
            }
        }
        self.parents[current].is_some()
    }

    /// Parent of an object, if any.
    #[must_use]
    pub(crate) fn parent(&self, index: usize) -> Option<usize> {
        self.parents.get(index).copied().flatten()
    }

    /// Whether any object has a parent.
    #[must_use]
    pub(crate) fn any(&self) -> bool {
        self.parents.iter().any(Option::is_some)
    }

    /// Whether an object is a parent or has one.
    #[must_use]
    pub(crate) fn linked(&self, index: usize) -> bool {
        self.parent(index).is_some() || self.children.get(index).is_some_and(|c| !c.is_empty())
    }

    /// Ancestors of an object, nearest first (validated depth ≤ [`MAX_DEPTH`]).
    pub(crate) fn ancestors(&self, index: usize) -> impl Iterator<Item = usize> + '_ {
        std::iter::successors(self.parent(index), |&current| self.parent(current)).take(MAX_DEPTH)
    }

    /// Topmost ancestor of an object, or the object itself.
    #[must_use]
    pub(crate) fn root(&self, index: usize) -> usize {
        self.ancestors(index).last().unwrap_or(index)
    }

    /// Descendants of an object, every one after its parent.
    #[must_use]
    pub(crate) fn descendants(&self, index: usize) -> Vec<usize> {
        let mut out = Vec::new();
        let mut frontier = vec![index];
        while let Some(current) = frontier.pop() {
            for &child in &self.children[current] {
                out.push(child);
                frontier.push(child);
            }
        }
        out
    }

    /// World placement from the local placement along one ancestor chain.
    pub(crate) fn world<E>(
        &self,
        index: usize,
        local: impl Fn(usize) -> Result<Placement, E>,
    ) -> Result<Placement, E> {
        let chain: Vec<usize> = self.ancestors(index).collect();
        let mut chain = chain.into_iter().rev();
        let Some(root) = chain.next() else {
            return local(index);
        };
        let mut resolved = local(root)?;
        for ancestor in chain {
            resolved = resolved.compose(&local(ancestor)?);
        }
        Ok(resolved.compose(&local(index)?))
    }
}

fn has_parent(object: &Value) -> bool {
    object.get("parent").is_some_and(|value| !value.is_null())
}

/// Same dispatch as the loader: a particle is neither an image nor a text.
fn is_particle(object: &Value) -> bool {
    object.get("image").and_then(Value::as_str).is_none()
        && object.get("text").is_none()
        && object.get("particle").and_then(Value::as_str).is_some()
}

fn object_label(object: &Value, index: usize) -> String {
    match object.get("id").and_then(Value::as_u64) {
        Some(id) => format!("object {id}"),
        None => format!("object #{index}"),
    }
}

/// Local placement of an authored object, with the loader's default origin:
/// the scene centre for a root image, shape or text, zero for anything else and for
/// every child (its origin is relative to the parent).
///
/// # Errors
/// Unreadable `origin`/`scale`/`angles`/`visible` values.
pub(crate) fn local_placement(
    object: &Value,
    parented: bool,
    centre: [f32; 3],
    props: &Value,
    asset: &str,
) -> Result<Placement, ContentError> {
    parse_local_placement(object, parented, centre, props, asset, None, false)
}

fn parse_local_placement(
    object: &Value,
    parented: bool,
    centre: [f32; 3],
    props: &Value,
    asset: &str,
    planned_visibility: Option<bool>,
    light_already_parsed: bool,
) -> Result<Placement, ContentError> {
    let default_origin = if !parented
        && (object.get("image").is_some()
            || object.get("text").is_some()
            || super::shape::is_object(object))
    {
        centre
    } else {
        [0.0; 3]
    };
    let vector = |key, default| {
        let parse = || super::vector(object.get(key), default, props, asset);
        // The lighting pass already reported these bindings for light objects.
        if light_already_parsed && matches!(key, "origin" | "angles") {
            with_speculative(parse)
        } else {
            parse()
        }
    };
    let origin = vector("origin", default_origin)?;
    let scale = vector("scale", [1.0; 3])?;
    let angles = vector("angles", [0.0; 3])?;
    let visible = match planned_visibility {
        Some(visible) => visible,
        None => local_visibility(object, props, asset, light_already_parsed)?,
    };
    Ok(Placement {
        origin,
        scale,
        angles,
        visible,
    })
}

fn local_visibility(
    object: &Value,
    props: &Value,
    asset: &str,
    light_already_parsed: bool,
) -> Result<bool, ContentError> {
    let parse = || super::boolean(object.get("visible"), true, props, asset);
    if light_already_parsed {
        with_speculative(parse)
    } else {
        parse()
    }
}

struct CachedPlacement {
    placement: Placement,
    warnings: Vec<ContentWarning>,
}

enum RewrittenObjects {
    None,
    Placed(Vec<Option<Value>>),
    Live {
        planned: Vec<Value>,
        locals: RefCell<Vec<Option<CachedPlacement>>>,
    },
}

/// World values for parented objects. Live planning only sets inherited
/// visibility up front and resolves transforms when preparing each object.
pub(crate) struct WorldObjects {
    rewritten: RewrittenObjects,
    links: Links,
}

impl WorldObjects {
    /// # Errors
    /// Invalid links or unreadable placements of linked objects.
    pub(crate) fn resolve(
        objects: &[Value],
        scene_size: [u32; 2],
        props: &Value,
        asset: &str,
    ) -> Result<Self, ContentError> {
        let links = Links::parse(objects, asset)?;
        if !links.any() {
            return Ok(Self {
                rewritten: RewrittenObjects::None,
                links,
            });
        }
        let mut rewritten = vec![None; objects.len()];
        let centre = [scene_size[0] as f32 / 2.0, scene_size[1] as f32 / 2.0, 0.0];
        let mut locals = vec![None; objects.len()];
        for index in 0..objects.len() {
            if links.linked(index) {
                locals[index] = Some(local_placement(
                    &objects[index],
                    links.parent(index).is_some(),
                    centre,
                    props,
                    asset,
                )?);
            }
        }
        for (index, slot) in rewritten.iter_mut().enumerate() {
            if links.parent(index).is_none() {
                continue;
            }
            let world = links.world(index, |i| {
                Ok::<_, ContentError>(locals[i].expect("every object on a parent chain is linked"))
            })?;
            *slot = Some(with_placement(&objects[index], world, asset)?);
        }
        Ok(Self {
            rewritten: RewrittenObjects::Placed(rewritten),
            links,
        })
    }

    pub(super) fn plan_live(
        objects: &[Value],
        props: &Value,
        asset: &str,
    ) -> Result<Self, ContentError> {
        let links = Links::parse(objects, asset)?;
        if !links.any() {
            return Ok(Self {
                rewritten: RewrittenObjects::None,
                links,
            });
        }
        let mut rewritten = objects.to_vec();
        let mut pending: Vec<_> = links
            .children
            .iter()
            .enumerate()
            .rev()
            .filter(|(index, children)| !children.is_empty() && links.parent(*index).is_none())
            .map(|(index, _)| (index, true))
            .collect();
        while let Some((index, parent_visible)) = pending.pop() {
            // A hidden ancestor is enough to defer validation of local visibility.
            let visible = parent_visible
                && local_visibility(
                    &objects[index],
                    props,
                    asset,
                    objects[index].get("light").is_some(),
                )?;
            rewritten[index]["visible"] = Value::Bool(visible);
            pending.extend(
                links.children[index]
                    .iter()
                    .rev()
                    .map(|&child| (child, visible)),
            );
        }
        Ok(Self {
            rewritten: RewrittenObjects::Live {
                planned: rewritten,
                locals: RefCell::new((0..objects.len()).map(|_| None).collect()),
            },
            links,
        })
    }

    pub(super) fn place_live<'a>(
        &'a self,
        objects: &'a [Value],
        index: usize,
        scene_size: [u32; 2],
        props: &Value,
        asset: &str,
    ) -> Result<Cow<'a, Value>, ContentError> {
        let RewrittenObjects::Live { planned, locals } = &self.rewritten else {
            return Ok(Cow::Borrowed(&objects[index]));
        };
        if !self.links.linked(index) {
            return Ok(Cow::Borrowed(&objects[index]));
        }
        let centre = [scene_size[0] as f32 / 2.0, scene_size[1] as f32 / 2.0, 0.0];
        // Publish through the scene's deduplication sink. In a hidden layer this
        // forwards the warnings to the enclosing preparation for commit or discard.
        let (world, warnings) = DeferredWarnings::collect(|| {
            self.links.world(index, |i| {
                let mut locals = locals.borrow_mut();
                let slot = &mut locals[i];
                let local = if let Some(local) = slot {
                    local
                } else {
                    let parent = self.links.parent(i);
                    // When an ancestor was hidden, planning only recorded inherited
                    // visibility. Validate the local value during preparation.
                    let parent_visible = parent
                        .is_none_or(|parent| planned[parent]["visible"].as_bool() == Some(true));
                    let visible = if parent_visible {
                        planned[i]["visible"].as_bool()
                    } else {
                        None
                    };
                    let (placement, warnings) = crate::collect_warnings(|| {
                        parse_local_placement(
                            &objects[i],
                            parent.is_some(),
                            centre,
                            props,
                            asset,
                            visible,
                            objects[i].get("light").is_some(),
                        )
                    });
                    let placement = match placement {
                        Ok(placement) => placement,
                        Err(error) => {
                            for warning in warnings {
                                crate::warning::warn(&warning.asset, warning.message);
                            }
                            return Err(error);
                        }
                    };
                    slot.insert(CachedPlacement {
                        placement,
                        warnings,
                    })
                };
                // An optional preparation may discard its warnings. Replay on reuse
                // so the first successful preparation can publish the diagnostics.
                for warning in &local.warnings {
                    crate::warning::warn(&warning.asset, warning.message.clone());
                }
                Ok(local.placement)
            })
        });
        if world.is_err() && self.links.parent(index).is_none() {
            // The root's loader decides which fields it needs, such as for a
            // zero-area solid or a sound object used as a parent.
            return Ok(Cow::Borrowed(&planned[index]));
        }
        warnings.publish();
        // Linked roots also use resolved values so their loaders do not report
        // the same placement bindings again when they draw the root itself.
        Ok(Cow::Owned(with_placement(&objects[index], world?, asset)?))
    }

    pub(super) fn root(&self, index: usize) -> usize {
        self.links.root(index)
    }

    pub(super) fn linked(&self, index: usize) -> bool {
        self.links.linked(index)
    }

    pub(super) fn group_objects<'a>(&'a self, objects: &'a [Value]) -> &'a [Value] {
        match &self.rewritten {
            RewrittenObjects::Live { planned, .. } => planned,
            _ => objects,
        }
    }

    /// The child with inherited visibility and any precomputed world transform.
    #[must_use]
    pub(crate) fn get<'a>(&'a self, objects: &'a [Value], index: usize) -> &'a Value {
        match &self.rewritten {
            RewrittenObjects::None => &objects[index],
            RewrittenObjects::Placed(placed) => placed[index].as_ref().unwrap_or(&objects[index]),
            RewrittenObjects::Live { planned, .. } => &planned[index],
        }
    }
}

fn with_placement(object: &Value, world: Placement, asset: &str) -> Result<Value, ContentError> {
    let mut object = object.clone();
    let map = object
        .as_object_mut()
        .ok_or_else(|| invalid(asset, "scene object is not a JSON object"))?;
    map.insert("origin".into(), json_vec(&world.origin));
    map.insert("scale".into(), json_vec(&world.scale));
    map.insert("angles".into(), json_vec(&world.angles));
    map.insert("visible".into(), Value::Bool(world.visible));
    Ok(object)
}

fn json_vec(values: &[f32; 3]) -> Value {
    Value::Array(values.iter().map(|&n| Value::from(f64::from(n))).collect())
}

#[cfg(test)]
#[path = "hierarchy_tests.rs"]
mod tests;
