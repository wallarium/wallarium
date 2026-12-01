//! One bounded semantic frontend, independent of both compiler routes.
//!
//! cpp expansion uses the same small BSD-licensed pp-rs implementation as Naga's
//! GLSL lexer. shaderc preprocessing is not used to produce route A's input.

use std::collections::{BTreeMap, BTreeSet};

use pp_rs::pp::Preprocessor;
use pp_rs::token::{Punct, TokenValue};
use regex::Regex;
use serde_json::Value;

use crate::input::{STAGE_BYTES, digest, lexical_line, validate_path};
use crate::model::*;

fn err(feature: &str, detail: impl Into<String>) -> SpikeError {
    SpikeError::new("frontend", feature, detail)
}
fn regex(pattern: &str) -> Regex {
    Regex::new(pattern).expect("static frontend regex is valid")
}

const HEADER: &str = r#"
#define mul(x,y) ((y)*(x))
#define lerp mix
#define frac fract
#define CAST2(x) (vec2(x))
#define CAST3(x) (vec3(x))
#define CAST4(x) (vec4(x))
#define CAST3X3(x) (mat3(x))
#define float2 vec2
#define float3 vec3
#define float4 vec4
#define int2 ivec2
#define int3 ivec3
#define int4 ivec4
#define saturate(x) (clamp(x,0.0,1.0))
#define texSample2D texture
#define texSample2DLod textureLod
#define log10(x) (log2(x)*0.301029995663981)
#define atan2 atan
#define fmod(x,y) ((x)-(y)*trunc((x)/(y)))
#define ddx dFdx
#define ddy(x) dFdy(-(x))
#define GLSL 1
"#;

#[derive(Debug, Clone)]
struct Metadata {
    name: Option<String>,
    ty: Option<String>,
    data: Value,
}
#[derive(Debug, Clone)]
struct Declaration {
    storage: String,
    name: String,
    ty: String,
    len: u32,
}
struct ParsedStage {
    code: String,
    declarations: Vec<Declaration>,
    metadata: Vec<Metadata>,
}

fn identifier(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value
            .bytes()
            .enumerate()
            .all(|(i, b)| b == b'_' || b.is_ascii_alphabetic() || i > 0 && b.is_ascii_digit())
}
fn value_type(name: &str) -> Result<ValueType, SpikeError> {
    match name {
        "float" => Ok(ValueType::Float),
        "int" => Ok(ValueType::Int),
        "vec2" => Ok(ValueType::Vec2),
        "vec3" => Ok(ValueType::Vec3),
        "vec4" => Ok(ValueType::Vec4),
        "mat3" => Ok(ValueType::Mat3),
        "mat4" => Ok(ValueType::Mat4),
        _ => Err(err("declaration_type", name)),
    }
}

fn metadata(source: &str) -> Result<(String, Vec<Metadata>), SpikeError> {
    let uniform = regex(r"\buniform\s+(\w+)\s+(\w+)");
    let mut text = String::new();
    let mut result = Vec::new();
    let mut in_block = false;
    for line in source.lines() {
        let (decl, comment) = lexical_line(line, &mut in_block);
        if decl.trim_start().starts_with("#require") {
            return Err(err("require_capability", decl.trim()));
        }
        if decl.trim_start().starts_with("#include") {
            return Err(err(
                "unexpanded_include",
                "input closure must expand includes",
            ));
        }
        if decl.trim_start().starts_with("#version") {
            continue;
        }
        text.push_str(line);
        text.push('\n');
        let Some(comment) = comment else {
            continue;
        };
        let Some(start) = comment.find('{') else {
            continue;
        };
        let data: Value = match serde_json::from_str(&comment[start..]) {
            Ok(v) => v,
            Err(_) => continue,
        };
        if !data.is_object() {
            continue;
        }
        let cap = uniform.captures(&decl);
        if cap.is_none() && data.get("combo").is_none() {
            continue;
        }
        if result.len() >= 512 {
            return Err(err("metadata_count", "512"));
        }
        let marker = format!("int _we_meta_{};\n", result.len());
        text.push_str(&marker);
        result.push(Metadata {
            name: cap.as_ref().map(|c| c[2].into()),
            ty: cap.as_ref().map(|c| c[1].into()),
            data,
        });
    }
    if text.len() > 2 * STAGE_BYTES {
        return Err(err("metadata_stage_bytes", "annotated stage too large"));
    }
    Ok((text, result))
}

fn punct(p: Punct) -> &'static str {
    match p {
        Punct::AddAssign => "+=",
        Punct::SubAssign => "-=",
        Punct::MulAssign => "*=",
        Punct::DivAssign => "/=",
        Punct::ModAssign => "%=",
        Punct::LeftShiftAssign => "<<=",
        Punct::RightShiftAssign => ">>=",
        Punct::AndAssign => "&=",
        Punct::XorAssign => "^=",
        Punct::OrAssign => "|=",
        Punct::Increment => "++",
        Punct::Decrement => "--",
        Punct::LogicalAnd => "&&",
        Punct::LogicalOr => "||",
        Punct::LogicalXor => "^^",
        Punct::LessEqual => "<=",
        Punct::GreaterEqual => ">=",
        Punct::EqualEqual => "==",
        Punct::NotEqual => "!=",
        Punct::LeftShift => "<<",
        Punct::RightShift => ">>",
        Punct::LeftBrace => "{",
        Punct::RightBrace => "}",
        Punct::LeftParen => "(",
        Punct::RightParen => ")",
        Punct::LeftBracket => "[",
        Punct::RightBracket => "]",
        Punct::LeftAngle => "<",
        Punct::RightAngle => ">",
        Punct::Semicolon => ";",
        Punct::Comma => ",",
        Punct::Colon => ":",
        Punct::Dot => ".",
        Punct::Equal => "=",
        Punct::Bang => "!",
        Punct::Minus => "-",
        Punct::Tilde => "~",
        Punct::Plus => "+",
        Punct::Star => "*",
        Punct::Slash => "/",
        Punct::Percent => "%",
        Punct::Pipe => "|",
        Punct::Caret => "^",
        Punct::Ampersand => "&",
        Punct::Question => "?",
    }
}

fn preprocess(
    source: &str,
    definitions: &BTreeMap<String, i32>,
    metas: Vec<Metadata>,
) -> Result<ParsedStage, SpikeError> {
    let mut header = HEADER.to_owned();
    for (name, value) in definitions {
        if !identifier(name) {
            return Err(err("combo_identifier", name));
        }
        header.push_str(&format!("#define {name} {value}\n"));
    }
    header.push_str(source);
    let pp = Preprocessor::new(&header);
    let mut output = String::new();
    let mut count = 0usize;
    for token in pp {
        count += 1;
        if count > 262_144 {
            return Err(err("preprocessed_tokens", "262144"));
        }
        let token = token.map_err(|(e, loc)| {
            err(
                "preprocessor",
                format!("{e:?} at {}..{}", loc.start, loc.end),
            )
        })?;
        let text = match token.value {
            TokenValue::Ident(v) => v,
            TokenValue::Integer(v) => {
                if v.width != 32 {
                    return Err(err("integer_width", v.width.to_string()));
                }
                format!("{}{}", v.value, if v.signed { "" } else { "u" })
            }
            TokenValue::Float(v) => {
                if v.width != 32 || !v.value.is_finite() {
                    return Err(err("float_width_or_range", "finite f32 required"));
                }
                format!("{:?}", v.value)
            }
            TokenValue::Punct(p) => punct(p).into(),
            TokenValue::Version(_) => {
                return Err(err(
                    "unexpected_version",
                    "source version must be normalized once",
                ));
            }
            TokenValue::Extension(_) => {
                return Err(err(
                    "extension_capability",
                    "extension directives require explicit admission",
                ));
            }
            TokenValue::Pragma(_) => {
                return Err(err(
                    "pragma_capability",
                    "pragma directives require explicit admission",
                ));
            }
        };
        if output
            .len()
            .checked_add(text.len() + 1)
            .is_none_or(|n| n > STAGE_BYTES)
        {
            return Err(err("expanded_stage_bytes", "1 MiB after preprocessing"));
        }
        output.push_str(&text);
        output.push(' ');
    }
    let marker = regex(r"int\s+_we_meta_(\d+)\s*;");
    let mut active_metadata = Vec::new();
    for c in marker.captures_iter(&output) {
        let index: usize = c[1].parse().map_err(|_| err("metadata_marker", "index"))?;
        active_metadata.push(
            metas
                .get(index)
                .ok_or_else(|| err("metadata_marker", "out of range"))?
                .clone(),
        );
    }
    let output = marker.replace_all(&output, "").into_owned();
    let declaration =
        regex(r"\b(uniform|attribute|varying)\s+(\w+)\s+(\w+)\s*(?:\[\s*(\d+)\s*\])?\s*;");
    let mut declarations = Vec::new();
    let mut names = BTreeSet::new();
    for c in declaration.captures_iter(&output) {
        if declarations.len() >= 128 {
            return Err(err("declaration_count", "128"));
        }
        let len = c.get(4).map_or(Ok(1), |v| {
            v.as_str()
                .parse::<u32>()
                .map_err(|_| err("array_length", "u32"))
        })?;
        if c.get(4).is_some() && len == 1 {
            return Err(err(
                "single_element_array",
                "plain-value and [1] layout must not be conflated",
            ));
        }
        if len == 0 || len > 64 || !identifier(&c[3]) {
            return Err(err("declaration_bounds", &c[3]));
        }
        if !names.insert(c[3].to_string()) {
            return Err(err("duplicate_active_declaration", &c[3]));
        }
        declarations.push(Declaration {
            storage: c[1].into(),
            ty: c[2].into(),
            name: c[3].into(),
            len,
        });
    }
    let code = declaration.replace_all(&output, "").into_owned();
    if regex(r"\b(uniform|attribute|varying)\b").is_match(&code) {
        return Err(err(
            "declaration_syntax",
            "unsupported declaration or qualifier",
        ));
    }
    Ok(ParsedStage {
        code,
        declarations,
        metadata: active_metadata,
    })
}

fn discover(
    metas: &[Metadata],
    explicit: &BTreeMap<String, i32>,
    textures: &BTreeMap<u32, String>,
) -> Result<BTreeMap<String, i32>, SpikeError> {
    let mut found = BTreeMap::new();
    for meta in metas {
        let Some(combo) = meta.data.get("combo").and_then(Value::as_str) else {
            continue;
        };
        if !identifier(combo) {
            return Err(err("combo_identifier", combo));
        }
        let combo = combo.to_ascii_uppercase();
        if explicit.contains_key(&combo) {
            continue;
        }
        let value = if meta.ty.as_deref() == Some("sampler2D") {
            let slot = sampler_slot(meta.name.as_deref().unwrap_or(""))?;
            if !textures.contains_key(&slot) {
                continue;
            }
            1
        } else {
            meta.data
                .get("default")
                .and_then(Value::as_i64)
                .and_then(|n| i32::try_from(n).ok())
                .ok_or_else(|| err("combo_default", combo.clone()))?
        };
        if let Some(previous) = found.insert(combo.clone(), value)
            && previous != value
        {
            return Err(err("combo_default_conflict", combo));
        }
    }
    Ok(found)
}

fn sampler_slot(name: &str) -> Result<u32, SpikeError> {
    name.strip_prefix("g_Texture")
        .and_then(|v| v.parse::<u32>().ok())
        .filter(|v| *v < 8)
        .ok_or_else(|| err("sampler_name_slot", name))
}
fn align(value: u32, alignment: u32) -> u32 {
    value.div_ceil(alignment) * alignment
}
fn layout(ty: ValueType, len: u32) -> (u32, u32, u32) {
    let (alignment, size) = match ty {
        ValueType::Float | ValueType::Int => (4, 4),
        ValueType::Vec2 => (8, 8),
        ValueType::Vec3 => (16, 12),
        ValueType::Vec4 => (16, 16),
        ValueType::Mat3 => (16, 48),
        ValueType::Mat4 => (16, 64),
    };
    if len > 1 {
        let stride = align(size, 16);
        (16, stride * len, stride)
    } else {
        (alignment, size, size)
    }
}
fn constant(value: &Value, ty: ValueType, len: u32) -> Result<ConstantValue, SpikeError> {
    if ty == ValueType::Int && len == 1 {
        return value
            .as_i64()
            .and_then(|n| i32::try_from(n).ok())
            .map(ConstantValue::Int)
            .ok_or_else(|| err("constant_type", "expected exact i32"));
    }
    let values: Vec<f32> = if let Some(s) = value.as_str() {
        if s.len() > 4096 {
            return Err(err("constant_bytes", "4096"));
        }
        s.split_whitespace()
            .map(|p| {
                p.parse::<f32>()
                    .map_err(|_| err("constant_number", "vector number"))
            })
            .collect::<Result<_, _>>()?
    } else if let Some(n) = value.as_f64() {
        vec![n as f32]
    } else {
        return Err(err(
            "constant_type",
            "number or numeric vector string required",
        ));
    };
    if values.len() != ty.components() * len as usize
        || values.iter().any(|v| !v.is_finite() || v.abs() > 1.0e8)
    {
        return Err(err("constant_arity_or_range", format!("{:?}[{len}]", ty)));
    }
    Ok(if ty == ValueType::Float && len == 1 {
        ConstantValue::Float(values[0])
    } else {
        ConstantValue::Floats(values)
    })
}

fn metadata_for<'a>(
    stage: &'a ParsedStage,
    decl: &Declaration,
) -> Result<Option<&'a Metadata>, SpikeError> {
    let matches: Vec<_> = stage
        .metadata
        .iter()
        .filter(|m| m.name.as_deref() == Some(&decl.name) && m.ty.as_deref() == Some(&decl.ty))
        .collect();
    if matches.len() > 1 {
        return Err(err("ambiguous_metadata", &decl.name));
    }
    Ok(matches.into_iter().next())
}

fn uniform_block(
    stage: Stage,
    parsed: &ParsedStage,
    source: &SourceProgram,
    bound: &mut BTreeSet<String>,
) -> Result<UniformBlock, SpikeError> {
    let mut offset = 0;
    let mut fields = Vec::new();
    for d in parsed
        .declarations
        .iter()
        .filter(|d| d.storage == "uniform" && d.ty != "sampler2D")
    {
        let ty = value_type(&d.ty)?;
        let (alignment, size, _) = layout(ty, d.len);
        offset = align(offset, alignment);
        let meta = metadata_for(parsed, d)?;
        let material = meta
            .and_then(|m| m.data.get("material"))
            .and_then(Value::as_str)
            .map(str::to_owned);
        let authored = material.as_ref().and_then(|key| {
            source
                .override_constants
                .get(key)
                .or_else(|| source.material_constants.get(key))
        });
        let raw = authored.or_else(|| meta.and_then(|m| m.data.get("default")));
        if authored.is_some()
            && let Some(key) = &material
        {
            bound.insert(key.clone());
        }
        let value = raw.map(|v| constant(v, ty, d.len)).transpose()?;
        fields.push(UniformField {
            name: d.name.clone(),
            ty,
            array_len: d.len,
            offset,
            material,
            value,
        });
        offset += size;
    }
    Ok(UniformBlock {
        stage,
        binding: if stage == Stage::Vertex { 0 } else { 1 },
        byte_len: align(offset, 16),
        fields,
    })
}

fn interface(decls: &[Declaration], storage: &str) -> Result<Vec<InterfaceVar>, SpikeError> {
    let mut vars = Vec::new();
    let mut location = 0;
    for d in decls.iter().filter(|d| d.storage == storage) {
        let ty = value_type(&d.ty)?;
        if location + ty.locations() * d.len > 32 {
            return Err(err("interface_locations", "32"));
        }
        vars.push(InterfaceVar {
            name: d.name.clone(),
            ty,
            array_len: d.len,
            location,
        });
        location += ty.locations() * d.len;
    }
    Ok(vars)
}
fn variable(v: &InterfaceVar, qualifier: &str) -> String {
    format!(
        "layout(location={}) {qualifier} {} {}{};\n",
        v.location,
        v.ty.glsl(),
        v.name,
        if v.array_len > 1 {
            format!("[{}]", v.array_len)
        } else {
            String::new()
        }
    )
}
fn flatten_interface(vars: &[InterfaceVar]) -> Result<Vec<InterfaceVar>, SpikeError> {
    let mut result = Vec::new();
    for v in vars {
        if matches!(v.ty, ValueType::Mat3 | ValueType::Mat4) {
            return Err(err("matrix_interface", "requires explicit column lowering"));
        }
        if v.array_len == 1 {
            result.push(v.clone());
        } else {
            for i in 0..v.array_len {
                result.push(InterfaceVar {
                    name: format!("_we_v_{}_{}", v.name, i),
                    ty: v.ty,
                    array_len: 1,
                    location: v.location + i,
                });
            }
        }
    }
    Ok(result)
}
fn normalize(
    parsed: &ParsedStage,
    stage: Stage,
    block: &UniformBlock,
    attributes: &[InterfaceVar],
    varyings: &[InterfaceVar],
    samplers: &[SamplerBinding],
) -> Result<String, SpikeError> {
    let mut code = parsed.code.clone();
    let mut prefix = String::from("#version 450\n");
    for d in parsed
        .declarations
        .iter()
        .filter(|d| d.storage == "varying" && d.len > 1)
    {
        let reference = regex(&format!(r"\b{}\s*\[\s*(\d+)\s*\]", regex::escape(&d.name)));
        for c in reference.captures_iter(&code) {
            if c[1]
                .parse::<u32>()
                .map_err(|_| err("varying_index", &d.name))?
                >= d.len
            {
                return Err(err("varying_index", &d.name));
            }
        }
        code = reference
            .replace_all(&code, |c: &regex::Captures<'_>| {
                format!("_we_v_{}_{}", d.name, &c[1])
            })
            .into_owned();
        if regex(&format!(r"\b{}\b", regex::escape(&d.name))).is_match(&code) {
            return Err(err("dynamic_interface_array_index", &d.name));
        }
    }
    if stage == Stage::Vertex {
        for var in attributes {
            prefix.push_str(&variable(var, "in"));
        }
    }
    for var in varyings {
        prefix.push_str(&variable(
            var,
            if stage == Stage::Vertex { "out" } else { "in" },
        ));
    }
    if stage == Stage::Fragment {
        prefix.push_str("layout(location=0) out vec4 _we_fragment_color;\n");
        code = regex(r"\bgl_FragColor\b")
            .replace_all(&code, "_we_fragment_color")
            .into_owned();
    }
    if !block.fields.is_empty() {
        prefix.push_str(&format!(
            "layout(set=0,binding={},std140) uniform {} {{\n",
            block.binding,
            if stage == Stage::Vertex {
                "WeVertex"
            } else {
                "WeFragment"
            }
        ));
        for f in &block.fields {
            prefix.push_str(&format!(
                "{} {}{};\n",
                f.ty.glsl(),
                f.name,
                if f.array_len > 1 {
                    format!("[{}]", f.array_len)
                } else {
                    String::new()
                }
            ));
        }
        prefix.push_str("};\n");
    }
    for sampler in samplers.iter().filter(|s| s.stages.contains(&stage)) {
        prefix.push_str(&format!("layout(set=0,binding={}) uniform texture2D _we_texture{};\nlayout(set=0,binding={}) uniform sampler _we_sampler{};\n",sampler.texture_binding,sampler.slot,sampler.sampler_binding,sampler.slot));
        let re = regex(&format!(r"\bg_Texture{}\b", sampler.slot));
        code = re
            .replace_all(
                &code,
                format!(
                    "sampler2D(_we_texture{},_we_sampler{})",
                    sampler.slot, sampler.slot
                ),
            )
            .into_owned();
    }
    // Direct per-vertex clip coordinates preserve both routes' semantics. No implicit
    // projection/UV/Y/depth patch is performed here; fixtures supply their matrix.
    prefix.push_str(&code);
    if prefix.len() > STAGE_BYTES {
        return Err(err("normalized_stage_bytes", "1 MiB"));
    }
    Ok(prefix)
}

pub fn prepare(source: &SourceProgram) -> Result<PipelineInput, SpikeError> {
    if source.vertex.len() > STAGE_BYTES
        || source.fragment.len() > STAGE_BYTES
        || source.closure.len() > 64
    {
        return Err(err("source_bounds", "stage or closure limit"));
    }
    if regex(r"\b_we_\w*").is_match(&source.vertex)
        || regex(r"\b_we_\w*").is_match(&source.fragment)
    {
        return Err(err(
            "reserved_identifier",
            "_we_ is reserved for explicit lowering",
        ));
    }
    let (vs, vm) = metadata(&source.vertex)?;
    let (fs, fm) = metadata(&source.fragment)?;
    let mut explicit = BTreeMap::new();
    for map in [&source.material_combos, &source.override_combos] {
        for (name, value) in map {
            if !identifier(name) {
                return Err(err("combo_identifier", name));
            }
            explicit.insert(name.to_ascii_uppercase(), *value);
        }
    }
    let mut textures = source.material_textures.clone();
    textures.extend(source.override_textures.clone());
    if textures.keys().any(|s| *s >= 8) {
        return Err(err("sampler_slots", "8"));
    }
    let mut discovered = discover(&vm, &explicit, &textures)?;
    for (name, value) in discover(&fm, &explicit, &textures)? {
        if let Some(previous) = discovered.insert(name.clone(), value)
            && previous != value
        {
            return Err(err("linked_combo_default_conflict", name));
        }
    }
    let mut definitions = discovered.clone();
    definitions.extend(explicit.clone());
    let vertex = preprocess(&vs, &definitions, vm)?;
    let fragment = preprocess(&fs, &definitions, fm)?;
    let attributes = interface(&vertex.declarations, "attribute")?;
    let varyings = interface(&vertex.declarations, "varying")?;
    let fragment_varyings = interface(&fragment.declarations, "varying")?;
    if fragment_varyings.len() != varyings.len() {
        return Err(err("linked_varyings", "active declaration counts differ"));
    }
    for var in &fragment_varyings {
        if !varyings
            .iter()
            .any(|v| v.name == var.name && v.ty == var.ty && v.array_len == var.array_len)
        {
            return Err(err("linked_varying_type", &var.name));
        }
    }
    if attributes
        .iter()
        .any(|v| v.array_len != 1 || matches!(v.ty, ValueType::Mat3 | ValueType::Mat4))
    {
        return Err(err(
            "attribute_layout",
            "only plain scalar/vector attributes admitted",
        ));
    }
    let varyings = flatten_interface(&varyings)?;
    if fragment
        .declarations
        .iter()
        .any(|d| d.storage == "attribute")
    {
        return Err(err("fragment_attribute", "unsupported"));
    }
    let mut bound = BTreeSet::new();
    let vb = uniform_block(Stage::Vertex, &vertex, source, &mut bound)?;
    let fb = uniform_block(Stage::Fragment, &fragment, source, &mut bound)?;
    for key in source
        .material_constants
        .keys()
        .chain(source.override_constants.keys())
    {
        if !bound.contains(key) {
            return Err(err("unbound_constant", key));
        }
    }
    let mut samplers: BTreeMap<u32, SamplerBinding> = BTreeMap::new();
    for (stage, parsed) in [(Stage::Vertex, &vertex), (Stage::Fragment, &fragment)] {
        for d in parsed
            .declarations
            .iter()
            .filter(|d| d.storage == "uniform" && d.ty == "sampler2D")
        {
            if d.len != 1 {
                return Err(err("sampler_array", &d.name));
            }
            let slot = sampler_slot(&d.name)?;
            let meta = metadata_for(parsed, d)?;
            if meta.is_some_and(|m| {
                m.data.get("require").is_some() || m.data.get("requireany").is_some()
            }) {
                return Err(err(
                    "sampler_requirement",
                    "active sampler require/requireany not admitted by this spike",
                ));
            }
            let default = meta
                .and_then(|m| m.data.get("default"))
                .and_then(Value::as_str);
            let asset = textures
                .get(&slot)
                .map(String::as_str)
                .or(default)
                .map(str::to_owned);
            if let Some(asset) = &asset {
                validate_path(asset)?;
            }
            if slot != 0 && asset.is_none() {
                return Err(err("missing_sampler_asset", slot.to_string()));
            }
            let s = samplers.entry(slot).or_insert(SamplerBinding {
                slot,
                texture_binding: 2 + 2 * slot,
                sampler_binding: 3 + 2 * slot,
                stages: Vec::new(),
                asset: asset.clone(),
            });
            if s.asset != asset {
                return Err(err("linked_sampler_default_conflict", slot.to_string()));
            }
            s.stages.push(stage);
        }
    }
    for slot in textures.keys() {
        if !samplers.contains_key(slot) {
            return Err(err("inactive_texture_slot", slot.to_string()));
        }
    }
    let samplers: Vec<_> = samplers.into_values().collect();
    let normalized_vertex = normalize(
        &vertex,
        Stage::Vertex,
        &vb,
        &attributes,
        &varyings,
        &samplers,
    )?;
    let normalized_fragment = normalize(
        &fragment,
        Stage::Fragment,
        &fb,
        &attributes,
        &varyings,
        &samplers,
    )?;
    let mut both = normalized_vertex.as_bytes().to_vec();
    both.push(0);
    both.extend_from_slice(normalized_fragment.as_bytes());
    Ok(PipelineInput {
        label: source.label.clone(),
        vertex: normalized_vertex,
        fragment: normalized_fragment,
        attributes,
        varyings,
        uniform_blocks: [vb, fb]
            .into_iter()
            .filter(|b| !b.fields.is_empty())
            .collect(),
        samplers,
        closure: source.closure.clone(),
        combos: explicit,
        discovered_combos: discovered,
        source_sha256: digest(&both),
    })
}

pub fn pack_uniform_block(
    block: &UniformBlock,
    builtins: &BTreeMap<String, ConstantValue>,
) -> Result<Vec<u8>, SpikeError> {
    if block.byte_len > 65536 {
        return Err(err("uniform_block_bytes", "64 KiB"));
    }
    let mut bytes = vec![0; block.byte_len as usize];
    for f in &block.fields {
        let v = f
            .value
            .as_ref()
            .or_else(|| builtins.get(&f.name))
            .ok_or_else(|| err("missing_builtin", &f.name))?;
        let raw: Vec<[u8; 4]> = match v {
            ConstantValue::Int(n) if f.ty == ValueType::Int && f.array_len == 1 => {
                vec![n.to_le_bytes()]
            }
            ConstantValue::Float(n)
                if f.ty == ValueType::Float && f.array_len == 1 && n.is_finite() =>
            {
                vec![n.to_le_bytes()]
            }
            ConstantValue::Floats(v)
                if f.ty != ValueType::Int
                    && v.len() == f.ty.components() * f.array_len as usize
                    && v.iter().all(|x| x.is_finite()) =>
            {
                v.iter().map(|n| n.to_le_bytes()).collect()
            }
            _ => return Err(err("uniform_value_type", &f.name)),
        };
        let (_, _, stride) = layout(f.ty, f.array_len);
        let components = f.ty.components();
        for (i, b) in raw.iter().enumerate() {
            let element = i / components;
            let component = i % components;
            let within = if f.ty == ValueType::Mat3 {
                component / 3 * 16 + component % 3 * 4
            } else {
                component * 4
            };
            let offset = f.offset as usize + element * stride as usize + within;
            bytes
                .get_mut(offset..offset + 4)
                .ok_or_else(|| err("uniform_layout_range", &f.name))?
                .copy_from_slice(b);
        }
    }
    Ok(bytes)
}
