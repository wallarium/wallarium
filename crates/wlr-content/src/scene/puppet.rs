//! Image-layer puppets: the model's `puppet` MDL and the object's `animationlayers`.

use std::collections::BTreeMap;
use std::sync::Arc;

use serde_json::Value;

use super::{boolean, number};
use crate::assets::Assets;
use crate::{
    ContentError, ImagePuppet, PuppetLayer, PuppetModel, PuppetParse, invalid, unsupported,
};

/// More layers than this are not authored by the editor; a bound for untrusted input.
const MAX_LAYERS: usize = 64;
/// Playback rates beyond this are treated as invalid content.
const MAX_RATE: f32 = 1000.0;

/// Parsed models of one scene load, shared by objects naming the same file.
#[derive(Clone, Default)]
pub(super) struct Models(BTreeMap<String, Option<Arc<PuppetModel>>>);

/// Inputs naming one image object.
pub(super) struct ImageObject<'a> {
    pub object: &'a Value,
    pub model: &'a Value,
    pub model_name: &'a str,
    pub props: &'a Value,
    pub name: &'a str,
    /// The layer reads the scene prefix under its own quad.
    pub composition: bool,
}

impl Models {
    /// Resolves the image's puppet. `None`: no puppet, or a puppet without a
    /// skeleton (drawn as the plain quad, with a warning). A newly parsed model's
    /// retained bytes are charged once to the scene decoded-bytes `budget`, like
    /// decoded textures; a cached file is not charged again.
    pub(super) fn load(
        &mut self,
        assets: &Assets,
        image: &ImageObject<'_>,
        budget: &mut usize,
    ) -> Result<Option<ImagePuppet>, ContentError> {
        let Some(path) = image.model.get("puppet").filter(|v| !v.is_null()) else {
            return Ok(None);
        };
        let path = path
            .as_str()
            .ok_or_else(|| invalid(image.model_name, "puppet must be a path"))?;
        if path.is_empty() {
            return Ok(None);
        }
        let _trace = crate::load_trace::span(crate::load_trace::Phase::Puppet);
        if image.composition {
            return Err(unsupported(image.name, "puppet on a composition layer"));
        }
        let model = match self.0.get(path) {
            Some(model) => model.clone(),
            None => {
                let limit = assets.limits.scene_decoded_bytes;
                let remaining = limit.saturating_sub(*budget);
                let parsed =
                    crate::puppet::parse_puppet_within(path, &assets.read(path)?, remaining)?;
                let model = match parsed {
                    PuppetParse::Model(model) => {
                        *budget = budget
                            .checked_add(model.retained_bytes())
                            .filter(|charged| *charged <= limit)
                            .ok_or_else(|| invalid(path, "scene puppet budget exceeded"))?;
                        for skipped in model.skipped() {
                            crate::warning::warn(path, skipped.to_string());
                        }
                        Some(Arc::new(model))
                    }
                    PuppetParse::NoSkeleton => {
                        crate::warning::warn(
                            path,
                            "puppet has no skeleton; the layer is drawn as its quad",
                        );
                        None
                    }
                };
                self.0.insert(path.to_owned(), model.clone());
                model
            }
        };
        let Some(model) = model else {
            return Ok(None);
        };
        let layers = layers(&model, image)?;
        Ok(Some(ImagePuppet::new(model, layers)))
    }
}

fn layers(model: &PuppetModel, image: &ImageObject<'_>) -> Result<Vec<PuppetLayer>, ContentError> {
    let name = image.name;
    let Some(authored) = image.object.get("animationlayers").filter(|v| !v.is_null()) else {
        return Ok(Vec::new());
    };
    let authored = authored
        .as_array()
        .ok_or_else(|| invalid(name, "animationlayers must be an array"))?;
    if authored.len() > MAX_LAYERS {
        return Err(invalid(name, "too many animation layers"));
    }
    let mut layers = Vec::with_capacity(authored.len());
    for layer in authored {
        if !boolean(layer.get("visible"), true, image.props, name)? {
            continue;
        }
        let id = layer
            .get("animation")
            .and_then(Value::as_i64)
            .and_then(|id| i32::try_from(id).ok())
            .ok_or_else(|| invalid(name, "animation layer needs an integer animation id"))?;
        let Some(animation) = model.animation_index(id) else {
            crate::warning::warn(
                name,
                format!("animation layer names missing puppet animation {id}; it is skipped"),
            );
            continue;
        };
        let rate = number(layer.get("rate"), 1.0, image.props, name)?;
        if rate.abs() > MAX_RATE {
            return Err(invalid(name, "animation layer rate outside limits"));
        }
        let blend = number(layer.get("blend"), 1.0, image.props, name)?;
        let additive = boolean(layer.get("additive"), false, image.props, name)?;
        layers.push(PuppetLayer {
            animation,
            rate,
            blend,
            additive,
        });
    }
    Ok(layers)
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    use serde_json::json;

    use super::*;
    use crate::puppet::writer::Mdl;

    static NEXT: AtomicU64 = AtomicU64::new(0);

    /// A project directory holding one synthetic MDL, removed on drop.
    struct Fixture(PathBuf);
    impl Fixture {
        fn new(mdl: &Mdl) -> Self {
            let root = std::env::temp_dir().join(format!(
                "wlr-puppet-budget-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::create_dir_all(root.join("models")).unwrap();
            std::fs::write(root.join("models/a.mdl"), mdl.bytes()).unwrap();
            Self(root)
        }
        fn assets(&self, scene_decoded_bytes: usize) -> Assets {
            let limits = crate::Limits {
                scene_decoded_bytes,
                ..crate::Limits::default()
            };
            Assets::open(&self.0, None, limits).unwrap()
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn load(
        models: &mut Models,
        assets: &Assets,
        budget: &mut usize,
    ) -> Result<Option<ImagePuppet>, ContentError> {
        let object = json!({});
        let model = json!({"puppet": "models/a.mdl"});
        let props = json!({});
        models.load(
            assets,
            &ImageObject {
                object: &object,
                model: &model,
                model_name: "models/a.json",
                props: &props,
                name: "layer",
                composition: false,
            },
            budget,
        )
    }

    #[test]
    fn parsed_model_is_charged_once_to_the_scene_budget() {
        let mdl = Mdl::two_bones().with_clip("loop").with_extra_tracks(1000);
        let fixture = Fixture::new(&mdl);
        let assets = fixture.assets(crate::Limits::default().scene_decoded_bytes);
        let mut models = Models::default();
        let mut budget = 100;
        let puppet = load(&mut models, &assets, &mut budget).unwrap().unwrap();
        let need = puppet.model().retained_bytes();
        assert_eq!(budget, 100 + need);
        let PuppetParse::Model(plain) =
            crate::parse_puppet("plain.mdl", &Mdl::two_bones().with_clip("loop").bytes()).unwrap()
        else {
            panic!("synthetic puppet has bones");
        };
        assert_eq!(
            need,
            plain.retained_bytes(),
            "extra tracks are not retained"
        );
        load(&mut models, &assets, &mut budget).unwrap().unwrap();
        assert_eq!(budget, 100 + need, "a cached model is not charged again");
    }

    #[test]
    fn model_over_the_remaining_scene_budget_is_refused() {
        let mdl = Mdl::two_bones().with_clip("loop");
        let fixture = Fixture::new(&mdl);
        let need = {
            let mut budget = 0;
            let assets = fixture.assets(crate::Limits::default().scene_decoded_bytes);
            load(&mut Models::default(), &assets, &mut budget).unwrap();
            budget
        };
        // Textures already took all but one byte short of the puppet.
        let assets = fixture.assets(1000 + need - 1);
        let mut budget = 1000;
        assert!(matches!(
            load(&mut Models::default(), &assets, &mut budget),
            Err(ContentError::Invalid { asset, reason })
                if asset == "models/a.mdl" && reason == "scene puppet budget exceeded"
        ));
        assert_eq!(budget, 1000, "a refused model is not charged");
        let assets = fixture.assets(1000 + need);
        load(&mut Models::default(), &assets, &mut budget).unwrap();
        assert_eq!(budget, 1000 + need);
    }
}
