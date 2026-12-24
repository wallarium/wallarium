use std::fs::File;
use std::path::Path;

#[path = "cef_script_body.rs"]
pub(crate) mod stream_body;
use stream_body::StreamBody;

use rustix::fs::{Mode, OFlags, ResolveFlags};

use crate::WebError;
use crate::byte_range::{ByteRange, Selection};

/// One answer to a media range. Chromium asks for the rest by itself, so the length of
/// the file does not matter.
const MEDIA_CHUNK: u64 = 4 * 1024 * 1024;

#[derive(Debug)]
pub(crate) enum AssetBody {
    /// A checked image of a preset, never more than 4 MiB.
    Buffered(Vec<u8>),
    /// A file, whole or, with the first byte and the length of the file, a range of it.
    Stream {
        body: StreamBody,
        range: Option<(u64, u64)>,
    },
    /// The range begins after the end of a media file of this length.
    Unsatisfiable(u64),
    Metadata(u64),
}
/// HTTP content coding for an asset stored in its encoded form.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ContentEncoding {
    Brotli,
    Gzip,
}

impl ContentEncoding {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Brotli => "br",
            Self::Gzip => "gzip",
        }
    }
}

/// Why a request gets no file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum NoFile {
    /// It is not there, or cannot be read.
    Missing,
    /// It is there, but its extension names no type the page may get.
    UnknownType,
}

type AssetResponse = (AssetBody, &'static str, Option<ContentEncoding>);

pub(crate) const ORIGIN: &str = "https://wallpaper.invalid/";

/// An owned directory descriptor serving only rooted project files.
#[derive(Debug)]
pub struct WebAssets {
    root: File,
    entry: String,
    imports: Option<crate::cef_imports::MountedImports>,
}

impl WebAssets {
    /// Opens a trusted first-party fixture root and validates its HTML entry before startup.
    ///
    /// Linux `openat2` with beneath/no-symlink resolution is required. The project
    /// directory is never mounted into the browser. A page may ask for any number of
    /// files of any size: each goes out in small pieces as fast as it is read, so what a
    /// file costs does not depend on its size (decision `web/files-by-pace-not-by-count`).
    ///
    /// # Errors
    /// Returns an error for an invalid entry, a symlink or a missing file.
    pub fn open(root: &Path, entry: &str) -> Result<Self, WebError> {
        validate_name(entry)?;
        if !matches!(
            Path::new(entry).extension().and_then(|v| v.to_str()),
            Some("html" | "htm")
        ) {
            return Err(WebError::Asset("entry must be an HTML file".into()));
        }
        let root = rustix::fs::open(
            root,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC | OFlags::NOFOLLOW,
            Mode::empty(),
        )
        .map_err(std::io::Error::from)?;
        let assets = Self {
            root: root.into(),
            entry: entry.to_owned(),
            imports: None,
        };
        match assets.open_regular(entry)? {
            Ok(_) => Ok(assets),
            Err(reason) => Err(WebError::Asset(format!("project entry {entry}: {reason}"))),
        }
    }

    pub(crate) fn install_imports(
        &mut self,
        imports: crate::cef_imports::MountedImports,
    ) -> Result<(), WebError> {
        if self.imports.is_some() {
            return Err(WebError::Limit("preset imports already installed"));
        }
        // Random names are not a collision proof. No authored base subtree may
        // occupy the reserved prefix when imports are enabled, even if none of
        // its files happens to equal a selected slot. Plain sessions reserve none.
        match rustix::fs::openat2(
            &self.root,
            crate::cef_imports::PREFIX.trim_end_matches('/'),
            OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NONBLOCK,
            Mode::empty(),
            ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_MAGICLINKS,
        ) {
            Ok(_) => {
                return Err(WebError::Asset(
                    "preset import namespace collides with a base subtree".into(),
                ));
            }
            Err(rustix::io::Errno::NOENT) => {}
            Err(error) => {
                return Err(WebError::Asset(format!(
                    "cannot validate preset import namespace: {error}"
                )));
            }
        }
        self.imports = Some(imports);
        Ok(())
    }
    pub(crate) fn project_files(&self) -> Result<ProjectFiles, WebError> {
        Ok(ProjectFiles(self.root.try_clone()?))
    }
    pub(crate) fn into_mount(self) -> (File, String) {
        (self.root, self.entry)
    }

    /// The file a request names, or why there is none to serve.
    ///
    /// # Errors
    /// A changed preset image, or a helper that cannot open files any more.
    pub(crate) fn request_http(
        &self,
        url: &str,
        method: &str,
        range: ByteRange,
    ) -> Result<Result<AssetResponse, NoFile>, WebError> {
        let head = method == "HEAD";
        let Some(name) = request_name(url, if head { "GET" } else { method }) else {
            return Ok(Err(NoFile::Missing));
        };
        if let Some(imports) = self.imports.as_ref()
            && name.as_str().starts_with(crate::cef_imports::PREFIX)
        {
            // Generated routes are ASCII/canonical. Reject alternate encoded
            // spellings as well as double decoding; this namespace has no paths.
            if url
                .strip_prefix(ORIGIN)
                .and_then(|path| path.split(['?', '#']).next())
                != Some(name.as_str())
            {
                return Ok(Err(NoFile::Missing));
            }
            // Unknown/forged namespace paths never fall back to base assets. The
            // route has no user-supplied filesystem suffix and is decoded once.
            if head {
                return imports.metadata_with_mime(name.as_str()).map(|asset| {
                    asset
                        .map(|(length, mime)| (AssetBody::Metadata(length), mime, None))
                        .ok_or(NoFile::Missing)
                });
            }
            let bytes = imports.read_with_mime(name.as_str())?;
            return Ok(bytes
                .map(|(bytes, mime)| (AssetBody::Buffered(bytes), mime, None))
                .ok_or(NoFile::Missing));
        }
        // For the page a file that cannot be served is a file that is not there: one
        // damaged file of a project is no reason to lose the others.
        let Ok((file, length)) = self.open_regular(name.as_str())? else {
            return Ok(Err(NoFile::Missing));
        };
        let Some((mime, encoding)) = asset_representation(Path::new(name.as_str())) else {
            return Ok(Err(NoFile::UnknownType));
        };
        let body = if head {
            AssetBody::Metadata(length)
        } else if mime.starts_with("audio/") || mime.starts_with("video/") {
            media(file, length, range)
        } else {
            AssetBody::Stream {
                body: StreamBody::new(file, 0, length),
                range: None,
            }
        };
        Ok(Ok((body, mime, encoding)))
    }

    /// Opens a file of the project, or says why it cannot be served.
    ///
    /// # Errors
    /// The helper itself ran out of what it needs to open files.
    fn open_regular(&self, name: &str) -> Result<Result<(File, u64), String>, WebError> {
        open_regular(&self.root, name)
    }
}

/// The names of the files of a project, which are its author's words and nobody else's.
#[derive(Debug)]
pub(crate) struct ProjectFiles(File);

impl ProjectFiles {
    #[cfg(test)]
    pub fn open(root: &Path) -> std::io::Result<Self> {
        File::open(root).map(Self)
    }
    /// The name of the file of the project at the encoded `path` of an address, if there is
    /// one. What the user chose from elsewhere is no file of the project.
    pub fn name(&self, path: &str) -> Option<String> {
        let path = path.strip_prefix('/')?.split(['?', '#']).next()?;
        let name = EncodedRequestPath(path).decode()?;
        let file = open_regular(&self.0, name.as_str()).ok()?;
        file.ok().map(|_| name.0)
    }
}

/// The last extension of `path`, if the engine knows files with it.
pub(crate) fn known_extension(path: &str) -> Option<String> {
    let path = Path::new(path);
    asset_representation(path)?;
    Some(path.extension()?.to_str()?.to_ascii_lowercase())
}

/// Opens a file under `root`, or says why it cannot be served.
fn open_regular(root: &File, name: &str) -> Result<Result<(File, u64), String>, WebError> {
    use rustix::io::Errno;
    validate_name(name)?;
    let file = match rustix::fs::openat2(
        root,
        name,
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NONBLOCK,
        Mode::empty(),
        ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_MAGICLINKS,
    ) {
        Ok(fd) => File::from(fd),
        Err(error @ (Errno::MFILE | Errno::NFILE | Errno::NOMEM)) => {
            return Err(std::io::Error::from(error).into());
        }
        Err(error) => return Ok(Err(format!("cannot open securely: {error}"))),
    };
    Ok(match file.metadata() {
        Ok(metadata) if metadata.is_file() => Ok((file, metadata.len())),
        Ok(_) => Err("not a regular file".into()),
        Err(error) => Err(error.to_string()),
    })
}

/// Sound and video go by ranges, as the browser asks for them; other files always whole.
fn media(file: File, length: u64, range: ByteRange) -> AssetBody {
    match range.select(length) {
        Selection::Unsatisfiable => AssetBody::Unsatisfiable(length),
        Selection::Whole => AssetBody::Stream {
            body: StreamBody::new(file, 0, length),
            range: None,
        },
        Selection::Part(range) => {
            let count = (range.end - range.start).min(MEDIA_CHUNK);
            AssetBody::Stream {
                body: StreamBody::new(file, range.start, count),
                range: Some((range.start, length)),
            }
        }
    }
}

/// Classifies on-disk HTTP representations as specified in decision `web/unity-webgl-supported`.
fn asset_representation(path: &Path) -> Option<(&'static str, Option<ContentEncoding>)> {
    let outer = path.extension()?.to_str()?.to_ascii_lowercase();
    let encoding = match outer.as_str() {
        "br" => Some(ContentEncoding::Brotli),
        "gz" => Some(ContentEncoding::Gzip),
        _ => None,
    };
    let extension = if encoding.is_some() {
        let inner = Path::new(path.file_stem()?)
            .extension()?
            .to_str()?
            .to_ascii_lowercase();
        if !matches!(
            inner.as_str(),
            "js" | "mjs" | "css" | "json" | "svg" | "wasm" | "data" | "mem" | "unityweb"
        ) {
            return None;
        }
        inner
    } else {
        outer
    };
    let mime = match extension.as_str() {
        "html" | "htm" => "text/html; charset=utf-8",
        "js" | "mjs" => "text/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "wav" => "audio/wav",
        "mp3" => "audio/mpeg",
        "ogg" | "oga" | "opus" => "audio/ogg",
        "flac" => "audio/flac",
        "m4a" => "audio/mp4",
        "aac" => "audio/aac",
        "webm" => "video/webm",
        "mp4" | "m4v" => "video/mp4",
        "json" => "application/json",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "svg" => "image/svg+xml",
        "webp" => "image/webp",
        "gif" => "image/gif",
        "ttf" => "font/ttf",
        "otf" => "font/otf",
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        "wasm" => "application/wasm",
        "data" | "mem" | "unityweb" => "application/octet-stream",
        _ => return None,
    };
    Some((mime, encoding))
}

fn validate_name(name: &str) -> Result<(), WebError> {
    // This is a filesystem name, not a URL. In particular '%' is literal here:
    // decoding it again would alias a different file or introduce traversal.
    if name.is_empty()
        || name.len() > 1024
        || name.split('/').count() > 16
        || name
            .split('/')
            .any(|p| p.is_empty() || p == "." || p == "..")
        || name.chars().any(|c| c.is_control() || c == '\\')
    {
        return Err(WebError::Asset(
            "expected a UTF-8 relative file path without controls, backslashes or traversal (depth <=16)".into(),
        ));
    }
    Ok(())
}

/// A decoded, validated filesystem name. Only the request boundary constructs it;
/// downstream extension checks and openat2 never percent-decode this value.
#[derive(Debug, PartialEq, Eq)]
struct DecodedName(String);
impl DecodedName {
    fn as_str(&self) -> &str {
        &self.0
    }
}

struct EncodedRequestPath<'a>(&'a str);
impl EncodedRequestPath<'_> {
    fn decode(self) -> Option<DecodedName> {
        // Every decoded byte needs at most three encoded bytes. Keep allocation
        // bounded before reading escapes, then enforce the unchanged 1024-byte cap.
        if self.0.len() > 3 * 1024 {
            return None;
        }
        let encoded = self.0.as_bytes();
        let mut decoded = Vec::with_capacity(encoded.len().min(1024));
        let mut offset = 0;
        while offset < encoded.len() {
            let byte = if encoded[offset] == b'%' {
                let high = hex(*encoded.get(offset + 1)?)?;
                let low = hex(*encoded.get(offset + 2)?)?;
                offset += 3;
                let byte = high * 16 + low;
                // URL escapes must not create a new filesystem component or a
                // platform-dependent separator. Literal '/' is handled below.
                if matches!(byte, b'/' | b'\\') {
                    return None;
                }
                byte
            } else {
                let byte = encoded[offset];
                offset += 1;
                byte
            };
            if decoded.len() == 1024 {
                return None;
            }
            decoded.push(byte);
        }
        let name = String::from_utf8(decoded).ok()?;
        validate_name(&name).ok()?;
        Some(DecodedName(name))
    }
}

fn hex(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// Encodes a previously validated filesystem path, retaining only literal path
/// separators and RFC3986 unreserved bytes. Percent signs are always escaped.
pub(crate) fn encode_path(name: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut encoded = String::with_capacity(name.len());
    for byte in name.bytes() {
        if byte.is_ascii_alphanumeric() || b"/-._~".contains(&byte) {
            encoded.push(char::from(byte));
        } else {
            encoded.push('%');
            encoded.push(char::from(HEX[usize::from(byte >> 4)]));
            encoded.push(char::from(HEX[usize::from(byte & 15)]));
        }
    }
    encoded
}

fn request_name(url: &str, method: &str) -> Option<DecodedName> {
    if method != "GET" {
        return None;
    }
    let encoded = url.strip_prefix(ORIGIN)?.split(['?', '#']).next()?;
    EncodedRequestPath(encoded).decode()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// One production `request_http` GET of an unencoded file, read to its end.
    pub(crate) fn whole_get(
        assets: &WebAssets,
        url: &str,
    ) -> Result<Option<(Vec<u8>, &'static str)>, WebError> {
        Ok(match assets.request_http(url, "GET", ByteRange::Absent)? {
            Err(_) => None,
            Ok((AssetBody::Buffered(bytes), mime, None)) => Some((bytes, mime)),
            Ok((AssetBody::Stream { mut body, .. }, mime, None)) => {
                let mut bytes = Vec::new();
                while !body.write_next(&mut bytes)? {}
                Some((bytes, mime))
            }
            Ok(other) => panic!("expected an unencoded file, got {other:?}"),
        })
    }

    #[test]
    fn requests_cannot_escape_origin_or_namespace() {
        for url in [
            "file:///etc/passwd",
            "https://wallpaper.invalid.evil/a.js",
            "https://wallpaper.invalid/../a.js",
            "https://wallpaper.invalid/%2e%2e/a.js",
            "https://wallpaper.invalid/a%2fb.js",
            "https://wallpaper.invalid//a.js",
            "https://wallpaper.invalid/a\\b.js",
        ] {
            assert_eq!(request_name(url, "GET"), None, "url {url}");
        }
        assert_eq!(
            request_name("https://wallpaper.invalid/sub/main.js?v=1", "GET").map(|name| name.0),
            Some("sub/main.js".to_owned())
        );
        assert_eq!(request_name("https://wallpaper.invalid/a.js", "POST"), None);
    }
}

#[cfg(test)]
#[path = "asset_url_tests.rs"]
mod url_tests;

#[cfg(test)]
#[path = "assets_large_script_tests.rs"]
mod large_script_tests;
