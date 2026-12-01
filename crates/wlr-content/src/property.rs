//! Owned property-module descriptions. Parsing never evaluates JavaScript.

use crate::{ContentError, invalid, unsupported};

/// Loader-assigned slot, independent of image/effect and prepared GPU-pass indices.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Vec3Slot(u32);

/// Original authored array coordinates, including invisible objects/effects.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PropertyIdentity {
    pub object_index: u64,
    pub effect_index: u64,
    pub pass_index: u64,
}

/// The retained CPU scene target, never a renderer pass index.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Vec3Target {
    TintColor { image: usize, effect: usize },
}

/// One source owned by a scene instance until moved into its host runtime.
pub struct PropertyModule {
    pub slot: Vec3Slot,
    pub identity: PropertyIdentity,
    pub target: Vec3Target,
    pub source: String,
    pub initial_vec3: [f32; 3],
}

impl std::fmt::Debug for PropertyModule {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PropertyModule")
            .field("slot", &self.slot)
            .field("identity", &self.identity)
            .field("target", &self.target)
            .field("source_bytes", &self.source.len())
            .field("initial_vec3", &self.initial_vec3)
            .finish()
    }
}

impl PropertyModule {
    /// Describes a tint-color module without interpreting or executing its source.
    /// The initial single-module profile assigns slot zero; callers cannot choose a raw slot.
    /// The loader and renderer separately verify target existence and uniqueness.
    ///
    /// # Errors
    /// Rejects oversized/empty sources, non-finite values and out-of-profile indices.
    pub fn tint_color(
        identity: PropertyIdentity,
        target: Vec3Target,
        source: String,
        initial_vec3: [f32; 3],
    ) -> Result<Self, ContentError> {
        let asset = "SceneScript";
        if source.is_empty() || source.len() > 4 << 20 {
            return Err(invalid(
                asset,
                "property module source must contain 1..4MiB UTF-8 bytes",
            ));
        }
        if !initial_vec3.iter().all(|value| value.is_finite()) {
            return Err(invalid(
                asset,
                "property module initial Vec3 must be finite",
            ));
        }
        if identity.object_index >= 4096 || identity.effect_index >= 32 {
            return Err(invalid(
                asset,
                "property module authored coordinates exceed scene bounds",
            ));
        }
        if identity.pass_index != 0 {
            return Err(unsupported(asset, "property module pass other than zero"));
        }
        let Vec3Target::TintColor { image, effect } = target;
        if image >= 4096 || effect >= 32 {
            return Err(invalid(
                asset,
                "property module target coordinates exceed scene bounds",
            ));
        }
        Ok(Self {
            slot: Vec3Slot(0),
            identity,
            target,
            source,
            initial_vec3,
        })
    }
}

pub(crate) fn validate_targets(scene: &crate::Scene) -> Result<(), ContentError> {
    if scene.property_modules.len() > 1 {
        return Err(unsupported("SceneScript", "more than one property module"));
    }
    let mut slots = std::collections::BTreeMap::new();
    for module in &scene.property_modules {
        let Vec3Target::TintColor { image, effect } = module.target;
        let tint = scene
            .images
            .get(image)
            .and_then(|image| image.effects.get(effect));
        let Some(crate::ImageEffect::Tint(tint)) = tint else {
            return Err(invalid(
                "SceneScript",
                "property module target is absent or not tint",
            ));
        };
        if tint.slot != Some(module.slot)
            || tint.color != module.initial_vec3
            || module.source.is_empty()
            || module.source.len() > 4 << 20
            || !module.initial_vec3.iter().all(|v| v.is_finite())
            || module.identity.object_index >= 4096
            || module.identity.effect_index >= 32
            || module.identity.pass_index != 0
            || slots.insert(module.slot, module.target).is_some()
        {
            return Err(invalid(
                "SceneScript",
                "invalid or duplicated property module slot, source, coordinates or initial Vec3",
            ));
        }
    }
    for (image_index, image) in scene.images.iter().enumerate() {
        for (effect_index, effect) in image.effects.iter().enumerate() {
            if let crate::ImageEffect::Tint(tint) = effect
                && let Some(slot) = tint.slot
                && slots.get(&slot)
                    != Some(&Vec3Target::TintColor {
                        image: image_index,
                        effect: effect_index,
                    })
            {
                return Err(invalid(
                    "SceneScript",
                    "tint references an unknown or differently targeted property slot",
                ));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn module(source: String, value: [f32; 3]) -> Result<PropertyModule, ContentError> {
        PropertyModule::tint_color(
            PropertyIdentity {
                object_index: 3,
                effect_index: 2,
                pass_index: 0,
            },
            Vec3Target::TintColor {
                image: 0,
                effect: 0,
            },
            source,
            value,
        )
    }
    #[test]
    fn arbitrary_source_is_owned_and_debug_redacts_it() {
        let source = "export function update(v) { return [v.x, 0.25, 0.75]; }";
        let module = module(source.into(), [0.1, 0.2, 0.3]).unwrap();
        assert_eq!(module.source, source);
        assert_eq!(module.identity.object_index, 3);
        let debug = format!("{module:?}");
        assert!(debug.contains("source_bytes"));
        assert!(!debug.contains(source));
    }
    #[test]
    fn descriptor_rejects_invalid_source_values_and_coordinates() {
        assert!(module(String::new(), [0.0; 3]).is_err());
        assert!(module("x".repeat((4 << 20) + 1), [0.0; 3]).is_err());
        assert!(module("x".into(), [f32::INFINITY, 0.0, 0.0]).is_err());
        for (object, effect, pass, target) in [
            (
                4096,
                0,
                0,
                Vec3Target::TintColor {
                    image: 0,
                    effect: 0,
                },
            ),
            (
                0,
                32,
                0,
                Vec3Target::TintColor {
                    image: 0,
                    effect: 0,
                },
            ),
            (
                0,
                0,
                1,
                Vec3Target::TintColor {
                    image: 0,
                    effect: 0,
                },
            ),
            (
                0,
                0,
                0,
                Vec3Target::TintColor {
                    image: 4096,
                    effect: 0,
                },
            ),
        ] {
            assert!(
                PropertyModule::tint_color(
                    PropertyIdentity {
                        object_index: object,
                        effect_index: effect,
                        pass_index: pass
                    },
                    target,
                    "x".into(),
                    [0.0; 3]
                )
                .is_err()
            );
        }
    }
}
