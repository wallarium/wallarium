//! Active texture slots resolve through retained preset authority, never Assets fallback.

use crate::shader::{
    input::{TextureBinding, TextureBindings, texture_bindings},
    model::SourceStamp,
};
use crate::{
    ContentError, PassTexture, RawImageSource, ResolvedProject, SceneLoadOptions, TextureAddress,
    TextureFilter, TextureSampling,
    assets::{AssetBytes, Assets},
    invalid,
    raw_image::{Crop, decode_cropped},
    unsupported,
};
use serde_json::Value;
use std::{collections::BTreeMap, fs::File};

/// One immutable property snapshot owns all import origins. Cache entries share
/// decoded frames deliberately; each binding retains its own sampling policy.
pub(super) struct TextureImports<'resolved> {
    resolved: Option<&'resolved ResolvedProject>,
    cache: BTreeMap<String, Import>,
    materials: crate::shader::pass::MaterialRegistry,
    /// Property and extent of every part decoded since [`TextureImports::begin_image`].
    new_imports: Option<Vec<(String, [u32; 2])>>,
}

/// One picture file and the parts of it that layers of different shapes show.
struct Import {
    stamp: FileStamp,
    /// Extent of the whole picture.
    whole: [u32; 2],
    /// Parts with distinct extents.
    parts: Vec<RawImageSource>,
}
impl Import {
    fn part(&self, extent: [u32; 2]) -> Option<&RawImageSource> {
        self.parts.iter().find(|part| part.extent() == extent)
    }
}

/// Change stamp of an opened import; see `fs_beneath::ChangeStamp` for its strength.
#[derive(PartialEq, Eq)]
struct FileStamp(crate::fs_beneath::ChangeStamp);
impl FileStamp {
    fn read(file: &File, asset: &str) -> Result<Self, ContentError> {
        let meta = file.metadata().map_err(|source| ContentError::Io {
            asset: asset.into(),
            source,
        })?;
        if !meta.is_file() {
            return Err(invalid(asset, "import is not a regular file"));
        }
        Ok(Self(crate::fs_beneath::ChangeStamp::of(&meta)))
    }
    fn len(&self) -> u64 {
        self.0.len()
    }
    fn verify(&self, file: &File, asset: &str) -> Result<(), ContentError> {
        if *self != Self::read(file, asset)? {
            return Err(changed(asset));
        }
        Ok(())
    }
}

fn changed(asset: &str) -> ContentError {
    invalid(asset, "preset import changed during preparation")
}

/// Metadata-only host authority, independent of worker texture name strings.
/// Material and instance maps use the same sparse override precedence as input.
pub(super) struct BindingPlan {
    bindings: BTreeMap<u32, TextureBinding>,
    asset: String,
    /// Size of the layer whose own picture is in slot zero. A picture a person
    /// picks for that slot is cropped to these proportions. An effect has none:
    /// its slot zero is the layer drawn so far.
    layer: Option<[f32; 2]>,
}
impl BindingPlan {
    pub(super) fn base(material: String, bindings: TextureBindings) -> Self {
        Self {
            bindings: bindings.textures,
            asset: material,
            layer: None,
        }
    }
    pub(super) fn cropped_to(self, layer: [f32; 2]) -> Self {
        Self {
            layer: Some(layer),
            ..self
        }
    }
    pub(super) fn effect_pass(
        assets: &Assets,
        instance: &Value,
        props: &Value,
        options: &SceneLoadOptions<'_>,
        index: usize,
    ) -> Result<Self, ContentError> {
        let name = instance
            .get("file")
            .and_then(Value::as_str)
            .ok_or_else(|| invalid("effect", "missing effect file"))?;
        let definition = read_json(assets, name, Some(options))?;
        let draws = definition
            .get("passes")
            .and_then(Value::as_array)
            .filter(|draws| !draws.is_empty() && draws.len() <= 32)
            .ok_or_else(|| invalid(name, "expected1..32 effect draws"))?;
        let draw = draws
            .iter()
            .filter(|pass| pass.get("command").is_none())
            .nth(index)
            .ok_or_else(|| invalid(name, "effect draw index outside definition"))?;
        let material_name = draw
            .get("material")
            .and_then(Value::as_str)
            .ok_or_else(|| invalid(name, "missing effect material"))?;
        let material = read_json(assets, material_name, Some(options))?;
        let mut bindings = bindings(one_pass(&material, material_name)?, props, material_name)?;
        let overrides = instance
            .get("passes")
            .and_then(Value::as_array)
            .filter(|passes| passes.len() <= draws.len())
            .ok_or_else(|| invalid(name, "invalid effect instance draws"))?;
        if let Some(pass) = overrides.get(index) {
            bindings.apply_overrides(self::bindings(pass, props, name)?);
        }
        Ok(Self {
            bindings: bindings.textures,
            asset: format!("{name} pass{index}"),
            layer: None,
        })
    }
    /// Native Tint shares exactly the same retained import authority and sparse
    /// material/instance precedence; it does not need a shader compiler child.
    pub(super) fn native_effect(
        assets: &Assets,
        instance: &Value,
        props: &Value,
        options: Option<&SceneLoadOptions<'_>>,
    ) -> Result<(Self, Value, String), ContentError> {
        let name = instance
            .get("file")
            .and_then(Value::as_str)
            .ok_or_else(|| invalid("effect", "missing effect file"))?;
        let definition = read_json(assets, name, options)?;
        let graph = one_pass(&definition, name)?;
        if graph.get("target").is_some() || graph.get("bind").is_some() {
            return Err(unsupported(name, "modified tint effect graph"));
        }
        let material_name = graph
            .get("material")
            .and_then(Value::as_str)
            .ok_or_else(|| invalid(name, "missing effect material"))?;
        let material = read_json(assets, material_name, options)?;
        let mut map = bindings(one_pass(&material, material_name)?, props, material_name)?;
        map.apply_overrides(bindings(one_pass(instance, name)?, props, name)?);
        let plan = Self {
            bindings: map.textures,
            asset: name.into(),
            layer: None,
        };
        Ok((plan, material, material_name.into()))
    }
    pub(super) fn has_binding(&self, slot: u32) -> bool {
        self.bindings.contains_key(&slot)
    }
    pub(super) fn tint_slots(&self) -> Result<(), ContentError> {
        if self.bindings.keys().any(|slot| *slot != 1) {
            return Err(unsupported(
                &self.asset,
                "native Tint permits only auxiliary texture slot one",
            ));
        }
        Ok(())
    }
    pub(super) fn resolve_tint_mask(
        &self,
        imports: &mut TextureImports<'_>,
        assets: &Assets,
        default: Option<&str>,
        budget: &mut usize,
        options: Option<&SceneLoadOptions<'_>>,
    ) -> Result<crate::TintMaskSource, ContentError> {
        let binding = self.bindings.get(&1);
        let name = binding
            .map(TextureBinding::name)
            .or(default)
            .ok_or_else(|| {
                unsupported(
                    &self.asset,
                    "active Tint mask slot one has no binding or default",
                )
            })?;
        if name.starts_with("_rt_") || name.starts_with("_alias_") {
            return Err(unsupported(
                &self.asset,
                "native Tint mask framebuffer alias",
            ));
        }
        crate::shader::input::validate_path(name)
            .map_err(|error| invalid(&self.asset, error.to_string()))?;
        super::check_preparation(options, name)?;
        let source = match binding {
            Some(TextureBinding::Import { property, relative }) => crate::TintMaskSource::Raw(
                imports.load(property, relative, None, assets, budget, options)?,
            ),
            Some(TextureBinding::Asset(_)) | None => crate::TintMaskSource::Asset(
                crate::shader::pass::load_texture(assets, name, budget, &|| {
                    super::check_preparation(options, name)
                })?
                .into(),
            ),
        };
        super::check_preparation(options, name)?;
        Ok(source)
    }
    pub(super) fn binding(&self, slot: u32) -> Result<&TextureBinding, ContentError> {
        self.bindings.get(&slot).ok_or_else(|| {
            invalid(
                &self.asset,
                format!("active texture slot {slot} has no host binding"),
            )
        })
    }
    pub(super) fn resolve(
        &self,
        imports: &mut TextureImports<'_>,
        assets: &Assets,
        slot: u32,
        name: &str,
        budget: &mut usize,
        options: &SceneLoadOptions<'_>,
    ) -> Result<PassTexture, ContentError> {
        let Some(binding) = self.bindings.get(&slot) else {
            // An active shader metadata default has no material/property entry.
            // Preserve its ordinary TEX namespace; it grants no import authority.
            crate::shader::input::validate_path(name)
                .map_err(|error| invalid(&self.asset, error.to_string()))?;
            return imports.materials.load(assets, name, slot, budget, options);
        };
        if binding.name() != name {
            return Err(invalid(
                &self.asset,
                "worker texture name differs from host slot plan",
            ));
        }
        match binding {
            TextureBinding::Asset(name) => {
                imports.materials.load(assets, name, slot, budget, options)
            }
            TextureBinding::Import { property, relative } => {
                let shape = self.layer.filter(|_| slot == 0);
                imports
                    .load(property, relative, shape, assets, budget, Some(options))
                    .map(PassTexture::Raw)
            }
        }
    }
}

fn bindings(pass: &Value, props: &Value, asset: &str) -> Result<TextureBindings, ContentError> {
    texture_bindings(pass, props).map_err(|error| binding_error(asset, error))
}
pub(super) fn binding_error(asset: &str, error: crate::shader::model::SpikeError) -> ContentError {
    if error.feature.starts_with("scene_texture") {
        unsupported(asset, error.to_string())
    } else {
        invalid(asset, error.to_string())
    }
}
fn one_pass<'data>(data: &'data Value, asset: &str) -> Result<&'data Value, ContentError> {
    let passes = data
        .get("passes")
        .and_then(Value::as_array)
        .ok_or_else(|| invalid(asset, "passes must be an array"))?;
    if passes.len() != 1 {
        return Err(unsupported(asset, "texture binding plan requires one pass"));
    }
    Ok(&passes[0])
}
fn read_json(
    assets: &Assets,
    name: &str,
    options: Option<&SceneLoadOptions<'_>>,
) -> Result<Value, ContentError> {
    read_json_source(assets, name, options).map(|(value, _, _)| value)
}

pub(super) fn read_stamped_json(
    assets: &Assets,
    name: &str,
    options: Option<&SceneLoadOptions<'_>>,
) -> Result<(Value, SourceStamp), ContentError> {
    let (value, bytes, origin) = read_json_source(assets, name, options)?;
    let stamp = SourceStamp {
        path: name.into(),
        origin: origin.into(),
        sha256: crate::shader::input::digest(&bytes),
        bytes: bytes.len(),
    };
    Ok((value, stamp))
}

fn read_json_source(
    assets: &Assets,
    name: &str,
    options: Option<&SceneLoadOptions<'_>>,
) -> Result<(Value, AssetBytes, &'static str), ContentError> {
    super::check_preparation(options, name)?;
    let (bytes, origin) = assets.read_with_origin_bounded(name, assets.limits.json_bytes)?;
    super::check_preparation(options, name)?;
    let value = crate::assets::parse_json(&bytes, name)?;
    super::check_preparation(options, name)?;
    Ok((value, bytes, origin))
}

impl<'resolved> TextureImports<'resolved> {
    pub(super) fn new(resolved: Option<&'resolved ResolvedProject>) -> Self {
        Self {
            resolved,
            cache: BTreeMap::new(),
            materials: crate::shader::pass::MaterialRegistry::default(),
            new_imports: None,
        }
    }

    pub(super) fn materials(&mut self) -> &mut crate::shader::pass::MaterialRegistry {
        &mut self.materials
    }

    pub(super) fn begin_image(&mut self) -> crate::shader::pass::MaterialRegistry {
        self.new_imports = Some(Vec::new());
        // Staging copies the registry entries while sharing their decoded pixels.
        let staged_materials = self.materials.clone();
        std::mem::replace(&mut self.materials, staged_materials)
    }

    pub(super) fn finish_image(
        &mut self,
        committed_materials: crate::shader::pass::MaterialRegistry,
        commit: bool,
    ) {
        let new_imports = self.new_imports.take().unwrap_or_default();
        if !commit {
            self.materials = committed_materials;
            for (property, extent) in new_imports {
                if let Some(import) = self.cache.get_mut(&property) {
                    import.parts.retain(|part| part.extent() != extent);
                    if import.parts.is_empty() {
                        self.cache.remove(&property);
                    }
                }
            }
        }
    }
    /// The picture of `property`, cropped to the proportions of `shape`.
    pub(super) fn load(
        &mut self,
        property: &str,
        relative: &str,
        shape: Option<[f32; 2]>,
        assets: &Assets,
        budget: &mut usize,
        options: Option<&SceneLoadOptions<'_>>,
    ) -> Result<RawImageSource, ContentError> {
        super::check_preparation(options, relative)?;
        let resolved = self.resolved.ok_or_else(|| {
            unsupported(
                relative,
                "scene texture import requires retained ResolvedProject",
            )
        })?;
        let origin = resolved.value_import_origin(property).ok_or_else(|| {
            unsupported(
                relative,
                "scene texture value has no winning preset import origin",
            )
        })?;
        let definition = resolved
            .properties()
            .definitions()
            .get(property)
            .ok_or_else(|| invalid(relative, "host property plan is not declared"))?;
        if definition.authored().get("type").and_then(Value::as_str) != Some("scenetexture")
            || definition.value().and_then(Value::as_str) != Some(relative)
        {
            return Err(invalid(
                relative,
                "host texture binding differs from effective property snapshot",
            ));
        }
        let known = self.cache.get(property);
        if let Some(part) =
            known.and_then(|import| import.part(Crop::kept(import.whole, shape).extent))
        {
            // Decode-once snapshot: immutable owned frames remain valid even if
            // the source changes later. No cached descriptor or new I/O is needed.
            return Ok(part.clone());
        }
        let file = resolved.open_import(origin, relative)?;
        super::check_preparation(options, relative)?;
        let stamp = FileStamp::read(&file, relative)?;
        // All layers of a scene show one state of the file.
        if known.is_some_and(|import| import.stamp != stamp) {
            return Err(changed(relative));
        }
        let len = usize::try_from(stamp.len())
            .map_err(|_| invalid(relative, "encoded import length overflow"))?;
        if len > assets.limits.asset_bytes {
            return Err(invalid(relative, "encoded import exceeds asset byte limit"));
        }
        let mut bytes = Vec::new();
        bytes
            .try_reserve_exact(len)
            .map_err(|_| invalid(relative, "encoded import allocation failed"))?;
        bytes.resize(len, 0);
        let mut position = 0;
        while position < len {
            super::check_preparation(options, relative)?;
            let end = (position + 65536).min(len);
            let read =
                crate::fs_beneath::read_at(&file, &mut bytes[position..end], position as u64)
                    .map_err(|source| ContentError::Io {
                        asset: relative.into(),
                        source,
                    })?;
            if read == 0 {
                return Err(invalid(relative, "short encoded import read"));
            }
            position += read;
            super::check_preparation(options, relative)?;
        }
        stamp.verify(&file, relative)?;
        let mut limits = assets.limits;
        limits.decoded_bytes = limits
            .decoded_bytes
            .min(limits.scene_decoded_bytes.saturating_sub(*budget));
        let (image, whole) = decode_cropped(&bytes, relative, limits, shape, &mut || {
            super::check_preparation(options, relative)
        })?;
        stamp.verify(&file, relative)?;
        super::check_preparation(options, relative)?;
        let total = budget
            .checked_add(image.retained_bytes())
            .ok_or_else(|| invalid(relative, "scene raw frame byte budget overflow"))?;
        if total > limits.scene_decoded_bytes {
            return Err(invalid(relative, "scene raw frame byte budget exceeded"));
        }
        // ROOT's explicit no-existing-policy port profile: NoFlags-equivalent
        // LinearRepeat, one retained mip. No original TEX is read for flags.
        let image = RawImageSource::new(
            image,
            TextureSampling {
                address: TextureAddress::Repeat,
                mag: TextureFilter::Linear,
                min: TextureFilter::Linear,
                mip: TextureFilter::Linear,
            },
        );
        let import = self.cache.entry(property.into()).or_insert(Import {
            stamp,
            whole,
            parts: Vec::new(),
        });
        import.parts.push(image.clone());
        if let Some(new_imports) = &mut self.new_imports {
            new_imports.push((property.into(), image.extent()));
        }
        *budget = total;
        Ok(image)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::ImageEncoder;
    use std::{
        path::PathBuf,
        sync::atomic::{AtomicU64, Ordering},
        time::{Duration, Instant},
    };
    static NEXT: AtomicU64 = AtomicU64::new(0);
    struct Fixture {
        root: PathBuf,
        resolved: ResolvedProject,
    }
    impl Fixture {
        fn new() -> Self {
            let root = std::env::temp_dir().join(format!(
                "wlr-active-import-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            let base = root.join("base");
            let preset = root.join("preset");
            std::fs::create_dir_all(&base).unwrap();
            std::fs::create_dir_all(preset.join("files")).unwrap();
            std::fs::write(base.join("project.json"),br#"{"type":"scene","file":"scene.json","general":{"properties":{"picture":{"type":"scenetexture","value":""}}}}"#).unwrap();
            std::fs::write(
                preset.join("project.json"),
                br#"{"dependency":"base","preset":{"picture":"files/image.png"}}"#,
            )
            .unwrap();
            let mut bytes = Vec::new();
            image::codecs::png::PngEncoder::new(&mut bytes)
                .write_image(
                    &[31, 47, 59, 255].repeat(6),
                    3,
                    2,
                    image::ExtendedColorType::Rgba8,
                )
                .unwrap();
            std::fs::write(preset.join("files/image.png"), bytes).unwrap();
            let resolved =
                crate::resolve_project(&preset, &BTreeMap::from([("base".into(), base)])).unwrap();
            Self { root, resolved }
        }
        fn gif() -> Self {
            let mut fixture = Self::new();
            let preset = fixture.root.join("preset");
            std::fs::write(
                preset.join("project.json"),
                br#"{"dependency":"base","preset":{"picture":"files/image.gif"}}"#,
            )
            .unwrap();
            let mut bytes = Vec::new();
            {
                let mut encoder = image::codecs::gif::GifEncoder::new(&mut bytes);
                encoder
                    .set_repeat(image::codecs::gif::Repeat::Infinite)
                    .unwrap();
                for color in [[31, 47, 59, 255], [101, 113, 127, 255]] {
                    encoder
                        .encode_frame(image::Frame::from_parts(
                            image::RgbaImage::from_pixel(3, 2, image::Rgba(color)),
                            0,
                            0,
                            image::Delay::from_numer_denom_ms(20, 1),
                        ))
                        .unwrap();
                }
            }
            std::fs::write(preset.join("files/image.gif"), bytes).unwrap();
            fixture.resolved = crate::resolve_project(
                &preset,
                &BTreeMap::from([("base".into(), fixture.root.join("base"))]),
            )
            .unwrap();
            fixture
        }

        fn assets(&self, remaining: usize) -> Assets {
            let limits = crate::Limits {
                scene_decoded_bytes: remaining,
                ..crate::Limits::default()
            };
            Assets::open(self.resolved.base_root(), None, limits).unwrap()
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    #[test]
    fn all_retained_bytes_charge_once_and_cache_shares_owned_pixels() {
        let f = Fixture::gif();
        let assets = f.assets(1024);
        let mut imports = TextureImports::new(Some(&f.resolved));
        let mut budget = 0;
        let first = imports
            .load(
                "picture",
                "files/image.gif",
                None,
                &assets,
                &mut budget,
                None,
            )
            .unwrap();
        assert_eq!(first.frame_count(), 2);
        let charged = first.retained_bytes();
        assert_eq!(budget, charged, "every compressed frame and one expanded");
        assert_eq!(
            first.frame_at(Duration::ZERO).rgba,
            [31, 47, 59, 255].repeat(6)
        );
        assert_eq!(
            first.frame_at(Duration::from_millis(20)).rgba,
            [101, 113, 127, 255].repeat(6)
        );
        // Cached decoded snapshot neither reopens the source nor duplicates pixels.
        std::fs::remove_file(f.root.join("preset/files/image.gif")).unwrap();
        let second = imports
            .load(
                "picture",
                "files/image.gif",
                None,
                &assets,
                &mut budget,
                None,
            )
            .unwrap();
        assert_eq!(budget, charged);
        assert_eq!(second.frame_count(), 2);
        assert!(std::ptr::eq(first.image(), second.image()));
        let f = Fixture::gif();
        // The compositor needs three 3x2 RGBA canvases beside the frames.
        let assets = f.assets(charged + 72 - 1);
        let mut imports = TextureImports::new(Some(&f.resolved));
        let mut budget = 0;
        assert!(
            matches!(imports.load("picture", "files/image.gif", None, &assets, &mut budget, None),Err(ContentError::Invalid {asset,reason}) if asset=="files/image.gif" && reason.contains("decoded byte limit"))
        );
        assert_eq!(budget, 0);
        assert!(imports.cache.is_empty());
    }

    #[test]
    fn cancellation_deadline_and_mutation_leave_no_retained_resource_or_charge() {
        let f = Fixture::new();
        let assets = f.assets(1024);
        let mut imports = TextureImports::new(Some(&f.resolved));
        let mut budget = 0;
        let calls = std::sync::atomic::AtomicU32::new(0);
        let cancel = || calls.fetch_add(1, Ordering::Relaxed) + 1 == 4;
        let options = SceneLoadOptions {
            shader_host: &crate::shader::worker::NoCompileHost,
            deadline: Instant::now() + Duration::from_secs(1),
            cancel: &cancel,
        };
        assert!(
            matches!(imports.load("picture","files/image.png",None,&assets,&mut budget,Some(&options)),Err(ContentError::Invalid{reason,..}) if reason.contains("cancelled"))
        );
        assert_eq!(budget, 0);
        assert!(imports.cache.is_empty());
        let options = SceneLoadOptions {
            shader_host: &crate::shader::worker::NoCompileHost,
            deadline: Instant::now() - Duration::from_secs(1),
            cancel: &(|| false),
        };
        assert!(
            matches!(imports.load("picture","files/image.png",None,&assets,&mut budget,Some(&options)),Err(ContentError::Invalid{reason,..}) if reason.contains("deadline"))
        );
        let path = f.root.join("preset/files/image.png");
        let file = File::open(&path).unwrap();
        let stamp = FileStamp::read(&file, "test").unwrap();
        std::fs::OpenOptions::new()
            .write(true)
            .open(path)
            .unwrap()
            .set_len(stamp.len() + 1)
            .unwrap();
        assert!(
            matches!(stamp.verify(&file,"test"),Err(ContentError::Invalid{reason,..}) if reason.contains("changed"))
        );
    }

    #[test]
    fn slot_name_is_not_import_authority() {
        let f = Fixture::new();
        let assets = f.assets(1024);
        let material = f.resolved.base_root().join("material.json");
        std::fs::write(
            material,
            br#"{"passes":[{"textures":["old"],"usertextures":["picture"]}]}"#,
        )
        .unwrap();
        let (data, stamp) = read_stamped_json(&assets, "material.json", None).unwrap();
        let pass = crate::shader::input::ImagePass::new(&data, "material.json", None).unwrap();
        let bindings = pass
            .texture_bindings(f.resolved.project().properties())
            .unwrap();
        let plan = BindingPlan::base(stamp.path, bindings);
        let mut imports = TextureImports::new(Some(&f.resolved));
        let mut budget = 0;
        let options = SceneLoadOptions {
            shader_host: &crate::shader::worker::NoCompileHost,
            deadline: Instant::now() + Duration::from_secs(1),
            cancel: &(|| false),
        };
        assert!(
            matches!(plan.resolve(&mut imports,&assets,0,"old",&mut budget,&options),Err(ContentError::Invalid{reason,..}) if reason.contains("differs from host"))
        );
        assert_eq!(budget, 0);
        assert!(imports.cache.is_empty());
    }
    /// The layer's own picture is cropped to the layer; a picture in another slot is
    /// whole, and a layer that fails gives back only the part it added.
    #[test]
    fn a_base_pass_crops_its_own_picture_and_a_failed_layer_leaves_the_other_part() {
        let f = Fixture::new();
        let assets = f.assets(1024);
        let options = SceneLoadOptions {
            shader_host: &crate::shader::worker::NoCompileHost,
            deadline: Instant::now() + Duration::from_secs(30),
            cancel: &(|| false),
        };
        let import = || TextureBinding::Import {
            property: "picture".into(),
            relative: "files/image.png".into(),
        };
        let plan = BindingPlan {
            bindings: BTreeMap::from([(0, import()), (1, import())]),
            asset: "material.json".into(),
            layer: None,
        }
        .cropped_to([10., 10.]);
        let mut imports = TextureImports::new(Some(&f.resolved));
        let mut budget = 0;
        let mut extent = |imports: &mut TextureImports<'_>, slot| {
            let texture = plan
                .resolve(
                    imports,
                    &assets,
                    slot,
                    "files/image.png",
                    &mut budget,
                    &options,
                )
                .unwrap();
            let PassTexture::Raw(picture) = texture else {
                panic!("expected the imported picture");
            };
            picture.extent()
        };
        assert_eq!(extent(&mut imports, 1), [3, 2]);
        let committed = imports.begin_image();
        assert_eq!(extent(&mut imports, 0), [2, 2]);
        imports.finish_image(committed, false);
        let kept: Vec<_> = imports.cache["picture"]
            .parts
            .iter()
            .map(RawImageSource::extent)
            .collect();
        assert_eq!(kept, [[3, 2]]);
        // Another part is another decode: it must come from the same file.
        std::fs::write(f.root.join("preset/files/image.png"), b"other").unwrap();
        let changed = plan.resolve(
            &mut imports,
            &assets,
            0,
            "files/image.png",
            &mut 0,
            &options,
        );
        assert!(
            matches!(changed, Err(ContentError::Invalid { reason, .. }) if reason.contains("changed"))
        );
    }

    #[test]
    fn prepared_textures_answer_their_slot_kind_without_reading_the_file_again() {
        let f = Fixture::new();
        let base = f.resolved.base_root();
        std::fs::create_dir_all(base.join("materials")).unwrap();
        // Two frames of a 2x1 RGBA sheet, each showing one pixel.
        let mut sheet = b"TEXV0005\0TEXI0001\0".to_vec();
        for value in [0u32, 6, 1, 1, 1, 1, 0] {
            sheet.extend_from_slice(&value.to_le_bytes());
        }
        sheet.extend_from_slice(b"TEXB0002\0");
        for value in [1u32, 1, 2, 1, 0, 0, 8] {
            sheet.extend_from_slice(&value.to_le_bytes());
        }
        sheet.extend_from_slice(&[41, 53, 67, 255, 71, 83, 97, 255]);
        sheet.extend_from_slice(b"TEXS0002\0");
        sheet.extend_from_slice(&2u32.to_le_bytes());
        for (x, seconds) in [(0.0f32, 0.25f32), (1.0, 0.5)] {
            sheet.extend_from_slice(&0u32.to_le_bytes());
            for value in [seconds, x, 0.0, 1.0, 0.0, 0.0, 1.0] {
                sheet.extend_from_slice(&value.to_le_bytes());
            }
        }
        let path = base.join("materials/sheet.tex");
        std::fs::write(&path, &sheet).unwrap();
        // Without a snapshot every read reaches the file.
        let assets = Assets::open(base, None, crate::Limits::default())
            .unwrap()
            .into_live();
        let options = SceneLoadOptions {
            shader_host: &crate::shader::worker::NoCompileHost,
            deadline: Instant::now() + Duration::from_secs(30),
            cancel: &(|| false),
        };
        let mut imports = TextureImports::new(Some(&f.resolved));
        let mut budget = 0;
        let mut load = |slot| {
            imports
                .materials()
                .load(&assets, "sheet", slot, &mut budget, &options)
        };
        assert!(matches!(load(1).unwrap(), PassTexture::SharedAsset(_)));
        assert!(
            matches!(load(0).unwrap(), PassTexture::Raw(_)),
            "a page bound by another slot does not stop slot zero from animating"
        );
        std::fs::remove_file(path).unwrap();
        assert!(matches!(load(0).unwrap(), PassTexture::Raw(_)));
        assert!(matches!(load(1).unwrap(), PassTexture::SharedAsset(_)));
    }

    #[test]
    fn authored_full_mips_share_charge_and_hits_precede_remaining_cap_without_failed_publish() {
        let f = Fixture::new();
        let base = f.resolved.base_root();
        std::fs::create_dir_all(base.join("materials")).unwrap();
        let mut tex = b"TEXV0005\0TEXI0001\0".to_vec();
        for n in [0u32, 2, 2, 1, 2, 1, 0] {
            tex.extend_from_slice(&n.to_le_bytes());
        }
        tex.extend_from_slice(b"TEXB0001\0");
        for n in [1u32, 2, 2, 1, 8] {
            tex.extend_from_slice(&n.to_le_bytes());
        }
        tex.extend_from_slice(&[11, 22, 33, 44, 55, 66, 77, 88]);
        for n in [1u32, 1, 4] {
            tex.extend_from_slice(&n.to_le_bytes());
        }
        tex.extend_from_slice(&[13, 29, 47, 61]);
        std::fs::write(base.join("materials/shared.tex"), &tex).unwrap();
        let mut assets = Assets::open(
            base,
            None,
            crate::Limits {
                decoded_bytes: 12,
                scene_decoded_bytes: 16,
                ..crate::Limits::default()
            },
        )
        .unwrap();
        let mut imports = TextureImports::new(Some(&f.resolved));
        let plan = BindingPlan {
            bindings: BTreeMap::new(),
            asset: "fixture.json".into(),
            layer: None,
        };
        let options = SceneLoadOptions {
            shader_host: &crate::shader::worker::NoCompileHost,
            deadline: std::time::Instant::now() + std::time::Duration::from_secs(30),
            cancel: &(|| false),
        };
        let mut budget = 0;
        let first = plan
            .resolve(&mut imports, &assets, 1, "shared", &mut budget, &options)
            .unwrap();
        let second = plan
            .resolve(&mut imports, &assets, 2, "shared", &mut budget, &options)
            .unwrap();
        assert_eq!(
            budget, 12,
            "one full-mip retained owner; remaining4 cannot decode another12"
        );
        assert!(std::ptr::eq(
            first.asset_texture().unwrap(),
            second.asset_texture().unwrap()
        ));
        assert_eq!(
            first.asset_texture().unwrap().mips[1].bytes,
            [13, 29, 47, 61]
        );
        tex[75] = 99;
        std::fs::write(base.join("materials/other.tex"), &tex).unwrap();
        assert!(matches!(
            plan.resolve(&mut imports, &assets, 1, "other", &mut budget, &options),
            Err(ContentError::Invalid { .. })
        ));
        assert_eq!(budget, 12);
        assets.limits.scene_decoded_bytes = 48;
        // Cancellation at the final registry checkpoint must publish neither charge nor entry.
        let calls = std::sync::atomic::AtomicU32::new(0);
        let cancel = || calls.fetch_add(1, Ordering::Relaxed) + 1 == 3;
        let cancelled = SceneLoadOptions {
            cancel: &cancel,
            ..options
        };
        assert!(
            imports
                .materials
                .load(&assets, "other", 0, &mut budget, &cancelled)
                .is_err()
        );
        assert_eq!(budget, 12);
        let different = imports
            .materials
            .load(&assets, "other", 0, &mut budget, &options)
            .unwrap();
        assert_eq!(
            budget, 24,
            "failed decode/cancel never cached a distinct retained owner"
        );
        assert!(!std::ptr::eq(
            first.asset_texture().unwrap(),
            different.asset_texture().unwrap()
        ));
        drop(imports);
        assert_eq!(
            second.asset_texture().unwrap().mips[1].bytes,
            [13, 29, 47, 61]
        );
    }
}

#[cfg(test)]
mod native_profile_tests {
    use super::*;
    #[test]
    fn disabled_native_material_keeps_validation_without_admitting_unused_import() {
        let pass = serde_json::json!({"blending":"normal","depthtest":"disabled","depthwrite":"disabled","cullmode":"nocull","usertextures":["picture"]});
        let props = serde_json::json!({"picture":{"type":"scenetexture","value":"files/mask.gif"}});
        super::super::active_native_material(
            &pass,
            &serde_json::json!({"visible":false}),
            &props,
            "tint-material",
        )
        .unwrap();
        assert!(
            matches!(super::super::active_native_material(&pass,&serde_json::json!({"visible":true}),&props,"tint-material"),Err(ContentError::Unsupported{asset,feature}) if asset=="tint-material" && feature=="scene texture imports in native auxiliary bindings")
        );
        let mut invalid = pass;
        invalid["blending"] = serde_json::json!("additive");
        assert!(
            matches!(super::super::active_native_material(&invalid,&serde_json::json!({"visible":false}),&props,"tint-material"),Err(ContentError::Unsupported{asset,feature}) if asset=="tint-material" && feature=="effect material blending")
        );
    }

    #[test]
    fn unsupported_native_auxiliary_replacement_cannot_silently_keep_old_mask() {
        let pass =
            serde_json::json!({"textures":[null,"original-mask"],"usertextures":[null,"picture"]});
        let nonempty =
            serde_json::json!({"picture":{"type":"scenetexture","value":"files/mask.gif"}});
        assert!(
            matches!(super::super::reject_native_texture_imports(&pass,&nonempty,"native-mask"),Err(ContentError::Unsupported{asset,feature}) if asset=="native-mask" && feature=="scene texture imports in native auxiliary bindings")
        );
        let empty = serde_json::json!({"picture":{"type":"scenetexture","value":""}});
        super::super::reject_native_texture_imports(&pass, &empty, "native-mask").unwrap();
        // An unbound nonempty project property is not an import dependency.
        super::super::reject_native_texture_imports(
            &serde_json::json!({"textures":[null,"original-mask"]}),
            &nonempty,
            "native-mask",
        )
        .unwrap();
    }
}
