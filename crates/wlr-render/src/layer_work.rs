use wlr_content::{PassTexture, SceneDraw, SceneImage};

use crate::{
    ImageDraw,
    authored::{self, TextureSlotRead},
    image_authored_passes,
};

/// The layers that contribute to this production, including offscreen reads.
/// A layer state change invalidates this set when its quad crosses degeneracy
/// or its composite changes whether it preserves the destination.
#[derive(Debug)]
pub(super) struct LayerWork {
    pub needed: Vec<bool>,
    reads: Vec<LayerReads>,
    members: Vec<Vec<usize>>,
    dirty: bool,
}

#[derive(Debug, Default)]
struct LayerReads {
    pixels: Vec<usize>,
    extents: Vec<usize>,
}

fn reads(image: &SceneImage) -> LayerReads {
    let mut reads = LayerReads::default();
    for pass in image_authored_passes(image) {
        for (&slot, texture) in &pass.textures {
            let PassTexture::LayerOutput(read) = texture else {
                continue;
            };
            match authored::texture_slot_read(pass, slot) {
                Some(TextureSlotRead::Pixels) => reads.pixels.push(read.image),
                Some(TextureSlotRead::Extent) => reads.extents.push(read.image),
                None => {}
            }
        }
    }
    for sources in [&mut reads.pixels, &mut reads.extents] {
        sources.sort_unstable();
        sources.dedup();
    }
    reads
}

impl LayerWork {
    pub fn new(images: &[SceneImage], order: &[SceneDraw]) -> Self {
        let mut members = vec![Vec::new(); images.len()];
        for &draw in order {
            if let SceneDraw::GroupMember { group, image } = draw {
                members[group].push(image);
            }
        }
        Self {
            needed: vec![false; images.len()],
            reads: images.iter().map(reads).collect(),
            members,
            dirty: true,
        }
    }

    pub fn visibility_changed(&mut self) {
        self.dirty = true;
    }

    /// Producers whose texture or packed extent fixes their prepared source size.
    pub fn active_producers(&self) -> Vec<bool> {
        let mut producers = vec![false; self.reads.len()];
        for &source in self
            .reads
            .iter()
            .flat_map(|reads| reads.pixels.iter().chain(&reads.extents))
        {
            producers[source] = true;
        }
        producers
    }

    /// Whether a layer reads the output of itself or a later one, which a frame
    /// draws after it.
    pub fn reads_ahead(&self, index: usize) -> bool {
        self.reads[index]
            .pixels
            .last()
            .is_some_and(|&producer| producer >= index)
    }

    pub fn replace_image(&mut self, index: usize, image: &SceneImage) {
        self.reads[index] = reads(image);
        self.dirty = true;
    }

    /// History layers run continuously, even while hidden. This preserves
    /// feedback across visibility changes and keeps the same nondecreasing
    /// source-time contract as an always-visible history layer.
    ///
    /// Returns whether the set was recomputed.
    pub fn refresh(
        &mut self,
        images: &[ImageDraw],
        order: &[SceneDraw],
        #[cfg(test)] draw_identity_composites: bool,
    ) -> bool {
        if !std::mem::take(&mut self.dirty) {
            return false;
        }
        self.needed.fill(false);
        let draws = |index: usize| {
            let image = &images[index];
            image.is_visible()
                && !image.skips_composite(
                    #[cfg(test)]
                    draw_identity_composites,
                )
        };
        let mut pending = Vec::with_capacity(images.len());
        for (index, image) in images.iter().enumerate() {
            if image.has_history {
                pending.push(index);
            }
        }
        for &draw in order {
            if let SceneDraw::Image(index) = draw
                && draws(index)
            {
                pending.push(index);
            }
        }
        while let Some(index) = pending.pop() {
            if std::mem::replace(&mut self.needed[index], true) {
                continue;
            }
            // Extent uniforms are packed during preparation.
            pending.extend(self.reads[index].pixels.iter().copied());
            pending.extend(
                self.members[index]
                    .iter()
                    .copied()
                    .filter(|&member| draws(member)),
            );
        }
        true
    }
}
