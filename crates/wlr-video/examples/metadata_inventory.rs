//! CPU-only bounded metadata inspection; input is an already opened regular file on stdin.
use serde_json::json;
use std::fs::File;
use wlr_video::{PrepareCancel, VideoError, inspect_metadata};

fn kind(error: &VideoError) -> &'static str {
    match error {
        VideoError::Cancelled => "cancelled",
        VideoError::Cleanup(_) => "cleanup",
        VideoError::Io(_) => "io",
        VideoError::Json(_) => "json",
        VideoError::Limit(_) => "limit",
        VideoError::Unsupported(_) => "unsupported",
        VideoError::Protocol(_) => "protocol",
        VideoError::Timeout(_) => "timeout",
        VideoError::Unreadable(_) | VideoError::Undecodable(_) | VideoError::Backend(_, _) => {
            "backend"
        }
    }
}
fn main() -> Result<(), Box<dyn std::error::Error>> {
    let input = File::from(rustix::io::dup(std::io::stdin())?);
    let mut result = match inspect_metadata(&input, &PrepareCancel::new()) {
        Ok(metadata) => {
            let admission = match metadata.admit_sdr() {
                Ok(info) => json!({"status":"admitted", "width":info.width,"height":info.height,
                    "codec":info.codec,"color_assumptions":info.color_assumptions}),
                Err(error) => {
                    json!({"status":"rejected","kind":kind(&error),"reason":error.to_string()})
                }
            };
            json!({"inspection":"ok","facts":metadata.facts(),"vfr_header_candidate":metadata.vfr_header_candidate(),
                "timing_proof":"UNKNOWN_HEADER_ONLY","admission":admission})
        }
        Err(error) => json!({"inspection":"failed","kind":kind(&error),"reason":error.to_string(),
            "admission":{"status":"unknown"}}),
    };
    result["inspector_version"] = json!(env!("CARGO_PKG_VERSION"));
    result["demuxer_scope"] = json!("mov,matroska,webm,avi; file,pipe; metadata only");
    println!("{result}");
    Ok(())
}
