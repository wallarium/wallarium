//! Decides whether a native renderer path may stand in for the shader a project resolves.
//!
//! Each native path has a reference shader that states what it computes. The
//! resolved stages are compared with it by computation
//! ([`equivalence`](super::equivalence)), so an engine update that only
//! reorganizes a shader keeps the path and one that changes the picture does not.

use std::collections::BTreeMap;

use serde_json::Value;

use super::model::{Comparison, SourceProgram};
use crate::{
    ContentError, SceneLoadOptions,
    assets::{AssetBytes, Assets},
    invalid,
    scene::check_preparation,
};

/// A shader with a native renderer path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum NativeShader {
    Image,
    Particle,
    /// A solid layer; one with zero alpha needs no draw at all.
    Solid,
}

/// What [`NativeShader::check`] needs before its answer.
pub(crate) enum NativeRequest {
    /// The sources alone decide.
    Settled(NativeMatch),
    /// The worker must compare the computations.
    Compare(Box<Comparison>),
}

impl NativeRequest {
    /// Runs the comparison, if one is needed, with the options it was built with.
    pub(crate) fn settle(
        self,
        options: Option<&SceneLoadOptions<'_>>,
    ) -> Result<NativeMatch, ContentError> {
        let Comparison {
            supplied,
            reference,
        } = match self {
            Self::Settled(answer) => return Ok(answer),
            Self::Compare(comparison) => *comparison,
        };
        let options = options.expect("a comparison is built only with load options");
        Ok(
            match super::worker::compare_owned(supplied, reference, options)? {
                Ok(()) => NativeMatch::Same,
                Err(difference) => NativeMatch::Different(difference.to_string()),
            },
        )
    }
}

/// Answer of [`NativeShader::check`].
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum NativeMatch {
    Same,
    /// The resolved shader computes something else, or equality is unproven.
    Different(String),
    /// The source differs from the reference and no isolated compiler is
    /// available to compare the computations.
    Unverified,
}

impl NativeShader {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Image => "genericimage2",
            Self::Particle => "genericparticle",
            Self::Solid => "flat",
        }
    }

    fn reference(self) -> [&'static str; 2] {
        match self {
            Self::Image => [
                include_str!("reference/genericimage2.vert"),
                include_str!("reference/genericimage2.frag"),
            ],
            Self::Particle => [
                include_str!("reference/genericparticle.vert"),
                include_str!("reference/genericparticle.frag"),
            ],
            Self::Solid => [
                include_str!("reference/flat.vert"),
                include_str!("reference/flat.frag"),
            ],
        }
    }

    /// Compares the shader the project resolves under `name`, specialized by `combos` (uppercase names)
    /// and the bound texture slots, with the reference specialized the same way.
    pub(crate) fn check(
        self,
        assets: &Assets,
        name: &str,
        combos: &BTreeMap<String, &Value>,
        textures: &BTreeMap<u32, String>,
        options: Option<&SceneLoadOptions<'_>>,
    ) -> Result<NativeMatch, ContentError> {
        self.request(assets, name, combos, textures, options)?
            .settle(options)
    }

    /// Answers [`check`](Self::check) from the sources alone, or builds the exact
    /// comparison it sends to the shader worker. The scene prefetch plans the
    /// same request ahead of the loader.
    pub(crate) fn request(
        self,
        assets: &Assets,
        name: &str,
        combos: &BTreeMap<String, &Value>,
        textures: &BTreeMap<u32, String>,
        options: Option<&SceneLoadOptions<'_>>,
    ) -> Result<NativeRequest, ContentError> {
        let [vertex, fragment] = ["vert", "frag"].map(|stage| format!("shaders/{name}.{stage}"));
        let read = |path: &str| {
            check_preparation(options, path)?;
            let (bytes, _) = assets.read_with_origin_bounded(path, super::input::STAGE_BYTES)?;
            check_preparation(options, path)?;
            Ok::<_, ContentError>(bytes)
        };
        let reference = self.reference();
        let same = |bytes: AssetBytes, reference: &str| {
            // Line endings are not part of a source.
            std::str::from_utf8(&bytes).is_ok_and(|source| source.lines().eq(reference.lines()))
        };
        if same(read(&vertex)?, reference[0]) && same(read(&fragment)?, reference[1]) {
            return Ok(NativeRequest::Settled(NativeMatch::Same));
        }
        let Some(options) = options else {
            return Ok(NativeRequest::Settled(NativeMatch::Unverified));
        };
        let mut values = BTreeMap::new();
        for (combo, value) in combos {
            let Some(value) = value.as_i64().and_then(|value| i32::try_from(value).ok()) else {
                return Ok(NativeRequest::Settled(NativeMatch::Different(format!(
                    "combo {combo} is not an integer"
                ))));
            };
            values.insert(combo.clone(), value);
        }
        let (sources, closure) = super::input::load_stages(assets, [&vertex, &fragment], options)
            .map_err(|error| invalid(name, error.to_string()))?;
        // The computation reads a slot, not the texture in it: the request names
        // each bound slot by its number, so that the same shader, combos and
        // bound slots make the same request in every scene and the answer is
        // shared (decision `perf/scene-disk-cache`).
        let bound: BTreeMap<u32, String> = textures
            .keys()
            .map(|slot| (*slot, format!("slot{slot}")))
            .collect();
        // The reference declares only the slots its path reads.
        let referenced = bound
            .iter()
            .filter(|(slot, _)| reference[1].contains(&format!("g_Texture{slot};")))
            .map(|(slot, name)| (*slot, name.clone()))
            .collect();
        let program = |[vertex, fragment]: [String; 2], textures, closure| SourceProgram {
            label: format!("shaders/{name}"),
            vertex,
            fragment,
            material_constants: BTreeMap::new(),
            override_constants: BTreeMap::new(),
            material_combos: values.clone(),
            override_combos: BTreeMap::new(),
            material_textures: textures,
            override_textures: BTreeMap::new(),
            closure,
            scripted_constants: std::collections::BTreeSet::new(),
        };
        Ok(NativeRequest::Compare(Box::new(Comparison {
            supplied: program(sources, bound, closure),
            reference: program(reference.map(str::to_owned), referenced, Vec::new()),
        })))
    }
}

#[cfg(test)]
#[path = "native_tests.rs"]
mod tests;
