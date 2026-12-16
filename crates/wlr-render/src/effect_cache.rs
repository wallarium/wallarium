//! Reuse of leading prepared draws in the layer's existing targets
//! (decision `render/static-effect-prefix-cache`).

use std::collections::BTreeMap;

use wlr_content::{HostUniform, HostUniformKind, PassTexture};

use crate::PreparedPass;

#[derive(Debug, Default)]
pub(super) struct Reads {
    pub dynamic: bool,
    pub targets: Vec<usize>,
    pub layers: Vec<usize>,
}

impl Reads {
    fn native(
        mode: f32,
        inputs: [usize; 3],
        timed_targets: &[(usize, crate::timed_image::TimedSource)],
    ) -> Self {
        Self {
            dynamic: mode != 6.0
                || timed_targets
                    .iter()
                    .any(|(index, source)| inputs.contains(index) && source.is_animated()),
            targets: inputs.to_vec(),
            layers: Vec::new(),
        }
    }

    pub fn authored_texture(&mut self, texture: &PassTexture, local_target: Option<usize>) {
        self.targets.extend(local_target);
        match texture {
            PassTexture::Asset(_) | PassTexture::SharedAsset(_) => {}
            PassTexture::Raw(source) => self.dynamic |= source.frame_count() != 1,
            // The host replaces a video's frame between productions.
            PassTexture::Video(_) => self.dynamic = true,
            PassTexture::SceneSnapshot(_) | PassTexture::LocalHistory { .. } => {
                self.dynamic = true;
            }
            PassTexture::LayerOutput(read) => self.layers.push(read.image),
            PassTexture::CurrentImage(_) | PassTexture::LocalTarget { .. } => {
                self.dynamic |= local_target.is_none();
            }
        }
    }
}

pub(super) fn dynamic_uniform(time: &[u32], has_audio: bool, host: &[HostUniform]) -> bool {
    !time.is_empty()
        || has_audio
        || host.iter().any(|field| match field.kind {
            HostUniformKind::ParallaxPosition | HostUniformKind::PointerPosition => true,
            HostUniformKind::LayerModelMatrix
            | HostUniformKind::ModelMatrix
            | HostUniformKind::NormalModelMatrix
            | HostUniformKind::ViewProjectionMatrix
            | HostUniformKind::Light(_)
            | HostUniformKind::TexelSize
            | HostUniformKind::TexelSizeHalf => false,
        })
}

#[derive(Debug)]
pub(super) struct Layer {
    pass_count: usize,
    source_dynamic: bool,
    source_dirty: bool,
    /// Covers this layer's source and passes before resolving LayerOutput reads.
    chain_static: bool,
    /// Includes the current classification of every LayerOutput producer.
    image_static: bool,
    /// Largest safe prefix for any tentative hit length. Partial invalidation
    /// can expose a scratch slot overwritten by a later cached draw.
    cutoffs: Vec<usize>,
    layer_reads: Vec<(usize, usize)>,
    valid: usize,
    revision: u64,
}

impl Layer {
    pub fn from_passes(
        image: usize,
        passes: &mut [PreparedPass],
        final_target: usize,
        source_dynamic: bool,
        animated_targets: &[(usize, crate::timed_image::TimedSource)],
    ) -> Self {
        let passes = passes.iter_mut().map(|pass| match pass {
            PreparedPass::Copy {
                source,
                destination,
                ..
            } => (
                *destination,
                Reads {
                    dynamic: true,
                    targets: vec![*source],
                    layers: Vec::new(),
                },
            ),
            PreparedPass::Native(pass) => (
                pass.output,
                Reads::native(pass.params.v[0][0], pass.inputs, animated_targets),
            ),
            PreparedPass::Authored(pass) => (pass.output, std::mem::take(&mut pass.cache_reads)),
        });
        Self::new(image, passes, final_target, source_dynamic)
    }

    fn new(
        index: usize,
        passes: impl IntoIterator<Item = (usize, Reads)>,
        final_target: usize,
        source_dynamic: bool,
    ) -> Self {
        #[derive(Default)]
        struct Lifetime {
            first_write: Option<usize>,
            last_write: usize,
            last_read: usize,
        }

        let mut targets = BTreeMap::<usize, Lifetime>::new();
        let mut pass_count = 0;
        let mut prefix = 0;
        let mut layer_reads = Vec::new();
        let mut still_static = !source_dynamic;
        for (step, (output, reads)) in passes.into_iter().enumerate() {
            pass_count = step + 1;
            let lifetime = targets.entry(output).or_default();
            lifetime.first_write.get_or_insert(step);
            lifetime.last_write = step;
            for target in reads.targets {
                targets.entry(target).or_default().last_read = step;
            }
            still_static &= !reads.dynamic && reads.layers.iter().all(|&producer| producer < index);
            if still_static {
                prefix = step + 1;
                layer_reads.extend(reads.layers.into_iter().map(|producer| (step, producer)));
            }
        }
        // Composition and LayerOutput both use this physical target. A producer's
        // final store must also survive between productions.
        targets.entry(final_target).or_default().last_read = pass_count;

        // A slot blocks exactly the cuts after its first write through the
        // earlier of its last write and last read (inclusive).
        let mut blocked_until = vec![0; prefix + 1];
        for target in targets.values() {
            if let Some(first) = target.first_write
                && let Some(blocked) = blocked_until.get_mut(first + 1)
            {
                *blocked = (*blocked).max(target.last_write.min(target.last_read));
            }
        }
        let mut safe = 0;
        let mut end = 0;
        for (cut, blocked) in blocked_until.iter_mut().enumerate() {
            end = end.max(*blocked);
            if cut > end {
                safe = cut;
            }
            *blocked = safe;
        }
        blocked_until.truncate(safe + 1);
        // A fully static chain needs every dependency for classification.
        if !still_static {
            layer_reads.retain(|&(pass, _)| pass < safe);
        }
        Self {
            pass_count,
            source_dynamic,
            source_dirty: false,
            chain_static: still_static,
            image_static: false,
            cutoffs: blocked_until,
            layer_reads,
            valid: 0,
            revision: 0,
        }
    }

    /// Leading passes whose output can be cached and must be rendered whole.
    pub fn cacheable_prefix(&self) -> usize {
        self.cutoffs.len() - 1
    }
}

#[derive(Debug)]
struct PlannedLayer {
    skip: usize,
    revision: u64,
    produced: bool,
}

#[derive(Debug)]
pub(super) struct Cache {
    images: Vec<Layer>,
    plan: Vec<PlannedLayer>,
    #[cfg(test)]
    disabled: bool,
}

impl Cache {
    pub fn new(images: usize) -> Self {
        Self {
            images: Vec::with_capacity(images),
            plan: Vec::with_capacity(images),
            #[cfg(test)]
            disabled: false,
        }
    }

    pub fn push_image(&mut self, layer: Layer) {
        self.images.push(layer);
        self.resolve_image_static(self.images.len() - 1);
    }

    pub fn replace_image(&mut self, image: usize, layer: Layer) {
        self.images[image] = layer;
        // Later layers may depend on the replaced image, directly or transitively.
        for index in image..self.images.len() {
            self.resolve_image_static(index);
        }
    }

    fn resolve_image_static(&mut self, image: usize) {
        let layer = &self.images[image];
        let image_static = layer.chain_static
            && layer
                .layer_reads
                .iter()
                .all(|&(_, producer)| self.image_static(producer));
        self.images[image].image_static = image_static;
    }

    pub fn image_static(&self, image: usize) -> bool {
        self.images
            .get(image)
            .is_some_and(|layer| layer.image_static)
    }

    /// Freeze every skip count and output revision before encoding. LayerOutput
    /// dependencies point to lower indices, including in prefix composition
    /// where producers are drawn before the rest of the scene.
    pub fn prepare(&mut self, production_revision: u64, needed: &[bool]) {
        self.plan.clear();
        for (layer, &produce) in self.images.iter().zip(needed) {
            if !produce {
                self.plan.push(PlannedLayer {
                    skip: 0,
                    revision: layer.revision,
                    produced: false,
                });
                continue;
            }
            let valid = self.valid_prefix(layer);
            let first_changed_input = layer
                .layer_reads
                .iter()
                .take_while(|&&(pass, _)| pass < valid)
                .find_map(|&(pass, producer)| {
                    (self.plan[producer].revision != self.images[producer].revision).then_some(pass)
                });
            let skip = layer.cutoffs[first_changed_input.unwrap_or(valid)];
            let changed = layer.revision == 0
                || skip < layer.pass_count
                || layer.source_dynamic
                || layer.source_dirty;
            self.plan.push(PlannedLayer {
                skip,
                produced: true,
                revision: if changed {
                    production_revision
                } else {
                    layer.revision
                },
            });
        }
    }

    fn valid_prefix(&self, layer: &Layer) -> usize {
        #[cfg(test)]
        if self.disabled {
            return 0;
        }
        layer.cutoffs[layer.valid]
    }

    /// The committed prefix for output-local redraws of native chains.
    pub fn reusable_prefix(&self, image: usize) -> usize {
        self.valid_prefix(&self.images[image])
    }

    pub fn planned_prefix(&self, image: usize) -> usize {
        self.plan[image].skip
    }

    pub fn invalidate(&mut self, image: usize, pass: usize) {
        let layer = &mut self.images[image];
        layer.valid = layer.valid.min(pass);
    }

    pub fn source_changed(&mut self, image: usize) {
        self.invalidate(image, 0);
        self.images[image].source_dirty = true;
    }

    /// Called only after the prepared production is submitted.
    pub fn commit(&mut self) {
        for (layer, planned) in self.images.iter_mut().zip(&self.plan) {
            if !planned.produced {
                // A producer can change in a frame its consumer skipped.
                // On reveal, rebuild the prefix against the current inputs.
                layer.valid = 0;
                continue;
            }
            layer.valid = layer.cacheable_prefix();
            layer.revision = planned.revision;
            layer.source_dirty = false;
        }
    }

    #[cfg(test)]
    fn disable(&mut self) {
        self.disabled = true;
    }
}

#[cfg(test)]
#[path = "effect_cache_tests.rs"]
mod tests;
