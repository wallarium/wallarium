//! One bounded semantic frontend, independent of both compiler routes.
//!
//! cpp expansion uses the same small BSD-licensed pp-rs implementation as Naga's
//! GLSL lexer. shaderc preprocessing is not used to produce route A's input.

use std::collections::{BTreeMap, BTreeSet};

use pp_rs::pp::Preprocessor;
use pp_rs::token::{Punct, TokenValue};
use regex::Regex;
use serde_json::Value;

use super::input::{STAGE_BYTES, digest, has_nested_constant_script, lexical_line, validate_path};
use super::model::*;

fn err(feature: &str, detail: impl Into<String>) -> SpikeError {
    SpikeError::new("frontend", feature, detail)
}
fn regex(pattern: &str) -> Regex {
    Regex::new(pattern).expect("static frontend regex is valid")
}

/// A one-element uniform array (`uniform vec4 g_LSpot_Color[LIGHTS_SPOT]` with
/// one light) becomes the plain value and every subscript of it is dropped:
/// any in-bounds index of a one-element array is 0, and WGSL clamps an
/// out-of-bounds one to element 0 too. Shader and upload plan then share the
/// plain layout, so the two are never conflated.
fn scalarize_single_uniform_arrays(source: &str) -> Result<String, SpikeError> {
    let single = regex(r"\buniform\s+(\w+)\s+(\w+)\s*\[\s*1\s*\]\s*;");
    let names: Vec<String> = single
        .captures_iter(source)
        .map(|c| c[2].to_owned())
        .collect();
    if names.is_empty() {
        return Ok(source.to_owned());
    }
    let mut text = single.replace_all(source, "uniform $1 $2;").into_owned();
    for name in names {
        let usage = regex(&format!(r"\b{}\s*\[", regex::escape(&name)));
        let mut out = String::with_capacity(text.len());
        let mut rest = text.as_str();
        while let Some(found) = usage.find(rest) {
            out.push_str(&rest[..found.start()]);
            out.push_str(&name);
            // Skip the balanced subscript.
            let mut depth = 0usize;
            let mut end = None;
            for (offset, ch) in rest[found.end() - 1..].char_indices() {
                match ch {
                    '[' => depth += 1,
                    ']' => {
                        depth -= 1;
                        if depth == 0 {
                            end = Some(found.end() - 1 + offset + 1);
                            break;
                        }
                    }
                    _ => {}
                }
            }
            let end = end.ok_or_else(|| err("single_element_array", "unbalanced subscript"))?;
            rest = &rest[end..];
        }
        out.push_str(rest);
        text = out;
    }
    Ok(text)
}

const HEADER: &str = r#"
#define mul(x,y) ((y)*(x))
#define lerp mix
#define frac fract
#define CAST2(x) (vec2(x))
#define CAST3(x) (vec3(x))
#define CAST4(x) (vec4(x))
#define CAST3X3(x) (mat3(x))
#define CASTI(x) (int(x))
#define CASTU(x) (uint(x))
#define CASTF(x) (float(x))
#define CAST4U(x) (uvec4(x))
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

/// The WE dialect follows HLSL scalar promotion: `max(0, color.rgb)` is legal
/// there, while GLSL only declares the vector-first `max(genType, float)`.
/// These typed overloads forward to that builtin; naga converts int literals.
const SCALAR_FIRST_OVERLOADS: &str = "
vec2 max(float a, vec2 b) { return max(b, a); }
vec3 max(float a, vec3 b) { return max(b, a); }
vec4 max(float a, vec4 b) { return max(b, a); }
vec2 min(float a, vec2 b) { return min(b, a); }
vec3 min(float a, vec3 b) { return min(b, a); }
vec4 min(float a, vec4 b) { return min(b, a); }
";

/// HLSL broadcasts a scalar operand of `pow` to the vector size
/// (`pow(color / luma, saturation)`); GLSL declares only same-type pairs.
const SCALAR_POW_OVERLOADS: &str = "
vec2 pow(vec2 a, float b) { return pow(a, vec2(b)); }
vec3 pow(vec3 a, float b) { return pow(a, vec3(b)); }
vec4 pow(vec4 a, float b) { return pow(a, vec4(b)); }
vec2 pow(float a, vec2 b) { return pow(vec2(a), b); }
vec3 pow(float a, vec3 b) { return pow(vec3(a), b); }
vec4 pow(float a, vec4 b) { return pow(vec4(a), b); }
";

/// HLSL truncates the wider operand of `lerp(float4, float3, t)` to the
/// narrower size (with a compiler warning); GLSL has no such `mix`. Only
/// mixed-size vector pairs with a scalar weight are declared.
const TRUNCATING_MIX_OVERLOADS: &str = "
vec3 mix(vec4 a, vec3 b, float t) { return mix(a.xyz, b, t); }
vec3 mix(vec3 a, vec4 b, float t) { return mix(a, b.xyz, t); }
vec2 mix(vec4 a, vec2 b, float t) { return mix(a.xy, b, t); }
vec2 mix(vec2 a, vec4 b, float t) { return mix(a, b.xy, t); }
vec2 mix(vec3 a, vec2 b, float t) { return mix(a.xy, b, t); }
vec2 mix(vec2 a, vec3 b, float t) { return mix(a, b.xy, t); }
";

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

/// WE reads annotation numbers such as `"range":[0,01]`, which strict JSON
/// rejects. Drop redundant leading zeros of numbers outside strings; any other
/// malformed annotation stays unparsed, as before.
fn strip_leading_zeros(annotation: &str) -> String {
    let bytes = annotation.as_bytes();
    let mut out = String::with_capacity(annotation.len());
    let mut in_string = false;
    let mut escaped = false;
    let mut index = 0;
    while index < bytes.len() {
        let byte = bytes[index];
        if in_string {
            if escaped {
                escaped = false;
            } else if byte == b'\\' {
                escaped = true;
            } else if byte == b'"' {
                in_string = false;
            }
        } else if byte == b'"' {
            in_string = true;
        } else if byte == b'0'
            && bytes.get(index + 1).is_some_and(u8::is_ascii_digit)
            && out
                .as_bytes()
                .last()
                .is_none_or(|last| !(last.is_ascii_alphanumeric() || *last == b'.'))
        {
            index += 1;
            continue;
        }
        // Non-ASCII bytes are only copied inside strings; split UTF-8 safely.
        let end = annotation[index..]
            .chars()
            .next()
            .map_or(index + 1, |c| index + c.len_utf8());
        out.push_str(&annotation[index..end]);
        index = end;
    }
    out
}

fn metadata(source: &str) -> Result<(String, Vec<Metadata>), SpikeError> {
    let uniform = regex(r"\buniform\s+(\w+)\s+(\w+)");
    let mut text = String::new();
    let mut result = Vec::new();
    let mut in_block = false;
    for line in source.lines() {
        let (decl, comment) = lexical_line(line, &mut in_block);
        if decl.trim_start().starts_with("#require") {
            let directive = decl.split_whitespace().collect::<Vec<_>>();
            if directive.as_slice() != ["#require", "LightingV1"] {
                return Err(err("require_capability", decl.trim()));
            }
            // Keep selection-sensitive presence through the same preprocessor.
            // There is no generated implementation or default lighting value.
            text.push_str("int _we_require_LightingV1;\n");
            continue;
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
        let annotation = &comment[start..];
        let data: Value = match serde_json::from_str(annotation)
            .or_else(|_| serde_json::from_str(&strip_leading_zeros(annotation)))
        {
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

// Preserve PP token categories until legacy-name handling is complete. Comments
// are already removed by pp-rs; strings/directives do not become identifiers.
#[derive(Debug)]
enum ExpandedToken {
    Ident(String),
    Punct(Punct),
    Number(String),
}
impl ExpandedToken {
    fn text(&self) -> &str {
        match self {
            Self::Ident(text) | Self::Number(text) => text,
            Self::Punct(value) => punct(*value),
        }
    }
    fn ident(&self) -> Option<&str> {
        match self {
            Self::Ident(text) => Some(text),
            _ => None,
        }
    }
}
fn expanded_tokens(source: &str) -> Result<Vec<ExpandedToken>, SpikeError> {
    let mut tokens = Vec::new();
    let mut bytes = 0usize;
    for token in Preprocessor::new(source) {
        if tokens.len() >= 262_144 {
            return Err(err("preprocessed_tokens", "262144"));
        }
        let token = token.map_err(|(error, location)| {
            err(
                "preprocessor",
                format!("{error:?} at {}..{}", location.start, location.end),
            )
        })?;
        let token = match token.value {
            TokenValue::Ident(value) => ExpandedToken::Ident(value),
            TokenValue::Integer(value) => {
                if value.width != 32 {
                    return Err(err("integer_width", value.width.to_string()));
                }
                ExpandedToken::Number(format!(
                    "{}{}",
                    value.value,
                    if value.signed { "" } else { "u" }
                ))
            }
            TokenValue::Float(value) => {
                if value.width != 32 || !value.value.is_finite() {
                    return Err(err("float_width_or_range", "finite f32 required"));
                }
                ExpandedToken::Number(format!("{:?}", value.value))
            }
            TokenValue::Punct(value) => ExpandedToken::Punct(value),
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
        bytes = bytes
            .checked_add(token.text().len() + 1)
            .filter(|bytes| *bytes <= STAGE_BYTES)
            .ok_or_else(|| err("expanded_stage_bytes", "1 MiB after preprocessing"))?;
        tokens
            .try_reserve(1)
            .map_err(|_| err("preprocessed_tokens", "token allocation"))?;
        tokens.push(token);
    }
    Ok(tokens)
}
fn render_expanded(tokens: &[ExpandedToken]) -> Result<String, SpikeError> {
    let mut output = String::new();
    for token in tokens {
        if output
            .len()
            .checked_add(token.text().len() + 1)
            .is_none_or(|n| n > STAGE_BYTES)
        {
            return Err(err(
                "expanded_stage_bytes",
                "1 MiB after identifier legalization",
            ));
        }
        output.push_str(token.text());
        output.push(' ');
    }
    Ok(output)
}
fn legacy_keyword(name: &str) -> bool {
    // Pinned Naga GLSL30 qualifier tokens which can collide with legacy locals.
    // Control-flow/type keywords are deliberately not legalized.
    matches!(
        name,
        "sample"
            | "centroid"
            | "flat"
            | "smooth"
            | "noperspective"
            | "layout"
            | "buffer"
            | "shared"
            | "restrict"
            | "readonly"
            | "writeonly"
    )
}
fn builtin_local_type(name: &str) -> bool {
    matches!(
        name,
        "bool"
            | "int"
            | "uint"
            | "float"
            | "vec2"
            | "vec3"
            | "vec4"
            | "ivec2"
            | "ivec3"
            | "ivec4"
            | "uvec2"
            | "uvec3"
            | "uvec4"
            | "bvec2"
            | "bvec3"
            | "bvec4"
            | "mat2"
            | "mat3"
            | "mat4"
            | "mat2x2"
            | "mat2x3"
            | "mat2x4"
            | "mat3x2"
            | "mat3x3"
            | "mat3x4"
            | "mat4x2"
            | "mat4x3"
            | "mat4x4"
    )
}
fn qualifier(name: &str) -> bool {
    legacy_keyword(name)
        || matches!(
            name,
            "in" | "out"
                | "inout"
                | "uniform"
                | "attribute"
                | "varying"
                | "invariant"
                | "const"
                | "lowp"
                | "mediump"
                | "highp"
        )
}
fn punct_at(tokens: &[ExpandedToken], index: usize, value: Punct) -> bool {
    matches!(tokens.get(index), Some(ExpandedToken::Punct(actual)) if *actual == value)
}
fn real_qualifier(tokens: &[ExpandedToken], index: usize) -> bool {
    let Some(name) = tokens[index].ident() else {
        return false;
    };
    if name == "layout" && punct_at(tokens, index + 1, Punct::LeftParen) {
        return true;
    }
    let mut next = index + 1;
    // The qualifier-run admission pass bounds this scan to sixteen tokens.
    while tokens
        .get(next)
        .and_then(ExpandedToken::ident)
        .is_some_and(qualifier)
    {
        next += 1;
    }
    // A qualifier prefix followed by a type and a declarator is never a value
    // reference, even if a different function declares a local of the same name.
    if tokens
        .get(next)
        .and_then(ExpandedToken::ident)
        .is_some_and(builtin_local_type)
        && tokens
            .get(next + 1)
            .and_then(ExpandedToken::ident)
            .is_some()
    {
        return true;
    }
    // Keep valid storage-block qualifier tokens intact. Such blocks remain
    // subject to the existing frontend/compiler capability profile.
    name == "buffer"
        && tokens
            .get(index + 1)
            .and_then(ExpandedToken::ident)
            .is_some()
        && punct_at(tokens, index + 2, Punct::LeftBrace)
}
fn local_declaration_start(tokens: &[ExpandedToken], mut index: usize) -> bool {
    while index > 0
        && tokens[index - 1]
            .ident()
            .is_some_and(|word| matches!(word, "const" | "lowp" | "mediump" | "highp"))
    {
        index -= 1;
    }
    if index == 0 {
        return false;
    }
    matches!(
        tokens[index - 1],
        ExpandedToken::Punct(Punct::LeftBrace | Punct::RightBrace | Punct::Semicolon)
    ) || punct_at(tokens, index - 1, Punct::LeftParen)
        && index >= 2
        && tokens[index - 2].ident() == Some("for")
}
/// Only builtin-typed direct locals (including comma/array/for declarators).
/// Initializers are traversed by balanced token ranges, not a textual regex.
fn local_declarators(
    tokens: &[ExpandedToken],
    pairs: &[Option<usize>],
    start: usize,
) -> Option<Vec<usize>> {
    let mut index = start + 1;
    let mut names = Vec::new();
    loop {
        tokens.get(index)?.ident()?;
        names.push(index);
        index += 1;
        while punct_at(tokens, index, Punct::LeftBracket) {
            index = pairs[index]? + 1;
        }
        if punct_at(tokens, index, Punct::Equal) {
            index += 1;
            while index < tokens.len() {
                match tokens[index] {
                    ExpandedToken::Punct(Punct::LeftParen | Punct::LeftBracket) => {
                        index = pairs[index]? + 1
                    }
                    ExpandedToken::Punct(Punct::Comma | Punct::Semicolon) => break,
                    ExpandedToken::Punct(Punct::LeftBrace | Punct::RightBrace) => return None,
                    _ => index += 1,
                }
            }
        }
        if punct_at(tokens, index, Punct::Semicolon) {
            return Some(names);
        }
        if !punct_at(tokens, index, Punct::Comma) {
            return None;
        }
        index += 1;
    }
}
fn legalize_local_identifiers(tokens: &mut [ExpandedToken]) -> Result<(), SpikeError> {
    if !tokens.iter().any(|t| t.ident().is_some_and(legacy_keyword)) {
        return Ok(());
    }
    // GLSL has a fixed set of qualifier categories. Refuse oversized runs
    // before suffix classification, including malformed repeated qualifiers.
    let mut qualifier_run = 0usize;
    for token in tokens.iter() {
        qualifier_run = if token.ident().is_some_and(qualifier) {
            qualifier_run + 1
        } else {
            0
        };
        if qualifier_run > 16 {
            return Err(err(
                "legacy_identifier_scope",
                "at most sixteen consecutive qualifiers",
            ));
        }
    }
    let scope_error = |index: usize| {
        err(
            "legacy_identifier_scope",
            format!(
                "{} at expanded token{index}: only proven builtin-typed function locals are legalized",
                tokens[index].text()
            ),
        )
    };
    let mut pairs = vec![None; tokens.len()];
    let mut delimiters = Vec::new();
    let mut enclosing = vec![None; tokens.len()];
    for (index, token) in tokens.iter().enumerate() {
        enclosing[index] = delimiters.last().map(|&(_, open)| open);
        if let ExpandedToken::Punct(punct) = token {
            match punct {
                Punct::LeftParen | Punct::LeftBracket | Punct::LeftBrace => {
                    if delimiters.len() >= 64 {
                        return Err(err(
                            "legacy_identifier_depth",
                            "64 balanced token delimiters",
                        ));
                    }
                    delimiters.push((*punct, index));
                }
                Punct::RightParen | Punct::RightBracket | Punct::RightBrace => {
                    let expected = match punct {
                        Punct::RightParen => Punct::LeftParen,
                        Punct::RightBracket => Punct::LeftBracket,
                        _ => Punct::LeftBrace,
                    };
                    let Some((open, begin)) = delimiters.pop() else {
                        return Err(scope_error(index));
                    };
                    if open != expected {
                        return Err(scope_error(index));
                    }
                    pairs[begin] = Some(index);
                    pairs[index] = Some(begin);
                }
                _ => {}
            }
        }
    }
    if !delimiters.is_empty() {
        return Err(err(
            "legacy_identifier_scope",
            "unbalanced token delimiters",
        ));
    }
    let mut local = vec![false; tokens.len()];
    let mut braces = Vec::new();
    let mut functions = 0usize;
    let mut structures = 0usize;
    for index in 0..tokens.len() {
        local[index] = functions > 0 && structures == 0;
        if punct_at(tokens, index, Punct::LeftBrace) {
            let function = braces.is_empty()
                && index > 0
                && punct_at(tokens, index - 1, Punct::RightParen)
                && pairs[index - 1]
                    .is_some_and(|open| open > 0 && tokens[open - 1].ident().is_some());
            let structure = index > 0 && tokens[index - 1].ident() == Some("struct")
                || index > 1 && tokens[index - 2].ident() == Some("struct");
            braces.push((function, structure));
            functions += usize::from(function);
            structures += usize::from(structure);
        } else if punct_at(tokens, index, Punct::RightBrace) {
            let (function, structure) = braces.pop().ok_or_else(|| scope_error(index))?;
            functions -= usize::from(function);
            structures -= usize::from(structure);
        }
    }
    let mut declarations = BTreeSet::new();
    let mut names = BTreeSet::new();
    for index in 0..tokens.len() {
        if local[index]
            && tokens[index].ident().is_some_and(builtin_local_type)
            && local_declaration_start(tokens, index)
            && let Some(declared) = local_declarators(tokens, &pairs, index)
        {
            for index in declared {
                if let Some(name) = tokens[index].ident().filter(|name| legacy_keyword(name)) {
                    declarations.insert(index);
                    names.insert(name);
                }
            }
        }
    }
    // Activate a binding at its declarator and retire it at its lexical end.
    // This rejects references in another function or after a for-init lifetime.
    let mut active = BTreeMap::<&str, usize>::new();
    let mut retire = BTreeMap::<usize, Vec<&str>>::new();
    for (index, token) in tokens.iter().enumerate() {
        if let Some(expired) = retire.remove(&index) {
            for name in expired {
                if let Some(count) = active.get_mut(name) {
                    *count -= 1;
                }
            }
        }
        if declarations.contains(&index) {
            let name = token.ident().ok_or_else(|| scope_error(index))?;
            let open = enclosing[index].ok_or_else(|| scope_error(index))?;
            let mut end = pairs[open].ok_or_else(|| scope_error(index))?;
            if punct_at(tokens, open, Punct::LeftParen) {
                if open == 0
                    || tokens[open - 1].ident() != Some("for")
                    || !punct_at(tokens, end + 1, Punct::LeftBrace)
                {
                    return Err(scope_error(index));
                }
                end = pairs[end + 1].ok_or_else(|| scope_error(index))?;
            }
            *active.entry(name).or_default() += 1;
            retire.entry(end).or_default().push(name);
        }
        if let Some(name) = token.ident().filter(|name| legacy_keyword(name)) {
            if real_qualifier(tokens, index) {
                continue;
            }
            if !local[index]
                || active.get(name).copied().unwrap_or(0) == 0
                || index > 0 && punct_at(tokens, index - 1, Punct::Dot)
                || !declarations.contains(&index)
                    && index > 0
                    && tokens[index - 1]
                        .ident()
                        .is_some_and(|word| word != "return")
            {
                return Err(scope_error(index));
            }
        }
    }
    // Borrow the complete expanded census while assigning fresh names. The map
    // owns only new names; no token/pixel/source deep clone hides a borrow issue.
    let replacements = {
        let census: BTreeSet<_> = tokens.iter().filter_map(ExpandedToken::ident).collect();
        let mut replacements = BTreeMap::new();
        let mut next = 0u32;
        for name in names {
            let generated = loop {
                let candidate = format!("_we_legacy_{next}");
                next = next
                    .checked_add(1)
                    .ok_or_else(|| err("legacy_identifier_names", "counter overflow"))?;
                if !census.contains(candidate.as_str()) {
                    break candidate;
                }
            };
            replacements.insert(name.to_owned(), generated);
        }
        replacements
    };
    // Compute classification before mutation so qualifiers cannot be affected by
    // a prior rewrite. Struct fields/member selectors never enter this profile.
    let rewrite: Vec<_> = (0..tokens.len())
        .map(|index| !real_qualifier(tokens, index))
        .collect();
    for (index, token) in tokens.iter_mut().enumerate() {
        if rewrite[index]
            && let ExpandedToken::Ident(name) = token
            && let Some(generated) = replacements.get(name)
        {
            *name = generated.clone();
        }
    }
    Ok(())
}

/// A `#if`/`#elif` operand like `g_Texture0Resolution.x` is a runtime uniform,
/// which no preprocessor can evaluate; WE accepts it as the undefined value 0
/// (C rule for unknown identifiers). Only member accesses in conditional
/// directives are replaced; everything else keeps the strict preprocessor.
fn relax_conditional_members(source: &str) -> std::borrow::Cow<'_, str> {
    let directive = regex(r"(?m)^[ \t]*#[ \t]*(?:if|elif)\b.*$");
    if !directive
        .find_iter(source)
        .any(|line| line.as_str().contains('.'))
    {
        return std::borrow::Cow::Borrowed(source);
    }
    let member = regex(r"\b[A-Za-z_]\w*(?:[ \t]*\.[ \t]*[A-Za-z_]\w*)+");
    directive.replace_all(source, |line: &regex::Captures<'_>| {
        member.replace_all(&line[0], "0").into_owned()
    })
}

/// An `#endif` with no open conditional block is dropped. Workshop shaders
/// ship such a line (one `#endif` too many after the last block of `main`);
/// glslang and pp-rs both reject it, while the published effect compiles in
/// Wallpaper Engine. Only `#endif` at depth 0 is affected: a stray `#else` or
/// `#elif`, and an unterminated block, keep the strict preprocessor error.
/// Directives inside comments are not counted.
fn drop_unmatched_endif(source: &str) -> std::borrow::Cow<'_, str> {
    let mut depth = 0usize;
    let mut in_block = false;
    let mut dropped = Vec::new();
    for (index, line) in source.lines().enumerate() {
        let (code, _) = lexical_line(line, &mut in_block);
        let Some(directive) = code.trim_start().strip_prefix('#') else {
            continue;
        };
        let name = directive
            .trim_start()
            .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
            .next()
            .unwrap_or_default();
        match name {
            "if" | "ifdef" | "ifndef" => depth += 1,
            "endif" if depth == 0 => dropped.push(index),
            "endif" => depth -= 1,
            _ => {}
        }
    }
    if dropped.is_empty() {
        return std::borrow::Cow::Borrowed(source);
    }
    let mut out = String::with_capacity(source.len());
    for (index, line) in source.lines().enumerate() {
        // An empty line keeps the line numbers of later diagnostics.
        if dropped.binary_search(&index).is_err() {
            out.push_str(line);
        }
        out.push('\n');
    }
    std::borrow::Cow::Owned(out)
}

/// HLSL converts scalars implicitly where GLSL requires a constructor. Two such
/// conversions occur in workshop shaders and are made explicit on the
/// space-separated expanded token stream:
/// - a uniform array index (`spectrum[g_Float]`) becomes `spectrum[int(..)]`;
/// - an `int`/`uint name = expr;` local initializer of more than one token
///   becomes `int(expr)`/`uint(expr)` (HLSL truncates a float; the constructor of
///   the same type is the identity). The expression keeps its own type, so a
///   float `%` stays a float remainder, truncated like HLSL `fmod`.
///
/// A single-token initializer (literal or name, e.g. a loop counter) is kept,
/// so canonical loops keep their literal shape.
fn hlsl_scalar_conversions(code: &str, arrays: &BTreeSet<&str>) -> Result<String, SpikeError> {
    let tokens: Vec<&str> = code.split_whitespace().collect();
    let truncated = sample_truncations(&tokens);
    let mut out: Vec<&str> = Vec::with_capacity(tokens.len());
    // Per open `[`: whether its index is wrapped in `int(`.
    let mut brackets: Vec<bool> = Vec::new();
    // Per wrapped `int x = ...`: the paren/bracket depth that ends it.
    let mut initializers: Vec<usize> = Vec::new();
    let mut depth = 0usize;
    let mut index = 0;
    while index < tokens.len() {
        let token = tokens[index];
        match token {
            "[" => {
                let wrapped = out.last().is_some_and(|name| arrays.contains(name));
                out.push("[");
                if wrapped {
                    out.extend(["int", "("]);
                }
                brackets.push(wrapped);
                depth += 1;
            }
            "]" => {
                if brackets.pop() == Some(true) {
                    out.push(")");
                }
                out.push("]");
                depth = depth.saturating_sub(1);
            }
            "(" => {
                out.push("(");
                depth += 1;
            }
            ")" => {
                out.push(")");
                if let Some(swizzle) = truncated.get(&index) {
                    out.extend([".", swizzle]);
                }
                depth = depth.saturating_sub(1);
            }
            ";" | "," => {
                if initializers.last() == Some(&depth) {
                    initializers.pop();
                    out.push(")");
                }
                out.push(token);
            }
            "int" | "uint"
                if tokens.get(index + 1).is_some_and(|name| identifier(name))
                    && tokens.get(index + 2) == Some(&"=") =>
            {
                // Find the end of this initializer at the current depth.
                let mut level = 0usize;
                let mut end = None;
                for (offset, next) in tokens[index + 3..].iter().enumerate() {
                    match *next {
                        "(" | "[" => level += 1,
                        ")" | "]" if level == 0 => break,
                        ")" | "]" => level -= 1,
                        ";" | "," if level == 0 => {
                            end = Some((offset, *next));
                            break;
                        }
                        _ => {}
                    }
                }
                out.extend([token, tokens[index + 1], "="]);
                index += 3;
                if let Some((length, ";")) = end
                    && length > 1
                {
                    out.extend([token, "("]);
                    initializers.push(depth);
                }
                continue;
            }
            _ => out.push(token),
        }
        index += 1;
    }
    if !brackets.is_empty() || !initializers.is_empty() {
        return Err(err("hlsl_conversion", "unbalanced brackets"));
    }
    let mut result = String::with_capacity(code.len() + 16 * out.len().min(1024));
    for token in out {
        if result.len() + token.len() + 1 > STAGE_BYTES {
            return Err(err("expanded_stage_bytes", "1 MiB after HLSL conversions"));
        }
        result.push_str(token);
        result.push(' ');
    }
    Ok(result)
}

/// Whether the stage code (declarations removed, tokens space-separated)
/// reads the global `name` anywhere a same-named local or parameter does not
/// shadow it. A builtin-typed declarator shadows from the end of its
/// statement to the end of its block (GLSL scope starts after the
/// initializer); a parameter shadows in the function body. Every unproven
/// case counts as a read, so the answer errs towards a strict interface.
/// Component count of a float scalar or vector.
fn float_width(ty: ValueType) -> Option<u32> {
    match ty {
        ValueType::Float => Some(1),
        ValueType::Vec2 => Some(2),
        ValueType::Vec3 => Some(3),
        ValueType::Vec4 => Some(4),
        _ => None,
    }
}

fn statically_read(code: &str, name: &str) -> bool {
    let tokens: Vec<&str> = code.split_whitespace().collect();
    // One frame per open `{` (index 0 is the global scope): declared there?
    let mut scopes = vec![false];
    let mut parameter = false;
    let mut statement = false;
    let mut parens = 0usize;
    for (index, &token) in tokens.iter().enumerate() {
        match token {
            "{" => scopes.push(std::mem::take(&mut parameter)),
            "}" => {
                scopes.pop();
                if scopes.is_empty() {
                    return true;
                }
            }
            "(" => parens += 1,
            ")" => parens = parens.saturating_sub(1),
            ";" if parens == 0 => {
                if std::mem::take(&mut statement) {
                    *scopes.last_mut().expect("global scope stays open") = true;
                }
                parameter = false;
            }
            _ if token == name => {
                let previous = index.checked_sub(1).map(|p| tokens[p]);
                if previous == Some(".") {
                    continue;
                }
                if previous.is_some_and(builtin_local_type) {
                    if parens > 0 {
                        parameter = true;
                    } else {
                        statement = true;
                    }
                    continue;
                }
                if !scopes.iter().any(|declared| *declared) {
                    return true;
                }
            }
            _ => {}
        }
    }
    false
}

/// HLSL truncates a vector stored into a narrower local to its leading
/// components (`float mask = texSample2D(g_Texture1, uv);` reads `.x`,
/// `vec3 albedo = texSample2D(…);` reads `.xyz`); GLSL refuses the store.
/// Without type inference the one shape whose type is known from the tokens
/// alone is handled: a `float`/`vec2`/`vec3` local whose whole initializer is
/// one `texture`/`textureLod` call (always `vec4` for the 2D samplers of the
/// WE dialect). Maps the index of each call's closing `)` to its swizzle.
fn sample_truncations(tokens: &[&str]) -> BTreeMap<usize, &'static str> {
    let mut result = BTreeMap::new();
    for (index, window) in tokens.windows(5).enumerate() {
        let [ty, name, assign, call, open] = window else {
            continue;
        };
        let swizzle = match *ty {
            "float" => "x",
            "vec2" => "xy",
            "vec3" => "xyz",
            _ => continue,
        };
        // A declaration, not a cast or a member: the type must start it.
        let starts = index == 0 || matches!(tokens[index - 1], ";" | "{" | "}" | ")" | "const");
        if !starts
            || !identifier(name)
            || *assign != "="
            || !matches!(*call, "texture" | "textureLod")
            || *open != "("
        {
            continue;
        }
        let mut level = 0usize;
        for (offset, token) in tokens[index + 4..].iter().enumerate() {
            match *token {
                "(" | "[" => level += 1,
                ")" | "]" => {
                    let Some(next) = level.checked_sub(1) else {
                        break;
                    };
                    level = next;
                    if level == 0 {
                        let close = index + 4 + offset;
                        if matches!(tokens.get(close + 1), Some(&";" | &",")) {
                            result.insert(close, swizzle);
                        }
                        break;
                    }
                }
                ";" => break,
                _ => {}
            }
        }
    }
    result
}

/// HLSL evaluates `x op= expr` for an `int`/`uint` variable as `x = (T)(x op
/// expr)`: a float right side promotes the operation, the result truncates
/// back (`int bar = step(..); bar *= 1.0 - smoothstep(..);`). GLSL has no such
/// assignment, so the statement becomes `x = T(float(x) op float(expr));`.
/// `float(..)` of a bool is 0/1 as in HLSL.
///
/// Applies only to a whole-statement `name op= expr;` outside parentheses (not
/// a `for` header), for `+= -= *= /=`, where every declaration of `name` in
/// the stage has the same integer type. A right side made only of integer
/// literals, same-typed integer names and integer operators is already valid
/// and stays unchanged, so integer counters keep their shape.
///
/// Any other target (`f`, `v.x`, `a[i]`) whose right side is a comparison or
/// logical expression at its top level (`shapeCoord.x += a < 0.0;`) gets
/// `float(expr)`: HLSL converts the bool to 0/1.
fn hlsl_compound_assignments(code: &str) -> Result<String, SpikeError> {
    let tokens: Vec<&str> = code.split_whitespace().collect();
    let mut types: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    for index in 0..tokens.len() {
        if !builtin_local_type(tokens[index]) {
            continue;
        }
        // `T a`, `T a, b, c`: each declarator name directly after `T` or a comma.
        let mut cursor = index + 1;
        while let Some(&name) = tokens.get(cursor) {
            if !identifier(name)
                || builtin_local_type(name)
                || !tokens
                    .get(cursor + 1)
                    .is_some_and(|next| matches!(*next, "=" | ";" | "," | ")" | "["))
            {
                break;
            }
            types.entry(name).or_default().insert(tokens[index]);
            if tokens[cursor + 1] != "," {
                break;
            }
            cursor += 2;
        }
    }
    let integer = |name: &str| -> Option<&str> {
        match types.get(name) {
            Some(set) if set.len() == 1 => set
                .first()
                .copied()
                .filter(|ty| matches!(*ty, "int" | "uint")),
            _ => None,
        }
    };
    let integer_literal = |token: &str| {
        let digits = token.strip_suffix('u').unwrap_or(token);
        !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())
    };
    let mut out: Vec<&str> = Vec::with_capacity(tokens.len());
    let mut depth = 0usize;
    let mut index = 0;
    while index < tokens.len() {
        let token = tokens[index];
        match token {
            "(" => depth += 1,
            ")" => depth = depth.saturating_sub(1),
            _ => {}
        }
        let statement_start =
            index == 0 || matches!(tokens[index - 1], ";" | "{" | "}" | ")" | "else");
        if !statement_start || depth != 0 || !identifier(token) || builtin_local_type(token) {
            out.push(token);
            index += 1;
            continue;
        }
        // Target: `name`, then any `.member` / `[index]` selectors.
        let mut cursor = index + 1;
        loop {
            match tokens.get(cursor).copied() {
                Some(".") if tokens.get(cursor + 1).is_some_and(|m| identifier(m)) => cursor += 2,
                Some("[") => {
                    let mut level = 0usize;
                    let close = tokens[cursor..].iter().position(|next| {
                        match *next {
                            "[" | "(" => level += 1,
                            "]" | ")" => level = level.saturating_sub(1),
                            ";" | "{" | "}" => return true,
                            _ => {}
                        }
                        level == 0
                    });
                    match close {
                        Some(offset) if tokens[cursor + offset] == "]" => cursor += offset + 1,
                        _ => break,
                    }
                }
                _ => break,
            }
        }
        let Some(operator) = tokens
            .get(cursor)
            .copied()
            .filter(|op| matches!(*op, "+=" | "-=" | "*=" | "/="))
        else {
            out.push(token);
            index += 1;
            continue;
        };
        // The right side ends at the `;` of this statement, outside nesting.
        let mut level = 0usize;
        let mut end = None;
        let mut boolean = false;
        for (offset, next) in tokens[cursor + 1..].iter().enumerate() {
            match *next {
                "(" | "[" => level += 1,
                ")" | "]" if level == 0 => break,
                ")" | "]" => level -= 1,
                ";" | "," | "{" | "}" if level == 0 => {
                    end = (*next == ";").then_some(cursor + 1 + offset);
                    break;
                }
                "<" | ">" | "<=" | ">=" | "==" | "!=" | "&&" | "||" | "!" | "?" if level == 0 => {
                    boolean |= *next != "?";
                    // A top-level `?:` yields its branches' type, not a bool.
                    if *next == "?" {
                        boolean = false;
                        break;
                    }
                }
                _ => {}
            }
        }
        let Some(end) = end.filter(|&end| end > cursor + 1) else {
            out.push(token);
            index += 1;
            continue;
        };
        let target = &tokens[index..cursor];
        let rhs = &tokens[cursor + 1..end];
        let op = &operator[..1];
        if let (Some(ty), 1) = (integer(token), target.len()) {
            let already_integer = rhs.iter().all(|part| {
                integer_literal(part)
                    || integer(part) == Some(ty)
                    || matches!(*part, "+" | "-" | "*" | "/" | "%" | "(" | ")")
            });
            if already_integer {
                out.push(token);
                index += 1;
                continue;
            }
            out.extend([
                token, "=", ty, "(", "float", "(", token, ")", op, "float", "(",
            ]);
            out.extend_from_slice(rhs);
            out.extend([")", ")", ";"]);
        } else if boolean {
            // `f += a < b;`: HLSL converts the bool operand to 0/1.
            out.extend_from_slice(target);
            out.extend([operator, "float", "("]);
            out.extend_from_slice(rhs);
            out.extend([")", ";"]);
        } else {
            out.push(token);
            index += 1;
            continue;
        }
        index = end + 1;
    }
    let mut result = String::with_capacity(code.len() + 16 * out.len().min(1024));
    for token in out {
        if result.len() + token.len() + 1 > STAGE_BYTES {
            return Err(err(
                "expanded_stage_bytes",
                "1 MiB after HLSL compound assignments",
            ));
        }
        result.push_str(token);
        result.push(' ');
    }
    Ok(result)
}

/// A combo used as a condition expands to an integer literal (`MOVE ? a : b`,
/// `if (MOVE)`); HLSL tests it against zero, GLSL requires a bool. Only an
/// integer literal that is the whole condition becomes `true`/`false`: the
/// operand of `?` directly after an operator or opening token, or the sole
/// token of an `if`/`while` condition.
fn hlsl_literal_conditions(code: &str) -> String {
    let tokens: Vec<&str> = code.split_whitespace().collect();
    let truth = |token: &str| -> Option<&'static str> {
        let digits = token.strip_suffix('u').unwrap_or(token);
        (!digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())).then(|| {
            if digits.bytes().all(|b| b == b'0') {
                "false"
            } else {
                "true"
            }
        })
    };
    let mut result = String::with_capacity(code.len());
    for (index, &token) in tokens.iter().enumerate() {
        let previous = index.checked_sub(1).map(|i| tokens[i]);
        let ternary = tokens.get(index + 1) == Some(&"?")
            && previous.is_some_and(|p| {
                matches!(
                    p,
                    "(" | "="
                        | "+="
                        | "-="
                        | "*="
                        | "/="
                        | ","
                        | "?"
                        | ":"
                        | "return"
                        | "&&"
                        | "||"
                )
            });
        let statement = previous == Some("(")
            && tokens.get(index + 1) == Some(&")")
            && index >= 2
            && matches!(tokens[index - 2], "if" | "while");
        match truth(token) {
            Some(value) if ternary || statement => result.push_str(value),
            _ => result.push_str(token),
        }
        result.push(' ');
    }
    result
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
    if regex(r"\b(min|max)\s*\(").is_match(source) {
        header.push_str(SCALAR_FIRST_OVERLOADS);
    }
    if regex(r"\bpow\s*\(").is_match(source) {
        header.push_str(SCALAR_POW_OVERLOADS);
    }
    if regex(r"\b(mix|lerp)\s*\(").is_match(source) {
        header.push_str(TRUNCATING_MIX_OVERLOADS);
    }
    header.push_str(&relax_conditional_members(&drop_unmatched_endif(source)));
    let mut tokens = expanded_tokens(&header)?;
    legalize_local_identifiers(&mut tokens)?;
    let output = render_expanded(&tokens)?;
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
    let known_requirement = regex(r"int\s+_we_require_LightingV1\s*;");
    if known_requirement.is_match(&output) && regex(r"\bPerformLighting_V1\b").is_match(&output) {
        return Err(err(
            "require_consumer",
            "active LightingV1 consumer PerformLighting_V1 has no host light bindings",
        ));
    }
    let output = known_requirement.replace_all(&output, "").into_owned();
    // Precision qualifiers have no effect on this desktop GLSL450/f32 profile.
    // They are reserved GLSL tokens, not user identifiers or material metadata.
    let output = regex(r"\b(lowp|mediump|highp)\b")
        .replace_all(&output, "")
        .into_owned();
    let output = scalarize_single_uniform_arrays(&output)?;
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
    let arrays: BTreeSet<&str> = declarations
        .iter()
        .filter(|d| d.storage == "uniform" && d.len > 1)
        .map(|d| d.name.as_str())
        .collect();
    let code = hlsl_scalar_conversions(&code, &arrays)?;
    let code = hlsl_compound_assignments(&code)?;
    let code = hlsl_literal_conditions(&code);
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
        let default = if meta.ty.as_deref() == Some("sampler2D") {
            None
        } else {
            Some(match meta.data.get("default") {
                None => 0,
                Some(value) => value
                    .as_i64()
                    .and_then(|n| i32::try_from(n).ok())
                    .ok_or_else(|| err("combo_default", combo.clone()))?,
            })
        };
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
            default.expect("ordinary COMBO default was validated above")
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
        // Authors write vector defaults as "0 1" and as "0.0, 1.0"; WE reads
        // both. A comma is only a separator: empty components stay errors.
        if s.contains(',')
            && s.split(',')
                .any(|component| component.split_whitespace().count() != 1)
        {
            return Err(err("constant_number", "vector number"));
        }
        s.split(|c: char| c.is_whitespace() || c == ',')
            .filter(|p| !p.is_empty())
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

fn authored_constant<'a>(source: &'a SourceProgram, key: &str) -> Option<&'a Value> {
    source
        .override_constants
        .get(key)
        .or_else(|| source.material_constants.get(key))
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
        let authored = if let Some(key) = &material
            && let Some(value) = authored_constant(source, key)
        {
            if has_nested_constant_script(value) {
                return Err(err("constant_nested_script", key));
            }
            bound.insert(key.clone());
            Some(value)
        } else {
            None
        };
        let raw = authored.or_else(|| meta.and_then(|m| m.data.get("default")));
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

/// Inter-stage locations one pipeline may use: the WebGPU default
/// `max_inter_stage_shader_variables`, which the renderer's device requests.
/// Vertex attributes use the same count (`max_vertex_attributes` is also 16).
pub const INTERFACE_LOCATIONS: u32 = 16;

/// A scalar `varying float name[N]` travels packed four per `vec4` location
/// and is a private array in each stage, so any index (also a dynamic one in
/// either stage) reads and writes that array. Vector arrays keep one location
/// per element: their elements are often texture coordinates whose sampling
/// policy follows the varying.
fn packed_varying(ty: ValueType, len: u32) -> bool {
    ty == ValueType::Float && len > 1
}
fn interface_locations(storage: &str, ty: ValueType, len: u32) -> u32 {
    if storage == "varying" && packed_varying(ty, len) {
        len.div_ceil(4)
    } else {
        ty.locations() * len
    }
}

fn interface(decls: &[Declaration], storage: &str) -> Result<Vec<InterfaceVar>, SpikeError> {
    let mut vars = Vec::new();
    let mut location = 0;
    for d in decls.iter().filter(|d| d.storage == storage) {
        let ty = value_type(&d.ty)?;
        let used = interface_locations(storage, ty, d.len);
        if location + used > INTERFACE_LOCATIONS {
            return Err(err(
                "interface_locations",
                format!(
                    "{storage} {} needs locations {location}..{} of {INTERFACE_LOCATIONS}",
                    d.name,
                    location + used
                ),
            ));
        }
        vars.push(InterfaceVar {
            name: d.name.clone(),
            ty,
            array_len: d.len,
            location,
        });
        location += used;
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
        } else if packed_varying(v.ty, v.array_len) {
            for slot in 0..v.array_len.div_ceil(4) {
                result.push(InterfaceVar {
                    name: format!("_we_p_{}_{}", v.name, slot),
                    ty: ValueType::Vec4,
                    array_len: 1,
                    location: v.location + slot,
                });
            }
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
// Project only finite fragment loops whose induction variable is used solely
// as a direct varying coordinate of a texture read. This precedes interface
// flattening; it does not admit runtime indexing or general loop substitution.
fn project_interface_loops(parsed: &ParsedStage, stage: Stage) -> Result<String, SpikeError> {
    if stage != Stage::Fragment {
        return Ok(parsed.code.clone());
    }
    let arrays: BTreeMap<_, _> = parsed
        .declarations
        .iter()
        .filter(|d| d.storage == "varying" && d.len > 1)
        .filter(|d| !value_type(&d.ty).is_ok_and(|ty| packed_varying(ty, d.len)))
        .map(|d| (d.name.as_str(), d.len))
        .collect();
    if arrays.is_empty() {
        return Ok(parsed.code.clone());
    }
    let samplers: BTreeSet<_> = parsed
        .declarations
        .iter()
        .filter(|d| d.storage == "uniform" && d.ty == "sampler2D")
        .map(|d| d.name.as_str())
        .collect();
    let tokens = expanded_tokens(&parsed.code)?;
    let failure = |detail: &str| err("interface_array_loop", detail);
    // Prefix counts avoid rescanning nested loop suffixes when finding the
    // enclosing loop of an unresolved interface access.
    let mut dynamic = vec![0usize; tokens.len() + 1];
    for (index, token) in tokens.iter().enumerate() {
        let access = token.ident().is_some_and(|name| arrays.contains_key(name))
            && punct_at(&tokens, index + 1, Punct::LeftBracket);
        let literal = matches!(tokens.get(index + 2), Some(ExpandedToken::Number(value)) if value.parse::<u32>().is_ok())
            && punct_at(&tokens, index + 3, Punct::RightBracket);
        dynamic[index + 1] = dynamic[index] + usize::from(access && !literal);
    }
    if dynamic[tokens.len()] == 0 {
        return Ok(parsed.code.clone());
    }
    let mut pairs = vec![None; tokens.len()];
    let mut stack = Vec::new();
    for (index, token) in tokens.iter().enumerate() {
        if let ExpandedToken::Punct(value) = token {
            match value {
                Punct::LeftParen | Punct::LeftBracket | Punct::LeftBrace => {
                    if stack.len() == 64 {
                        return Err(failure("64 token delimiter depth"));
                    }
                    stack.push((*value, index));
                }
                Punct::RightParen | Punct::RightBracket | Punct::RightBrace => {
                    let expected = match value {
                        Punct::RightParen => Punct::LeftParen,
                        Punct::RightBracket => Punct::LeftBracket,
                        _ => Punct::LeftBrace,
                    };
                    let Some((open, begin)) = stack.pop() else {
                        return Err(failure("unbalanced loop delimiters"));
                    };
                    if open != expected {
                        return Err(failure("unbalanced loop delimiters"));
                    }
                    pairs[begin] = Some(index);
                }
                _ => {}
            }
        }
    }
    if !stack.is_empty() {
        return Err(failure("unbalanced loop delimiters"));
    }
    let mut output = String::new();
    let mut emitted = 0usize;
    let mut depth = 0usize;
    let mut append = |text: &str| -> Result<(), SpikeError> {
        if emitted >= 262_144
            || output
                .len()
                .checked_add(text.len() + 1)
                .is_none_or(|n| n > STAGE_BYTES)
        {
            return Err(err(
                "interface_array_expansion",
                "262144 tokens / 1 MiB expanded stage",
            ));
        }
        if matches!(text, "(" | "[" | "{") {
            depth += 1;
            if depth > 64 {
                return Err(err(
                    "interface_array_expansion",
                    "64 output delimiter depth",
                ));
            }
        } else if matches!(text, ")" | "]" | "}") {
            depth = depth
                .checked_sub(1)
                .ok_or_else(|| failure("unbalanced output"))?;
        }
        emitted += 1;
        output.push_str(text);
        output.push(' ');
        Ok(())
    };
    let mut index = 0;
    while index < tokens.len() {
        if tokens[index].ident() != Some("for") || !punct_at(&tokens, index + 1, Punct::LeftParen) {
            append(tokens[index].text())?;
            index += 1;
            continue;
        }
        let close = pairs[index + 1].ok_or_else(|| failure("for header"))?;
        let begin = close + 1;
        if !punct_at(&tokens, begin, Punct::LeftBrace) {
            // Unrelated loops keep their existing compiler route. An unresolved
            // unbraced interface read is still refused by varying flattening.
            append(tokens[index].text())?;
            index += 1;
            continue;
        }
        let end = pairs[begin].ok_or_else(|| failure("for body"))?;
        if dynamic[end] == dynamic[begin] {
            append(tokens[index].text())?;
            index += 1;
            continue;
        }
        let ident = |offset| tokens.get(index + offset).and_then(ExpandedToken::ident);
        let induction = ident(3).ok_or_else(|| failure("int induction identifier"))?;
        let limit = tokens
            .get(index + 9)
            .and_then(|token| match token {
                ExpandedToken::Number(value) => value.parse::<u32>().ok(),
                _ => None,
            })
            .filter(|limit| (1..=64).contains(limit))
            .ok_or_else(|| failure("literal loop limit 1..64"))?;
        if close != index + 13
            || ident(2) != Some("int")
            || !punct_at(&tokens, index + 4, Punct::Equal)
            || tokens[index + 5].text() != "0"
            || !punct_at(&tokens, index + 6, Punct::Semicolon)
            || ident(7) != Some(induction)
            || !punct_at(&tokens, index + 8, Punct::LeftAngle)
            || !punct_at(&tokens, index + 10, Punct::Semicolon)
            || !punct_at(&tokens, index + 11, Punct::Increment)
            || ident(12) != Some(induction)
        {
            return Err(failure("expected for(int i=0;i<L;++i)"));
        }
        for cursor in begin + 1..end {
            if tokens[cursor].ident().is_some_and(|name| {
                matches!(
                    name,
                    "for" | "while" | "do" | "break" | "continue" | "return" | "discard"
                )
            }) {
                return Err(failure("nested loop or early control transfer"));
            }
            if let Some(name) = tokens[cursor]
                .ident()
                .filter(|name| arrays.contains_key(name))
            {
                // Direct builtin texture(sampler, array[i]) is a read, never an
                // lvalue or an unknown inout argument. No index side effects.
                if cursor < 4
                    || tokens[cursor - 4].ident() != Some("texture")
                    || !punct_at(&tokens, cursor - 3, Punct::LeftParen)
                    || !tokens[cursor - 2]
                        .ident()
                        .is_some_and(|sampler| samplers.contains(sampler))
                    || !punct_at(&tokens, cursor - 1, Punct::Comma)
                    || !punct_at(&tokens, cursor + 1, Punct::LeftBracket)
                    || tokens.get(cursor + 2).and_then(ExpandedToken::ident) != Some(induction)
                    || !punct_at(&tokens, cursor + 3, Punct::RightBracket)
                    || !punct_at(&tokens, cursor + 4, Punct::RightParen)
                {
                    return Err(failure("only direct texture coordinate array[i] reads"));
                }
                if limit > arrays[name] {
                    return Err(failure("loop domain exceeds varying array"));
                }
            }
            if tokens[cursor].ident() == Some(induction)
                && (cursor < 2
                    || !punct_at(&tokens, cursor - 1, Punct::LeftBracket)
                    || !tokens[cursor - 2]
                        .ident()
                        .is_some_and(|name| arrays.contains_key(name))
                    || !punct_at(&tokens, cursor + 1, Punct::RightBracket))
            {
                return Err(failure("induction mutation, shadow or escape"));
            }
        }
        // One enclosing block retains statement attachment (including else),
        // and a separate original body scope retains each iteration's locals.
        append("{")?;
        for value in 0..limit {
            let literal = value.to_string();
            for token in &tokens[begin..=end] {
                append(if token.ident() == Some(induction) {
                    &literal
                } else {
                    token.text()
                })?;
            }
        }
        append("}")?;
        index = end + 1;
    }
    Ok(output)
}

fn normalize(
    parsed: &ParsedStage,
    stage: Stage,
    block: &UniformBlock,
    attributes: &[InterfaceVar],
    varyings: &[InterfaceVar],
    narrowed: &BTreeMap<String, ValueType>,
    samplers: &[SamplerBinding],
) -> Result<String, SpikeError> {
    let mut code = project_interface_loops(parsed, stage)?;
    let mut prefix = String::from("#version 450\n");
    let packed: Vec<&Declaration> = parsed
        .declarations
        .iter()
        .filter(|d| d.storage == "varying")
        .filter(|d| value_type(&d.ty).is_ok_and(|ty| packed_varying(ty, d.len)))
        .collect();
    for d in parsed
        .declarations
        .iter()
        .filter(|d| d.storage == "varying" && d.len > 1)
        .filter(|d| !packed.iter().any(|p| p.name == d.name))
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
    // HLSL fragment inputs are mutable locals (`v_TexCoord = v_TexCoord.yx;`);
    // a GLSL `in` is read-only. A written input arrives under `_we_in_<name>`
    // and is copied into a private variable of its name at entry.
    // A narrowed input (decision `shaders/narrower-fragment-input-leading`) is copied the same way, taking the
    // leading components of the producer's wider value.
    let mut written = Vec::new();
    for var in varyings {
        let mut var = var.clone();
        let narrow = narrowed.get(&var.name).copied();
        if stage == Stage::Fragment
            && !var.name.starts_with("_we_")
            && (narrow.is_some()
                || regex(&format!(
                    r"\b{}\b(?:\s*\.\s*\w+)?\s*(?:=[^=]|\+=|-=|\*=|/=|\+\+|--)",
                    regex::escape(&var.name)
                ))
                .is_match(&code))
        {
            let ty = narrow.unwrap_or(var.ty);
            prefix.push_str(&format!("{} {};\n", ty.glsl(), var.name));
            let swizzle = match narrow.and_then(float_width) {
                Some(1) => ".x",
                Some(2) => ".xy",
                Some(3) => ".xyz",
                _ => "",
            };
            written.push((var.name.clone(), swizzle));
            var.name = format!("_we_in_{}", var.name);
        }
        prefix.push_str(&variable(
            &var,
            if stage == Stage::Vertex { "out" } else { "in" },
        ));
    }
    if !written.is_empty() {
        let entry = regex(r"\bvoid\s+main\s*\(\s*(?:void\s*)?\)\s*\{");
        let mut entries = entry.find_iter(&code);
        let (Some(main), None) = (entries.next(), entries.next()) else {
            return Err(err("written_input_entry", "expected one void main()"));
        };
        let copies: String = written
            .iter()
            .map(|(name, swizzle)| format!("{name}=_we_in_{name}{swizzle};"))
            .collect();
        code.insert_str(main.end(), &copies);
    }
    if !packed.is_empty() {
        code = lower_packed_varyings(&code, stage, &packed, &mut prefix)?;
    }
    if stage == Stage::Fragment {
        prefix.push_str("layout(location=0) out vec4 _we_fragment_color;\n");
        code = regex(r"\bgl_FragColor\b")
            .replace_all(&code, "_we_fragment_color")
            .into_owned();
    }
    let mut padded_arrays = Vec::new();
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
            let padded = padded_array_slot(f);
            if padded.is_some() {
                padded_arrays.push(f);
            }
            prefix.push_str(&format!(
                "{} {}{};\n",
                padded.map_or(f.ty.glsl(), |(slot, _)| slot),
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
    if !padded_arrays.is_empty() {
        code = lower_padded_arrays(&code, &padded_arrays, &mut prefix)?;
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

/// Packed scalar varying arrays (see [`packed_varying`]): each stage keeps a
/// private `float _we_va_<name>[N]`. The vertex stage runs the authored `main`
/// and then stores the array into its `vec4` slots; the fragment stage loads
/// the slots into the array before the authored `main` body. Must run after
/// the stage's interface declarations are in `prefix`.
fn lower_packed_varyings(
    code: &str,
    stage: Stage,
    packed: &[&Declaration],
    prefix: &mut String,
) -> Result<String, SpikeError> {
    let entry = regex(r"\bvoid\s+main\s*\(\s*(?:void\s*)?\)\s*\{");
    let mut entries = entry.find_iter(code);
    let (Some(main), None) = (entries.next(), entries.next()) else {
        return Err(err("packed_varying_entry", "expected one void main()"));
    };
    let mut transfer = String::new();
    for d in packed {
        prefix.push_str(&format!("float _we_va_{}[{}];\n", d.name, d.len));
        for slot in 0..d.len.div_ceil(4) {
            let lanes = (0..4).map(|lane| slot * 4 + lane);
            if stage == Stage::Vertex {
                let elements: Vec<String> = lanes
                    .map(|index| {
                        if index < d.len {
                            format!("_we_va_{}[{index}]", d.name)
                        } else {
                            "0.0".to_owned()
                        }
                    })
                    .collect();
                transfer.push_str(&format!(
                    "_we_p_{}_{slot}=vec4({});\n",
                    d.name,
                    elements.join(",")
                ));
            } else {
                for (index, component) in lanes.zip(["x", "y", "z", "w"]) {
                    if index < d.len {
                        transfer.push_str(&format!(
                            "_we_va_{name}[{index}]=_we_p_{name}_{slot}.{component};\n",
                            name = d.name
                        ));
                    }
                }
            }
        }
    }
    let mut lowered = String::with_capacity(code.len() + 64);
    if stage == Stage::Vertex {
        // The authored body may `return` early; the stores follow its call.
        lowered.push_str(&code[..main.start()]);
        lowered.push_str("void _we_vertex_main(){");
        lowered.push_str(&code[main.end()..]);
        lowered.push_str("\nvoid main(){_we_vertex_main();\n");
        lowered.push_str(&transfer);
        lowered.push_str("}\n");
    } else {
        prefix.push_str("void _we_load_varying_arrays(){\n");
        prefix.push_str(&transfer);
        prefix.push_str("}\n");
        lowered.push_str(&code[..main.end()]);
        lowered.push_str("_we_load_varying_arrays();");
        lowered.push_str(&code[main.end()..]);
    }
    for d in packed {
        lowered = regex(&format!(r"\b{}\b", regex::escape(&d.name)))
            .replace_all(&lowered, format!("_we_va_{}", d.name))
            .into_owned();
    }
    Ok(lowered)
}

/// std140 gives scalar/vec2/vec3 array elements a 16-byte stride that WGSL cannot
/// express for those element types. Such a uniform is declared as its padded
/// vec4/ivec4 slot array (identical bytes) and copied into a private array of the
/// authored type at entry, so authored reads and by-value arguments keep types.
fn padded_array_slot(field: &UniformField) -> Option<(&'static str, &'static str)> {
    if field.array_len <= 1 {
        return None;
    }
    match field.ty {
        ValueType::Float => Some(("vec4", ".x")),
        ValueType::Int => Some(("ivec4", ".x")),
        ValueType::Vec2 => Some(("vec4", ".xy")),
        ValueType::Vec3 => Some(("vec4", ".xyz")),
        ValueType::Vec4 | ValueType::Mat3 | ValueType::Mat4 => None,
    }
}

fn lower_padded_arrays(
    code: &str,
    fields: &[&UniformField],
    prefix: &mut String,
) -> Result<String, SpikeError> {
    let entry = regex(r"\bvoid\s+main\s*\(\s*(?:void\s*)?\)\s*\{");
    let mut entries = entry.find_iter(code);
    let (Some(main), None) = (entries.next(), entries.next()) else {
        return Err(err("uniform_array_entry", "expected one void main()"));
    };
    let mut loader = String::from("void _we_load_uniform_arrays(){\n");
    for field in fields {
        let (_, swizzle) = padded_array_slot(field).expect("caller selected padded arrays");
        prefix.push_str(&format!(
            "{} _we_ua_{}[{}];\n",
            field.ty.glsl(),
            field.name,
            field.array_len
        ));
        for index in 0..field.array_len {
            loader.push_str(&format!(
                "_we_ua_{name}[{index}]={name}[{index}]{swizzle};\n",
                name = field.name
            ));
        }
    }
    loader.push_str("}\n");
    let mut lowered = String::with_capacity(code.len() + 64);
    lowered.push_str(&code[..main.end()]);
    lowered.push_str("_we_load_uniform_arrays();");
    lowered.push_str(&code[main.end()..]);
    for field in fields {
        lowered = regex(&format!(r"\b{}\b", regex::escape(&field.name)))
            .replace_all(&lowered, format!("_we_ua_{}", field.name))
            .into_owned();
    }
    prefix.push_str(&loader);
    Ok(lowered)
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
    let combos = source.material_combos.iter().chain(&source.override_combos);
    for (name, _) in combos.clone() {
        if !identifier(name) {
            return Err(err("combo_identifier", name));
        }
    }
    let explicit = super::input::effective_combos(combos.map(|(name, value)| (name, *value)));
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
    // Material keys of every value uniform in the unpreprocessed source, including
    // combo-disabled branches. A constant naming one of these has a known owner.
    let declared: BTreeSet<String> = vm
        .iter()
        .chain(&fm)
        .filter(|meta| meta.name.is_some() && meta.ty.as_deref() != Some("sampler2D"))
        .filter_map(|meta| meta.data.get("material").and_then(Value::as_str))
        .map(str::to_owned)
        .collect();
    let mut vertex = preprocess(&vs, &definitions, vm)?;
    let mut fragment = preprocess(&fs, &definitions, fm)?;
    // A declared but unread interface is not a host vertex semantic. In particular,
    // preprocessor-disabled vertex color must not require a fabricated color stream.
    vertex.declarations.retain(|declaration| {
        declaration.storage != "attribute"
            || regex(&format!(r"\b{}\b", declaration.name)).is_match(&vertex.code)
    });
    // GLSL permits an unused fragment input without a producer (decision `shaders/unread-fragment-input-omitted`):
    // a link fails only for a statically read one. Keep every read input
    // strict; an absent declaration that no code reads — not even through a
    // reference a same-named local shadows — is omitted.
    fragment.declarations.retain(|declaration| {
        declaration.storage != "varying"
            || vertex
                .declarations
                .iter()
                .any(|output| output.storage == "varying" && output.name == declaration.name)
            || statically_read(&fragment.code, &declaration.name)
    });
    // An unread sampler default is not an active graph dependency. Explicit
    // material texture slots still undergo the strict inactive-slot check below.
    // A declared `g_TextureNResolution` in either stage keeps sampler N bound
    // when a texture or default exists: the engine derives that value from it.
    // An assetless slot binds nothing; its resolution is the zero GL default.
    let resolutions: BTreeSet<String> = [&vertex, &fragment]
        .into_iter()
        .flat_map(|parsed| &parsed.declarations)
        .filter(|d| d.storage == "uniform" && d.ty == "vec4")
        .filter_map(|d| d.name.strip_suffix("Resolution").map(str::to_owned))
        .collect();
    for parsed in [&mut vertex, &mut fragment] {
        let metadata = parsed.metadata.clone();
        parsed.declarations.retain(|declaration| {
            if declaration.storage != "uniform" || declaration.ty != "sampler2D" {
                return true;
            }
            if regex(&format!(r"\b{}\b", declaration.name)).is_match(&parsed.code) {
                return true;
            }
            if !resolutions.contains(&declaration.name) {
                return false;
            }
            // Only the resolution may read it: keep it when something is
            // bound. Slot 0 is always the pass source.
            let has_default = metadata.iter().any(|meta| {
                meta.name.as_deref() == Some(declaration.name.as_str())
                    && meta.data.get("default").and_then(Value::as_str).is_some()
            });
            has_default
                || sampler_slot(&declaration.name)
                    .is_ok_and(|slot| slot == 0 || textures.contains_key(&slot))
        });
    }
    let attributes = interface(&vertex.declarations, "attribute")?;
    let varyings = interface(&vertex.declarations, "varying")?;
    let fragment_varyings = interface(&fragment.declarations, "varying")?;
    // A vertex may produce outputs the fragment does not consume. Preserve the
    // producer's shared locations; every retained fragment input stays strict.
    if fragment_varyings.len() > varyings.len() {
        return Err(err(
            "linked_varyings",
            "fragment input count exceeds vertex outputs",
        ));
    }
    // A fragment input narrower than its float producer reads the leading
    // components, as a D3D pixel shader reads a subset of the register the
    // vertex shader wrote (decision `shaders/narrower-fragment-input-leading`).
    let mut narrowed = BTreeMap::new();
    for var in &fragment_varyings {
        match varyings.iter().find(|v| v.name == var.name) {
            Some(v) if v.ty == var.ty && v.array_len == var.array_len => {}
            Some(v)
                if v.array_len == 1
                    && var.array_len == 1
                    && float_width(var.ty).is_some_and(|narrow| {
                        float_width(v.ty).is_some_and(|wide| narrow < wide)
                    }) =>
            {
                narrowed.insert(var.name.clone(), var.ty);
            }
            _ => return Err(err("linked_varying_type", &var.name)),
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
    let mut vb = uniform_block(Stage::Vertex, &vertex, source, &mut bound)?;
    let mut fb = uniform_block(Stage::Fragment, &fragment, source, &mut bound)?;
    for key in source
        .material_constants
        .keys()
        .chain(source.override_constants.keys())
    {
        if bound.contains(key) {
            // A scripted constant of a live uniform is admitted here: pass
            // preparation records it as a host-written slot (decision `scenescript/constant-script-scene-program`),
            // and a host without a SceneScript program for it refuses.
        } else if declared.contains(key) {
            // Owned by a uniform the selected combos compiled out: the value
            // (and any script) is unobservable, exactly as in the editor.
        } else if authored_constant(source, key).is_some_and(has_nested_constant_script) {
            return Err(err("constant_nested_script", key));
        } else if source.scripted_constants.contains(key) {
            return Err(err("constant_script", key));
        } else {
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
            // `require`/`requireany` only decide when the editor offers the slot;
            // an active sampler is bound by its texture or default like any other.
            let meta = metadata_for(parsed, d)?;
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
    // A slot whose sampler the source declares but the selected combos leave
    // unread (e.g. pulse noise under AUDIOPROCESSING) is inert and not bound.
    // A texture for a slot no source declaration names stays a strict error.
    let declared_samplers = regex(r"\buniform\s+sampler2D\s+g_Texture(\d+)\b");
    let declared_slots: BTreeSet<u32> = [&source.vertex, &source.fragment]
        .into_iter()
        .flat_map(|stage| declared_samplers.captures_iter(stage))
        .filter_map(|capture| capture[1].parse().ok())
        .collect();
    for slot in textures.keys() {
        if !samplers.contains_key(slot) && !declared_slots.contains(slot) {
            return Err(err("inactive_texture_slot", slot.to_string()));
        }
    }
    // The resolution of a declared sampler that the combos leave unread and
    // unbound (blur_combine's mask under MASK 0) has no texture to measure:
    // like an unset GL uniform it is zero. Any other unbound read still refuses.
    for block in [&mut vb, &mut fb] {
        for field in &mut block.fields {
            let Some(name) = field.name.strip_suffix("Resolution") else {
                continue;
            };
            if field.ty == ValueType::Vec4
                && field.value.is_none()
                && resolutions.contains(name)
                && let Ok(slot) = sampler_slot(name)
                && slot != 0
                && declared_slots.contains(&slot)
                && !samplers.contains_key(&slot)
            {
                field.value = Some(ConstantValue::Floats(vec![0.0; 4]));
            }
        }
    }
    let samplers: Vec<_> = samplers.into_values().collect();
    let normalized_vertex = normalize(
        &vertex,
        Stage::Vertex,
        &vb,
        &attributes,
        &varyings,
        &BTreeMap::new(),
        &samplers,
    )?;
    let normalized_fragment = normalize(
        &fragment,
        Stage::Fragment,
        &fb,
        &attributes,
        &varyings,
        &narrowed,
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
    pack_uniforms(block, builtins, false)
}

/// Host engine uniforms replace authored defaults, matching CPass setup order.
/// The caller supplies only recognized, strictly typed engine values.
pub(crate) fn pack_uniform_block_with_host_values(
    block: &UniformBlock,
    builtins: &BTreeMap<String, ConstantValue>,
) -> Result<Vec<u8>, SpikeError> {
    pack_uniforms(block, builtins, true)
}

fn pack_uniforms(
    block: &UniformBlock,
    builtins: &BTreeMap<String, ConstantValue>,
    host_priority: bool,
) -> Result<Vec<u8>, SpikeError> {
    if block.byte_len > 65536 {
        return Err(err("uniform_block_bytes", "64 KiB"));
    }
    let mut bytes = vec![0; block.byte_len as usize];
    for f in &block.fields {
        let v = if host_priority {
            builtins.get(&f.name).or(f.value.as_ref())
        } else {
            f.value.as_ref().or_else(|| builtins.get(&f.name))
        }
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

#[cfg(test)]
mod local_combo_tests {
    use super::*;
    #[test]
    fn single_element_uniform_arrays_become_plain_values_with_subscripts_dropped() {
        let out = scalarize_single_uniform_arrays(
            "uniform vec4 c[1];uniform vec4 d[2];varying float v[1];\
             void main(){x=c[0].rgb*c[l].w+c[a[i]].x+d[1].x+cc[0];}",
        )
        .unwrap();
        assert_eq!(
            out,
            "uniform vec4 c;uniform vec4 d[2];varying float v[1];\
             void main(){x=c.rgb*c.w+c.x+d[1].x+cc[0];}"
        );
        assert!(scalarize_single_uniform_arrays("uniform vec4 c[1];x=c[0;").is_err());
    }

    #[test]
    fn legacy_expanded_identifier_census_avoids_existing_generated_names() {
        // The public guard refuses authored reserved names; pp-rs does not
        // support token paste. Test the expanded-token boundary directly.
        let mut tokens = expanded_tokens("#define EXISTING _we_legacy_0\n#define LOCAL sample\nvoid main(){vec4 EXISTING;vec4 LOCAL;LOCAL=EXISTING;}").unwrap();
        legalize_local_identifiers(&mut tokens).unwrap();
        let output = render_expanded(&tokens).unwrap();
        assert!(output.contains("vec4 _we_legacy_0 ; vec4 _we_legacy_1 ;"));
        assert!(output.contains("_we_legacy_1 = _we_legacy_0 ;"));
    }

    #[test]
    fn legacy_identifier_expansion_and_scope_bounds_refuse_adversarial_inputs() {
        let repeated = format!("void main(){{{}vec4 x;}}", "sample ".repeat(100_000));
        let mut tokens = expanded_tokens(&repeated).unwrap();
        assert_eq!(
            legalize_local_identifiers(&mut tokens).unwrap_err().feature,
            "legacy_identifier_scope"
        );
        let nested = format!(
            "void main(){{float sample;{}sample{};}}",
            "(".repeat(64),
            ")".repeat(64)
        );
        let mut tokens = expanded_tokens(&nested).unwrap();
        assert_eq!(
            legalize_local_identifiers(&mut tokens).unwrap_err().feature,
            "legacy_identifier_depth"
        );
        assert_eq!(
            expanded_tokens(&";".repeat(262_145)).unwrap_err().feature,
            "preprocessed_tokens"
        );
        let huge_identifiers = format!(
            "{} {}",
            "a".repeat(STAGE_BYTES / 2),
            "b".repeat(STAGE_BYTES / 2)
        );
        assert_eq!(
            expanded_tokens(&huge_identifiers).unwrap_err().feature,
            "expanded_stage_bytes"
        );
    }

    #[test]
    fn ordinary_combo_missing_default_is_zero_but_malformed_default_is_never_hidden_by_override() {
        let metadata = |data| Metadata {
            name: None,
            ty: None,
            data,
        };
        let absent = metadata(serde_json::json!({"combo":"COPYBG"}));
        assert_eq!(
            discover(
                std::slice::from_ref(&absent),
                &BTreeMap::new(),
                &BTreeMap::new()
            )
            .unwrap()["COPYBG"],
            0
        );
        let explicit = BTreeMap::from([("COPYBG".into(), 1)]);
        assert!(
            discover(&[absent], &explicit, &BTreeMap::new())
                .unwrap()
                .is_empty()
        );
        let valid = metadata(serde_json::json!({"combo":"KERNEL","default":1}));
        assert_eq!(
            discover(&[valid], &BTreeMap::new(), &BTreeMap::new()).unwrap()["KERNEL"],
            1
        );
        for value in [
            Value::Null,
            serde_json::json!("0"),
            serde_json::json!(0.5),
            serde_json::json!(2147483648i64),
        ] {
            let malformed = metadata(serde_json::json!({"combo":"COPYBG","default":value}));
            assert_eq!(
                discover(&[malformed], &explicit, &BTreeMap::new())
                    .unwrap_err()
                    .feature,
                "combo_default"
            );
        }
    }

    #[test]
    fn only_endif_at_depth_zero_is_dropped() {
        let source = "#if A\nx\n#endif\n// #if in a comment\n/* #ifdef B */\n#endif // stray\ny\n";
        assert_eq!(
            drop_unmatched_endif(source),
            "#if A\nx\n#endif\n// #if in a comment\n/* #ifdef B */\n\ny\n"
        );
        let nested = "#ifdef A\n#ifndef B\n#endif\n#endif\n";
        assert!(matches!(
            drop_unmatched_endif(nested),
            std::borrow::Cow::Borrowed(_)
        ));
        // A stray `#else` and an unterminated block keep the strict errors.
        assert!(expanded_tokens(&drop_unmatched_endif("#else\n#endif\n")).is_err());
        assert!(expanded_tokens(&drop_unmatched_endif("#if 1\nx\n")).is_err());
        assert!(expanded_tokens(&drop_unmatched_endif("#if 1\nx\n#endif\n#endif\n")).is_ok());
    }

    #[test]
    fn integer_compound_assignment_promotes_like_hlsl() {
        let convert = |code: &str| hlsl_compound_assignments(code).unwrap();
        assert_eq!(
            convert("int bar = int ( step ( a , b ) ) ; bar *= 1.0 - s ;"),
            "int bar = int ( step ( a , b ) ) ; bar = int ( float ( bar ) * float ( 1.0 - s ) ) ; "
        );
        assert_eq!(
            convert("uint n ; if ( c ) n += f > 0.0 ;"),
            "uint n ; if ( c ) n = uint ( float ( n ) + float ( f > 0.0 ) ) ; "
        );
        // Declarator lists register every name.
        assert_eq!(
            convert("int a , b ; b /= x ;"),
            "int a , b ; b = int ( float ( b ) / float ( x ) ) ; "
        );
        // A bool right side converts to 0/1 for any target.
        assert_eq!(
            convert("vec2 c ; c . x += a - b < 0.0 ; float bar ; bar *= x > 0.0 && y < 1.0 ;"),
            "vec2 c ; c . x += float ( a - b < 0.0 ) ; float bar ; bar *= float ( x > 0.0 && y < 1.0 ) ; "
        );
        assert_eq!(
            convert("float m [ 2 ] ; m [ i + 1 ] -= ! ok ;"),
            "float m [ 2 ] ; m [ i + 1 ] -= float ( ! ok ) ; "
        );
        // Integer right sides, float targets, `for` headers, element and
        // ambiguous targets, `?:` and nested comparisons and other operators
        // keep their text.
        for kept in [
            "int i = 0 ; int k ; i += 1 ; i -= k * 2 ;",
            "float f ; f *= 0.5 ;",
            "int i ; for ( i = 0 ; i < 4 ; i += 1.0 ) { }",
            "int v [ 2 ] ; v [ 0 ] *= 0.5 ;",
            "int t ; float g ( float t ) { t *= 0.5 ; return t ; }",
            "int s ; s <<= 1.5 ;",
            "float f ; f += a < b ? 1.0 : 2.0 ;",
            "float f ; f += step ( a < b , 1.0 ) ;",
        ] {
            let expected: String = kept
                .split_whitespace()
                .map(|token| format!("{token} "))
                .collect();
            assert_eq!(convert(kept), expected, "{kept}");
        }
    }

    #[test]
    fn literal_conditions_become_bools_like_hlsl() {
        assert_eq!(
            hlsl_literal_conditions("v += 0 ? a : 0.5 ; w = ( 2u ? b : c ) ;"),
            "v += false ? a : 0.5 ; w = ( true ? b : c ) ; "
        );
        assert_eq!(
            hlsl_literal_conditions("if ( 1 ) { } while ( 0 ) { }"),
            "if ( true ) { } while ( false ) { } "
        );
        // Literals inside a larger condition or outside conditions are kept.
        for kept in [
            "x = a * 0 ? b : c ;",
            "if ( 1 > a ) { }",
            "f ( 1 ) ;",
            "x = 1.0 ? a : b ;",
        ] {
            assert_eq!(hlsl_literal_conditions(kept), format!("{kept} "));
        }
    }

    #[test]
    fn scalar_varying_arrays_pack_four_per_location_within_the_limit() {
        let decl = |storage: &str, ty: &str, name: &str, len| Declaration {
            storage: storage.into(),
            name: name.into(),
            ty: ty.into(),
            len,
        };
        let vars = interface(
            &[
                decl("varying", "vec4", "v_TexCoord", 1),
                decl("varying", "float", "level", 30),
                decl("varying", "vec2", "taps", 3),
            ],
            "varying",
        )
        .unwrap();
        assert_eq!(
            vars.iter().map(|v| v.location).collect::<Vec<_>>(),
            [0, 1, 9]
        );
        let flat = flatten_interface(&vars).unwrap();
        assert_eq!(flat.len(), 1 + 8 + 3);
        assert_eq!(flat[1].name, "_we_p_level_0");
        assert_eq!(flat[8].name, "_we_p_level_7");
        assert_eq!((flat[8].ty, flat[8].location), (ValueType::Vec4, 8));
        assert_eq!(flat[9].name, "_we_v_taps_0");
        // 64 floats need 16 slots: with one more varying the limit is exceeded.
        let full = [decl("varying", "float", "level", 64)];
        assert!(interface(&full, "varying").is_ok());
        let over = [decl("varying", "vec2", "uv", 1), full[0].clone()];
        assert_eq!(
            interface(&over, "varying").unwrap_err().feature,
            "interface_locations"
        );
        // Attributes and vector arrays stay one location per element.
        assert!(interface(&[decl("varying", "vec4", "taps", 17)], "varying").is_err());
        assert!(interface(&[decl("attribute", "float", "a", 17)], "attribute").is_err());
    }
}
