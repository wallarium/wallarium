//! CPU-only proof entry for bounded properties and explicitly allowlisted presets.

use std::{collections::BTreeMap, io::Read, path::PathBuf};

use serde_json::json;
use wlr_content::{Limits, resolve_project};

const MAX_ARGUMENTS: usize = 512;
const MAX_ARGUMENT_BYTES: usize = 128 << 10;
const MAX_DEPENDENCIES: usize = 128;
const MAX_PROBES: usize = 16;
const MAX_TOTAL_IMPORT_BYTES: u64 = 128 << 20;

fn invalid(message: &str) -> std::io::Error {
    std::io::Error::other(message)
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut arguments = Vec::new();
    let mut argument_bytes = 0usize;
    for argument in std::env::args_os().skip(1) {
        let argument = argument
            .into_string()
            .map_err(|_| invalid("arguments must be UTF-8"))?;
        argument_bytes += argument.len();
        if arguments.len() >= MAX_ARGUMENTS
            || argument.len() > 4096
            || argument_bytes > MAX_ARGUMENT_BYTES
        {
            return Err(invalid("argument budget exceeded").into());
        }
        arguments.push(argument);
    }
    let mut arguments = arguments.into_iter();
    let selected = arguments.next().ok_or_else(|| invalid(
        "usage: inspect_properties SELECTED_ROOT [--dependency ID=ROOT] [--import INDEX:files/RELATIVE]",
    ))?;
    let mut dependencies = BTreeMap::new();
    let mut probes: Vec<(usize, String)> = Vec::new();
    while let Some(option) = arguments.next() {
        let value = arguments
            .next()
            .ok_or_else(|| invalid("option requires a value"))?;
        match option.as_str() {
            "--dependency" => {
                let (identifier, root) = value
                    .split_once('=')
                    .ok_or_else(|| invalid("dependency requires ID=ROOT"))?;
                if identifier.is_empty()
                    || identifier.len() > 128
                    || root.is_empty()
                    || !identifier
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
                {
                    return Err(invalid("invalid dependency identifier or empty root").into());
                }
                if dependencies.len() >= MAX_DEPENDENCIES
                    || dependencies
                        .insert(identifier.to_owned(), PathBuf::from(root))
                        .is_some()
                {
                    return Err(
                        invalid("duplicate dependency or dependency budget exceeded").into(),
                    );
                }
            }
            "--import" => {
                let (index, relative) = value
                    .split_once(':')
                    .ok_or_else(|| invalid("import requires INDEX:RELATIVE"))?;
                let index: usize = index
                    .parse()
                    .map_err(|_| invalid("invalid import origin index"))?;
                if relative.is_empty()
                    || relative.len() > 1024
                    || probes.len() >= MAX_PROBES
                    || probes.iter().any(|(prior_index, prior_relative)| {
                        *prior_index == index && prior_relative == relative
                    })
                {
                    return Err(invalid("duplicate import or import probe budget exceeded").into());
                }
                probes.push((index, relative.to_owned()));
            }
            _ => return Err(invalid("unknown option").into()),
        }
    }
    let resolved = resolve_project(&PathBuf::from(selected), &dependencies)?;
    let definitions = resolved.properties().definitions();
    let overridden = definitions
        .keys()
        .filter(|key| resolved.value_import_origin(key).is_some())
        .count();
    let changed = definitions
        .values()
        .filter(|definition| definition.value() != definition.authored().get("value"))
        .count();
    let origins: Vec<_> = resolved
        .import_origins()
        .iter()
        .enumerate()
        .map(|(index, origin)| {
            let mapped = definitions
                .keys()
                .filter(|key| {
                    resolved
                        .value_import_origin(key)
                        .is_some_and(|mapped| std::ptr::eq(mapped, origin))
                })
                .count();
            json!({"index":index,"mapped_properties":mapped})
        })
        .collect();
    let mut total_bytes = 0u64;
    let mut imports = Vec::new();
    let mut scratch = [0u8; 16 << 10];
    for (index, relative) in probes {
        let origin = resolved
            .import_origins()
            .get(index)
            .ok_or_else(|| invalid("import origin index out of range"))?;
        let mut file = resolved.open_import(origin, &relative)?;
        let mut bytes = 0u64;
        loop {
            let count = file.read(&mut scratch)?;
            if count == 0 {
                break;
            }
            bytes += count as u64;
            total_bytes += count as u64;
            if bytes > Limits::default().asset_bytes as u64 || total_bytes > MAX_TOTAL_IMPORT_BYTES
            {
                return Err(invalid("import read budget exceeded").into());
            }
        }
        // Deliberately omit CLI roots, dependency IDs, property names and raw values.
        imports.push(json!({"origin_index":index,"bytes_read":bytes}));
    }
    let report = json!({
        "schema":1,
        "kind":format!("{:?}", resolved.project().kind()),
        "entry":resolved.project().file(),
        "definitions":definitions.len(),
        "preset_overridden":overridden,
        "changed_defaults":changed,
        "external_keys":resolved.properties().external_overrides().len(),
        "origins":origins,
        "imports":imports,
        "total_import_bytes":total_bytes,
    });
    serde_json::to_writer_pretty(std::io::stdout().lock(), &report)?;
    Ok(())
}
