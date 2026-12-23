//! Composition groups: a composition layer without `copybackground` draws its
//! descendants (objects whose `parent` chain reaches it) into its own target
//! instead of the scene. Planning reads only `id`/`parent` and is bounded.
//!
//! This is the minimal parent interface the render path needs: which group,
//! if any, owns an object. Parent transforms are not resolved here.
use std::collections::{BTreeMap, BTreeSet};

use serde_json::Value;

use super::{ContentError, PrefixRead, invalid, unsupported};

/// Longest `parent` chain followed; deeper hierarchies are refused.
const MAX_PARENT_DEPTH: usize = 64;

#[derive(Debug, Default)]
pub(super) struct CompositionGroups {
    /// Object index → owning group object index, for every object inside a group.
    member_of: BTreeMap<usize, usize>,
    /// Parents that are the frame itself.
    frames: BTreeSet<usize>,
}

impl CompositionGroups {
    /// `prefix_read` is asked only about objects that some other object names as
    /// its parent, so scenes without hierarchy evaluate nothing.
    pub(super) fn plan(
        objects: &[Value],
        asset: &str,
        mut prefix_read: impl FnMut(&Value) -> Option<PrefixRead>,
    ) -> Result<Self, ContentError> {
        let parent_of = |object: &Value| object.get("parent").and_then(Value::as_u64);
        if !objects.iter().any(|object| parent_of(object).is_some()) {
            return Ok(Self::default());
        }
        // Ambiguous (duplicate) ids resolve to no parent.
        let mut ids: BTreeMap<u64, Option<usize>> = BTreeMap::new();
        for (index, object) in objects.iter().enumerate() {
            if let Some(id) = object.get("id").and_then(Value::as_u64) {
                ids.entry(id)
                    .and_modify(|slot| *slot = None)
                    .or_insert(Some(index));
            }
        }
        let parent_index = |index: usize| {
            parent_of(&objects[index])
                .and_then(|id| ids.get(&id).copied().flatten())
                .filter(|&parent| parent != index)
        };
        let mut parents = BTreeMap::new();
        let mut result = Self::default();
        for index in 0..objects.len() {
            let mut cursor = index;
            let mut owner = None;
            for depth in 0.. {
                let Some(parent) = parent_index(cursor) else {
                    break;
                };
                if parent == index {
                    return Err(invalid(asset, "object parent chain forms a cycle"));
                }
                if depth == MAX_PARENT_DEPTH {
                    return Err(unsupported(
                        asset,
                        "object parent chain deeper than 64 or cyclic",
                    ));
                }
                let read = *parents
                    .entry(parent)
                    .or_insert_with(|| prefix_read(&objects[parent]));
                if read == Some(PrefixRead::Frame) {
                    result.frames.insert(parent);
                }
                if read == Some(PrefixRead::Group) {
                    if owner.is_some() {
                        return Err(unsupported(asset, "nested composition groups"));
                    }
                    owner = Some(parent);
                }
                cursor = parent;
            }
            if let Some(owner) = owner {
                result.member_of.insert(index, owner);
            }
        }
        Ok(result)
    }

    /// Whether a parent of some object is a fullscreen layer.
    pub(super) fn is_frame(&self, object_index: usize) -> bool {
        self.frames.contains(&object_index)
    }

    /// The group object that draws this object, if any.
    pub(super) fn group_of(&self, object_index: usize) -> Option<usize> {
        self.member_of.get(&object_index).copied()
    }

    /// Moves every member draw directly before its group's own draw, keeping
    /// source order among members. `group_images` maps a loaded group object
    /// to its image index; members of a group that was not loaded are dropped.
    pub(super) fn reorder(
        &self,
        draws: Vec<(usize, crate::SceneDraw)>,
        group_images: &BTreeMap<usize, usize>,
        asset: &str,
    ) -> Result<Vec<crate::SceneDraw>, ContentError> {
        if self.member_of.is_empty() {
            return Ok(draws.into_iter().map(|(_, draw)| draw).collect());
        }
        let mut members: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
        let mut rest = Vec::with_capacity(draws.len());
        for (object_index, draw) in draws {
            match (self.group_of(object_index), draw) {
                (Some(group), crate::SceneDraw::Image(image)) => {
                    members.entry(group).or_default().push(image);
                }
                (Some(_), crate::SceneDraw::Particles { .. }) => {
                    return Err(unsupported(
                        asset,
                        "particle system inside a composition group",
                    ));
                }
                _ => rest.push((object_index, draw)),
            }
        }
        let mut order = Vec::with_capacity(rest.len());
        for (object_index, draw) in rest {
            if let Some(&group) = group_images.get(&object_index)
                && let Some(list) = members.remove(&object_index)
            {
                order.extend(
                    list.into_iter()
                        .map(|image| crate::SceneDraw::GroupMember { group, image }),
                );
            }
            order.push(draw);
        }
        if !members.is_empty() {
            return Err(unsupported(
                asset,
                "group member whose composition layer was not loaded",
            ));
        }
        Ok(order)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SceneDraw;
    use serde_json::json;

    fn groups(objects: &[Value]) -> Result<CompositionGroups, ContentError> {
        CompositionGroups::plan(objects, "scene", |object| {
            object.get("group").map(|_| PrefixRead::Group)
        })
    }

    #[test]
    fn scenes_without_parents_ask_nothing() {
        let objects = vec![json!({"id": 1, "group": true}), json!({"id": 2})];
        let plan = CompositionGroups::plan(&objects, "scene", |_| panic!("no parent, no question"))
            .unwrap();
        assert_eq!(plan.group_of(1), None);
    }

    #[test]
    fn descendants_belong_to_their_nearest_group_and_others_do_not() {
        let objects = vec![
            json!({"id": 1, "group": true}),
            json!({"id": 2, "parent": 1}),
            json!({"id": 3, "parent": 2}),
            json!({"id": 4}),
            json!({"id": 5, "parent": 4}),
            json!({"id": 6, "parent": 99}),
        ];
        let plan = groups(&objects).unwrap();
        assert_eq!(plan.group_of(1), Some(0));
        assert_eq!(plan.group_of(2), Some(0));
        assert_eq!(plan.group_of(0), None);
        assert_eq!(plan.group_of(4), None);
        assert_eq!(plan.group_of(5), None);
    }

    #[test]
    fn bad_chains_fail() {
        let cycle = vec![json!({"id": 1, "parent": 2}), json!({"id": 2, "parent": 1})];
        assert!(matches!(groups(&cycle), Err(ContentError::Invalid { .. })));
        let nested = vec![
            json!({"id": 1, "group": true}),
            json!({"id": 2, "group": true, "parent": 1}),
            json!({"id": 3, "parent": 2}),
        ];
        assert!(matches!(
            groups(&nested),
            Err(ContentError::Unsupported { .. })
        ));
    }

    #[test]
    fn members_move_before_their_group_in_source_order() {
        let objects = vec![
            json!({"id": 1}),
            json!({"id": 2, "group": true}),
            json!({"id": 3, "parent": 2}),
            json!({"id": 4}),
            json!({"id": 5, "parent": 2}),
        ];
        let plan = groups(&objects).unwrap();
        let draws = (0..5).map(|i| (i, SceneDraw::Image(i))).collect();
        let order = plan
            .reorder(draws, &BTreeMap::from([(1, 1)]), "scene")
            .unwrap();
        assert_eq!(
            order,
            vec![
                SceneDraw::Image(0),
                SceneDraw::GroupMember { group: 1, image: 2 },
                SceneDraw::GroupMember { group: 1, image: 4 },
                SceneDraw::Image(1),
                SceneDraw::Image(3),
            ]
        );
        let particles = vec![
            (0, SceneDraw::Image(0)),
            (2, SceneDraw::Particles { start: 0, len: 1 }),
        ];
        assert!(
            plan.reorder(particles, &BTreeMap::from([(1, 1)]), "scene")
                .is_err()
        );
    }
}
