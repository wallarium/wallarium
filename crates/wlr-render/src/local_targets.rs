//! Driver-free local version admission and preparation-only GPU target indices.
use super::{Gpu, ImageTarget, RenderError, input, rgba_bytes};
use std::collections::BTreeMap;
use wlr_content::{
    AuthoredPass, ImageEffect, ImageSource, LocalHistoryId, LocalTargetId, PassContext,
    PassTexture, SceneImage, TextureAddress, TextureFilter, TextureSampling,
};

#[derive(Clone, Copy, PartialEq, Eq)]
struct Version {
    extent: [u32; 2],
    sampling: TextureSampling,
    anisotropy: u16,
}
fn linear(address: TextureAddress) -> TextureSampling {
    TextureSampling {
        address,
        mag: TextureFilter::Linear,
        min: TextureFilter::Linear,
        mip: TextureFilter::Linear,
    }
}
fn copy_info(image: &SceneImage) -> Option<&wlr_content::TextureInfo> {
    match &image.source {
        ImageSource::TextureWithInfo { copy, .. } => Some(&copy.info),
        _ => image.effects.iter().find_map(|effect| match effect {
            ImageEffect::AuthoredPass(pass) => pass.source_copy.as_ref().map(|copy| &copy.info),
            _ => None,
        }),
    }
}
fn ingress(image: &SceneImage) -> Version {
    let (extent, sampling) = match &image.source {
        ImageSource::AuthoredBase(pass) => (
            pass.output_extent,
            match pass.textures.get(&0) {
                Some(asset @ (PassTexture::Asset(_) | PassTexture::SharedAsset(_))) => {
                    asset
                        .asset_texture()
                        .expect("matched TEX asset")
                        .info
                        .sampling
                }
                Some(PassTexture::Raw(source)) => source.sampling(),
                Some(PassTexture::Video(binding)) => binding.sampling,
                Some(PassTexture::SceneSnapshot(read)) => read.sampling,
                _ => linear(TextureAddress::ClampToEdge),
            },
        ),
        ImageSource::Raw(source) => (source.extent(), source.sampling()),
        ImageSource::Video(binding) => (binding.extent(), binding.sampling),
        ImageSource::Texture(_) | ImageSource::TextureWithInfo { .. } => match copy_info(image) {
            Some(info) => (info.logical, info.sampling),
            None => (image.source.extent(), linear(TextureAddress::ClampToEdge)),
        },
    };
    Version {
        extent,
        sampling,
        anisotropy: 1,
    }
}
fn output_sampling(image: &SceneImage) -> Result<TextureSampling, RenderError> {
    let info = match &image.source {
        ImageSource::AuthoredBase(base) => match base.textures.get(&0) {
            Some(asset @ (PassTexture::Asset(_) | PassTexture::SharedAsset(_))) => {
                Some(&asset.asset_texture().expect("matched TEX asset").info)
            }
            _ => None,
        },
        ImageSource::Texture(_) | ImageSource::TextureWithInfo { .. } => copy_info(image),
        ImageSource::Raw(_) | ImageSource::Video(_) => None,
    };
    if info.is_some_and(|info| info.flags & 8 != 0 && info.flags & 2 == 0) {
        return Err(input("local FBO ClampToBorder flag8 is unsupported"));
    }
    Ok(info.map_or(linear(TextureAddress::Repeat), |info| info.sampling))
}
pub(crate) fn output_anisotropy(sampling: TextureSampling) -> Result<u16, RenderError> {
    use TextureFilter::{Linear, Nearest};
    match (sampling.mag, sampling.min, sampling.mip) {
        (Linear, Linear, Linear) => Ok(8),
        (Nearest, Nearest, Nearest) => Ok(1),
        _ => Err(input("local FBO requires uniform original-source filters")),
    }
}

pub(super) fn validate(image: &SceneImage) -> Result<(), RenderError> {
    // Content effects retain their own32 bound; a local effect expands to at
    // most32 ordered draws without replacing its original content identity.
    let logical_effects = image
        .effects
        .iter()
        .filter(|effect| match effect {
            ImageEffect::CopyBackground | ImageEffect::LocalCopy(_) => false,
            ImageEffect::AuthoredPass(pass) => {
                !matches!(pass.context, PassContext::LocalEffect(local) if local.draw != 0)
            }
            _ => true,
        })
        .count();
    if logical_effects > 32 || image.effects.len() > 32 * 32 {
        return Err(input("more than32 original effects or1024 prepared draws"));
    }
    let mut current = ingress(image);
    let mut versions = BTreeMap::new();
    let mut histories = BTreeMap::new();
    for effect in &image.effects {
        if let ImageEffect::LocalCopy(copy) = effect {
            if copy.local.scope >= 32
                || copy.local.draw != 1
                || copy.destination.scope != copy.local.scope
                || copy.destination.target >= 16
                || copy.source
                    != (LocalTargetId {
                        scope: copy.local.scope,
                        version: 1,
                    })
                || histories
                    .insert(
                        copy.destination,
                        Version {
                            extent: copy.extent,
                            sampling: copy.local.output_sampling,
                            anisotropy: output_anisotropy(copy.local.output_sampling)?,
                        },
                    )
                    .is_some()
            {
                return Err(input("invalid or duplicate history copy"));
            }
            rgba_bytes(copy.extent)?;
        }
    }
    let mut copied = std::collections::BTreeSet::new();
    let mut completed = std::collections::BTreeSet::new();
    let mut previous = None;
    for effect in &image.effects {
        if matches!(effect,ImageEffect::Tint(tint) if !tint.enabled) {
            continue;
        }
        if let ImageEffect::LocalCopy(copy) = effect {
            if previous != Some((copy.local.scope, copy.local.draw - 1))
                || versions.get(&copy.source) != histories.get(&copy.destination)
                || versions
                    .get(&LocalTargetId {
                        scope: copy.local.scope,
                        version: 0,
                    })
                    .is_none_or(|ingress| ingress.extent != copy.local.ingress_extent)
            {
                return Err(input(
                    "history copy read-before-write/extent/sampler/order mismatch",
                ));
            }
            if !copied.insert(copy.destination) {
                return Err(input("history copied twice"));
            }
            previous = Some((copy.local.scope, copy.local.draw));
            continue;
        }
        let ImageEffect::AuthoredPass(pass) = effect else {
            previous = None;
            continue;
        };
        rgba_bytes(pass.output_extent)?;
        match pass.context {
            PassContext::LocalEffect(local) => {
                if local.scope >= 32 || local.draw >= 32 {
                    return Err(input("local effect scope/draw exceeds32"));
                }
                if histories.keys().any(|id| id.scope == local.scope) {
                    if !matches!(local.draw, 0 | 2) {
                        return Err(input("history requires two draws around copy"));
                    }
                    if local.draw == 2 {
                        completed.insert(local.scope);
                    }
                }
                rgba_bytes(local.ingress_extent)?;
                if local.output_sampling != output_sampling(image)? {
                    return Err(input(
                        "local output sampler differs from original-source flags/NoFlags policy",
                    ));
                }
                if local.draw == 0 {
                    if local.ingress_extent != current.extent
                        || versions
                            .insert(
                                LocalTargetId {
                                    scope: local.scope,
                                    version: 0,
                                },
                                current,
                            )
                            .is_some()
                    {
                        return Err(input(
                            "duplicate local instance or ingress extent differs from current target",
                        ));
                    }
                } else if previous != Some((local.scope, local.draw - 1)) {
                    return Err(input("local draws must be contiguous and ordered"));
                }
                for resource in pass.textures.values() {
                    match resource {
                        PassTexture::LocalTarget {
                            id,
                            extent,
                            sampling,
                            anisotropy,
                        } => {
                            let expected = Version {
                                extent: *extent,
                                sampling: *sampling,
                                anisotropy: *anisotropy,
                            };
                            if id.scope != local.scope
                                || id.version > local.draw
                                || versions.get(id) != Some(&expected)
                            {
                                return Err(input(
                                    "local read-before-write/cross-instance/extent/sampler mismatch",
                                ));
                            }
                        }
                        PassTexture::LocalHistory {
                            id,
                            extent,
                            sampling,
                            anisotropy,
                        } => {
                            let expected = Version {
                                extent: *extent,
                                sampling: *sampling,
                                anisotropy: *anisotropy,
                            };
                            if id.scope != local.scope || histories.get(id) != Some(&expected) {
                                return Err(input(
                                    "history read without matching image/effect-owned copy",
                                ));
                            }
                        }
                        PassTexture::CurrentImage(_) => {
                            return Err(input("local reads require explicit version metadata"));
                        }
                        PassTexture::SceneSnapshot(_) => {
                            return Err(input("scene snapshot outside base pass"));
                        }
                        PassTexture::Asset(_)
                        | PassTexture::SharedAsset(_)
                        | PassTexture::Raw(_)
                        | PassTexture::Video(_)
                        | PassTexture::LayerOutput(_) => {}
                    }
                }
                let output = local
                    .output()
                    .ok_or_else(|| input("local version overflow"))?;
                current = Version {
                    extent: pass.output_extent,
                    sampling: local.output_sampling,
                    anisotropy: output_anisotropy(local.output_sampling)?,
                };
                if versions.insert(output, current).is_some() {
                    return Err(input("duplicate local output version"));
                }
                previous = Some((local.scope, local.draw));
            }
            _ => {
                if pass.textures.values().any(|resource| {
                    matches!(
                        resource,
                        PassTexture::LocalTarget { .. } | PassTexture::LocalHistory { .. }
                    )
                }) {
                    return Err(input("local read outside local effect"));
                }
                previous = None;
                current.extent = pass.output_extent;
            }
        }
    }
    if histories
        .keys()
        .any(|id| !copied.contains(id) || !completed.contains(&id.scope))
    {
        return Err(input("incomplete history draw/copy/draw sequence"));
    }
    Ok(())
}

fn require_capability(anisotropy: u16, supported: bool) -> Result<(), RenderError> {
    if anisotropy > 1 && !supported {
        return Err(input(
            "local linear FBO sampling requires anisotropy8; adapter capability absent (no silent downgrade)",
        ));
    }
    Ok(())
}
/// Pure adapter capability admission, before any scene GPU allocation.
pub(crate) fn capabilities(gpu: &Gpu, image: &SceneImage) -> Result<(), RenderError> {
    let flags = gpu.adapter.get_downlevel_capabilities().flags;
    #[cfg(test)]
    let flags = if ANISOTROPY_DISABLED.get() {
        flags & !wgpu::DownlevelFlags::ANISOTROPIC_FILTERING
    } else {
        flags
    };
    capabilities_for_flags(image, flags)
}

#[cfg(test)]
thread_local! {
    static ANISOTROPY_DISABLED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[cfg(test)]
pub(crate) fn without_anisotropic_filtering<T>(run: impl FnOnce() -> T) -> T {
    struct Restore(bool);
    impl Drop for Restore {
        fn drop(&mut self) {
            ANISOTROPY_DISABLED.set(self.0);
        }
    }
    let _restore = Restore(ANISOTROPY_DISABLED.replace(true));
    run()
}

// One production admission path; private CPU controls may remove the flag.
pub(super) fn capabilities_for_flags(
    image: &SceneImage,
    flags: wgpu::DownlevelFlags,
) -> Result<(), RenderError> {
    let supported = flags.contains(wgpu::DownlevelFlags::ANISOTROPIC_FILTERING);
    for effect in &image.effects {
        if let ImageEffect::AuthoredPass(pass) = effect {
            if let PassContext::LocalEffect(local) = pass.context {
                require_capability(output_anisotropy(local.output_sampling)?, supported).map_err(
                    |error| {
                        input(format!(
                            "local effect{} draw{} output: {error}",
                            local.scope, local.draw
                        ))
                    },
                )?;
            }
            for (slot, resource) in &pass.textures {
                if let PassTexture::LocalHistory { anisotropy, .. } = resource {
                    require_capability(*anisotropy, supported)?;
                }
                if let PassTexture::LocalTarget { id, anisotropy, .. } = resource {
                    require_capability(*anisotropy, supported).map_err(|error| {
                        input(format!(
                            "local effect{} version{} slot{slot}: {error}",
                            id.scope, id.version
                        ))
                    })?;
                }
            }
        }
    }
    Ok(())
}

#[derive(Default)]
pub(crate) struct LocalTargets {
    indices: BTreeMap<LocalTargetId, usize>,
    histories: BTreeMap<LocalHistoryId, usize>,
}
impl LocalTargets {
    pub(crate) fn add_history(
        &mut self,
        id: LocalHistoryId,
        index: usize,
    ) -> Result<(), RenderError> {
        if self.histories.insert(id, index).is_some() {
            return Err(input("duplicate prepared history"));
        }
        Ok(())
    }
    pub(crate) fn copy_indices(
        &self,
        copy: &wlr_content::LocalTargetCopy,
    ) -> Result<(usize, usize), RenderError> {
        Ok((
            *self
                .indices
                .get(&copy.source)
                .ok_or_else(|| input("copy source not produced"))?,
            *self
                .histories
                .get(&copy.destination)
                .ok_or_else(|| input("copy history not allocated"))?,
        ))
    }
    pub(crate) fn history_resources<'a>(
        &self,
        targets: &'a [ImageTarget],
    ) -> Result<BTreeMap<LocalHistoryId, &'a ImageTarget>, RenderError> {
        self.histories
            .iter()
            .map(|(&id, &index)| {
                targets
                    .get(index)
                    .map(|target| (id, target))
                    .ok_or_else(|| input("history target index missing"))
            })
            .collect()
    }
    pub(crate) fn capture(
        &mut self,
        pass: &AuthoredPass,
        current: usize,
    ) -> Result<(), RenderError> {
        if let PassContext::LocalEffect(local) = pass.context
            && local.draw == 0
            && self
                .indices
                .insert(
                    LocalTargetId {
                        scope: local.scope,
                        version: 0,
                    },
                    current,
                )
                .is_some()
        {
            return Err(input("local ingress must be captured once"));
        }
        Ok(())
    }
    pub(crate) fn validate_attachment(
        &self,
        pass: &AuthoredPass,
        current: usize,
        output: usize,
    ) -> Result<(), RenderError> {
        if current == output || pass.textures.values().any(|texture| {
            matches!(texture,PassTexture::LocalTarget { id,.. } if self.indices.get(id)==Some(&output))
        }) {
            return Err(input("scratch attachment aliases a live pass input"));
        }
        Ok(())
    }

    pub(crate) fn resources<'targets>(
        &self,
        targets: &'targets [ImageTarget],
    ) -> Result<BTreeMap<LocalTargetId, &'targets ImageTarget>, RenderError> {
        self.indices
            .iter()
            .map(|(&id, &index)| {
                targets
                    .get(index)
                    .map(|target| (id, target))
                    .ok_or_else(|| input("local prepared target index missing"))
            })
            .collect()
    }
    pub(crate) fn written(
        &mut self,
        pass: &AuthoredPass,
        output: usize,
    ) -> Result<(), RenderError> {
        if let PassContext::LocalEffect(local) = pass.context {
            let id = local
                .output()
                .ok_or_else(|| input("local output version overflow"))?;
            if self.indices.insert(id, output).is_some() {
                return Err(input("local output version written twice"));
            }
        }
        Ok(())
    }
}

/// Explicit per-read request: captured existing ingress1 or preceding local8/1.
/// Typed preflight verifies this against its producer; it is not a test override.
pub(super) fn sampler_descriptor(
    sampling: TextureSampling,
    anisotropy: u16,
) -> Result<wgpu::SamplerDescriptor<'static>, RenderError> {
    if !matches!(anisotropy, 1 | 8) || anisotropy == 8 && output_anisotropy(sampling)? != 8 {
        return Err(input("invalid local sampler anisotropy/filter profile"));
    }
    Ok(wgpu::SamplerDescriptor {
        label: Some("local-version-exact-sampler"),
        anisotropy_clamp: anisotropy,
        ..super::sampler_descriptor(sampling)
    })
}
pub(crate) fn new_sampler(
    gpu: &Gpu,
    sampling: TextureSampling,
    anisotropy: u16,
) -> Result<wgpu::Sampler, RenderError> {
    sampler_with_request(gpu, sampling, anisotropy).map(|(sampler, _)| sampler)
}
/// The returned request is exactly the object passed to creation, not introspection.
pub(super) fn sampler_with_request(
    gpu: &Gpu,
    sampling: TextureSampling,
    anisotropy: u16,
) -> Result<(wgpu::Sampler, wgpu::SamplerDescriptor<'static>), RenderError> {
    let descriptor = sampler_descriptor(sampling, anisotropy)?;
    require_capability(
        anisotropy,
        gpu.adapter
            .get_downlevel_capabilities()
            .flags
            .contains(wgpu::DownlevelFlags::ANISOTROPIC_FILTERING),
    )?;
    let sampler = super::checked(gpu, || Ok(gpu.device.create_sampler(&descriptor)))?;
    Ok((sampler, descriptor))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn local_linear_eight_nearest_one_and_ingress_one_are_distinct_and_no_capability_downgrade() {
        for (filter, aniso) in [(TextureFilter::Linear, 8), (TextureFilter::Nearest, 1)] {
            let sampling = TextureSampling {
                address: TextureAddress::Repeat,
                mag: filter,
                min: filter,
                mip: filter,
            };
            assert_eq!(output_anisotropy(sampling).unwrap(), aniso);
            let local = sampler_descriptor(sampling, aniso).unwrap();
            assert_eq!(local.anisotropy_clamp, aniso);
            assert_eq!((local.lod_min_clamp, local.lod_max_clamp), (0., 32.));
            assert_eq!(local.address_mode_u, wgpu::AddressMode::Repeat);
            assert_eq!(
                super::super::sampler_descriptor(sampling).anisotropy_clamp,
                1,
                "ordinary assets unchanged"
            );
        }
        let linear = linear(TextureAddress::ClampToEdge);
        assert_eq!(
            sampler_descriptor(linear, 1).unwrap().anisotropy_clamp,
            1,
            "captured existing ingress"
        );
        assert!(sampler_descriptor(linear, 2).is_err());
        assert!(require_capability(8, false).is_err());
        assert!(require_capability(8, true).is_ok());
        assert!(require_capability(1, false).is_ok());
    }
}
