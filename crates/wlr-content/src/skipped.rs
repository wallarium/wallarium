//! Features a loaded scene contains but the engine does not play; each one
//! makes the scene's support verdict `partial` (decision `scene/puppet-simulation-partial`).

use std::fmt;
use std::sync::Arc;

use crate::{PuppetModel, Scene};

/// One authored feature that the scene keeps but the engine does not play.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SkippedFeature {
    /// Bones whose simulation settings move them (`s` set and `r` or `t` on);
    /// they follow their animation only.
    PuppetBoneSimulation {
        /// Relative path of the MDL file.
        puppet: String,
        /// Bone indices in file order, never empty.
        bones: Vec<u16>,
    },
    /// Bones marked for inverse kinematics (`ik: true`); they follow their
    /// animation only.
    PuppetInverseKinematics {
        /// Relative path of the MDL file.
        puppet: String,
        /// Bone indices in file order, never empty.
        bones: Vec<u16>,
    },
    /// Attachment points of the `MDAT` sections.
    PuppetAttachments {
        /// Relative path of the MDL file.
        puppet: String,
        /// Number of attachments, at least one.
        count: usize,
    },
}

impl fmt::Display for SkippedFeature {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Asset names are untrusted: never print control characters.
        match self {
            Self::PuppetBoneSimulation { puppet, bones } => write!(
                formatter,
                "puppet bone simulation is not played ({}, {})",
                puppet.escape_debug(),
                BoneList(bones)
            ),
            Self::PuppetInverseKinematics { puppet, bones } => write!(
                formatter,
                "puppet inverse kinematics is not played ({}, {})",
                puppet.escape_debug(),
                BoneList(bones)
            ),
            Self::PuppetAttachments { puppet, count } => write!(
                formatter,
                "puppet attachments are not applied ({}, {count} attachment{})",
                puppet.escape_debug(),
                if *count == 1 { "" } else { "s" }
            ),
        }
    }
}

/// `bone 8` or `bones 3, 8`.
struct BoneList<'a>(&'a [u16]);

impl fmt::Display for BoneList<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(if self.0.len() == 1 { "bone" } else { "bones" })?;
        for (position, bone) in self.0.iter().enumerate() {
            let separator = if position == 0 { " " } else { ", " };
            write!(formatter, "{separator}{bone}")?;
        }
        Ok(())
    }
}

impl Scene {
    /// Skipped features of every puppet layer, in `images` order. The loader
    /// shares one parsed model per file, so a model on several layers is
    /// reported once, at its first layer.
    pub fn skipped_features(&self) -> Vec<SkippedFeature> {
        let mut models: Vec<&Arc<PuppetModel>> = Vec::new();
        let mut skipped = Vec::new();
        for puppet in self.images.iter().filter_map(|image| image.puppet.as_ref()) {
            let model = puppet.model();
            if models.iter().any(|seen| Arc::ptr_eq(seen, model)) {
                continue;
            }
            models.push(model);
            skipped.extend_from_slice(model.skipped());
        }
        skipped
    }
}

#[cfg(test)]
mod tests {
    use super::SkippedFeature;

    #[test]
    fn reasons_name_the_puppet_and_bones_without_control_characters() {
        let simulation = SkippedFeature::PuppetBoneSimulation {
            puppet: "models/RIG BODY_puppet.mdl".into(),
            bones: vec![8],
        };
        assert_eq!(
            simulation.to_string(),
            "puppet bone simulation is not played (models/RIG BODY_puppet.mdl, bone 8)"
        );
        let kinematics = SkippedFeature::PuppetInverseKinematics {
            puppet: "a\n.mdl".into(),
            bones: vec![3, 8],
        };
        assert_eq!(
            kinematics.to_string(),
            "puppet inverse kinematics is not played (a\\n.mdl, bones 3, 8)"
        );
        let attachments = SkippedFeature::PuppetAttachments {
            puppet: "a.mdl".into(),
            count: 2,
        };
        assert_eq!(
            attachments.to_string(),
            "puppet attachments are not applied (a.mdl, 2 attachments)"
        );
    }
}
