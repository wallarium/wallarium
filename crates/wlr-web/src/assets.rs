use std::fs::File;
use std::io::Read;
use std::path::Path;
use std::time::{Duration, Instant};

#[path = "cef_script_body.rs"]
pub(crate) mod stream_body;
use stream_body::StreamBody;

use rustix::fs::{Mode, OFlags, ResolveFlags};

use crate::WebError;
use crate::byte_range::{ByteRange, Selection};
use crate::cef_rate::FixedWindow;

pub(crate) const MAX_ASSET_BYTES: u64 = crate::cef_imports::MAX_FILE_BYTES;
const MAX_BUFFERED_BYTES: u64 = 32 * 1024 * 1024;
const MAX_REQUESTS: u64 = 512;
const MAX_SCRIPT_BYTES: u64 = 64 * 1024 * 1024;
const MAX_BINARY_BYTES: u64 = 256 * 1024 * 1024;
/// One answer to a media range. Chromium asks for the rest by itself, so the length of
/// the file does not matter.
const MEDIA_CHUNK: u64 = MAX_ASSET_BYTES;
const MAX_STREAM_RESERVATIONS: u64 = 512 * 1024 * 1024;

#[derive(Debug)]
pub(crate) enum AssetBody {
    Buffered(Vec<u8>),
    /// The range begins after the end of a media file of this length.
    Unsatisfiable(u64),
    Metadata(u64),
    Stream(StreamBody),
    /// A sound or video file, whole or, with the first byte and the length of the
    /// file, a range of it.
    Media {
        body: StreamBody,
        range: Option<(u64, u64)>,
    },
    Busy,
    RangeUnsupported,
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

type AssetResponse = (AssetBody, &'static str, Option<ContentEncoding>);

/// How the file of a representation is sent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Delivery {
    /// At once or as a stream; a file over the limit ends the browser.
    UpTo(u64),
    /// Sound and video, of any length: by ranges or whole.
    Media,
}

/// Whether another body over 4 MiB may be sent now.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Places {
    pub page: bool,
    pub media: bool,
}

#[derive(Clone, Copy)]
struct HttpAdmission {
    places: Places,
    range: ByteRange,
}

/// What one kind of files may take: in a session, or in a minute of a wallpaper that
/// has no end.
#[derive(Debug)]
struct Budget {
    requests: FixedWindow,
    streams: FixedWindow,
}
impl Budget {
    fn per(window: Duration) -> Self {
        Self {
            requests: FixedWindow::new(MAX_REQUESTS, window),
            streams: FixedWindow::new(MAX_STREAM_RESERVATIONS, window),
        }
    }
}
pub(crate) const ORIGIN: &str = "https://wallpaper.invalid/";

/// An owned directory descriptor serving only bounded, rooted project files.
#[derive(Debug)]
pub struct WebAssets {
    root: File,
    entry: String,
    imports: Option<crate::cef_imports::MountedImports>,
    /// Scripts, styles, images and data. Spent, it ends the browser.
    page: Budget,
    /// Ordinary files that are read at once.
    buffered: FixedWindow,
    /// Sound and video. Spent, it only refuses more of them.
    media: Budget,
}

impl WebAssets {
    /// Opens a trusted first-party fixture root and validates its HTML entry before startup.
    ///
    /// Linux `openat2` with beneath/no-symlink resolution is required. The project
    /// directory is never mounted into the browser. Ordinary reads are capped at 4 MiB;
    /// a session permits 512 requests and 32 MiB of buffered asset reads, including repeat reads.
    /// HTTP streams are limited to 64 MiB per script and 256 MiB per binary asset.
    /// The shared reservation budget is 512 MiB per session or per 60 seconds in
    /// continuous mode (decision `web/unity-webgl-supported`). Sound and video of any
    /// length go by ranges of up to 4 MiB, on budgets of their own (decision
    /// `web/media-by-ranges`).
    ///
    /// # Errors
    /// Returns an error for an invalid entry, symlink, missing file, or exceeded budget.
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
        let mut assets = Self {
            root: root.into(),
            entry: entry.to_owned(),
            imports: None,
            page: Budget::per(Duration::MAX),
            buffered: FixedWindow::new(MAX_BUFFERED_BYTES, Duration::MAX),
            media: Budget::per(Duration::MAX),
        };
        assets.read_entry()?;
        Ok(assets)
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
    pub(crate) fn continuous(&mut self) {
        const MINUTE: Duration = Duration::from_secs(60);
        self.page = Budget::per(MINUTE);
        self.buffered = FixedWindow::new(MAX_BUFFERED_BYTES, MINUTE);
        self.media = Budget::per(MINUTE);
    }
    pub(crate) fn into_mount(self) -> (File, String) {
        (self.root, self.entry)
    }

    pub(crate) fn request_http(
        &mut self,
        url: &str,
        method: &str,
        places: Places,
        range: ByteRange,
        now: Instant,
    ) -> Result<Option<AssetResponse>, WebError> {
        self.request_inner(url, method, HttpAdmission { places, range }, now)
    }

    fn request_inner(
        &mut self,
        url: &str,
        method: &str,
        http: HttpAdmission,
        now: Instant,
    ) -> Result<Option<AssetResponse>, WebError> {
        let head = method == "HEAD";
        let name = request_name(url, if head { "GET" } else { method });
        let representation = name
            .as_ref()
            .and_then(|name| asset_representation(Path::new(name.as_str())));
        if matches!(representation, Some((_, _, Delivery::Media))) {
            if self.media.requests.charge(now, 1).is_err() {
                return Ok(Some((AssetBody::Busy, "text/plain", None)));
            }
        } else {
            self.page.requests.charge(now, 1)?;
        }
        let Some(name) = name else {
            return Ok(None);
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
                return Ok(None);
            }
            // Unknown/forged namespace paths never fall back to base assets. The
            // route has no user-supplied filesystem suffix and is decoded once.
            if head {
                return imports.metadata_with_mime(name.as_str()).map(|asset| {
                    asset.map(|(length, mime)| (AssetBody::Metadata(length), mime, None))
                });
            }
            let bytes = imports.read_with_mime(name.as_str())?;
            if let Some((bytes, _)) = &bytes {
                self.buffered.charge(now, bytes.len() as u64)?;
            }
            return Ok(bytes.map(|(bytes, mime)| (AssetBody::Buffered(bytes), mime, None)));
        }
        let Some((mime, encoding, delivery)) = representation else {
            return Ok(None);
        };
        // For the page a file that cannot be served is a file that is not there: one
        // damaged file of a project is no reason to lose the others.
        let Ok((file, length)) = self.open_regular(name.as_str())? else {
            return Ok(None);
        };
        let maximum = match delivery {
            Delivery::Media if head => return Ok(Some((AssetBody::Metadata(length), mime, None))),
            Delivery::Media => {
                let body = self.media(file, length, http, now);
                return Ok(Some((body, mime, None)));
            }
            Delivery::UpTo(maximum) => maximum,
        };
        if head {
            if length > maximum {
                return Err(WebError::Limit(
                    "HEAD asset exceeds representation byte limit",
                ));
            }
            return Ok(Some((AssetBody::Metadata(length), mime, encoding)));
        }
        if length > MAX_ASSET_BYTES && maximum > MAX_ASSET_BYTES {
            if length > maximum {
                return Err(WebError::Limit(
                    "asset stream exceeds representation byte limit",
                ));
            }
            if http.range != ByteRange::Absent && encoding.is_none() {
                return Ok(Some((AssetBody::RangeUnsupported, "text/plain", None)));
            }
            if !http.places.page {
                return Ok(Some((AssetBody::Busy, "text/plain", None)));
            }
            // Cancellation cannot refund the reservation for the full on-disk length.
            self.page.streams.charge(now, length)?;
            return Ok(Some((
                AssetBody::Stream(StreamBody::new(file, 0, length)),
                mime,
                encoding,
            )));
        }
        if length > MAX_ASSET_BYTES {
            return Err(WebError::Asset(format!(
                "{}: over the limit of 4 MiB",
                name.as_str()
            )));
        }
        self.buffered.charge(now, length)?;
        Ok(read_at_once(file, length)
            .ok()
            .map(|bytes| (AssetBody::Buffered(bytes), mime, encoding)))
    }

    /// The body of a sound or video file, or why there is none.
    fn media(&mut self, file: File, length: u64, http: HttpAdmission, now: Instant) -> AssetBody {
        match http.range.select(length) {
            Selection::Unsatisfiable => AssetBody::Unsatisfiable(length),
            // Bounded by the number of requests.
            Selection::Part(range) => {
                let count = (range.end - range.start).min(MEDIA_CHUNK);
                AssetBody::Media {
                    body: StreamBody::new(file, range.start, count),
                    range: Some((range.start, length)),
                }
            }
            Selection::Whole => {
                if (length > MAX_ASSET_BYTES && !http.places.media)
                    || self.media.streams.charge(now, length).is_err()
                {
                    return AssetBody::Busy;
                }
                AssetBody::Media {
                    body: StreamBody::new(file, 0, length),
                    range: None,
                }
            }
        }
    }

    fn read_entry(&mut self) -> Result<(), WebError> {
        let unusable = |reason| WebError::Asset(format!("project entry {}: {reason}", self.entry));
        let (file, length) = self.open_regular(&self.entry)?.map_err(unusable)?;
        if length > MAX_ASSET_BYTES {
            return Err(unusable("over the limit of 4 MiB".into()));
        }
        read_at_once(file, length)?;
        self.buffered.charge(Instant::now(), length)
    }

    /// Opens a file of the project, or says why it cannot be served.
    ///
    /// # Errors
    /// The helper itself ran out of what it needs to open files.
    fn open_regular(&self, name: &str) -> Result<Result<(File, u64), String>, WebError> {
        use rustix::io::Errno;
        validate_name(name)?;
        let file = match rustix::fs::openat2(
            &self.root,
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
}

fn read_at_once(file: File, length: u64) -> std::io::Result<Vec<u8>> {
    let mut bytes = Vec::with_capacity(length as usize);
    file.take(length).read_to_end(&mut bytes)?;
    Ok(bytes)
}

/// Classifies on-disk HTTP representations as specified in decision `web/unity-webgl-supported`.
fn asset_representation(path: &Path) -> Option<(&'static str, Option<ContentEncoding>, Delivery)> {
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
    let delivery = match extension.as_str() {
        "js" | "mjs" => Delivery::UpTo(MAX_SCRIPT_BYTES),
        "wasm" | "data" | "mem" | "unityweb" => Delivery::UpTo(MAX_BINARY_BYTES),
        _ if mime.starts_with("audio/") || mime.starts_with("video/") => Delivery::Media,
        _ => Delivery::UpTo(MAX_ASSET_BYTES),
    };
    Some((mime, encoding, delivery))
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

    impl Places {
        pub(crate) const FREE: Self = Self {
            page: true,
            media: true,
        };
        pub(crate) const TAKEN: Self = Self {
            page: false,
            media: false,
        };
    }

    /// One production `request_http` GET whose body must be buffered and unencoded.
    pub(crate) fn buffered_get(
        assets: &mut WebAssets,
        url: &str,
    ) -> Result<Option<(Vec<u8>, &'static str)>, WebError> {
        Ok(
            match assets.request_http(
                url,
                "GET",
                Places::FREE,
                ByteRange::Absent,
                Instant::now(),
            )? {
                None => None,
                Some((AssetBody::Buffered(bytes), mime, None)) => Some((bytes, mime)),
                Some(other) => panic!("expected a buffered unencoded asset, got {other:?}"),
            },
        )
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
    #[test]
    fn repeated_asset_requests_cannot_exceed_session_budget() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/web/timed");
        let mut assets = WebAssets::open(&root, "index.html").expect("first-party assets");
        for _ in 0..512 {
            let response = buffered_get(&mut assets, "https://wallpaper.invalid/style.css")
                .expect("request within count budget");
            assert!(
                response.is_some(),
                "allowed stylesheet remains available within the budget"
            );
        }
        assert!(matches!(
            buffered_get(&mut assets, "https://wallpaper.invalid/style.css"),
            Err(WebError::Limit(_))
        ));
    }
}

#[cfg(test)]
#[path = "asset_url_tests.rs"]
mod url_tests;

#[cfg(test)]
#[path = "assets_large_script_tests.rs"]
mod large_script_tests;
