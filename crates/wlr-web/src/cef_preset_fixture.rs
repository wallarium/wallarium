//! Private first-party resolver/filesystem fixtures; no browser/native process.
use serde_json::{Value, json};
use std::{collections::BTreeMap, io::Cursor, path::PathBuf};

pub(crate) struct Fixture {
    pub root: PathBuf,
    pub base: PathBuf,
    pub inner: PathBuf,
    pub outer: PathBuf,
}
impl Fixture {
    pub fn new() -> Self {
        let root = std::env::temp_dir().join(format!(
            "wlr-preset-import-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&root).unwrap();
        let fixture = Self {
            base: root.join("base"),
            inner: root.join("inner"),
            outer: root.join("outer"),
            root,
        };
        for path in [&fixture.base, &fixture.inner, &fixture.outer] {
            std::fs::create_dir(path).unwrap();
            std::fs::create_dir(path.join("files")).unwrap();
        }
        fixture.schema(json!({
            "picture":{"type":"file","value":""},"second":{"type":"file","value":""},
            "flag":{"type":"bool","value":false},"empty":{"type":"file","value":""},
            "nil":{"type":"file","value":null},"absent":{"type":"file"},
            "directory":{"type":"directory","value":""}
        }));
        std::fs::write(
            fixture.base.join("index.html"),
            b"<!doctype html><title>base</title>",
        )
        .unwrap();
        std::fs::write(fixture.base.join("same.png"), Self::png([90, 80, 70, 255])).unwrap();
        std::fs::write(
            fixture.inner.join("files/same.png"),
            Self::png([13, 53, 193, 255]),
        )
        .unwrap();
        std::fs::write(
            fixture.outer.join("files/same.png"),
            Self::png([17, 101, 231, 255]),
        )
        .unwrap();
        fixture
    }
    pub fn schema(&self, properties: Value) {
        std::fs::write(
            self.base.join("project.json"),
            serde_json::to_vec(
                &json!({"type":"web","file":"index.html","general":{"properties":properties}}),
            )
            .unwrap(),
        )
        .unwrap();
    }
    pub fn resolve(&self, inner: Value, outer: Value) -> wlr_content::ResolvedProject {
        std::fs::write(
            self.inner.join("project.json"),
            serde_json::to_vec(&json!({"dependency":"base","preset":inner})).unwrap(),
        )
        .unwrap();
        std::fs::write(
            self.outer.join("project.json"),
            serde_json::to_vec(&json!({"dependency":"inner","preset":outer})).unwrap(),
        )
        .unwrap();
        wlr_content::resolve_project(
            &self.outer,
            &BTreeMap::from([
                ("base".into(), self.base.clone()),
                ("inner".into(), self.inner.clone()),
            ]),
        )
        .unwrap()
    }
    pub fn gif() -> Vec<u8> {
        let mut bytes = Vec::new();
        {
            let mut encoder = image::codecs::gif::GifEncoder::new(&mut bytes);
            encoder
                .set_repeat(image::codecs::gif::Repeat::Infinite)
                .unwrap();
            for (color, millis) in [([255, 0, 0, 255], 40), ([0, 0, 255, 255], 70)] {
                encoder
                    .encode_frame(image::Frame::from_parts(
                        image::RgbaImage::from_pixel(2, 2, image::Rgba(color)),
                        0,
                        0,
                        image::Delay::from_numer_denom_ms(millis, 1),
                    ))
                    .unwrap();
            }
        }
        bytes
    }
    pub fn webp() -> Vec<u8> {
        let colors = [
            [17, 53, 193, 255],
            [231, 101, 17, 128],
            [33, 99, 165, 255],
            [201, 37, 83, 64],
        ];
        let pixels =
            image::RgbaImage::from_fn(2, 2, |x, y| image::Rgba(colors[(y * 2 + x) as usize]));
        let mut bytes = Cursor::new(Vec::new());
        pixels
            .write_to(&mut bytes, image::ImageFormat::WebP)
            .unwrap();
        bytes.into_inner()
    }
    pub fn jpeg() -> Vec<u8> {
        let pixels = image::RgbImage::from_fn(64, 32, |x, y| {
            let level = [32, 96, 160, 224][usize::from(y >= 16) * 2 + usize::from(x >= 32)];
            image::Rgb([level; 3])
        });
        let mut bytes = Vec::new();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut bytes, 100)
            .encode_image(&pixels)
            .unwrap();
        bytes
    }
    pub fn png(color: [u8; 4]) -> Vec<u8> {
        let mut bytes = Cursor::new(Vec::new());
        image::RgbaImage::from_pixel(2, 2, image::Rgba(color))
            .write_to(&mut bytes, image::ImageFormat::Png)
            .unwrap();
        bytes.into_inner()
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}
