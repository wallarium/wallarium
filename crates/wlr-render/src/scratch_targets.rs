//! Preparation-only exact last-read allocation for image-local render targets.
//! Uploaded sources/history are never candidates; every final image remains live.
use super::{self as authored, Gpu, ImageTarget, RenderError};
use std::{
    cmp::Reverse,
    collections::{BTreeMap, BinaryHeap},
};
use wlr_content::{ImageEffect, ImageSource, LocalTargetId, PassContext, PassTexture, SceneImage};

#[derive(Clone, Copy)]
struct Lifetime {
    extent: [u32; 2],
    first: usize,
    last: usize,
}
#[derive(Default)]
struct Graph {
    nodes: Vec<Lifetime>,
    aliases: BTreeMap<LocalTargetId, Option<usize>>,
    current: Option<usize>,
}
impl Graph {
    fn read(&mut self, node: Option<usize>, step: usize) {
        if let Some(node) = node {
            self.nodes[node].last = self.nodes[node].last.max(step);
        }
    }
    fn write(&mut self, extent: [u32; 2], step: usize) -> usize {
        let node = self.nodes.len();
        self.nodes.push(Lifetime {
            extent,
            first: step,
            last: step,
        });
        self.current = Some(node);
        node
    }
    fn target(&self, id: LocalTargetId) -> Result<Option<usize>, RenderError> {
        self.aliases
            .get(&id)
            .copied()
            .ok_or_else(|| RenderError::Input("scratch read before version write".into()))
    }
}

pub(crate) struct Plan {
    base: Option<usize>,
    copy: Option<usize>,
    outputs: Vec<Option<usize>>,
    extents: Vec<[u32; 2]>,
    pub saved: u64,
    pub native_saved: u64,
}
impl Plan {
    pub fn new(
        image: &SceneImage,
        copy: Option<&wlr_content::SourceCopy>,
    ) -> Result<Option<Self>, RenderError> {
        let mut graph = Graph::default();
        let mut step = 0;
        let base = if let ImageSource::AuthoredBase(pass) = &image.source {
            Some(graph.write(pass.output_extent, step))
        } else {
            None
        }; // Immutable upload; never pooled, even when its last read ends.
        step += 1;
        let copy = if let Some(copy) = copy {
            graph.read(graph.current, step);
            Some(graph.write(copy.info.logical, step))
        } else {
            None
        };
        let last_effect = image
            .effects
            .iter()
            .rposition(|effect| !matches!(effect, ImageEffect::Tint(tint) if !tint.enabled));
        let mut final_pulse = None;
        let mut outputs = Vec::with_capacity(image.effects.len());
        for (index, effect) in image.effects.iter().enumerate() {
            step += 1;
            match effect {
                ImageEffect::AuthoredPass(pass) => {
                    if let PassContext::LocalEffect(local) = pass.context
                        && local.draw == 0
                    {
                        let id = LocalTargetId {
                            scope: local.scope,
                            version: 0,
                        };
                        if graph.aliases.insert(id, graph.current).is_some() {
                            return Err(RenderError::Input(
                                "scratch ingress captured twice".into(),
                            ));
                        }
                    }
                    // Conservative current read also covers any future implicit slot0.
                    graph.read(graph.current, step);
                    for texture in pass.textures.values() {
                        if let PassTexture::LocalTarget { id, .. } = texture {
                            graph.read(graph.target(*id)?, step);
                        }
                    }
                    let output = graph.write(pass.output_extent, step);
                    if let PassContext::LocalEffect(local) = pass.context {
                        let id = local
                            .output()
                            .ok_or_else(|| RenderError::Input("scratch version overflow".into()))?;
                        if graph.aliases.insert(id, Some(output)).is_some() {
                            return Err(RenderError::Input("scratch version written twice".into()));
                        }
                    }
                    outputs.push(Some(output));
                }
                ImageEffect::LocalCopy(copy) => {
                    graph.read(graph.target(copy.source)?, step);
                    outputs.push(None); // Persistent history is a separate allocation.
                }
                // These native implementations bind only current plus immutable
                // uploaded auxiliaries. Godrays also keeps current as its base
                // throughout all five internal draws. Treat that whole execution
                // as one read boundary with persistent native targets.
                ImageEffect::CopyBackground
                | ImageEffect::Godrays(_)
                | ImageEffect::WaterRipple(_) => {
                    graph.read(graph.current, step);
                    graph.current = None;
                    outputs.push(None);
                }
                ImageEffect::AudioPulse(_) => {
                    graph.read(graph.current, step);
                    if last_effect == Some(index)
                        && let Some(input) = graph.current
                    {
                        let output = graph.write(graph.nodes[input].extent, step);
                        final_pulse = Some((index, output));
                    } else {
                        graph.current = None;
                    }
                    // Resolve the optional native output after allocating authored slots.
                    outputs.push(None);
                }
                ImageEffect::Tint(tint) => {
                    if tint.enabled {
                        graph.read(graph.current, step);
                        graph.current = None;
                    }
                    outputs.push(None);
                }
            }
        }
        graph.read(graph.current, step + 1); // Survives preparation and ALL shared output leases.
        if graph.nodes.is_empty() {
            return Ok(None);
        }
        let authored_end = final_pulse.map_or(graph.nodes.len(), |(_, node)| node);
        let Allocation {
            mapping,
            extents,
            saved,
            available,
        } = allocate(&graph.nodes[..authored_end])?;
        let mut plan = Self {
            base: base.map(|node| mapping[node]),
            copy: copy.map(|node| mapping[node]),
            outputs: outputs
                .into_iter()
                .map(|node| node.map(|node| mapping[node]))
                .collect(),
            extents,
            saved,
            native_saved: 0,
        };
        if let Some((effect, node)) = final_pulse {
            let pulse = graph.nodes[node];
            // Preserve one-shot COPY initialization and the live replacement binding.
            // The final write stays live for composition and LayerOutput. Reuse requires
            // an earlier last read, including named reads and history copies. The Pulse
            // input is read at the Pulse step (decision `render/native-final-pulse-scratch-reuse`).
            let protected = plan.copy.filter(|_| plan.copy_retained());
            if let Some(slot) = reusable_pulse_slot(&available, pulse, protected) {
                plan.outputs[effect] = Some(slot);
                plan.native_saved = authored::rgba_bytes(pulse.extent)?;
            }
        }
        Ok(Some(plan))
    }
    /// The normalized immutable input survives every later write in this image.
    pub fn copy_retained(&self) -> bool {
        self.copy
            .is_some_and(|slot| !self.outputs.iter().flatten().any(|output| *output == slot))
    }
    pub fn storage(&self) -> Vec<Option<usize>> {
        vec![None; self.extents.len()]
    }
    pub fn base(&self) -> Option<usize> {
        self.base
    }
    pub fn copy(&self) -> Option<usize> {
        self.copy
    }
    pub fn output(&self, effect: usize) -> Option<usize> {
        self.outputs[effect]
    }
    pub fn target(
        &self,
        gpu: &Gpu,
        targets: &mut Vec<ImageTarget>,
        slots: &mut [Option<usize>],
        slot: usize,
    ) -> Result<usize, RenderError> {
        if let Some(index) = slots[slot] {
            return Ok(index);
        }
        let index = targets.len();
        targets.push(authored::new_target(gpu, self.extents[slot])?);
        slots[slot] = Some(index);
        Ok(index)
    }
}

type Available = BTreeMap<[u32; 2], BinaryHeap<Reverse<(usize, usize)>>>;

struct Allocation {
    mapping: Vec<usize>,
    extents: Vec<[u32; 2]>,
    saved: u64,
    available: Available,
}

fn reusable_pulse_slot(
    available: &Available,
    pulse: Lifetime,
    protected: Option<usize>,
) -> Option<usize> {
    available
        .get(&pulse.extent)?
        .iter()
        .filter_map(|&Reverse((last, slot))| {
            (last < pulse.first && protected != Some(slot)).then_some((last, slot))
        })
        .min()
        .map(|(_, slot)| slot)
}

fn allocate(nodes: &[Lifetime]) -> Result<Allocation, RenderError> {
    let mut extents = Vec::new();
    let mut available = Available::new();
    let mut mapping = Vec::with_capacity(nodes.len());
    let mut original = 0u64;
    let mut retained = 0u64;
    for node in nodes {
        let bytes = authored::rgba_bytes(node.extent)?;
        original = original
            .checked_add(bytes)
            .ok_or_else(|| RenderError::Input("scratch original byte overflow".into()))?;
        // Strict inequality: a source read and an attachment write at the SAME
        // operation must never alias. Extent matches preserve viewport/UV meaning.
        let pool = available.entry(node.extent).or_default();
        let slot = if pool
            .peek()
            .is_some_and(|Reverse((last, _))| *last < node.first)
        {
            pool.pop().expect("checked nonempty pool").0.1
        } else {
            let slot = extents.len();
            extents.push(node.extent);
            retained = retained
                .checked_add(bytes)
                .ok_or_else(|| RenderError::Input("scratch retained byte overflow".into()))?;
            slot
        };
        pool.push(Reverse((node.last, slot)));
        mapping.push(slot);
    }
    Ok(Allocation {
        mapping,
        extents,
        saved: original - retained,
        available,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pulse() -> ImageEffect {
        ImageEffect::AudioPulse(wlr_content::AudioPulse {
            mask_uv_scale: [1.; 2],
            mask: None,
            channel: 3,
            frequencies: [0, 15],
            bounds: [0., 1.],
            exponent: 1.,
            amount: 1.,
            blend_mode: 0,
            tints: [[1.; 3]; 2],
            pulse_alpha: false,
            pulse_color: true,
        })
    }

    fn tint(enabled: bool) -> ImageEffect {
        ImageEffect::Tint(wlr_content::Tint {
            mask: None,
            alpha: 0.5,
            color: [0.5; 3],
            slot: None,
            enabled,
            blend_mode: 0,
        })
    }

    fn normalized_image() -> SceneImage {
        let mut layer = authored::tests::local_image();
        let [
            ImageEffect::AuthoredPass(first),
            ImageEffect::AuthoredPass(second),
        ] = &mut layer.effects[..]
        else {
            panic!("fixture has two authored effects")
        };
        first.output_extent = [7, 3];
        let PassTexture::LocalTarget { extent, .. } = second.textures.get_mut(&1).unwrap() else {
            panic!("fixture has a named input")
        };
        *extent = first.output_extent;
        layer
    }

    #[test]
    fn prepared_metadata_pool_preserves_late_ingress_and_history_reads() {
        let mut image = super::super::tests::local_image();
        let copy = authored::initial_copy(&image).unwrap();
        let plan = Plan::new(&image, copy).unwrap().unwrap();
        assert_eq!(plan.copy(), Some(0));
        assert_eq!(plan.outputs, [Some(1), Some(0)]);
        assert_eq!(plan.saved, 84, "7x3 copy is dead before the final7x3 draw");
        let ImageEffect::AuthoredPass(second) = &mut image.effects[1] else {
            panic!("fixture authored")
        };
        let PassTexture::LocalTarget {
            id,
            extent,
            anisotropy,
            ..
        } = second.textures.get_mut(&1).unwrap()
        else {
            panic!("fixture named input")
        };
        id.version = 0;
        *extent = [7, 3];
        *anisotropy = 1;
        let plan = Plan::new(&image, authored::initial_copy(&image).unwrap())
            .unwrap()
            .unwrap();
        assert_eq!(
            plan.saved, 0,
            "same-operation previous ingress read forbids recycling copy"
        );
        assert_ne!(plan.copy(), plan.output(1));

        let mut image = super::super::tests::local_image();
        let ImageEffect::AuthoredPass(first) = &mut image.effects[0] else {
            panic!("fixture authored")
        };
        first.output_extent = [7, 3];
        let ImageEffect::AuthoredPass(second) = &mut image.effects[1] else {
            panic!("fixture authored")
        };
        let PassTexture::LocalTarget { extent, .. } = second.textures.get_mut(&1).unwrap() else {
            panic!("fixture named input")
        };
        *extent = [7, 3];
        let PassContext::LocalEffect(mut local) = second.context else {
            panic!("fixture local")
        };
        local.draw = 2;
        second.context = PassContext::LocalEffect(local);
        second.textures.insert(
            2,
            PassTexture::LocalHistory {
                id: wlr_content::LocalHistoryId {
                    scope: 2,
                    target: 0,
                },
                extent: [7, 3],
                sampling: local.output_sampling,
                anisotropy: 8,
            },
        );
        local.draw = 1;
        image.effects.insert(
            1,
            ImageEffect::LocalCopy(wlr_content::LocalTargetCopy {
                local,
                source: LocalTargetId {
                    scope: 2,
                    version: 1,
                },
                destination: wlr_content::LocalHistoryId {
                    scope: 2,
                    target: 0,
                },
                extent: [7, 3],
            }),
        );
        let plan = Plan::new(&image, authored::initial_copy(&image).unwrap())
            .unwrap()
            .unwrap();
        assert_eq!(plan.extents.len(), 2);
        assert_eq!(
            plan.outputs,
            [Some(1), None, Some(0)],
            "copy is a read, never a scratch allocation"
        );
        assert_eq!(
            plan.saved, 84,
            "persistent history is not pooled or discounted"
        );
        assert_ne!(plan.output(0), plan.output(2));

        image.effects.push(pulse());
        let plan = Plan::new(&image, authored::initial_copy(&image).unwrap())
            .unwrap()
            .unwrap();
        assert_eq!(plan.outputs, [Some(1), None, Some(0), Some(1)]);
        assert_eq!(plan.saved, 84);
        assert_eq!(
            plan.native_saved, 84,
            "Pulse reuses the slot after both history and draw reads"
        );
    }

    #[test]
    fn initialization_requires_a_copy_slot_without_any_later_writer() {
        let mut image = super::super::tests::local_image();
        let plan = Plan::new(&image, authored::initial_copy(&image).unwrap())
            .unwrap()
            .unwrap();
        assert!(
            !plan.copy_retained(),
            "final draw overwrites copy: cannot normalize once"
        );
        image.effects.pop();
        let plan = Plan::new(&image, authored::initial_copy(&image).unwrap())
            .unwrap()
            .unwrap();
        assert!(
            plan.copy_retained(),
            "single differently-sized draw retains immutable copy"
        );
        assert_ne!(plan.copy(), plan.output(0));
    }

    #[test]
    fn mixed_native_boundary_keeps_named_inputs_and_native_outputs_persistent() {
        let mut image = super::super::tests::local_image();
        let ImageEffect::AuthoredPass(first) = &mut image.effects[0] else {
            panic!("fixture authored")
        };
        first.output_extent = [7, 3];
        let ImageEffect::AuthoredPass(second) = &mut image.effects[1] else {
            panic!("fixture authored")
        };
        let PassTexture::LocalTarget { extent, .. } = second.textures.get_mut(&1).unwrap() else {
            panic!("fixture named input")
        };
        *extent = [7, 3];
        image.effects.insert(0, tint(true));
        let plan = Plan::new(&image, authored::initial_copy(&image).unwrap())
            .unwrap()
            .unwrap();
        assert_eq!(plan.copy(), Some(0));
        assert_eq!(plan.outputs, [None, Some(0), Some(1)]);
        assert_eq!(plan.extents, [[7, 3]; 2]);
        assert_eq!(plan.saved, 84, "only dead authored ingress is discounted");
        assert_ne!(
            plan.output(1),
            plan.output(2),
            "same-step named input survives after native boundary"
        );

        // Tint still owns a separate target, even when its input is pooled.
        let native = image.effects.remove(0);
        image.effects.push(native);
        let plan = Plan::new(&image, authored::initial_copy(&image).unwrap())
            .unwrap()
            .unwrap();
        assert_eq!(plan.outputs, [Some(1), Some(0), None]);
        assert_eq!(plan.saved, 84);
        assert_eq!(plan.extents.len(), 2);

        image.effects[2] = pulse();
        let plan = Plan::new(&image, authored::initial_copy(&image).unwrap())
            .unwrap()
            .unwrap();
        assert_eq!(plan.outputs, [Some(1), Some(0), Some(1)]);
        assert_eq!(plan.saved, 84);
        assert_eq!(plan.native_saved, 84);
        assert_eq!(plan.extents.len(), 2);
    }

    #[test]
    fn final_pulse_reuses_dead_authored_slot_after_normalization() {
        let mut image = normalized_image();
        let before = authored::ImagePlan::new(&image, false, false).unwrap();
        assert!(matches!(
            before.source,
            Some(authored::SourcePath::Normalize {
                initialize: false,
                ..
            })
        ));
        let before = before.scratch.unwrap();
        image.effects.extend([pulse(), tint(false)]);
        let after = authored::ImagePlan::new(&image, false, false).unwrap();
        assert!(matches!(
            after.source,
            Some(authored::SourcePath::Normalize {
                initialize: false,
                ..
            })
        ));
        let after = after.scratch.unwrap();
        assert_eq!(after.output(2), before.output(0));
        assert_ne!(
            after.output(2),
            after.output(1),
            "Pulse samples the preceding draw"
        );
        assert_eq!(after.output(3), None);
        assert_eq!(after.extents, before.extents);
        let physical_targets = after.extents.len() + usize::from(after.output(2).is_none());
        assert_eq!(
            physical_targets, 2,
            "the unpooled Pulse would make three targets"
        );
        assert_eq!(after.saved, before.saved);
        assert_eq!(after.native_saved, authored::rgba_bytes([7, 3]).unwrap());
    }

    #[test]
    fn final_pulse_reuses_the_authored_base_slot() {
        let mut image = authored::tests::local_image();
        let mut base = authored::tests::ready();
        base.context = PassContext::Base;
        image.source = ImageSource::AuthoredBase(Box::new(base));
        let mut effect = authored::tests::ready();
        effect.textures.insert(
            1,
            PassTexture::CurrentImage(wlr_content::SceneSnapshotRead::sampling_policy()),
        );
        image.effects = vec![ImageEffect::AuthoredPass(Box::new(effect)), pulse()];
        let plan = Plan::new(&image, authored::initial_copy(&image).unwrap())
            .unwrap()
            .unwrap();
        assert_eq!(
            plan.output(1),
            plan.base(),
            "Pulse writes the dead base slot"
        );
        assert_ne!(plan.output(1), plan.output(0));
        assert_eq!(plan.extents, [[7, 3]; 2]);

        let ImageSource::AuthoredBase(base) = &mut image.source else {
            unreachable!("fixture authored base")
        };
        base.output_extent = [3, 7];
        let plan = Plan::new(&image, authored::initial_copy(&image).unwrap())
            .unwrap()
            .unwrap();
        assert_eq!(
            plan.output(1),
            None,
            "equal byte size alone cannot match extent"
        );
    }

    #[test]
    fn final_pulse_preserves_a_copy_initialized_once() {
        let mut image = normalized_image();
        image.effects.truncate(1);
        for add_pulse in [false, true] {
            if add_pulse {
                image.effects.push(pulse());
            }
            let plan = authored::ImagePlan::new(&image, false, false).unwrap();
            assert!(matches!(
                plan.source,
                Some(authored::SourcePath::Normalize {
                    initialize: true,
                    ..
                })
            ));
            let plan = plan.scratch.unwrap();
            assert!(plan.copy_retained());
            if add_pulse {
                assert_eq!(plan.output(1), None, "only the retained COPY is available");
                assert_eq!(plan.native_saved, 0);
            }
        }
    }

    #[test]
    fn nonfinal_pulse_and_native_only_layers_keep_separate_targets() {
        let mut image = normalized_image();
        image.effects.extend([
            pulse(),
            ImageEffect::AuthoredPass(Box::new(authored::tests::ready())),
        ]);
        let plan = Plan::new(&image, authored::initial_copy(&image).unwrap())
            .unwrap()
            .unwrap();
        assert_eq!(plan.output(2), None, "an authored draw follows Pulse");
        assert_eq!(plan.native_saved, 0);

        image.effects[2] = tint(true);
        image.effects[3] = pulse();
        let plan = Plan::new(&image, authored::initial_copy(&image).unwrap())
            .unwrap()
            .unwrap();
        assert_eq!(plan.output(3), None, "Pulse reads a native output");
        assert_eq!(plan.native_saved, 0);

        let ImageSource::TextureWithInfo { image: level, .. } = &image.source else {
            unreachable!("fixture has source COPY metadata")
        };
        let raster = wlr_content::DecodedImage {
            width: level.width,
            height: level.height,
            rgba: level.bytes.clone(),
        };
        image.source = ImageSource::Texture(raster);
        image.effects = vec![pulse()];
        assert!(
            Plan::new(&image, authored::initial_copy(&image).unwrap())
                .unwrap()
                .is_none()
        );
        // A native-only layer may normalize a source, but its only slot is the read input.
        image.source = authored::tests::local_image().source;
        let plan = Plan::new(&image, authored::initial_copy(&image).unwrap())
            .unwrap()
            .unwrap();
        assert_eq!(plan.output(0), None);
        assert_eq!(plan.native_saved, 0);
    }

    #[test]
    fn pulse_slot_requires_the_last_named_or_history_read_to_be_earlier() {
        // Exercise the slot rule with synthetic late reads. An actual named read
        // or LocalCopy after Pulse also makes Pulse ineligible as the final effect.
        for (last_read, expected) in [(1, Some(0)), (2, None), (3, None)] {
            let mut graph = Graph::default();
            let id = LocalTargetId {
                scope: 0,
                version: 1,
            };
            let named = graph.write([7, 3], 0);
            graph.aliases.insert(id, Some(named));
            graph.write([7, 3], 1);
            graph.read(graph.current, 2);
            let output = graph.write([7, 3], 2);
            graph.read(graph.target(id).unwrap(), last_read);
            graph.read(graph.current, 4);
            let allocation = allocate(&graph.nodes[..output]).unwrap();
            assert_eq!(
                reusable_pulse_slot(&allocation.available, graph.nodes[output], None),
                expected,
                "named target read at step {last_read}"
            );
        }
    }

    #[test]
    fn reused_pulse_reduces_the_image_reservation_and_native_ledger() {
        let mut image = normalized_image();
        image.effects.push(pulse());
        let scene = wlr_content::Scene {
            width: 7,
            height: 3,
            clear_color: [0.; 4],
            images: vec![image],
            draw_order: None,
            particles: Vec::new(),
            particle_atlases: Vec::new(),
            sounds: Vec::new(),
            property_animations: Vec::new(),
            property_modules: Vec::new(),
            bloom: None,
            parallax: None,
            camera_zoom: wlr_content::CameraZoom::ONE,
            shake: None,
        };
        let image = &scene.images[0];
        let storage = crate::material_storage::Plan::new(&scene, false).unwrap();
        let mut plan = authored::ImagePlan::new(image, false, false).unwrap();
        let account = |plan: &authored::ImagePlan<'_>| {
            let (retained, extra) =
                crate::image_reservation(image, plan, &storage, u64::MAX).unwrap();
            let ledger = crate::gpu_budget::report(
                &scene,
                std::slice::from_ref(plan),
                &storage,
                retained,
                &[(0, 0); 4],
            )
            .unwrap();
            (retained, extra, ledger)
        };
        let (retained, extra, ledger) = account(&plan);
        let scratch = plan.scratch.as_mut().unwrap();
        // Reconstruct the same layer with a separate final Pulse target.
        scratch.outputs[2] = None;
        scratch.native_saved = 0;
        let (unpooled, unpooled_extra, unpooled_ledger) = account(&plan);
        assert_eq!(unpooled - retained, authored::rgba_bytes([7, 3]).unwrap());
        assert_eq!(extra, unpooled_extra);
        assert!(
            ledger.contains("native_targets: 0, authored_scratch: 168, final_targets: 84"),
            "{ledger}"
        );
        assert!(
            unpooled_ledger
                .contains("native_targets: 84, authored_scratch: 168, final_targets: 84"),
            "{unpooled_ledger}"
        );
    }

    #[test]
    fn exact_last_reads_keep_ingress_named_forks_copy_and_final_live() {
        // Handwritten lifetimes: copy/ingress0 read again at step4; named result1
        // consumed at step5; results2/3 are dead before result4 is produced.
        let nodes = [
            Lifetime {
                extent: [8, 4],
                first: 0,
                last: 4,
            },
            Lifetime {
                extent: [8, 4],
                first: 1,
                last: 5,
            },
            Lifetime {
                extent: [8, 4],
                first: 2,
                last: 3,
            },
            Lifetime {
                extent: [8, 4],
                first: 3,
                last: 4,
            },
            Lifetime {
                extent: [8, 4],
                first: 4,
                last: 5,
            },
            Lifetime {
                extent: [8, 4],
                first: 5,
                last: 6,
            },
        ];
        let Allocation {
            mapping,
            extents,
            saved,
            ..
        } = allocate(&nodes).unwrap();
        assert_eq!(mapping, [0, 1, 2, 3, 2, 0]);
        assert_eq!(extents, [[8, 4]; 4]);
        assert_eq!(saved, 256);
        assert_ne!(
            mapping[1], mapping[4],
            "late named input cannot be overwritten"
        );
        assert_ne!(
            mapping[4], mapping[5],
            "same-operation read/write cannot alias"
        );
        let varied = [
            Lifetime {
                extent: [4, 8],
                first: 6,
                last: 7,
            },
            Lifetime {
                extent: [8, 4],
                first: 7,
                last: 8,
            },
        ];
        let Allocation {
            mapping,
            extents,
            saved,
            ..
        } = allocate(&varied).unwrap();
        assert_eq!(mapping, [0, 1]);
        assert_eq!(extents, [[4, 8], [8, 4]]);
        assert_eq!(saved, 0);
        let live: Vec<_> = (0..8)
            .map(|first| Lifetime {
                extent: [4096; 2],
                first,
                last: 9,
            })
            .collect();
        let Allocation {
            mapping,
            extents,
            saved,
            ..
        } = allocate(&live).unwrap();
        assert_eq!(mapping, (0..8).collect::<Vec<_>>());
        assert_eq!(extents.len(), 8);
        assert_eq!(
            saved, 0,
            "the eight-live-target512MiB negative cannot be discounted"
        );
    }
}
