//! Scene-local owned atlas resources. No global filename cache or pixel clones.
use crate::{AtlasMetadata, ContentError, DecodedImage, MaterialTexture, assets::Assets, invalid};
use std::{collections::BTreeMap, sync::Arc};

/// An index into the owning Scene's immutable particle-atlas arena.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct AtlasId(usize);
impl AtlasId {
    /// Index in the same Scene's particle_atlases; never a process-global identity.
    pub fn index(self) -> usize {
        self.0
    }
}

/// Sampling interpretation applied only by the native particle fragment shader.
/// Decoded TEX channels remain unchanged for every other texture consumer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParticleAtlasFormat {
    R8,
    Rg88,
    /// Plain color atlas: sampled RGBA is used unchanged.
    Rgba8888,
}

/// One owned validated atlas. Pages retain every authored mip once per Scene.
#[derive(Debug)]
pub struct PreparedAtlas {
    pub(crate) metadata: AtlasMetadata,
    pub(crate) pages: Vec<MaterialTexture>,
    pub(crate) format: ParticleAtlasFormat,
    pub(crate) decoded_bytes: usize,
}
impl PreparedAtlas {
    /// Decodes TEX bytes for a renderer test with a single-atlas scene arena.
    ///
    /// Put the returned atlas at index zero of the scene's atlas arena to use
    /// the returned particle texture.
    ///
    /// # Errors
    /// Returns the production TEX decoder's validation errors.
    #[doc(hidden)]
    pub fn single_from_tex_for_test(data: &[u8]) -> Result<(ParticleTexture, Self), ContentError> {
        let atlas = crate::texture::decode_particle_atlas(
            data,
            None,
            "particle atlas test fixture",
            crate::Limits::default(),
            &mut || Ok(()),
        )?;
        Ok((ParticleTexture::Atlas(AtlasId(0)), atlas))
    }

    /// Validated frame geometry and author timing, without pixel copies.
    pub fn metadata(&self) -> &AtlasMetadata {
        &self.metadata
    }
    /// Physical pages with complete authored mip chains.
    pub fn pages(&self) -> &[MaterialTexture] {
        &self.pages
    }
    /// Native particle-only channel interpretation.
    pub fn format(&self) -> ParticleAtlasFormat {
        self.format
    }
    /// Retained decoded RGBA pages/mips plus metadata charge, counted once.
    pub fn decoded_bytes(&self) -> usize {
        self.decoded_bytes
    }
}

/// Immutable decoded static pixels shared by independently owned particle systems.
/// The allocation survives its preparation registry until the last system drops it.
#[derive(Debug, Clone)]
pub struct PreparedStaticTexture(Arc<DecodedImage>);
impl PreparedStaticTexture {
    /// Borrow the immutable pixels; cloning this handle never copies RGBA storage.
    pub fn image(&self) -> &DecodedImage {
        &self.0
    }
}

/// Inline static fixtures remain supported; prepared scenes share static pixels.
#[derive(Debug)]
pub enum ParticleTexture {
    Static(DecodedImage),
    SharedStatic(PreparedStaticTexture),
    Atlas(AtlasId),
}
impl ParticleTexture {
    /// Both inline and prepared static representations expose the same immutable view.
    pub fn static_image(&self) -> Option<&DecodedImage> {
        match self {
            Self::Static(image) => Some(image),
            Self::SharedStatic(texture) => Some(texture.image()),
            Self::Atlas(_) => None,
        }
    }

    /// Logical per-particle extent, not an atlas page extent. Invalid foreign IDs
    /// are rejected by consumers rather than guessed or replaced with frame zero.
    pub fn extent(&self, atlases: &[PreparedAtlas]) -> Option<[u32; 2]> {
        match self {
            Self::Static(image) => Some([image.width, image.height]),
            Self::SharedStatic(texture) => Some([texture.image().width, texture.image().height]),
            Self::Atlas(id) => atlases
                .get(id.index())
                .map(|atlas| atlas.metadata.logical_extent()),
        }
    }
}

#[derive(Default)]
pub(crate) struct AtlasRegistry {
    // This registry belongs to exactly one Assets/Scene load, which sees one
    // content per asset path: the TEX path is the whole identity. The same names
    // in another project never reuse this arena, even with identical bytes.
    atlases: BTreeMap<String, AtlasId>,
    statics: BTreeMap<String, PreparedStaticTexture>,
    resources: Vec<PreparedAtlas>,
}
/// Whether a TEX header (at least its first 26 bytes) marks a sprite sheet.
pub(crate) fn is_spritesheet(header: &[u8], path: &str) -> Result<bool, ContentError> {
    let flags = header
        .get(22..26)
        .map(|raw| u32::from_le_bytes(raw.try_into().expect("four byte header")))
        .ok_or_else(|| crate::invalid(path, "truncated texture header"))?;
    Ok(flags & 4 != 0)
}

impl AtlasRegistry {
    pub(crate) fn into_resources(self) -> Vec<PreparedAtlas> {
        self.resources
    }

    /// Whether `normal` can be sampled at `albedo`'s frame UVs: the same frame
    /// grid and page extents, plain RGBA channels (refraction, decision `particles/refraction-atlas-no-normal`).
    pub(crate) fn same_layout(&self, albedo: AtlasId, normal: AtlasId) -> bool {
        let (Some(albedo), Some(normal)) = (
            self.resources.get(albedo.index()),
            self.resources.get(normal.index()),
        ) else {
            return false;
        };
        normal.format == ParticleAtlasFormat::Rgba8888
            && albedo.metadata.frames() == normal.metadata.frames()
            && albedo.metadata.logical_extent() == normal.metadata.logical_extent()
            && albedo.pages.len() == normal.pages.len()
            && albedo
                .pages
                .iter()
                .zip(&normal.pages)
                .all(|(a, n)| a.info.storage == n.info.storage)
    }

    pub(crate) fn load(
        &mut self,
        assets: &Assets,
        name: &str,
        budget: &mut usize,
        checkpoint: &mut impl FnMut() -> Result<(), ContentError>,
    ) -> Result<ParticleTexture, ContentError> {
        let path = format!("materials/{name}.tex");
        checkpoint()?;
        if let Some(&id) = self.atlases.get(&path) {
            return Ok(ParticleTexture::Atlas(id));
        }
        // Fixed legacy static RGBA/mip0 policy has its own identity namespace.
        if let Some(texture) = self.statics.get(&path) {
            return Ok(ParticleTexture::SharedStatic(texture.clone()));
        }
        let bytes = assets.read(&path)?;
        checkpoint()?;
        if !is_spritesheet(&bytes, &path)? {
            if self.statics.len() >= 4096 {
                return Err(invalid(
                    &path,
                    "scene static particle texture count exceeds4096",
                ));
            }
            let mut limits = assets.limits;
            limits.decoded_bytes = limits
                .decoded_bytes
                .min(limits.scene_decoded_bytes.saturating_sub(*budget));
            let image = crate::texture::decode_particle_image(&bytes, &path, limits)?;
            let charged = budget
                .checked_add(image.rgba.len())
                .filter(|n| *n <= assets.limits.scene_decoded_bytes)
                .ok_or_else(|| invalid(&path, "scene decoded particle budget exceeded"))?;
            checkpoint()?;
            let texture = PreparedStaticTexture(Arc::new(image));
            self.statics.insert(path, texture.clone());
            *budget = charged;
            return Ok(ParticleTexture::SharedStatic(texture));
        }
        let mut limits = assets.limits;
        limits.decoded_bytes = limits
            .decoded_bytes
            .min(limits.scene_decoded_bytes.saturating_sub(*budget));
        let sidecar_name = format!("{path}-json");
        let sidecar = assets.read_optional_with_origin_bounded(
            &sidecar_name,
            assets.limits.json_bytes.min(64 << 10),
        )?;
        checkpoint()?;
        if self.resources.len() >= 4096 {
            return Err(invalid(&path, "scene particle atlas count exceeds4096"));
        }
        let atlas = crate::texture::decode_particle_atlas(
            &bytes,
            sidecar.as_ref().map(|(b, _)| b.as_slice()),
            &path,
            limits,
            checkpoint,
        )?;
        let charged = budget
            .checked_add(atlas.decoded_bytes())
            .filter(|n| *n <= assets.limits.scene_decoded_bytes)
            .ok_or_else(|| invalid(&path, "scene decoded atlas budget exceeded"))?;
        checkpoint()?;
        self.resources
            .try_reserve(1)
            .map_err(|_| invalid(&path, "scene atlas arena allocation"))?;
        let id = AtlasId(self.resources.len());
        self.resources.push(atlas);
        self.atlases.insert(path, id);
        *budget = charged;
        Ok(ParticleTexture::Atlas(id))
    }
}

#[cfg(test)]
#[path = "particle_atlas_tests.rs"]
mod tests;
