//! Bounded project/package/shared source loading. Authored sources remain private inputs.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::Read;
use std::path::{Component, Path};
use std::time::Instant;

use rustix::fs::{Mode, OFlags, ResolveFlags};
use rustix::io::Errno;
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::model::{SourceProgram, SourceStamp, SpikeError};

pub const STAGE_BYTES: usize = 1 << 20;
const JSON_BYTES: usize = 4 << 20;
const PACKAGE_BYTES: usize = 256 << 20;
const FILES: usize = 64;
const DEPTH: usize = 16;

pub fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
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

fn open_root(path: &Path) -> Result<File, SpikeError> {
    rustix::fs::open(
        path,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC | OFlags::NONBLOCK,
        Mode::empty(),
    )
    .map(File::from)
    .map_err(|e| err("root_open", e.to_string()))
}

fn loose(root: &File, name: &str, limit: usize) -> Result<Option<Vec<u8>>, SpikeError> {
    validate_path(name)?;
    let fd = match rustix::fs::openat2(
        root,
        name,
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NONBLOCK,
        Mode::empty(),
        ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_MAGICLINKS,
    ) {
        Ok(fd) => fd,
        Err(Errno::NOENT) => return Ok(None),
        Err(e) => return Err(err("asset_openat2", format!("{name}: {e}"))),
    };
    let file = File::from(fd);
    let meta = file
        .metadata()
        .map_err(|e| err("asset_metadata", e.to_string()))?;
    if !meta.is_file() || meta.len() > limit as u64 {
        return Err(err("asset_bytes", name));
    }
    let mut bytes = Vec::new();
    file.take(limit as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| err("asset_read", e.to_string()))?;
    if bytes.len() > limit {
        return Err(err("asset_grew", name));
    }
    Ok(Some(bytes))
}

struct TableReader<'a> {
    bytes: &'a [u8],
    pos: usize,
}
impl<'a> TableReader<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8], SpikeError> {
        let end = self
            .pos
            .checked_add(n)
            .ok_or_else(|| err("pkg_overflow", "offset"))?;
        let b = self
            .bytes
            .get(self.pos..end)
            .ok_or_else(|| err("pkg_truncated", self.pos.to_string()))?;
        self.pos = end;
        Ok(b)
    }
    fn u32(&mut self) -> Result<u32, SpikeError> {
        let b = self.take(4)?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }
    fn string(&mut self) -> Result<&'a str, SpikeError> {
        let n = self.u32()? as usize;
        if n > 1024 {
            return Err(err("pkg_name_bytes", n.to_string()));
        }
        std::str::from_utf8(self.take(n)?).map_err(|e| err("pkg_utf8", e.to_string()))
    }
}

struct Package {
    bytes: Vec<u8>,
    entries: BTreeMap<String, std::ops::Range<usize>>,
}
impl Package {
    fn parse(bytes: Vec<u8>) -> Result<Self, SpikeError> {
        if bytes.len() > PACKAGE_BYTES {
            return Err(err("pkg_bytes", "256 MiB"));
        }
        let mut r = TableReader {
            bytes: &bytes,
            pos: 0,
        };
        if !r
            .string()?
            .strip_prefix("PKGV")
            .is_some_and(|s| s.len() == 4 && s.bytes().all(|b| b.is_ascii_digit()))
        {
            return Err(err("pkg_family", "expected PKGV + four ASCII digits"));
        }
        let n = r.u32()?;
        if n > 16384 {
            return Err(err("pkg_count", n.to_string()));
        }
        let mut entries = BTreeMap::new();
        for _ in 0..n {
            let name = r.string()?.to_owned();
            validate_path(&name)?;
            let off = r.u32()? as usize;
            let len = r.u32()? as usize;
            if len > 64 << 20 {
                return Err(err("pkg_asset_bytes", name));
            }
            let end = off
                .checked_add(len)
                .ok_or_else(|| err("pkg_overflow", &name))?;
            if entries.insert(name, off..end).is_some() {
                return Err(err("pkg_duplicate", "duplicate path"));
            }
        }
        for (name, range) in &mut entries {
            range.start = range
                .start
                .checked_add(r.pos)
                .ok_or_else(|| err("pkg_overflow", name))?;
            range.end = range
                .end
                .checked_add(r.pos)
                .ok_or_else(|| err("pkg_overflow", name))?;
            if range.end > bytes.len() {
                return Err(err("pkg_range", name));
            }
        }
        Ok(Self { bytes, entries })
    }
}

pub struct Sources {
    project: File,
    shared: Option<File>,
    package: Option<Package>,
    stamps: BTreeMap<String, SourceStamp>,
    deadline: Instant,
}

impl Sources {
    pub fn open(
        project: &Path,
        shared: Option<&Path>,
        deadline: Instant,
    ) -> Result<Self, SpikeError> {
        let project = open_root(project)?;
        let shared = shared.map(open_root).transpose()?;
        let package = loose(&project, "scene.pkg", PACKAGE_BYTES)?
            .map(Package::parse)
            .transpose()?;
        let mut result = Self {
            project,
            shared,
            package,
            stamps: BTreeMap::new(),
            deadline,
        };
        if let Some(package) = &result.package {
            result.stamps.insert(
                "scene.pkg".into(),
                SourceStamp {
                    path: "scene.pkg".into(),
                    origin: "project".into(),
                    sha256: digest(&package.bytes),
                    bytes: package.bytes.len(),
                },
            );
        }
        Ok(result)
    }

    fn check_deadline(&self) -> Result<(), SpikeError> {
        if Instant::now() >= self.deadline {
            return Err(err("job_deadline", "source loading exceeded job deadline"));
        }
        Ok(())
    }

    fn bytes(&self, name: &str, limit: usize) -> Result<(Vec<u8>, &'static str), SpikeError> {
        self.check_deadline()?;
        validate_path(name)?;
        if let Some(b) = loose(&self.project, name, limit)? {
            return Ok((b, "project"));
        }
        if let Some(p) = &self.package
            && let Some(range) = p.entries.get(name)
        {
            if range.len() > limit {
                return Err(err("asset_bytes", name));
            }
            return Ok((p.bytes[range.clone()].to_vec(), "package"));
        }
        if let Some(root) = &self.shared
            && let Some(b) = loose(root, name, limit)?
        {
            return Ok((b, "shared"));
        }
        Err(err("asset_missing", name))
    }

    fn read(&mut self, name: &str, limit: usize) -> Result<String, SpikeError> {
        let (bytes, origin) = self.bytes(name, limit)?;
        let stamp = SourceStamp {
            path: name.into(),
            origin: origin.into(),
            sha256: digest(&bytes),
            bytes: bytes.len(),
        };
        if let Some(prior) = self.stamps.get(name)
            && prior != &stamp
        {
            return Err(err("source_changed", name));
        }
        if !self.stamps.contains_key(name) && self.stamps.len() >= FILES {
            return Err(err("closure_files", "64 files including JSON/package"));
        }
        self.stamps.insert(name.into(), stamp);
        String::from_utf8(bytes).map_err(|e| err("source_utf8", e.to_string()))
    }

    pub fn json(&mut self, name: &str) -> Result<Value, SpikeError> {
        serde_json::from_str(&self.read(name, JSON_BYTES)?)
            .map_err(|e| err("json", format!("{name}: {e}")))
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

    pub fn verify(&self) -> Result<(), SpikeError> {
        for (name, stamp) in &self.stamps {
            let limit = if name == "scene.pkg" {
                PACKAGE_BYTES
            } else {
                JSON_BYTES
            };
            let (bytes, origin) = self.bytes(name, limit)?;
            if origin != stamp.origin || digest(&bytes) != stamp.sha256 {
                return Err(err("source_changed", name));
            }
        }
        Ok(())
    }

    pub fn stamps(&self) -> Vec<SourceStamp> {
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
            let v = if let Some(obj) = v.as_object() {
                if obj.get("script").is_some_and(|x| !x.is_null()) {
                    return Err(err("constant_script", k));
                }
                if let Some(user) = obj.get("user") {
                    let user = user
                        .as_str()
                        .ok_or_else(|| err("conditional_user_binding", k))?;
                    props
                        .get(user)
                        .and_then(|v| v.get("value"))
                        .ok_or_else(|| err("missing_user_property", k))?
                } else {
                    obj.get("value").ok_or_else(|| err("constant_default", k))?
                }
            } else {
                v
            };
            if !v.is_number() && !v.is_string() {
                return Err(err("constant_value_type", k));
            }
            Ok((k.clone(), v.clone()))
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

pub fn load_effect_at(
    sources: &mut Sources,
    effect_file: &str,
    label: &str,
    object_index: usize,
    effect_index: usize,
) -> Result<SourceProgram, SpikeError> {
    let project = sources.json("project.json")?;
    if project
        .get("type")
        .and_then(Value::as_str)
        .is_none_or(|s| !s.eq_ignore_ascii_case("scene"))
    {
        return Err(err("project_type", "scene required"));
    }
    let scene = sources.json(string(&project, "file")?)?;
    let props = &project["general"]["properties"];
    let objects = list(&scene, "objects")?;
    if objects.len() > 4096 {
        return Err(err("object_count", "4096"));
    }
    let object = objects
        .get(object_index)
        .ok_or_else(|| err("object_index", object_index.to_string()))?;
    let effects = list(object, "effects")?;
    if effects.len() > 32 {
        return Err(err("effect_count", "32 per object"));
    }
    let instance = effects
        .get(effect_index)
        .ok_or_else(|| err("effect_index", effect_index.to_string()))?;
    if instance.get("file").and_then(Value::as_str) != Some(effect_file) {
        return Err(err("effect_selector_mismatch", effect_file));
    }
    let definition = sources.json(effect_file)?;
    let passes = list(&definition, "passes")?;
    if passes.len() != 1
        || definition
            .get("fbos")
            .is_some_and(|v| v.as_array().is_none_or(|v| !v.is_empty()))
    {
        return Err(err(
            "effect_graph",
            "spike accepts one pass without targets/FBOs",
        ));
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
    let material = sources.json(string(&passes[0], "material")?)?;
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
        let value = match pass.get(key) {
            None => default,
            Some(value) => value
                .as_str()
                .ok_or_else(|| err("material_state_type", format!("{key}: expected string")))?,
        };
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
    let mut material_textures = textures(pass.get("textures"))?;
    material_textures.extend(textures(pass.get("usertextures"))?);
    let mut override_textures = textures(over.get("textures"))?;
    override_textures.extend(textures(over.get("usertextures"))?);
    sources.verify()?;
    Ok(SourceProgram {
        label: label.into(),
        vertex,
        fragment,
        material_constants: constants(pass.get("constantshadervalues"), props)?,
        override_constants: constants(over.get("constantshadervalues"), props)?,
        material_combos: combos(pass.get("combos"))?,
        override_combos: combos(over.get("combos"))?,
        material_textures,
        override_textures,
        closure: sources.stamps(),
    })
}
