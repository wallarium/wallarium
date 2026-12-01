//! Source closure resolved through the same rooted Assets snapshot as the scene.
use super::model::{SourceProgram, SourceStamp, SpikeError};
use crate::assets::Assets;
use crate::scene::{BindingResolution, walk_bindings};
use crate::{ContentError, MediaThumbnailKind, SceneLoadOptions};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path};
#[cfg(any(test, feature = "test-support"))]
use std::{
    sync::{Condvar, Mutex},
    thread::{self, ThreadId},
};
pub const STAGE_BYTES: usize = 1 << 20;
const JSON_BYTES: usize = 4 << 20;
const FILES: usize = 64;
const DEPTH: usize = 16;

/// Matching both stock stage digests in a closure with no includes identifies
/// the shader whose fragment alpha is `g_Alpha`, scaled by `v_Color.a` only in
/// the `VERTEXCOLOR` variant. Tests substitute the digest pair for fixture shaders.
const STOCK_FLAT_FRAGMENT_SHA256: &str =
    "7e0503a1821089475b884e4e8b0fb1987108f7d00c5cb353da7695eac7796477";
/// Stock vertex stage paired with `STOCK_FLAT_FRAGMENT_SHA256`.
const STOCK_FLAT_VERTEX_SHA256: &str =
    "3659d0455c48d9c57b329675c42ce0e7f76628865bc2ce7c8452e1b63fdb9805";

#[path = "local_input.rs"]
mod local;
pub(crate) use local::load as load_local_effect;

pub fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

#[cfg(any(test, feature = "test-support"))]
static STOCK_FLAT_OVERRIDE: Mutex<Option<(String, String)>> = Mutex::new(None);
#[cfg(any(test, feature = "test-support"))]
static STOCK_FLAT_OWNER: Mutex<Option<ThreadId>> = Mutex::new(None);
#[cfg(any(test, feature = "test-support"))]
static STOCK_FLAT_AVAILABLE: Condvar = Condvar::new();

// Ownership spans the closure. The mutex only protects changes to ownership.
#[cfg(any(test, feature = "test-support"))]
struct StockFlatScope {
    outermost: bool,
}

#[cfg(any(test, feature = "test-support"))]
impl StockFlatScope {
    fn acquire() -> Self {
        let caller = thread::current().id();
        let mut owner = STOCK_FLAT_AVAILABLE
            .wait_while(
                STOCK_FLAT_OWNER
                    .lock()
                    .expect("stock-flat owner mutex poisoned"),
                |owner| owner.is_some_and(|owner| owner != caller),
            )
            .expect("stock-flat owner mutex poisoned while waiting");
        let outermost = owner.is_none();
        *owner = Some(caller);
        Self { outermost }
    }
}

#[cfg(any(test, feature = "test-support"))]
impl Drop for StockFlatScope {
    fn drop(&mut self) {
        if self.outermost {
            *STOCK_FLAT_OWNER
                .lock()
                .expect("stock-flat owner mutex poisoned") = None;
            STOCK_FLAT_AVAILABLE.notify_one();
        }
    }
}

/// Test support for substituting the stock-flat stage digests process-wide.
///
/// Substitutions on different threads are serialized. The calling thread can
/// nest substitutions, and threads spawned inside `run` can read the active
/// pair. The previous pair is restored on return or during unwinding.
/// Available in tests and with `test-support`.
#[cfg(any(test, feature = "test-support"))]
pub fn with_stock_flat_stages<R>(vertex: &[u8], fragment: &[u8], run: impl FnOnce() -> R) -> R {
    struct Restore(Option<(String, String)>);
    impl Drop for Restore {
        fn drop(&mut self) {
            *STOCK_FLAT_OVERRIDE
                .lock()
                .expect("stock-flat digest mutex poisoned") = self.0.take();
        }
    }

    let pair = (digest(vertex), digest(fragment));
    let _owner = StockFlatScope::acquire();
    // Restore the digests before the ownership guard lets another caller in.
    let _restore = Restore(
        STOCK_FLAT_OVERRIDE
            .lock()
            .expect("stock-flat digest mutex poisoned")
            .replace(pair),
    );
    run()
}

#[cfg(test)]
fn with_real_stock_flat_stages<R>(run: impl FnOnce() -> R) -> R {
    let _owner = StockFlatScope::acquire();
    let uses_real_stages = STOCK_FLAT_OVERRIDE
        .lock()
        .expect("stock-flat digest mutex poisoned")
        .is_none();
    assert!(uses_real_stages, "expected the restored stock-flat digests");
    run()
}

/// Lexical comment handling for directives/metadata; shader code itself is retained.
pub(crate) fn lexical_line(line: &str, in_block: &mut bool) -> (String, Option<String>) {
    let bytes = line.as_bytes();
    let mut code = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if *in_block {
            if bytes.get(i..i + 2) == Some(b"*/") {
                *in_block = false;
                i += 2;
                code.push(b' ');
            } else {
                i += 1;
            }
        } else if bytes.get(i..i + 2) == Some(b"/*") {
            *in_block = true;
            i += 2;
            code.push(b' ');
        } else if bytes.get(i..i + 2) == Some(b"//") {
            return (
                String::from_utf8(code).expect("comment boundaries are ASCII"),
                Some(line[i + 2..].into()),
            );
        } else {
            code.push(bytes[i]);
            i += 1;
        }
    }
    (
        String::from_utf8(code).expect("comment boundaries are ASCII"),
        None,
    )
}

fn err(feature: &str, detail: impl Into<String>) -> SpikeError {
    SpikeError::new("input", feature, detail)
}

pub fn validate_path(name: &str) -> Result<(), SpikeError> {
    if name.is_empty()
        || name.len() > 1024
        || name.contains(['\\', '\0'])
        || name.split('/').any(|s| matches!(s, "" | "." | ".."))
        || Path::new(name)
            .components()
            .any(|c| !matches!(c, Component::Normal(_)))
    {
        return Err(err(
            "asset_namespace",
            "expected bounded relative asset path",
        ));
    }
    Ok(())
}

struct Sources<'assets, 'host> {
    assets: &'assets Assets,
    options: &'assets SceneLoadOptions<'host>,
    stamps: BTreeMap<String, SourceStamp>,
}
impl Sources<'_, '_> {
    fn check_deadline(&self) -> Result<(), SpikeError> {
        if (self.options.cancel)() {
            return Err(err("cancelled", "host cancelled preparation"));
        }
        if std::time::Instant::now() >= self.options.deadline {
            return Err(err("deadline", "host preparation deadline"));
        }
        Ok(())
    }
    fn read(&mut self, name: &str, limit: usize) -> Result<String, SpikeError> {
        self.check_deadline()?;
        validate_path(name)?;
        let (bytes, origin) = self
            .assets
            .read_with_origin_bounded(name, limit)
            .map_err(|e| err("asset_read", e.to_string()))?;
        if bytes.len() > limit {
            return Err(err("source_bytes", name));
        }
        let stamp = SourceStamp {
            path: name.into(),
            origin: origin.into(),
            sha256: digest(&bytes),
            bytes: bytes.len(),
        };
        self.record_stamp(stamp)?;
        String::from_utf8(bytes).map_err(|e| err("source_utf8", e.to_string()))
    }
    fn record_stamp(&mut self, stamp: SourceStamp) -> Result<(), SpikeError> {
        let path = &stamp.path;
        if self.stamps.get(path).is_some_and(|old| old != &stamp) {
            return Err(err("source_changed", path));
        }
        if !self.stamps.contains_key(path) && self.stamps.len() >= FILES {
            return Err(err("closure_files", "64"));
        }
        self.stamps.insert(stamp.path.clone(), stamp);
        Ok(())
    }
    fn json(&mut self, name: &str) -> Result<Value, SpikeError> {
        let value = self.material_json(name)?;
        self.assets.diagnose_pass_constant_animations(name, &value);
        Ok(value)
    }

    fn material_json(&mut self, name: &str) -> Result<Value, SpikeError> {
        let value = {
            let source = self.read(name, JSON_BYTES)?;
            let _trace = crate::load_trace::span(crate::load_trace::Phase::Json);
            serde_json::from_str(&source).map_err(|e| err("json", format!("{name}: {e}")))?
        };
        self.assets.diagnose_other_property_animations(name, &value);
        Ok(value)
    }
    pub fn stage(&mut self, name: &str) -> Result<String, SpikeError> {
        let mut active = BTreeSet::new();
        self.expand(name, &mut active, 0)
    }

    fn expand(
        &mut self,
        name: &str,
        active: &mut BTreeSet<String>,
        depth: usize,
    ) -> Result<String, SpikeError> {
        if depth > DEPTH {
            return Err(err("include_depth", "16"));
        }
        if !active.insert(name.into()) {
            return Err(err("include_cycle", name));
        }
        let source = self.read(name, STAGE_BYTES)?;
        let mut output = String::new();
        let mut in_block = false;
        for line in source.lines() {
            self.check_deadline()?;
            let (visible, _) = lexical_line(line, &mut in_block);
            let trimmed = visible.trim();
            if let Some(rest) = trimmed.strip_prefix("#include") {
                if !line.trim_start().starts_with("#include") {
                    return Err(err(
                        "include_comment_boundary",
                        "directive following a block comment requires separate line",
                    ));
                }
                let rest = rest.trim();
                let include = rest
                    .strip_prefix('"')
                    .and_then(|v| v.split_once('"'))
                    .filter(|(_, tail)| tail.trim().is_empty() || tail.trim().starts_with("//"))
                    .map(|(name, _)| name)
                    .ok_or_else(|| {
                        err(
                            "include_syntax",
                            "only a quoted relative include is supported",
                        )
                    })?;
                validate_path(include)?;
                // WE includes resolve from the shader namespace root, not the including directory.
                let path = format!("shaders/{include}");
                let expanded = self.expand(&path, active, depth + 1)?;
                if output
                    .len()
                    .checked_add(expanded.len() + 1)
                    .is_none_or(|n| n > STAGE_BYTES)
                {
                    return Err(err("expanded_stage_bytes", "1 MiB"));
                }
                output.push_str(&expanded);
                output.push('\n');
            } else {
                if output
                    .len()
                    .checked_add(line.len() + 1)
                    .is_none_or(|n| n > STAGE_BYTES)
                {
                    return Err(err("expanded_stage_bytes", "1 MiB"));
                }
                output.push_str(line);
                output.push('\n');
            }
        }
        active.remove(name);
        Ok(output)
    }

    fn verify(&self) -> Result<(), SpikeError> {
        for (name, stamp) in &self.stamps {
            self.check_deadline()?;
            let (bytes, origin) = self
                .assets
                .read_with_origin_bounded(name, stamp.bytes)
                .map_err(|e| err("source_verify", e.to_string()))?;
            if origin != stamp.origin || digest(&bytes) != stamp.sha256 {
                return Err(err("source_changed", name));
            }
        }
        Ok(())
    }
    fn stamps(&self) -> Vec<SourceStamp> {
        self.stamps.values().cloned().collect()
    }
}
fn string<'a>(value: &'a Value, key: &str) -> Result<&'a str, SpikeError> {
    value
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| err("json_field", format!("{key} must be string")))
}
fn list<'a>(value: &'a Value, key: &str) -> Result<&'a [Value], SpikeError> {
    value
        .get(key)
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .ok_or_else(|| err("json_field", format!("{key} must be array")))
}
fn combos(value: Option<&Value>) -> Result<BTreeMap<String, i32>, SpikeError> {
    let Some(value) = value else {
        return Ok(BTreeMap::new());
    };
    let obj = value
        .as_object()
        .ok_or_else(|| err("combo_type", "expected object"))?;
    if obj.len() > 64 {
        return Err(err("combo_count", "64"));
    }
    obj.iter()
        .map(|(k, v)| {
            let n = v
                .as_i64()
                .and_then(|n| i32::try_from(n).ok())
                .ok_or_else(|| err("combo_type", k))?;
            Ok((k.clone(), n))
        })
        .collect()
}

/// Shader combo names are case-insensitive; the last layer wins.
pub(crate) fn effective_combos<'a, T>(
    entries: impl Iterator<Item = (&'a String, T)>,
) -> BTreeMap<String, T> {
    entries
        .map(|(name, value)| (name.to_ascii_uppercase(), value))
        .collect()
}

pub(crate) fn layered_combos<'a>(
    material: Option<&'a Value>,
    instance: Option<&'a Value>,
) -> BTreeMap<String, &'a Value> {
    let entries =
        |combos: Option<&'a Value>| combos.and_then(Value::as_object).into_iter().flatten();
    effective_combos(entries(material).chain(entries(instance)))
}

// Resolved constants carry this marker through the shader worker request. Authored
// numeric and string values cannot produce it.
const NESTED_SCRIPT_MARKER: &str = "nested_script";

pub(super) fn has_nested_constant_script(value: &Value) -> bool {
    value.get(NESTED_SCRIPT_MARKER).and_then(Value::as_bool) == Some(true)
}

fn constants(value: Option<&Value>, props: &Value) -> Result<BTreeMap<String, Value>, SpikeError> {
    let Some(value) = value else {
        return Ok(BTreeMap::new());
    };
    let obj = value
        .as_object()
        .ok_or_else(|| err("constant_type", "expected object"))?;
    if obj.len() > 128 {
        return Err(err("constant_count", "128"));
    }
    obj.iter()
        .map(|(k, v)| {
            let mut warned = false;
            let mut has_nested_script = false;
            let binding = walk_bindings(
                v,
                |level| {
                    if !std::ptr::eq(level, v) && level.get("script").is_some() {
                        has_nested_script |= constant_has_script(level);
                    }
                    Ok(())
                },
                |user| -> Result<_, SpikeError> {
                    // `"user": null` is an unbound property slot, like an absent key.
                    if user.is_null() {
                        return Ok(None);
                    }
                    let user = user
                        .as_str()
                        .ok_or_else(|| err("conditional_user_binding", k))?;
                    let bound = props.get(user).and_then(|v| v.get("value"));
                    if bound.is_none() && !warned {
                        // Upstream keeps the authored constant (a0ddce58,
                        // Data/Parsers/UserSettingParser.cpp).
                        crate::warning::warn(
                            k,
                            format!(
                                "user property {user:?} is not defined; using the material value"
                            ),
                        );
                        warned = true;
                    }
                    Ok(bound)
                },
            )?;
            let resolved = match binding {
                BindingResolution::Value(value) => value,
                BindingResolution::MissingValue => return Err(err("constant_default", k)),
                BindingResolution::DepthExceeded => return Err(err("constant_value_type", k)),
            };
            if has_nested_script {
                return Ok((k.clone(), serde_json::json!({(NESTED_SCRIPT_MARKER): true})));
            }
            if !resolved.is_number() && !resolved.is_string() {
                return Err(err("constant_value_type", k));
            }
            Ok((k.clone(), resolved.clone()))
        })
        .collect()
}
/// Keys whose winning instance/material constant carries a non-null script.
pub(crate) fn scripted_constants(
    material: Option<&Value>,
    over: Option<&Value>,
) -> std::collections::BTreeSet<String> {
    winning_constants(material, over)
        .filter(|(_, value)| constant_has_script(value))
        .map(|(key, _)| key.clone())
        .collect()
}

fn constant_has_script(value: &Value) -> bool {
    value.get("script").is_some_and(|script| {
        !script.is_null() && !(script.as_str() == Some("") && value.get("animation").is_some())
    })
}

fn winning_constants<'a>(
    material: Option<&'a Value>,
    over: Option<&'a Value>,
) -> impl Iterator<Item = (&'a String, &'a Value)> {
    let over = over.and_then(Value::as_object);
    material
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
        .filter(move |(key, _)| over.is_none_or(|over| !over.contains_key(*key)))
        .chain(over.into_iter().flatten())
}

pub(super) fn animated_constants(
    material: Option<&Value>,
    over: Option<&Value>,
    asset: &str,
) -> BTreeMap<String, Value> {
    if let (Some(material), Some(over)) = (
        material.and_then(Value::as_object),
        over.and_then(Value::as_object),
    ) {
        for (key, value) in material {
            if value.get("animation").is_some() && over.contains_key(key) {
                crate::warning::warn(
                    asset,
                    format!(
                        "constantshadervalues.{key}: pass override replaces material value and animation"
                    ),
                );
            }
        }
    }
    winning_constants(material, over)
        .filter_map(|(key, value)| {
            let animation = value.get("animation")?;
            if constant_has_script(value) {
                let reason = if value["script"].is_string() {
                    "script owns property"
                } else {
                    "script field must be a string"
                };
                crate::warning::warn(
                    asset,
                    format!("constantshadervalues.{key}: {reason}; keyframe animation ignored"),
                );
                return None;
            }
            Some((key.clone(), animation.clone()))
        })
        .collect()
}

fn textures(value: Option<&Value>) -> Result<BTreeMap<u32, String>, SpikeError> {
    let Some(value) = value else {
        return Ok(BTreeMap::new());
    };
    let slots = value
        .as_array()
        .ok_or_else(|| err("texture_slots", "expected sparse array"))?;
    if slots.len() > 8 {
        return Err(err("sampler_slots", "8"));
    }
    let mut result = BTreeMap::new();
    for (i, v) in slots.iter().enumerate() {
        if v.is_null() {
            continue;
        }
        let name = v
            .as_str()
            .ok_or_else(|| err("texture_slots", "expected string or null"))?;
        validate_path(name)?;
        result.insert(i as u32, name.into());
    }
    Ok(result)
}

/// Literal asset names and user-property keys occupy separate namespaces.
/// An explicitly empty declared scene texture retains the exact ordinary slot.
pub(crate) fn texture_names(
    pass: &Value,
    props: &Value,
) -> Result<BTreeMap<u32, String>, SpikeError> {
    TextureInput::TexOnly.names(texture_bindings(pass, props)?.textures)
}

/// Import names on the worker wire are presence/diagnostic data, not authority.
#[derive(Debug)]
pub(crate) enum TextureBinding {
    Asset(String),
    Import { property: String, relative: String },
}

impl TextureBinding {
    pub(crate) fn name(&self) -> &str {
        match self {
            Self::Asset(name) => name,
            Self::Import { relative, .. } => relative,
        }
    }
}

#[derive(Debug, Default)]
pub(crate) struct TextureBindings {
    pub textures: BTreeMap<u32, TextureBinding>,
    /// A slot mapped to `None` explicitly selects the ordinary texture.
    pub media_thumbnails: BTreeMap<u32, Option<MediaThumbnailKind>>,
    /// Authored names hidden by a property import in this pass.
    replaced_literals: BTreeMap<u32, String>,
    /// Empty declared properties also clear inherited imports.
    cleared_property_slots: BTreeSet<u32>,
}

impl TextureBindings {
    pub(crate) fn has_media_thumbnail_binding(&self) -> bool {
        self.media_thumbnails.values().any(Option::is_some)
    }

    pub(crate) fn apply_overrides(&mut self, overrides: Self) {
        self.restore_cleared_textures(&overrides);
        override_media_thumbnail_slots(&mut self.media_thumbnails, &overrides);
        self.textures.extend(overrides.textures);
    }

    /// Resolve cleared property imports before overlaying the instance textures.
    pub(super) fn restore_cleared_textures(&mut self, overrides: &Self) {
        for slot in &overrides.cleared_property_slots {
            if let Some(name) = self.replaced_literals.remove(slot) {
                self.textures.insert(*slot, TextureBinding::Asset(name));
            } else if matches!(self.textures.get(slot), Some(TextureBinding::Import { .. })) {
                self.textures.remove(slot);
            }
        }
    }
}

pub(crate) fn texture_bindings(pass: &Value, props: &Value) -> Result<TextureBindings, SpikeError> {
    texture_bindings_with_fallback(pass, props, None)
}

fn texture_bindings_with_fallback(
    pass: &Value,
    props: &Value,
    fallback: Option<&BTreeMap<u32, TextureBinding>>,
) -> Result<TextureBindings, SpikeError> {
    let mut result = TextureBindings {
        textures: textures(pass.get("textures"))?
            .into_iter()
            .map(|(slot, name)| (slot, TextureBinding::Asset(name)))
            .collect(),
        ..TextureBindings::default()
    };
    let Some(bindings) = pass.get("usertextures") else {
        return Ok(result);
    };
    let bindings = bindings.as_array().ok_or_else(|| {
        err(
            "scene_texture_bindings",
            "expected sparse property-key array",
        )
    })?;
    if bindings.len() > 8 {
        return Err(err("sampler_slots", "8"));
    }
    for (slot, binding) in bindings.iter().enumerate() {
        if binding.is_null() {
            continue;
        }
        let slot = slot as u32;
        if binding.is_object() {
            let name = system_texture(binding)?;
            let kind = media_thumbnail_kind(name);
            if kind.is_none() {
                let authored = result
                    .textures
                    .get(&slot)
                    .or_else(|| fallback.and_then(|slots| slots.get(&slot)));
                report_media_stand_in(name, slot, authored.map(TextureBinding::name));
            }
            result.media_thumbnails.insert(slot, kind);
            continue;
        }
        let key = binding
            .as_str()
            .filter(|key| !key.is_empty() && key.len() <= 1024)
            .ok_or_else(|| err("scene_texture_property", "expected bounded property key"))?;
        // A key the project does not declare can never carry a value (the
        // editor shows no control for it), so the slot inherits the material's
        // binding (decision `shaders/undeclared-usertextures-keep-own`).
        let Some(definition) = props.get(key) else {
            continue;
        };
        if definition.get("type").and_then(Value::as_str) != Some("scenetexture") {
            return Err(err(
                "scene_texture_property",
                "property must declare type scenetexture",
            ));
        }
        match definition.get("value") {
            Some(Value::String(value)) if value.is_empty() => {
                result.media_thumbnails.insert(slot, None);
                result.cleared_property_slots.insert(slot);
            }
            Some(Value::String(value)) => {
                validate_path(value)?;
                if !value.starts_with("files/") {
                    return Err(err("scene_texture_import", "import must be beneath files/"));
                }
                let replaced = result.textures.insert(
                    slot,
                    TextureBinding::Import {
                        property: key.to_owned(),
                        relative: value.to_owned(),
                    },
                );
                if let Some(TextureBinding::Asset(name)) = replaced {
                    result.replaced_literals.insert(slot, name);
                }
            }
            Some(Value::Null) => {
                return Err(err(
                    "scene_texture_null",
                    "null replacement semantics are not supported",
                ));
            }
            None => {
                return Err(err(
                    "scene_texture_missing_value",
                    "absent replacement semantics are not supported",
                ));
            }
            Some(_) => return Err(err("scene_texture_value", "replacement must be a string")),
        }
    }
    Ok(result)
}

pub(crate) fn has_media_thumbnail_binding(pass: &Value) -> bool {
    pass.get("usertextures")
        .and_then(Value::as_array)
        .is_some_and(|bindings| {
            bindings.iter().any(|binding| {
                binding.is_object()
                    && system_texture(binding)
                        .is_ok_and(|name| media_thumbnail_kind(name).is_some())
            })
        })
}

fn media_thumbnail_kind(name: &str) -> Option<MediaThumbnailKind> {
    match name {
        "$mediaThumbnail" => Some(MediaThumbnailKind::Current),
        "$mediaPreviousThumbnail" => Some(MediaThumbnailKind::Previous),
        _ => None,
    }
}

/// Validates the shape and namespace of a system texture binding.
fn system_texture(binding: &Value) -> Result<&str, SpikeError> {
    let object = binding.as_object().expect("caller checked an object");
    let name = object.get("name").and_then(Value::as_str);
    let kind = object.get("type").and_then(Value::as_str);
    if object.len() != 2 || kind != Some("system") {
        return Err(err(
            "scene_texture_system",
            "expected {name, type: system} binding",
        ));
    }
    let name = name
        .filter(|name| name.len() <= 64)
        .ok_or_else(|| err("scene_texture_system", "expected bounded system name"))?;
    if name.starts_with("$media") && name.len() > "$media".len() {
        return Ok(name);
    }
    let printable: String = name
        .chars()
        .map(|c| if c.is_ascii_graphic() { c } else { '?' })
        .collect();
    Err(err(
        "scene_texture_system",
        format!("unsupported system texture {printable}"),
    ))
}

/// Each unsupported `$media*` name and its fallback are reported once per process.
fn report_media_stand_in(name: &str, slot: u32, authored: Option<&str>) {
    if crate::warning::is_speculative() {
        return;
    }
    static REPORTED: std::sync::Mutex<std::collections::BTreeSet<(String, u32, String)>> =
        std::sync::Mutex::new(std::collections::BTreeSet::new());
    let authored = authored.unwrap_or("none");
    let key = (name.to_owned(), slot, authored.to_owned());
    crate::warning::warn_once(
        name,
        format!(
            "media integration unavailable; showing the authored texture {authored} in slot {slot}"
        ),
        move || {
            REPORTED
                .lock()
                .expect("media report set lock is never held across a panic")
                .insert(key)
        },
    );
}

fn media_thumbnail_slots(
    mut material: BTreeMap<u32, Option<MediaThumbnailKind>>,
    overrides: &TextureBindings,
) -> BTreeMap<u32, MediaThumbnailKind> {
    override_media_thumbnail_slots(&mut material, overrides);
    active_media_thumbnail_slots(&material)
}

fn override_media_thumbnail_slots(
    material: &mut BTreeMap<u32, Option<MediaThumbnailKind>>,
    overrides: &TextureBindings,
) {
    material.retain(|slot, _| !overrides.textures.contains_key(slot));
    material.extend(
        overrides
            .media_thumbnails
            .iter()
            .map(|(&slot, &kind)| (slot, kind)),
    );
}

fn active_media_thumbnail_slots(
    slots: &BTreeMap<u32, Option<MediaThumbnailKind>>,
) -> BTreeMap<u32, MediaThumbnailKind> {
    slots
        .iter()
        .filter_map(|(&slot, &kind)| kind.map(|kind| (slot, kind)))
        .collect()
}

#[derive(Clone, Copy)]
enum TextureInput {
    TexOnly,
    HostResolvedImports,
}

impl TextureInput {
    fn names(
        self,
        bindings: BTreeMap<u32, TextureBinding>,
    ) -> Result<BTreeMap<u32, String>, SpikeError> {
        bindings
            .into_iter()
            .map(|(slot, binding)| match binding {
                TextureBinding::Asset(name) => Ok((slot, name)),
                TextureBinding::Import { relative, .. }
                    if matches!(self, Self::HostResolvedImports) =>
                {
                    Ok((slot, relative))
                }
                TextureBinding::Import { .. } => Err(err(
                    "scene_texture_import",
                    "nonempty replacement requires retained import consumer",
                )),
            })
            .collect()
    }
}

fn material_state<'a>(pass: &'a Value, key: &str, default: &'a str) -> Result<&'a str, SpikeError> {
    match pass.get(key) {
        None => Ok(default),
        Some(value) => value
            .as_str()
            .ok_or_else(|| err("material_state_type", format!("{key}: expected string"))),
    }
}

#[cfg(test)]
pub(crate) fn load_effect(
    assets: &Assets,
    instance: &Value,
    props: &Value,
    options: &SceneLoadOptions<'_>,
) -> Result<SourceProgram, SpikeError> {
    load_effect_inner(assets, instance, props, options, TextureInput::TexOnly)
        .map(|source| source.program)
}

/// Host-only animation and media bindings accompany the static source plan.
#[derive(Debug)]
pub(crate) struct AuthoredSource {
    pub program: SourceProgram,
    pub animations: BTreeMap<String, Value>,
    pub media_thumbnails: BTreeMap<u32, MediaThumbnailKind>,
}

pub(crate) fn load_effect_with_imports(
    assets: &Assets,
    instance: &Value,
    props: &Value,
    options: &SceneLoadOptions<'_>,
) -> Result<AuthoredSource, SpikeError> {
    load_effect_inner(
        assets,
        instance,
        props,
        options,
        TextureInput::HostResolvedImports,
    )
}

fn load_effect_inner(
    assets: &Assets,
    instance: &Value,
    props: &Value,
    options: &SceneLoadOptions<'_>,
    textures: TextureInput,
) -> Result<AuthoredSource, SpikeError> {
    let effect_file = string(instance, "file")?;
    let label = effect_file;
    let mut owned = Sources {
        assets,
        options,
        stamps: BTreeMap::new(),
    };
    let sources = &mut owned;
    let definition = sources.json(effect_file)?;
    let passes = list(&definition, "passes")?;
    if passes.len() != 1
        || definition
            .get("fbos")
            .is_some_and(|v| v.as_array().is_none_or(|v| !v.is_empty()))
    {
        return Err(err("effect_graph", "one pass without named targets/FBOs"));
    }
    if ["target", "source", "command", "bind"]
        .iter()
        .any(|k| passes[0].get(k).is_some())
    {
        return Err(err(
            "effect_graph",
            "target/bind/command require graph packet",
        ));
    }
    let material = sources.material_json(string(&passes[0], "material")?)?;
    let material_passes = list(&material, "passes")?;
    if material_passes.len() != 1 {
        return Err(err("material_pass_count", "one required"));
    }
    let pass = &material_passes[0];
    for (key, default) in [
        ("blending", "normal"),
        ("depthtest", "disabled"),
        ("depthwrite", "disabled"),
        ("cullmode", "nocull"),
    ] {
        let value = material_state(pass, key, default)?;
        if value != default {
            return Err(err("material_state", key));
        }
    }
    let overrides = list(instance, "passes")?;
    if overrides.len() != 1 {
        return Err(err("instance_pass_count", "one required"));
    }
    let over = &overrides[0];
    let shader = string(pass, "shader")?;
    validate_path(shader)?;
    let vertex = sources.stage(&format!("shaders/{shader}.vert"))?;
    let fragment = sources.stage(&format!("shaders/{shader}.frag"))?;
    let mut material = texture_bindings(pass, props)?;
    let overrides = texture_bindings(over, props)?;
    material.restore_cleared_textures(&overrides);
    let media_thumbnails = media_thumbnail_slots(material.media_thumbnails, &overrides);
    let material_textures = textures.names(material.textures)?;
    let override_textures = textures.names(overrides.textures)?;
    sources.verify()?;
    let material_values = pass.get("constantshadervalues");
    let override_values = over.get("constantshadervalues");
    Ok(AuthoredSource {
        program: SourceProgram {
            label: label.into(),
            vertex,
            fragment,
            material_constants: constants(material_values, props)?,
            override_constants: constants(override_values, props)?,
            material_combos: combos(pass.get("combos"))?,
            override_combos: combos(over.get("combos"))?,
            material_textures,
            override_textures,
            closure: sources.stamps(),
            scripted_constants: scripted_constants(material_values, override_values),
        },
        animations: animated_constants(material_values, override_values, label),
        media_thumbnails,
    })
}

/// Validates image overrides when their layer is prepared.
pub(crate) fn image_instance<'a>(
    object: &'a Value,
    scene: &str,
) -> Result<Option<&'a Value>, ContentError> {
    let Some(instance) = object.get("instance").filter(|value| !value.is_null()) else {
        return Ok(None);
    };
    let asset = || {
        let model = object.get("image").and_then(Value::as_str).unwrap_or(scene);
        let name = crate::property_animation::object_asset(object, model);
        format!("{scene}: image {name:?}")
    };
    let fields = instance
        .as_object()
        .ok_or_else(|| crate::invalid(&asset(), "instance must be an object or null"))?;
    let mut unknown = Vec::new();
    for (key, value) in fields {
        match key.as_str() {
            "combos" | "constantshadervalues" if !value.is_object() => {
                return Err(crate::invalid(
                    &asset(),
                    format!("instance.{key} must be an object"),
                ));
            }
            "textures" | "usertextures" if !value.is_array() => {
                return Err(crate::invalid(
                    &asset(),
                    format!("instance.{key} must be an array"),
                ));
            }
            "id" | "combos" | "textures" | "usertextures" | "constantshadervalues" => {}
            _ if !crate::warning::is_speculative() => unknown.push(key.as_str()),
            _ => {}
        }
    }
    if !unknown.is_empty() {
        crate::warning::warn(
            &asset(),
            format!("ignoring unknown image instance keys: {unknown:?}"),
        );
    }
    Ok(Some(instance))
}

/// Earlier scans use the material fallback for malformed instances.
pub(crate) fn image_instance_for_scan<'a>(object: &'a Value, scene: &str) -> Option<&'a Value> {
    crate::warning::with_speculative(|| image_instance(object, scene).ok().flatten())
}

/// One image pass with the instance that supplies its overrides.
pub(crate) struct ImagePass<'a> {
    pub material: &'a Value,
    pub pass: &'a Value,
    instance: Option<&'a Value>,
}

impl<'a> ImagePass<'a> {
    pub(crate) fn new(
        material: &'a Value,
        name: &str,
        instance: Option<&'a Value>,
    ) -> Result<Self, ContentError> {
        let passes = material
            .get("passes")
            .and_then(Value::as_array)
            .ok_or_else(|| crate::invalid(name, "passes must be an array"))?;
        let [pass] = passes.as_slice() else {
            return Err(crate::unsupported(name, "multi-pass image material"));
        };
        Ok(Self {
            material,
            pass,
            instance,
        })
    }

    fn instance_combos(&self) -> Option<&'a Value> {
        self.instance.and_then(|instance| instance.get("combos"))
    }

    fn instance_constants(&self) -> Option<&'a Value> {
        self.instance
            .and_then(|instance| instance.get("constantshadervalues"))
    }

    pub(crate) fn has_instance_constants(&self) -> bool {
        self.instance_constants()
            .and_then(Value::as_object)
            .is_some_and(|constants| !constants.is_empty())
    }

    pub(crate) fn combos(&self) -> BTreeMap<String, &Value> {
        layered_combos(self.pass.get("combos"), self.instance_combos())
    }

    /// Plain authored slot before user texture resolution.
    pub(crate) fn literal_texture(&self, slot: usize) -> Option<&str> {
        let texture = |pass: &'a Value| {
            pass.get("textures")?
                .as_array()?
                .get(slot)
                .filter(|value| !value.is_null())
        };
        self.instance
            .and_then(texture)
            .or_else(|| texture(self.pass))?
            .as_str()
    }

    pub(crate) fn texture_bindings(&self, props: &Value) -> Result<TextureBindings, SpikeError> {
        let mut material = texture_bindings(self.pass, props)?;
        if let Some(instance) = self.instance {
            let overrides =
                texture_bindings_with_fallback(instance, props, Some(&material.textures))?;
            material.apply_overrides(overrides);
        }
        Ok(material)
    }
}

/// Base material state is deferred to final layer compositing; the owned pass
/// itself writes raw RGBA to an isolated intermediate with replacement blending.
#[derive(Debug)]
pub(crate) struct BaseSource {
    pub program: SourceProgram,
    pub animations: BTreeMap<String, Value>,
    pub media_thumbnails: BTreeMap<u32, MediaThumbnailKind>,
    pub blend_mode: crate::BlendMode,
    pub stock_flat: bool,
}

#[cfg(test)]
pub(crate) fn load_base(
    assets: &Assets,
    material_name: &str,
    props: &Value,
    options: &SceneLoadOptions<'_>,
) -> Result<BaseSource, SpikeError> {
    let mut sources = Sources {
        assets,
        options,
        stamps: BTreeMap::new(),
    };
    let material = sources.material_json(material_name)?;
    let pass = ImagePass::new(&material, material_name, None)
        .map_err(|error| err("material_pass_count", error.to_string()))?;
    let bindings = pass.texture_bindings(props)?;
    load_base_inner(
        sources,
        material_name,
        &pass,
        props,
        TextureInput::TexOnly.names(bindings.textures)?,
        active_media_thumbnail_slots(&bindings.media_thumbnails),
    )
}

pub(crate) fn load_base_with_imports(
    assets: &Assets,
    stamp: &SourceStamp,
    pass: &ImagePass<'_>,
    bindings: &TextureBindings,
    props: &Value,
    options: &SceneLoadOptions<'_>,
) -> Result<BaseSource, SpikeError> {
    let sources = Sources {
        assets,
        options,
        stamps: BTreeMap::from([(stamp.path.clone(), stamp.clone())]),
    };
    load_base_inner(
        sources,
        &stamp.path,
        pass,
        props,
        bindings
            .textures
            .iter()
            .map(|(&slot, binding)| (slot, binding.name().to_owned()))
            .collect(),
        active_media_thumbnail_slots(&bindings.media_thumbnails),
    )
}

/// Validate only base-pass capabilities; effect graphs use their own admission.
pub(crate) fn base_material_state(
    material: &Value,
    pass: &Value,
    asset: &str,
) -> Result<crate::BlendMode, SpikeError> {
    if let Some(value) = material.get("fbos")
        && !value.is_array()
    {
        return Err(err(
            "material_state_type",
            format!("{asset}: fbos: expected array"),
        ));
    }
    if material
        .get("fbos")
        .is_some_and(|value| value.as_array().is_some_and(|values| !values.is_empty()))
    {
        return Err(err(
            "base_graph",
            format!("{asset}: fbos requires graph capability"),
        ));
    }
    for field in ["target", "source", "command", "bind"] {
        if pass.get(field).is_some() {
            return Err(err(
                "base_graph",
                format!("{asset}: {field} requires graph capability"),
            ));
        }
    }
    let blend_mode = match material_state(pass, "blending", "normal").map_err(|mut error| {
        error.detail = format!("{asset}: {}", error.detail);
        error
    })? {
        "normal" => crate::BlendMode::Opaque,
        "translucent" => crate::BlendMode::Translucent,
        "additive" => crate::BlendMode::Additive,
        other => return Err(err("material_state", format!("{asset}: blending {other}"))),
    };
    for (key, default) in [
        ("depthtest", "disabled"),
        ("depthwrite", "disabled"),
        ("cullmode", "nocull"),
    ] {
        if material_state(pass, key, default).map_err(|mut error| {
            error.detail = format!("{asset}: {}", error.detail);
            error
        })? != default
        {
            return Err(err("material_state", format!("{asset}: {key}")));
        }
    }
    Ok(blend_mode)
}

fn is_stock_flat(
    stamps: &BTreeMap<String, SourceStamp>,
    vertex_path: &str,
    fragment_path: &str,
) -> bool {
    let matches_stages = |vertex_sha256: &str, fragment_sha256: &str| {
        stamps.len() == 2
            && [
                (vertex_path, vertex_sha256),
                (fragment_path, fragment_sha256),
            ]
            .into_iter()
            .all(|(path, sha256)| stamps.get(path).is_some_and(|stamp| stamp.sha256 == sha256))
    };
    #[cfg(any(test, feature = "test-support"))]
    if let Some((vertex, fragment)) = STOCK_FLAT_OVERRIDE
        .lock()
        .expect("stock-flat digest mutex poisoned")
        .as_ref()
    {
        return matches_stages(vertex, fragment);
    }
    matches_stages(STOCK_FLAT_VERTEX_SHA256, STOCK_FLAT_FRAGMENT_SHA256)
}

fn load_base_inner(
    mut sources: Sources<'_, '_>,
    material_name: &str,
    image_pass: &ImagePass<'_>,
    props: &Value,
    material_textures: BTreeMap<u32, String>,
    media_thumbnails: BTreeMap<u32, MediaThumbnailKind>,
) -> Result<BaseSource, SpikeError> {
    let pass = image_pass.pass;
    let blend_mode = base_material_state(image_pass.material, pass, material_name)?;
    let shader = string(pass, "shader")?;
    validate_path(shader)?;
    let vertex_path = format!("shaders/{shader}.vert");
    let fragment_path = format!("shaders/{shader}.frag");
    // Classify the shader closure alone. Verification also covers the material JSON.
    let material_stamps = std::mem::take(&mut sources.stamps);
    let vertex = sources.stage(&vertex_path)?;
    let fragment = sources.stage(&fragment_path)?;
    let stock_flat = is_stock_flat(&sources.stamps, &vertex_path, &fragment_path);
    for stamp in material_stamps.into_values() {
        sources.record_stamp(stamp)?;
    }
    sources.verify()?;
    let material_values = pass.get("constantshadervalues");
    let override_values = image_pass.instance_constants();
    Ok(BaseSource {
        program: SourceProgram {
            label: material_name.to_owned(),
            vertex,
            fragment,
            material_constants: constants(material_values, props)?,
            override_constants: constants(override_values, props)?,
            material_combos: combos(pass.get("combos"))?,
            override_combos: combos(image_pass.instance_combos())?,
            material_textures,
            override_textures: BTreeMap::new(),
            closure: sources.stamps(),
            scripted_constants: scripted_constants(material_values, override_values),
        },
        animations: animated_constants(material_values, override_values, material_name),
        media_thumbnails,
        blend_mode,
        stock_flat,
    })
}

pub(crate) fn verify_closure(
    assets: &Assets,
    stamps: &[SourceStamp],
    options: &SceneLoadOptions<'_>,
) -> Result<(), SpikeError> {
    for stamp in stamps {
        if (options.cancel)() || std::time::Instant::now() >= options.deadline {
            return Err(err(
                "cancelled_or_deadline",
                "during source closure verification",
            ));
        }
        let (bytes, origin) = assets
            .read_with_origin_bounded(&stamp.path, stamp.bytes)
            .map_err(|e| err("source_verify", e.to_string()))?;
        if origin != stamp.origin || digest(&bytes) != stamp.sha256 {
            return Err(err("source_changed", &stamp.path));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{MediaThumbnailKind, TextureBinding, TextureInput, texture_bindings};

    #[test]
    fn media_thumbnails_mark_slots_and_keep_authored_fallbacks_without_warning() {
        let props = serde_json::json!({});
        let ((current, previous), warnings) = crate::collect_warnings(|| {
            let parse = |name| {
                let pass = serde_json::json!({
                    "textures": [null, "util/black", "noise"],
                    "usertextures": [null, {"name": name, "type": "system"}],
                });
                texture_bindings(&pass, &props).unwrap()
            };
            (parse("$mediaThumbnail"), parse("$mediaPreviousThumbnail"))
        });
        assert!(warnings.is_empty(), "{warnings:?}");
        for (bindings, kind) in [
            (current, MediaThumbnailKind::Current),
            (previous, MediaThumbnailKind::Previous),
        ] {
            assert_eq!(
                bindings.media_thumbnails,
                std::collections::BTreeMap::from([(1, Some(kind))])
            );
            assert!(
                matches!(&bindings.textures[&1], TextureBinding::Asset(name) if name == "util/black")
            );
            assert_eq!(bindings.textures[&2].name(), "noise");
        }
    }

    #[test]
    fn unsupported_media_textures_warn_and_keep_the_fallback() {
        let props = serde_json::json!({});
        // The stand-in is reported once, however often bindings are resolved.
        let probe = serde_json::json!({
            "textures": [null, null, "util/black"],
            "usertextures": [null, null, {"name": "$mediaFoo", "type": "system"}],
        });
        let (_, warnings) = crate::collect_warnings(|| {
            for _ in 0..3 {
                let bindings = texture_bindings(&probe, &props).unwrap();
                assert_eq!(bindings.media_thumbnails[&2], None);
                assert_eq!(bindings.textures[&2].name(), "util/black");
            }
        });
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert_eq!(warnings[0].asset, "$mediaFoo");
        assert_eq!(
            warnings[0].message,
            "media integration unavailable; showing the authored texture util/black in slot 2"
        );
    }

    #[test]
    fn rejects_other_system_names_and_invalid_bindings() {
        let props = serde_json::json!({});
        for binding in [
            serde_json::json!({"name": "$desktopWallpaper", "type": "system"}),
            serde_json::json!({"name": "$media", "type": "system"}),
            serde_json::json!({"name": "$mediaThumbnail", "type": "user"}),
            serde_json::json!({"name": "$mediaThumbnail", "type": "system", "extra": 1}),
        ] {
            let pass = serde_json::json!({"textures": ["a"], "usertextures": [binding]});
            let error = super::texture_names(&pass, &props).unwrap_err();
            assert_eq!(error.feature, "scene_texture_system", "{error}");
        }
    }

    #[test]
    fn import_names_are_presence_only_and_host_plan_retains_slot_and_property() {
        let props =
            serde_json::json!({"picture":{"type":"scenetexture","value":"files/image.gif"}});
        let pass =
            serde_json::json!({"textures":["original",null,"noise"],"usertextures":["picture"]});
        assert_eq!(
            super::texture_names(&pass, &props).unwrap_err().feature,
            "scene_texture_import"
        );
        let names = TextureInput::HostResolvedImports
            .names(texture_bindings(&pass, &props).unwrap().textures)
            .unwrap();
        assert_eq!(names[&0], "files/image.gif");
        assert_eq!(names[&2], "noise");
        let bindings = texture_bindings(&pass, &props).unwrap();
        assert!(
            matches!(&bindings.textures[&0], TextureBinding::Import{property,relative} if property=="picture" && relative=="files/image.gif")
        );
        let empty = serde_json::json!({"picture":{"type":"scenetexture","value":""}});
        assert_eq!(
            TextureInput::HostResolvedImports
                .names(texture_bindings(&pass, &empty).unwrap().textures)
                .unwrap()[&0],
            "original"
        );
    }

    #[test]
    fn override_empty_property_restores_literal_slot() {
        let props = json!({
            "cover": {"type": "scenetexture", "value": "files/cover.png"},
            "picture": {"type": "scenetexture", "value": ""}
        });
        let parse = |pass: &Value| texture_bindings(pass, &props).unwrap();
        let material = json!({"textures": ["material"], "usertextures": ["cover"]});
        let empty = json!({"textures": [null], "usertextures": ["picture"]});

        let mut bindings = parse(&material);
        bindings.apply_overrides(parse(&empty));
        assert!(
            matches!(bindings.textures.get(&0), Some(TextureBinding::Asset(name)) if name == "material")
        );

        let mut bindings = parse(&material);
        bindings.apply_overrides(parse(
            &json!({"textures": ["instance"], "usertextures": ["picture"]}),
        ));
        assert!(
            matches!(bindings.textures.get(&0), Some(TextureBinding::Asset(name)) if name == "instance")
        );

        let mut bindings = parse(&json!({"usertextures": ["cover"]}));
        bindings.apply_overrides(parse(&empty));
        assert!(!bindings.textures.contains_key(&0));

        let mut bindings = parse(&material);
        bindings.apply_overrides(parse(&json!({"usertextures": [null]})));
        assert!(
            matches!(bindings.textures.get(&0), Some(TextureBinding::Import { property, relative })
            if property == "cover" && relative == "files/cover.png")
        );
    }

    #[test]
    fn declared_empty_texture_property_keeps_exact_material_and_override_slots() {
        let props = serde_json::json!({"picture":{"type":"scenetexture","value":""}});
        let material =
            serde_json::json!({"textures":["original",null,"mask"],"usertextures":["picture"]});
        assert_eq!(
            super::texture_names(&material, &props).unwrap(),
            std::collections::BTreeMap::from([(0, "original".into()), (2, "mask".into())])
        );
        let override_pass =
            serde_json::json!({"textures":[null,null,"instance-mask"],"usertextures":["picture"]});
        assert_eq!(
            super::texture_names(&override_pass, &props).unwrap(),
            std::collections::BTreeMap::from([(2, "instance-mask".into())])
        );
        for value in [
            serde_json::json!("files/replacement.png"),
            serde_json::Value::Null,
            serde_json::json!(17),
        ] {
            let props = serde_json::json!({"picture":{"type":"scenetexture","value":value}});
            assert!(
                super::texture_names(&material, &props)
                    .unwrap_err()
                    .feature
                    .starts_with("scene_texture")
            );
        }
        // An undeclared key carries no value: the authored slots stay (decision `shaders/undeclared-usertextures-keep-own`).
        assert_eq!(
            super::texture_names(&material, &serde_json::json!({})).unwrap(),
            std::collections::BTreeMap::from([(0, "original".into()), (2, "mask".into())])
        );
        assert_eq!(
            super::texture_names(&serde_json::json!({"textures":["picture"]}), &props).unwrap()[&0],
            "picture",
            "ordinary literal stays literal even when same schema key exists"
        );
    }

    use super::*;
    use serde_json::json;
    use std::path::PathBuf;
    use std::time::{Duration, Instant};

    #[test]
    fn stock_flat_requires_both_stage_digests_and_no_includes() {
        let vertex = "shaders/renamed.vert";
        let fragment = "shaders/renamed.frag";
        let stamp = |path: &str, sha256: &str| SourceStamp {
            path: path.into(),
            sha256: sha256.into(),
            origin: "shared".into(),
            bytes: 0,
        };
        let mut stamps = BTreeMap::from([
            (vertex.into(), stamp(vertex, STOCK_FLAT_VERTEX_SHA256)),
            (fragment.into(), stamp(fragment, STOCK_FLAT_FRAGMENT_SHA256)),
        ]);
        with_real_stock_flat_stages(|| {
            assert!(is_stock_flat(&stamps, vertex, fragment), "exact stage pair");

            stamps.get_mut(fragment).unwrap().sha256 = digest(b"modified fragment");
            assert!(!is_stock_flat(&stamps, vertex, fragment), "modified stage");
            stamps.get_mut(fragment).unwrap().sha256 = STOCK_FLAT_FRAGMENT_SHA256.into();

            let include = "shaders/common.glsl";
            stamps.insert(include.into(), stamp(include, &digest(b"include")));
            assert!(!is_stock_flat(&stamps, vertex, fragment), "extra include");
            stamps.remove(include);

            stamps.get_mut(vertex).unwrap().origin = "project".into();
            stamps.get_mut(fragment).unwrap().origin = "package".into();
            assert!(
                is_stock_flat(&stamps, vertex, fragment),
                "stock bytes from other origins"
            );
        });
    }

    #[test]
    fn stock_flat_stage_override_is_scoped() {
        let vertex = "shaders/fixture.vert";
        let fragment = "shaders/fixture.frag";
        let stamps = |vertex_sha256: &str, fragment_sha256: &str| {
            [(vertex, vertex_sha256), (fragment, fragment_sha256)]
                .into_iter()
                .map(|(path, sha256)| {
                    (
                        path.into(),
                        SourceStamp {
                            path: path.into(),
                            sha256: sha256.into(),
                            origin: "shared".into(),
                            bytes: 0,
                        },
                    )
                })
                .collect()
        };
        let stock = stamps(STOCK_FLAT_VERTEX_SHA256, STOCK_FLAT_FRAGMENT_SHA256);
        let synthetic = stamps(&digest(b"v"), &digest(b"f"));

        with_stock_flat_stages(b"v", b"f", || {
            assert!(is_stock_flat(&synthetic, vertex, fragment));
            assert!(!is_stock_flat(&stock, vertex, fragment));

            let result = std::panic::catch_unwind(|| {
                with_stock_flat_stages(b"inner v", b"inner f", || panic!("unwind nested override"));
            });
            assert!(result.is_err());
            assert!(is_stock_flat(&synthetic, vertex, fragment));
        });

        with_real_stock_flat_stages(|| {
            assert!(is_stock_flat(&stock, vertex, fragment));
            assert!(!is_stock_flat(&synthetic, vertex, fragment));
        });
    }

    #[test]
    fn stock_flat_stage_override_is_visible_on_other_threads() {
        let vertex = "shaders/fixture.vert";
        let fragment = "shaders/fixture.frag";
        let stamps = |vertex_sha256: &str, fragment_sha256: &str| {
            [(vertex, vertex_sha256), (fragment, fragment_sha256)]
                .into_iter()
                .map(|(path, sha256)| {
                    (
                        path.into(),
                        SourceStamp {
                            path: path.into(),
                            sha256: sha256.into(),
                            origin: "shared".into(),
                            bytes: 0,
                        },
                    )
                })
                .collect()
        };
        let stock = stamps(STOCK_FLAT_VERTEX_SHA256, STOCK_FLAT_FRAGMENT_SHA256);
        let fixture = stamps(&digest(b"v"), &digest(b"f"));

        with_stock_flat_stages(b"v", b"f", || {
            std::thread::scope(|scope| {
                scope.spawn(|| {
                    assert!(
                        is_stock_flat(&fixture, vertex, fragment),
                        "the spawned thread must recognize the substituted pair"
                    );
                    assert!(
                        !is_stock_flat(&stock, vertex, fragment),
                        "the real pair is displaced during the override"
                    );
                });
            });
        });

        with_real_stock_flat_stages(|| {
            std::thread::scope(|scope| {
                scope.spawn(|| {
                    assert!(
                        is_stock_flat(&stock, vertex, fragment),
                        "the real pair is restored when the override ends"
                    );
                });
            });
        });
    }

    #[test]
    fn installed_stock_flat_matches_stage_digests() {
        let root = std::env::var_os("WLR_ASSETS_ROOT")
            .map(PathBuf::from)
            .or_else(|| {
                std::env::var_os("HOME").map(|home| {
                    PathBuf::from(home)
                        .join(".local/share/Steam/steamapps/common/wallpaper_engine/assets")
                })
            });
        let Some(root) = root else {
            eprintln!("skipping stock-flat digest check: WLR_ASSETS_ROOT and HOME are unset");
            return;
        };
        let [vertex, fragment] =
            ["shaders/flat.vert", "shaders/flat.frag"].map(|stage| std::fs::read(root.join(stage)));
        if [&vertex, &fragment].into_iter().any(
            |stage| matches!(stage, Err(error) if error.kind() == std::io::ErrorKind::NotFound),
        ) {
            eprintln!(
                "skipping stock-flat digest check: shader stages missing under {}",
                root.display()
            );
            return;
        }
        assert_eq!(
            digest(&vertex.expect("read shaders/flat.vert")),
            STOCK_FLAT_VERTEX_SHA256,
            "shaders/flat.vert"
        );
        assert_eq!(
            digest(&fragment.expect("read shaders/flat.frag")),
            STOCK_FLAT_FRAGMENT_SHA256,
            "shaders/flat.frag"
        );
    }

    struct Fixture(PathBuf);
    impl Fixture {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "wlr-authored-source-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            std::fs::create_dir_all(path.join("shaders")).unwrap();
            std::fs::write(
                path.join("effect.json"),
                br#"{"passes":[{"material":"material.json"}]}"#,
            )
            .unwrap();
            std::fs::write(
                path.join("shaders/original.vert"),
                b"attribute vec3 position; void main(){gl_Position=vec4(position,1.0);}",
            )
            .unwrap();
            std::fs::write(
                path.join("shaders/original.frag"),
                b"#include \"common.glsl\"\nvoid main(){gl_FragColor=vec4(original_color,1.0);}",
            )
            .unwrap();
            std::fs::write(
                path.join("shaders/common.glsl"),
                b"const vec3 original_color=vec3(0.2,0.4,0.7);",
            )
            .unwrap();
            Self(path)
        }
        fn material(&self, state: Value) {
            std::fs::write(self.0.join("material.json"),serde_json::to_vec(&json!({"passes":[{"shader":"original","textures":[null,null,"default-mask"],"blending":state}]})).unwrap()).unwrap();
        }
        fn assets(&self) -> Assets {
            Assets::open(&self.0, None, crate::Limits::default()).unwrap()
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    static NOT_CANCELLED: fn() -> bool = || false;
    fn options() -> SceneLoadOptions<'static> {
        SceneLoadOptions {
            shader_host: &crate::shader::worker::NoCompileHost,
            deadline: Instant::now() + Duration::from_secs(10),
            cancel: &NOT_CANCELLED,
        }
    }

    #[test]
    fn property_animation_constant_selection_uses_the_winning_wrapper() {
        let material = json!({
            "amount": {"value": 1, "animation": {"relative": true}},
            "scripted": {"value": 2, "animation": {}, "script": "export function update(value) { return value; }"},
            "static_override": {"value": 3, "animation": {}},
            "gain": {"value": 4, "script": "export function update(value) { return value; }"},
            "empty_script": {"value": 5, "animation": {}, "script": ""}
        });
        let instance = json!({
            "amount": {"value": 6, "animation": {"relative": false}},
            "static_override": 7,
            "gain": {"value": 8, "animation": {}}
        });
        let (animated, warnings) = crate::collect_warnings(|| {
            animated_constants(Some(&material), Some(&instance), "effect.json")
        });
        assert_eq!(
            animated,
            BTreeMap::from([
                ("amount".into(), json!({"relative": false})),
                ("empty_script".into(), json!({})),
                ("gain".into(), json!({})),
            ])
        );
        assert_eq!(
            scripted_constants(Some(&material), Some(&instance)),
            BTreeSet::from(["scripted".into()]),
        );
        assert_eq!(warnings.len(), 3, "{warnings:?}");
        for (key, reason) in [
            ("amount", "pass override replaces material"),
            ("static_override", "pass override replaces material"),
            ("scripted", "script owns property"),
        ] {
            assert!(
                warnings.iter().any(|warning| {
                    warning
                        .message
                        .contains(&format!("constantshadervalues.{key}: {reason}"))
                }),
                "{warnings:?}"
            );
        }
    }

    #[test]
    fn source_closure_preserves_sparse_overrides_and_detects_changed_include() {
        let root = Fixture::new();
        root.material(json!("normal"));
        let assets = root.assets();
        let options = options();
        let instance =
            json!({"file":"effect.json","passes":[{"textures":[null,null,"instance-mask"]}]});
        let source = load_effect(&assets, &instance, &json!({}), &options).unwrap();
        assert_eq!(source.material_textures.get(&2).unwrap(), "default-mask");
        assert_eq!(source.override_textures.get(&2).unwrap(), "instance-mask");
        assert!(!source.override_textures.contains_key(&1));
        assert!(source.fragment.contains("original_color=vec3"));
        assert_eq!(source.closure.len(), 5);
        std::fs::write(
            root.0.join("shaders/common.glsl"),
            b"const vec3 original_color=vec3(0.9);",
        )
        .unwrap();
        assert!(verify_closure(&assets, &source.closure, &options).is_err());
    }

    #[test]
    fn malformed_state_and_recursive_include_are_explicit_source_failures() {
        let root = Fixture::new();
        let options = options();
        let instance = json!({"file":"effect.json","passes":[{}]});
        root.material(json!(17));
        assert_eq!(
            load_effect(&root.assets(), &instance, &json!({}), &options)
                .unwrap_err()
                .feature,
            "material_state_type"
        );
        root.material(json!("normal"));
        std::fs::write(
            root.0.join("shaders/common.glsl"),
            b"#include \"common.glsl\"",
        )
        .unwrap();
        assert_eq!(
            load_effect(&root.assets(), &instance, &json!({}), &options)
                .unwrap_err()
                .feature,
            "include_cycle"
        );
        let cancelled = SceneLoadOptions {
            cancel: &(|| true),
            ..options
        };
        assert_eq!(
            load_effect(&root.assets(), &instance, &json!({}), &cancelled)
                .unwrap_err()
                .feature,
            "cancelled"
        );
    }

    #[test]
    fn base_source_has_no_effect_or_placeholder_texture_dependency() {
        let root = Fixture::new();
        std::fs::remove_file(root.0.join("effect.json")).unwrap();
        std::fs::write(
            root.0.join("material.json"),
            serde_json::to_vec(&json!({"passes":[{
                "shader":"original","blending":"translucent","textures":[],
                "constantshadervalues":{"original_gain":{"user":"gain","value":0.1}}
            }]}))
            .unwrap(),
        )
        .unwrap();
        let assets = root.assets();
        let options = options();
        let base = load_base(
            &assets,
            "material.json",
            &json!({"gain":{"value":0.625}}),
            &options,
        )
        .unwrap();
        assert_eq!(base.blend_mode, crate::BlendMode::Translucent);
        assert!(base.program.material_textures.is_empty());
        assert!(base.program.override_textures.is_empty());
        assert!(base.program.override_constants.is_empty());
        assert_eq!(
            base.program.material_constants["original_gain"],
            json!(0.625)
        );
        assert_eq!(base.program.closure.len(), 4);
        assert!(
            !base
                .program
                .closure
                .iter()
                .any(|stamp| stamp.path == "effect.json")
        );
        std::fs::write(
            root.0.join("shaders/common.glsl"),
            b"const vec3 original_color=vec3(0.8);",
        )
        .unwrap();
        assert!(verify_closure(&assets, &base.program.closure, &options).is_err());
    }

    #[test]
    fn base_source_rejects_malformed_and_nonempty_fbos_before_source_resolution() {
        let root = Fixture::new();
        for (fbos, feature) in [
            (json!({}), "material_state_type"),
            (json!([{"name":"output"}]), "base_graph"),
        ] {
            std::fs::write(
                root.0.join("material.json"),
                serde_json::to_vec(&json!({"fbos":fbos,"passes":[{"shader":"missing"}]})).unwrap(),
            )
            .unwrap();
            let error =
                load_base(&root.assets(), "material.json", &json!({}), &options()).unwrap_err();
            assert_eq!(error.feature, feature);
            assert!(error.detail.contains("material.json"));
            assert!(error.detail.contains("fbos"));
        }
    }

    #[test]
    fn base_material_state_preserves_uninterpreted_combos_and_constants() {
        let pass = json!({"combos":{"FUTURE_COMBO":3}, "constantshadervalues":{"future":7}});
        assert_eq!(
            base_material_state(&json!({}), &pass, "material.json").unwrap(),
            crate::BlendMode::Opaque
        );
        for (blend, expected) in [
            ("normal", crate::BlendMode::Opaque),
            ("translucent", crate::BlendMode::Translucent),
            ("additive", crate::BlendMode::Additive),
        ] {
            let pass = json!({"blending":blend,"depthtest":"disabled","depthwrite":"disabled","cullmode":"nocull"});
            assert_eq!(
                base_material_state(&json!({"fbos":[]}), &pass, "material.json").unwrap(),
                expected
            );
        }
    }

    #[test]
    fn base_source_rejects_graph_state_types_and_cancellation_before_source_resolution() {
        let root = Fixture::new();
        let options = options();
        for (pass, feature) in [
            (
                json!({"shader":"missing","blending":17}),
                "material_state_type",
            ),
            (
                json!({"shader":"missing","depthtest":true}),
                "material_state_type",
            ),
            (
                json!({"shader":"missing","depthwrite":"enabled"}),
                "material_state",
            ),
            (
                json!({"shader":"missing","target":"_rt_FullFrameBuffer"}),
                "base_graph",
            ),
        ] {
            std::fs::write(
                root.0.join("material.json"),
                serde_json::to_vec(&json!({"passes":[pass]})).unwrap(),
            )
            .unwrap();
            assert_eq!(
                load_base(&root.assets(), "material.json", &json!({}), &options)
                    .unwrap_err()
                    .feature,
                feature
            );
        }
        let cancelled = SceneLoadOptions {
            cancel: &(|| true),
            ..options
        };
        assert_eq!(
            load_base(&root.assets(), "missing.json", &json!({}), &cancelled)
                .unwrap_err()
                .feature,
            "cancelled"
        );
    }

    #[test]
    fn local_graph_keeps_sparse_pass_overrides_definition_bind_precedence_and_atomic_closure() {
        let root = Fixture::new();
        root.material(json!("normal"));
        std::fs::write(root.0.join("effect.json"),serde_json::to_vec(&json!({
            "fbos":[{"name":"A","format":"rgba_backbuffer","scale":4}],
            "passes":[{"material":"material.json","target":"A","bind":[{"name":"previous","index":0}]},
                      {"material":"material.json","bind":[{"name":"A","index":0},{"name":"previous","index":2}]}]
        })).unwrap()).unwrap();
        let instance = json!({"file":"effect.json","passes":[null,{"textures":[null,null,"_rt_scene_forbidden"],"combos":{"KERNEL":2}}]});
        let assets = root.assets();
        let options = options();
        let graph = load_local_effect(&assets, &instance, &json!({}), &options).unwrap();
        assert!(graph.local);
        assert_eq!(graph.draws.len(), 2);
        assert_eq!(graph.targets["A"], 4.);
        assert_eq!(graph.draws[0].target.as_deref(), Some("A"));
        assert_eq!(
            graph.draws[1].source.program.override_textures[&2],
            "previous"
        );
        assert_eq!(graph.draws[1].source.program.override_combos["KERNEL"], 2);
        assert!(graph.draws[0].source.program.override_combos.is_empty());
        assert_eq!(
            graph.draws[0].source.program.closure,
            graph.draws[1].source.program.closure
        );
        std::fs::write(
            root.0.join("shaders/common.glsl"),
            b"changed during local preparation",
        )
        .unwrap();
        assert!(verify_closure(&assets, &graph.draws[0].source.program.closure, &options).is_err());
    }

    #[test]
    fn local_graph_restores_material_texture_for_empty_property_override() {
        let root = Fixture::new();
        std::fs::write(
            root.0.join("material.json"),
            serde_json::to_vec(&json!({
                "passes": [{
                    "shader": "original",
                    "textures": [null, "util/white"],
                    "usertextures": [null, "cover"]
                }]
            }))
            .unwrap(),
        )
        .unwrap();
        std::fs::write(
            root.0.join("shaders/original.frag"),
            b"uniform sampler2D g_Texture1;\n\
              void main() { gl_FragColor = texSample2D(g_Texture1, vec2(0.5)); }\n",
        )
        .unwrap();
        std::fs::write(
            root.0.join("effect.json"),
            serde_json::to_vec(&json!({
                "fbos": [{"name": "A"}],
                "passes": [
                    {"material": "material.json", "target": "A"},
                    {"material": "material.json", "bind": [{"name": "A", "index": 0}]}
                ]
            }))
            .unwrap(),
        )
        .unwrap();
        let props = json!({
            "cover": {"type": "scenetexture", "value": "files/cover.png"},
            "picture": {"type": "scenetexture", "value": ""}
        });
        let assets = root.assets();
        let options = options();
        let instance = json!({
            "file": "effect.json",
            "passes": [{"usertextures": [null, "picture"]}]
        });
        let graph = load_local_effect(&assets, &instance, &props, &options).unwrap();
        let cleared = &graph.draws[0].source.program;
        assert_eq!(cleared.material_textures[&1], "util/white");
        assert!(!cleared.override_textures.contains_key(&1));
        let inherited = &graph.draws[1].source.program;
        assert_eq!(inherited.material_textures[&1], "files/cover.png");

        let instance = json!({
            "file": "effect.json",
            "passes": [{"textures": [null, "instance"], "usertextures": [null, "picture"]}]
        });
        let graph = load_local_effect(&assets, &instance, &props, &options).unwrap();
        let overridden = &graph.draws[0].source.program;
        assert_eq!(overridden.material_textures[&1], "util/white");
        assert_eq!(overridden.override_textures[&1], "instance");
    }

    #[test]
    fn local_graph_defaults_omitted_target_scale_and_format() {
        // Built-in blurprecise declares `_rt_FullCompoBuffer1` without `scale`.
        let root = Fixture::new();
        root.material(json!("normal"));
        std::fs::write(
            root.0.join("effect.json"),
            serde_json::to_vec(&json!({
                "fbos":[{"name":"A","format":"rgba_backbuffer"},{"name":"B"}],
                "passes":[{"material":"material.json","target":"A"},
                          {"material":"material.json","target":"B","bind":[{"name":"A","index":0}]},
                          {"material":"material.json","bind":[{"name":"B","index":0}]}]
            }))
            .unwrap(),
        )
        .unwrap();
        let graph = load_local_effect(
            &root.assets(),
            &json!({"file":"effect.json","passes":[]}),
            &json!({}),
            &options(),
        )
        .unwrap();
        assert_eq!(graph.targets["A"], 1.);
        assert_eq!(graph.targets["B"], 1.);
    }
    #[test]
    fn local_graph_rejects_bad_target_metadata_and_operations_before_shader_worker() {
        let root = Fixture::new();
        root.material(json!("normal"));
        let options = options();
        for (graph, feature) in [
            (
                json!({"fbos":[{"name":"A","format":"hdr","scale":2}],"passes":[{"material":"missing"}]}),
                "local_target_format",
            ),
            (
                json!({"fbos":[{"name":"A","format":"rgba8888","scale":0}],"passes":[{"material":"missing"}]}),
                "local_target_scale",
            ),
            (
                json!({"fbos":[{"name":"A","format":"rgba8888","scale":1},{"name":"A","format":"rgba8888","scale":1}],"passes":[{"material":"missing"}]}),
                "local_target_duplicate",
            ),
            (
                json!({"passes":[{"material":"missing","target":"unknown"}]}),
                "local_target_unknown",
            ),
            (
                json!({"passes":[{"material":"missing","command":"copy"},{"material":"missing"}]}),
                "effect_draw_operation",
            ),
            (json!({"passes":[]}), "effect_draw_count"),
        ] {
            std::fs::write(
                root.0.join("effect.json"),
                serde_json::to_vec(&graph).unwrap(),
            )
            .unwrap();
            let result = load_local_effect(
                &root.assets(),
                &json!({"file":"effect.json","passes":[]}),
                &json!({}),
                &options,
            );
            let error = match result {
                Ok(_) => panic!("malformed local graph admitted"),
                Err(error) => error,
            };
            assert_eq!(error.feature, feature);
        }
    }

    #[test]
    fn undefined_user_constant_keeps_material_value_with_warning() {
        let props = serde_json::json!({"speed":{"type":"slider","value":3}});
        let value = serde_json::json!({
            "bound":{"user":"speed","value":1},
            "orphan":{"user":"newproperty4","value":0.5},
            "plain":2
        });
        let (constants, warnings) =
            crate::collect_warnings(|| super::constants(Some(&value), &props));
        let constants = constants.unwrap();
        assert_eq!(constants["bound"], 3);
        assert_eq!(constants["orphan"], 0.5);
        assert_eq!(constants["plain"], 2);
        assert_eq!(warnings.len(), 1);
        assert_eq!(warnings[0].asset, "orphan");
        assert!(warnings[0].message.contains("newproperty4"));
        let no_default = serde_json::json!({"orphan":{"user":"newproperty4"}});
        let (result, _) = crate::collect_warnings(|| super::constants(Some(&no_default), &props));
        assert_eq!(result.unwrap_err().feature, "constant_default");
    }

    #[test]
    fn nested_constant_script_is_inert_for_a_combo_disabled_uniform() {
        use crate::shader::{frontend, model::ConstantValue};

        let authored =
            json!({"gain": {"value": {"user": "speed", "script": "return 2;", "value": 1}}});
        let props = json!({"speed": {"value": 3}});
        let mut source = SourceProgram {
            label: "nested-script".into(),
            vertex: "void main() { gl_Position = vec4(0.0); }".into(),
            fragment: r#"
#if USE_GAIN
uniform float u_Gain; // {"material":"gain"}
void main() { gl_FragColor = vec4(u_Gain); }
#else
void main() { gl_FragColor = vec4(1.0); }
#endif
"#
            .into(),
            material_constants: constants(Some(&authored), &props).unwrap(),
            override_constants: BTreeMap::new(),
            material_combos: BTreeMap::from([("USE_GAIN".into(), 0)]),
            override_combos: BTreeMap::new(),
            material_textures: BTreeMap::new(),
            override_textures: BTreeMap::new(),
            closure: Vec::new(),
            scripted_constants: scripted_constants(Some(&authored), None),
        };
        assert!(source.scripted_constants.is_empty());
        let pipeline = frontend::prepare(&source).unwrap();
        assert!(pipeline.uniform_blocks.is_empty());

        source.material_combos.insert("USE_GAIN".into(), 1);
        let error = frontend::prepare(&source).unwrap_err();
        assert_eq!(error.feature, "constant_nested_script");
        assert_eq!(error.detail, "gain");

        source.override_constants.insert("gain".into(), json!(0.5));
        let pipeline = frontend::prepare(&source).unwrap();
        assert_eq!(
            pipeline.uniform_blocks[0].fields[0].value,
            Some(ConstantValue::Float(0.5))
        );

        let nested_script = source.material_constants.remove("gain").unwrap();
        source
            .material_constants
            .insert("undeclared".into(), nested_script);
        let error = frontend::prepare(&source).unwrap_err();
        assert_eq!(error.feature, "constant_nested_script");
        assert_eq!(error.detail, "undeclared");
    }
}
