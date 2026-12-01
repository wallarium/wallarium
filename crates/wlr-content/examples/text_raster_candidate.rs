//! Frozen-input F08 candidate export, independent of native reference metrics.

use std::{
    collections::BTreeMap,
    fs::OpenOptions,
    io::{Read, Write},
    os::unix::fs::OpenOptionsExt,
    path::{Component, Path, PathBuf},
};

use serde_json::json;
use wlr_content::{Limits, rasterize_text};

const FONT: &[u8] = include_bytes!("../../../fixtures/fonts/dejavu-sans/DejaVuSans.ttf");
const FONT_SHA256: &str = "6038a160b491e121c1f12c7bccb4a9c8730296e3adc1086a059404ed84b7451c";
const FONT_LIMIT: u64 = 8 << 20;
const OUTPUT_LIMIT: usize = 1 << 20;

fn invalid(message: &str) -> std::io::Error {
    std::io::Error::other(message)
}

fn output(prefix: &Path, suffix: &str) -> PathBuf {
    let mut path = prefix.as_os_str().to_owned();
    path.push(suffix);
    PathBuf::from(path)
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut options = BTreeMap::new();
    let mut arguments = std::env::args_os().skip(1);
    let mut total_bytes = 0usize;
    for _ in 0..4 {
        let key = arguments.next().ok_or_else(|| invalid(
            "usage: --font FONT --case arabic|arabic-marks|latin --size-px 32|64 --output ABS_PREFIX",
        ))?.into_string().map_err(|_| invalid("option must be UTF-8"))?;
        let value = arguments
            .next()
            .ok_or_else(|| invalid("option requires a value"))?
            .into_string()
            .map_err(|_| invalid("option value must be UTF-8"))?;
        total_bytes += key.len() + value.len();
        if key.len() > 32 || value.len() > 4096 || total_bytes > 16384 {
            return Err(invalid("argument byte budget exceeded").into());
        }
        if !["--font", "--case", "--size-px", "--output"].contains(&key.as_str())
            || options.insert(key, value).is_some()
        {
            return Err(invalid("unknown or duplicate option").into());
        }
    }
    if arguments.next().is_some() {
        return Err(invalid("exactly four options required").into());
    }
    let (text, direction) = match options["--case"].as_str() {
        "arabic" => ("سلام عالم", "rtl"),
        "arabic-marks" => ("سَلَام عَالَم", "rtl"),
        "latin" => ("AV gyp", "ltr"),
        _ => return Err(invalid("unknown fixed candidate case").into()),
    };
    let size = match options["--size-px"].as_str() {
        "32" => 32u32,
        "64" => 64u32,
        _ => return Err(invalid("size must be exactly 32 or 64 pixels per em").into()),
    };
    let prefix = Path::new(&options["--output"]);
    if !prefix.is_absolute()
        || !matches!(prefix.components().next_back(), Some(Component::Normal(_)))
    {
        return Err(invalid("output prefix must be an absolute file prefix").into());
    }
    let parent = prefix
        .parent()
        .ok_or_else(|| invalid("output parent required"))?;
    if !parent.is_dir() {
        return Err(invalid("output parent must already exist").into());
    }
    // A hostile FIFO must not block before the same descriptor is validated.
    let font = OpenOptions::new()
        .read(true)
        .custom_flags(rustix::fs::OFlags::NONBLOCK.bits() as i32)
        .open(&options["--font"])?;
    let metadata = font.metadata()?;
    if !metadata.is_file() || metadata.len() > FONT_LIMIT {
        return Err(invalid("font must be a regular file within 8 MiB").into());
    }
    let mut bytes = Vec::new();
    font.take(FONT_LIMIT + 1).read_to_end(&mut bytes)?;
    // Exact bytes, not the CLI path/family name, establish the recorded hash.
    if bytes.len() as u64 > FONT_LIMIT || bytes != FONT || FONT.len() != 759720 {
        return Err(invalid("font bytes differ from the frozen licensed F08 fixture").into());
    }
    let raster = rasterize_text(
        text,
        &bytes,
        size as f32,
        Limits {
            decoded_bytes: OUTPUT_LIMIT,
            ..Limits::default()
        },
    )?;
    let expected = u64::from(raster.image.width) * u64::from(raster.image.height) * 4;
    if expected != raster.image.rgba.len() as u64 {
        return Err(invalid("candidate returned non-tight RGBA output").into());
    }
    let metadata = serde_json::to_vec_pretty(&json!({
        "case_id":format!("{}-{size}",options["--case"]),
        "text":text,
        "size_px":size,
        "font_sha256":FONT_SHA256,
        "width":raster.image.width,
        "height":raster.image.height,
        "ink_origin":raster.ink_origin,
        "advance":raster.advance,
        "glyph_count":raster.glyph_count,
        "direction":direction,
        "language":null,
        "language_source":"unset",
    }))?;
    if metadata.len() > 4096 || metadata.len() + raster.image.rgba.len() > OUTPUT_LIMIT {
        return Err(invalid("candidate output exceeds 1 MiB total").into());
    }
    // Create-new refuses existing files/symlinks. A failed command may leave an
    // incomplete pair; success requires both writes, never reuse partial output.
    let mut json = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(output(prefix, ".json"))?;
    let mut rgba = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(output(prefix, ".rgba"))?;
    rgba.write_all(&raster.image.rgba)?;
    json.write_all(&metadata)?;
    Ok(())
}
