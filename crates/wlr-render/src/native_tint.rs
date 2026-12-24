//! Source-identified native Tint resource preparation, outside the frame loop.
use super::{Gpu, ImageTarget, RenderError, authored, timed_image};
use wlr_content::{Tint, TintMaskAmount, TintMaskSource};

pub(super) fn reservation(tint: &Tint, bc: bool) -> Result<u64, RenderError> {
    if !Tint::BLEND_MODES.contains(&tint.blend_mode) {
        return Err(RenderError::Input(format!(
            "unsupported native Tint blend mode {}",
            tint.blend_mode
        )));
    }
    if !tint
        .color
        .iter()
        .chain(std::iter::once(&tint.alpha))
        .all(|v| v.is_finite() && v.abs() <= 1.0e8)
    {
        return Err(RenderError::Input("unsupported native Tint values".into()));
    }
    if !tint.enabled {
        return Ok(0);
    }
    match tint.mask.as_ref().map(|mask| &mask.source) {
        None => Ok(0),
        Some(TintMaskSource::Asset(texture)) => {
            let filter = if texture.info.flags & 1 != 0 {
                wlr_content::TextureFilter::Nearest
            } else {
                wlr_content::TextureFilter::Linear
            };
            let sampling = wlr_content::TextureSampling {
                address: if texture.info.flags & 2 != 0 {
                    wlr_content::TextureAddress::ClampToEdge
                } else {
                    wlr_content::TextureAddress::Repeat
                },
                mag: filter,
                min: filter,
                mip: filter,
            };
            if texture.info.flags & !(1 | 2 | 524288) != 0 || texture.info.sampling != sampling {
                return Err(RenderError::Input(
                    "native Tint mask flags/sampling disagree with TEX profile".into(),
                ));
            }
            authored::material_bytes(texture, bc)
        }
        Some(TintMaskSource::Raw(source)) => timed_image::reservation(source, bc),
    }
}

/// Returned sampler is only temporary preparation ownership: the created bind
/// group retains its resource, and the target/timed registry own the texture.
pub(super) fn prepare(
    gpu: &Gpu,
    tint: &Tint,
    current: usize,
    targets: &mut Vec<ImageTarget>,
    timed: &mut Vec<(usize, timed_image::TimedSource)>,
) -> Result<(usize, Option<wgpu::Sampler>, [f32; 4]), RenderError> {
    reservation(tint, gpu.bc_textures())?;
    let Some(mask) = tint.mask.as_ref().filter(|_| tint.enabled) else {
        return Ok((current, None, [1., 1., 0., 0.]));
    };
    let (target, source, sampling, scale) = match &mask.source {
        TintMaskSource::Asset(texture) => (
            authored::upload_material(gpu, texture)?,
            None,
            texture.info.sampling,
            [
                texture.info.logical[0] as f32 / texture.info.storage[0] as f32,
                texture.info.logical[1] as f32 / texture.info.storage[1] as f32,
            ],
        ),
        TintMaskSource::Raw(source) => {
            let (target, timed) = timed_image::prepare(gpu, source)?;
            (target, Some(timed), source.sampling(), [1., 1.])
        }
    };
    let sampler = authored::new_sampler(gpu, sampling)?;
    targets.push(target);
    let index = targets.len() - 1;
    if let Some(source) = source {
        timed.push((index, source));
    }
    let mode = match mask.amount {
        TintMaskAmount::ReplaceAlpha => 1.,
        TintMaskAmount::MultiplyAlpha => 2.,
    };
    Ok((index, Some(sampler), [scale[0], scale[1], mode, 0.]))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use wlr_content::{
        DecodedImage, MaterialLevel, MaterialTexture, TexelLayout, TextureAddress, TextureFilter,
        TextureInfo, TextureSampling, TintMask,
    };
    fn tint() -> Tint {
        Tint {
            mask: None,
            alpha: 0.5,
            color: [0.5; 3],
            slot: None,
            enabled: true,
            blend_mode: 0,
        }
    }
    #[test]
    fn mask_reservation_rejects_bad_mips_before_driver_and_disabled_owns_none() {
        let mut tint = tint();
        tint.mask = Some(TintMask {
            amount: TintMaskAmount::MultiplyAlpha,
            source: TintMaskSource::Asset(
                MaterialTexture {
                    texels: TexelLayout::Rgba8,
                    info: TextureInfo {
                        storage: [2, 1],
                        logical: [2, 1],
                        flags: 3,
                        sampling: TextureSampling {
                            address: TextureAddress::ClampToEdge,
                            mag: TextureFilter::Nearest,
                            min: TextureFilter::Nearest,
                            mip: TextureFilter::Nearest,
                        },
                        mip_extents: vec![[2, 1]],
                    },
                    mips: vec![MaterialLevel {
                        width: 2,
                        height: 1,
                        bytes: vec![0; 7],
                    }],
                }
                .into(),
            ),
        });
        assert!(reservation(&tint, false).is_err());
        tint.enabled = false;
        assert_eq!(reservation(&tint, false).unwrap(), 0);
        tint.enabled = true;
        let Some(TintMask {
            source: TintMaskSource::Asset(texture),
            ..
        }) = &mut tint.mask
        else {
            unreachable!()
        };
        Arc::get_mut(texture).unwrap().mips[0].bytes.push(0);
        assert_eq!(reservation(&tint, false).unwrap(), 8);
        {
            let Some(TintMask {
                source: TintMaskSource::Asset(texture),
                ..
            }) = &mut tint.mask
            else {
                unreachable!()
            };
            Arc::get_mut(texture).unwrap().info.mip_extents.push([1, 1]);
        }
        assert!(
            reservation(&tint, false).is_err(),
            "declared second mip cannot be omitted"
        );
        {
            let Some(TintMask {
                source: TintMaskSource::Asset(texture),
                ..
            }) = &mut tint.mask
            else {
                unreachable!()
            };
            let texture = Arc::get_mut(texture).unwrap();
            texture.info.mip_extents.pop();
            texture.info.sampling.mag = TextureFilter::Linear;
        }
        assert!(
            reservation(&tint, false).is_err(),
            "TEX flags must retain the actual sampler policy"
        );
        if let Some(TintMask {
            source: TintMaskSource::Asset(texture),
            ..
        }) = &mut tint.mask
        {
            Arc::get_mut(texture).unwrap().info.sampling.mag = TextureFilter::Nearest;
        }
        assert_eq!(reservation(&tint, false).unwrap(), 8);
        if let Some(TintMask {
            source: TintMaskSource::Asset(texture),
            ..
        }) = &mut tint.mask
        {
            let texture = Arc::get_mut(texture).unwrap();
            texture.texels = TexelLayout::R8;
            texture.mips[0].bytes = vec![0, 192];
        }
        assert_eq!(reservation(&tint, false).unwrap(), 2);
        tint.alpha = f32::NAN;
        assert!(reservation(&tint, false).is_err());
    }
    #[test]
    fn malformed_raw_canvas_is_rejected_without_allocating_a_driver_resource() {
        let mut tint = tint();
        tint.mask = Some(TintMask {
            amount: TintMaskAmount::ReplaceAlpha,
            source: TintMaskSource::Raw(wlr_content::RawImageSource::new(
                wlr_content::RawImage::Static(DecodedImage {
                    width: 2,
                    height: 1,
                    rgba: vec![0; 7],
                }),
                TextureSampling {
                    address: TextureAddress::Repeat,
                    mag: TextureFilter::Linear,
                    min: TextureFilter::Linear,
                    mip: TextureFilter::Linear,
                },
            )),
        });
        assert!(reservation(&tint, false).is_err());
    }
}
