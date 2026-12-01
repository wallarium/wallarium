//! First-party inputs and preregistered literal pixels; no candidate graph evaluator.
use std::{
    fs::{self, DirBuilder, OpenOptions},
    io::Write,
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, Instant},
};
use wlr_content::shader::worker::ShaderCompileHost;
use wlr_content::{Scene, SceneLoadOptions, load_project, load_scene_with_options};

pub const ORACLE_PIN: &str = "b3d7b4c6f2cce99f2f1b888600e6df217e8e34d42147adeb401cddf4e235a02b";
pub const SOURCE: [[u8; 4]; 4] = [
    [10, 20, 30, 255],
    [14, 24, 34, 255],
    [18, 28, 38, 255],
    [22, 32, 42, 255],
];
const SOURCE_PRIME: [[u8; 4]; 4] = [
    [11, 21, 31, 255],
    [15, 25, 35, 255],
    [19, 29, 39, 255],
    [23, 33, 43, 255],
];
const PADDED: [[u8; 4]; 8] = [
    [10, 20, 30, 255],
    [14, 24, 34, 255],
    [201, 202, 203, 255],
    [211, 212, 213, 255],
    [18, 28, 38, 255],
    [22, 32, 42, 255],
    [221, 222, 223, 255],
    [231, 232, 233, 255],
];
const QUADRANTS: [[u8; 4]; 16] = [
    [10, 20, 30, 255],
    [10, 20, 30, 255],
    [14, 24, 34, 255],
    [14, 24, 34, 255],
    [10, 20, 30, 255],
    [10, 20, 30, 255],
    [14, 24, 34, 255],
    [14, 24, 34, 255],
    [18, 28, 38, 255],
    [18, 28, 38, 255],
    [22, 32, 42, 255],
    [22, 32, 42, 255],
    [18, 28, 38, 255],
    [18, 28, 38, 255],
    [22, 32, 42, 255],
    [22, 32, 42, 255],
];
// Expected arrays are literal transcriptions of the pinned, pre-candidate card.
const P: [[u8; 4]; 4] = [
    [13, 25, 37, 255],
    [17, 29, 41, 255],
    [21, 33, 45, 255],
    [25, 37, 49, 255],
];
const PQ: [[u8; 4]; 4] = [
    [38, 25, 13, 255],
    [42, 29, 17, 255],
    [46, 33, 21, 255],
    [50, 37, 25, 255],
];
const PQR: [[u8; 4]; 4] = [
    [76, 26, 15, 255],
    [84, 30, 19, 255],
    [92, 34, 23, 255],
    [100, 38, 27, 255],
];
const COMBINE: [[u8; 4]; 4] = [
    [86, 46, 45, 255],
    [98, 54, 53, 255],
    [110, 62, 61, 255],
    [122, 70, 69, 255],
];
const TWO_SCOPES: [[u8; 4]; 8] = [
    [86, 46, 45, 255],
    [98, 54, 53, 255],
    [89, 48, 47, 255],
    [101, 56, 55, 255],
    [110, 62, 61, 255],
    [122, 70, 69, 255],
    [113, 64, 63, 255],
    [125, 72, 71, 255],
];
const HALF: [[u8; 4]; 16] = [
    [30, 50, 20, 255],
    [30, 50, 20, 255],
    [38, 58, 20, 255],
    [38, 58, 20, 255],
    [30, 50, 20, 255],
    [30, 50, 20, 255],
    [38, 58, 20, 255],
    [38, 58, 20, 255],
    [46, 66, 20, 255],
    [46, 66, 20, 255],
    [54, 74, 20, 255],
    [54, 74, 20, 255],
    [46, 66, 20, 255],
    [46, 66, 20, 255],
    [54, 74, 20, 255],
    [54, 74, 20, 255],
];
const QUARTER: [[u8; 4]; 16] = [
    [30, 50, 10, 255],
    [30, 50, 10, 255],
    [34, 54, 10, 255],
    [34, 54, 10, 255],
    [30, 50, 10, 255],
    [30, 50, 10, 255],
    [34, 54, 10, 255],
    [34, 54, 10, 255],
    [38, 58, 10, 255],
    [38, 58, 10, 255],
    [42, 62, 10, 255],
    [42, 62, 10, 255],
    [38, 58, 10, 255],
    [38, 58, 10, 255],
    [42, 62, 10, 255],
    [42, 62, 10, 255],
];
const PADDED_EXPECTED: [[u8; 4]; 4] = [
    [10, 20, 30, 255],
    [10, 24, 34, 255],
    [10, 28, 38, 255],
    [10, 32, 42, 255],
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    P,
    PQ,
    PQR,
    Targets,
    Scopes,
    ScopesReverse,
    Half,
    Quarter,
    HalfInputResolution,
    QuarterInputResolution,
    HalfBindingResolution,
    QuarterBindingResolution,
    Padded,
    ReducedThenOrdinary,
    ReducedThenLocal,
    WrongOrder2,
    WrongOrder3,
    WrongPrevious,
    WrongOutputResolution,
    WrongRepeatedCrop,
}
pub const KINDS: [Kind; 20] = [
    Kind::P,
    Kind::PQ,
    Kind::PQR,
    Kind::Targets,
    Kind::Scopes,
    Kind::ScopesReverse,
    Kind::Half,
    Kind::Quarter,
    Kind::HalfInputResolution,
    Kind::QuarterInputResolution,
    Kind::HalfBindingResolution,
    Kind::QuarterBindingResolution,
    Kind::Padded,
    Kind::ReducedThenOrdinary,
    Kind::ReducedThenLocal,
    Kind::WrongOrder2,
    Kind::WrongOrder3,
    Kind::WrongPrevious,
    Kind::WrongOutputResolution,
    Kind::WrongRepeatedCrop,
];
#[derive(Debug)]
pub struct Case {
    pub kind: Kind,
    pub label: &'static str,
    pub extent: [u32; 2],
    pub expected: Vec<u8>,
    pub wrong_of: Option<&'static str>,
}
fn bytes(pixels: &[[u8; 4]]) -> Vec<u8> {
    pixels.iter().flatten().copied().collect()
}
impl Case {
    pub fn new(kind: Kind) -> Self {
        let (label, extent, expected, wrong_of) = match kind {
            Kind::P => ("f1-p", [2, 2], bytes(&P), None),
            Kind::PQ => ("f1-pq", [2, 2], bytes(&PQ), None),
            Kind::PQR => ("f1-pqr", [2, 2], bytes(&PQR), None),
            Kind::Targets => ("f2-targets", [2, 2], bytes(&COMBINE), None),
            Kind::Scopes => ("f2-scopes", [4, 2], bytes(&TWO_SCOPES), None),
            Kind::ScopesReverse => ("f2-scopes-reversed", [4, 2], bytes(&TWO_SCOPES), None),
            Kind::Half => ("f3-half", [4, 4], bytes(&HALF), None),
            Kind::Quarter => ("f3-quarter", [4, 4], bytes(&QUARTER), None),
            Kind::HalfInputResolution => (
                "f3-half-input-resolution",
                [4, 4],
                [40, 40, 0, 255].repeat(16),
                None,
            ),
            Kind::QuarterInputResolution => (
                "f3-quarter-input-resolution",
                [4, 4],
                [40, 40, 0, 255].repeat(16),
                None,
            ),
            Kind::HalfBindingResolution => (
                "f3-half-binding-resolution",
                [4, 4],
                [20, 40, 0, 255].repeat(16),
                None,
            ),
            Kind::QuarterBindingResolution => (
                "f3-quarter-binding-resolution",
                [4, 4],
                [10, 40, 0, 255].repeat(16),
                None,
            ),
            Kind::Padded => ("f4-padded", [2, 2], bytes(&PADDED_EXPECTED), None),
            Kind::ReducedThenOrdinary => (
                "f3-reduced-then-ordinary",
                [4, 4],
                [20, 20, 0, 255].repeat(16),
                None,
            ),
            Kind::ReducedThenLocal => (
                "f3-reduced-then-local",
                [4, 4],
                [20, 20, 0, 255].repeat(16),
                None,
            ),
            Kind::WrongOrder2 => (
                "wrong-order-qp",
                [2, 2],
                bytes(&[
                    [34, 25, 17, 255],
                    [38, 29, 21, 255],
                    [42, 33, 25, 255],
                    [46, 37, 29, 255],
                ]),
                Some("f1-pq"),
            ),
            Kind::WrongOrder3 => (
                "wrong-order-qrp",
                [2, 2],
                bytes(&[
                    [65, 26, 19, 255],
                    [73, 30, 23, 255],
                    [81, 34, 27, 255],
                    [89, 38, 31, 255],
                ]),
                Some("f1-pqr"),
            ),
            Kind::WrongPrevious => (
                "wrong-previous-latest",
                [2, 2],
                bytes(&[
                    [152, 52, 30, 255],
                    [168, 60, 38, 255],
                    [184, 68, 46, 255],
                    [200, 76, 54, 255],
                ]),
                Some("f2-targets"),
            ),
            Kind::WrongOutputResolution => (
                "wrong-output-resolution",
                [4, 4],
                bytes(&[
                    [30, 50, 40, 255],
                    [30, 50, 40, 255],
                    [38, 58, 40, 255],
                    [38, 58, 40, 255],
                    [30, 50, 40, 255],
                    [30, 50, 40, 255],
                    [38, 58, 40, 255],
                    [38, 58, 40, 255],
                    [46, 66, 40, 255],
                    [46, 66, 40, 255],
                    [54, 74, 40, 255],
                    [54, 74, 40, 255],
                    [46, 66, 40, 255],
                    [46, 66, 40, 255],
                    [54, 74, 40, 255],
                    [54, 74, 40, 255],
                ]),
                Some("f3-half"),
            ),
            Kind::WrongRepeatedCrop => (
                "wrong-repeated-crop",
                [2, 2],
                bytes(&[
                    [10, 20, 30, 255],
                    [10, 20, 30, 255],
                    [10, 28, 38, 255],
                    [10, 28, 38, 255],
                ]),
                Some("f4-padded"),
            ),
        };
        Self {
            kind,
            label,
            extent,
            expected,
            wrong_of,
        }
    }
    pub fn expected_sha256(&self) -> &'static str {
        match self.kind {
            Kind::P => "cd4b7e13bb3ecd0ad21d8e026879fe9cc23c37c50e2de016968b2290a5140f31",
            Kind::PQ => "7ce9dcd1e12a5a5be276a6b73f1d0c2f2568eaaeab87e75feccae5a02376cf54",
            Kind::PQR => "f3bc718ae39f637d001f6fd286c2f2401391f57d12583854208f459d650aa322",
            Kind::Targets => "37d8b62d693b6a3b11d26c5a5bbcfd4829b1dbf858dd4df9ade0a9f16316d1ea",
            Kind::Scopes | Kind::ScopesReverse => {
                "0858dc69fea4c2df3f0d3ece9c5276ed54a38ef98bac195c2c41efb70d914590"
            }
            Kind::Half => "e7157ed18f1d01f41be9e3c2efb8615cf35c7067b5d489245ff171575cf54fcb",
            Kind::Quarter => "4750f3a3c743f30a0eaaa95d73fb1d3ba7da25d5982669cfe85b1c089f2fab51",
            Kind::HalfInputResolution | Kind::QuarterInputResolution => {
                "c9ba7c5fc4fb64cc8f0287b0a0703b11e3554ca65fe421c358a3047c9eee67a5"
            }
            Kind::HalfBindingResolution => {
                "1b12ac9900492ea1fb55db81fceb75cda2dfb9a01789fce5b77ee8680d19b5d8"
            }
            Kind::QuarterBindingResolution => {
                "6617483cadd373d16d96ac25fa84327390f1dc128d80892cd2a842f4beb0f44a"
            }
            Kind::Padded => "e6766671bfdc26689922ffa0f7a5d63d48c846a8e79002c291118516f7336019",
            Kind::ReducedThenOrdinary | Kind::ReducedThenLocal => {
                "bd442fbfb5336fa602633419d2bc3588976efdae67e49e9d59075ec53a86efa7"
            }
            Kind::WrongOrder2 => "20ba685f5a5bb2dc8ac8bd8e463f69e3444e05913b71d570a7c632e52a29464b",
            Kind::WrongOrder3 => "5628812e8c18a9f35172dedf5b663db74ae945e495a36eadbcbb567893141ef7",
            Kind::WrongPrevious => {
                "cb0eb833110b1ffab80c2bce0c55b3edc144030fda6d414c46804ea37a7da67d"
            }
            Kind::WrongOutputResolution => {
                "d2c7c2f64f8d212b1b6d73a28bea3671d31291410db33dc64ff8bb302ac70c11"
            }
            Kind::WrongRepeatedCrop => {
                "de24717b3571c94b88f1aea67a73380e8309ba459a3618205c4203aa8537fca7"
            }
        }
    }
    pub fn draw_count(&self) -> usize {
        match self.kind {
            Kind::P => 1,
            Kind::ReducedThenOrdinary => 2,
            Kind::ReducedThenLocal => 3,
            Kind::PQ | Kind::WrongOrder2 => 2,
            Kind::PQR | Kind::WrongOrder3 => 3,
            Kind::Targets | Kind::Scopes | Kind::ScopesReverse | Kind::WrongPrevious => 4,
            _ => 2,
        }
    }
}
const VERTEX: &str = "attribute vec3 a_Position; attribute vec2 a_TexCoord; varying vec2 uv;void main(){uv=a_TexCoord;gl_Position=vec4(a_Position,1.0);}";
const SAMPLE: &str = "uniform sampler2D g_Texture0;varying vec2 uv;";
fn fragment(name: &str) -> String {
    let body = match name {
        "p" => {
            "vec4 c=texSample2D(g_Texture0,uv);gl_FragColor=vec4(c.rgb+vec3(3.0,5.0,7.0)/255.0,c.a);"
        }
        "q" => "vec4 c=texSample2D(g_Texture0,uv);gl_FragColor=vec4(c.b+1.0/255.0,c.g,c.r,c.a);",
        "r" => {
            "vec4 c=texSample2D(g_Texture0,uv);gl_FragColor=vec4(2.0*c.r,c.g+1.0/255.0,c.b+2.0/255.0,c.a);"
        }
        "sum" => {
            "gl_FragColor=vec4(texSample2D(g_Texture0,uv).rgb+texSample2D(g_Texture2,uv).rgb,1.0);"
        }
        "half" => {
            "vec2 p=(2.0*floor(uv*2.0)+vec2(0.5))/4.0;gl_FragColor=texSample2D(g_Texture0,p);"
        }
        "quarter" => "gl_FragColor=texSample2D(g_Texture0,vec2(0.125));",
        "input-resolution" => {
            "gl_FragColor=vec4(10.0*g_Texture0Resolution.xy/255.0,0.0,texSample2D(g_Texture0,uv).a);"
        }
        "combine" => {
            "vec4 c=texSample2D(g_Texture0,uv);vec4 p=texSample2D(g_Texture2,uv);gl_FragColor=vec4(c.r+p.g,c.g+p.b,10.0*g_Texture0Resolution.x/255.0,1.0);"
        }
        "binding-resolution" => {
            "gl_FragColor=vec4(10.0*g_Texture0Resolution.x/255.0,10.0*g_Texture2Resolution.x/255.0,0.0,min(texSample2D(g_Texture0,uv).a,texSample2D(g_Texture2,uv).a));"
        }
        "wrong-resolution" => {
            "vec4 c=texSample2D(g_Texture0,uv);vec4 p=texSample2D(g_Texture2,uv);gl_FragColor=vec4(c.r+p.g,c.g+p.b,40.0/255.0,1.0);"
        }
        "padded-first" => "gl_FragColor=texSample2D(g_Texture0,vec2(0.2,0.25));",
        "padded-combine" => {
            "vec2 p=vec2(0.2+0.5*floor(uv.x*2.0),(floor(uv.y*2.0)+0.5)/2.0);vec4 c=texSample2D(g_Texture0,p);vec4 a=texSample2D(g_Texture2,p);gl_FragColor=vec4(c.r,a.g,a.b,a.a);"
        }
        "repeat-crop" => {
            "vec2 p=vec2(0.2+0.5*floor(uv.x*2.0),(floor(uv.y*2.0)+0.5)/2.0);vec4 c=texSample2D(g_Texture0,p);p.x*=0.5;vec4 a=texSample2D(g_Texture2,p);gl_FragColor=vec4(c.r,a.g,a.b,a.a);"
        }
        "copy" => "gl_FragColor=texSample2D(g_Texture0,uv);",
        _ => panic!("unknown first-party shader"),
    };
    let extra = if matches!(
        name,
        "sum"
            | "combine"
            | "binding-resolution"
            | "wrong-resolution"
            | "padded-combine"
            | "repeat-crop"
    ) {
        "uniform sampler2D g_Texture2;"
    } else {
        ""
    };
    let resolution = if name == "binding-resolution" {
        "uniform vec4 g_Texture0Resolution;uniform vec4 g_Texture2Resolution;"
    } else if matches!(name, "input-resolution" | "combine") {
        "uniform vec4 g_Texture0Resolution;"
    } else {
        ""
    };
    format!("{SAMPLE}\n{extra}\n{resolution}\nvoid main(){{{body}}}")
}
fn draw(shader: &str, target: Option<&str>, bind: &str) -> String {
    let target = target
        .map(|name| format!(",\"target\":\"{name}\""))
        .unwrap_or_default();
    format!("{{\"material\":\"materials/{shader}.json\"{target}{bind}}}")
}
fn bind(name: &str, slot: u32) -> String {
    format!(",\"bind\":[{{\"name\":\"{name}\",\"index\":{slot}}}]")
}
fn combined_binds(previous: &str) -> String {
    format!(",\"bind\":[{{\"name\":\"A\",\"index\":0}},{{\"name\":\"{previous}\",\"index\":2}}]")
}
pub fn graph(kind: Kind) -> String {
    let (fbos,draws)=match kind {
        Kind::P=>(String::new(),vec![draw("p",None,"")]),
        Kind::PQ=>(String::new(),vec![draw("p",None,""),draw("q",None,"")]),
        Kind::PQR=>(String::new(),vec![draw("p",None,""),draw("q",None,""),draw("r",None,"")]),
        Kind::ReducedThenOrdinary|Kind::ReducedThenLocal => ("\"fbos\":[{\"name\":\"A\",\"scale\":2,\"format\":\"rgba8888\"}],".into(),vec![draw("half",Some("A"),&bind("previous",0))]),
        Kind::WrongOrder2=>(String::new(),vec![draw("q",None,""),draw("p",None,"")]),
        Kind::WrongOrder3=>(String::new(),vec![draw("q",None,""),draw("r",None,""),draw("p",None,"")]),
        Kind::Targets|Kind::Scopes|Kind::ScopesReverse|Kind::WrongPrevious=>("\"fbos\":[{\"name\":\"A\",\"scale\":1,\"format\":\"rgba8888\"},{\"name\":\"B\",\"scale\":1,\"format\":\"rgba8888\"}],".into(),vec![draw("p",Some("A"),&bind("previous",0)),draw("q",Some("B"),&bind("A",0)),draw("r",Some("A"),&bind("B",0)),draw("sum",None,&combined_binds(if kind==Kind::WrongPrevious{"A"}else{"previous"}))]),
        _=>{
            let scale=if matches!(kind,Kind::Quarter|Kind::QuarterInputResolution|Kind::QuarterBindingResolution){4}else{2};
            let first=if matches!(kind,Kind::Padded|Kind::WrongRepeatedCrop){"padded-first"}else if matches!(kind,Kind::HalfInputResolution|Kind::QuarterInputResolution){"input-resolution"}else if scale==4{"quarter"}else{"half"};
            let last=match kind {Kind::HalfInputResolution|Kind::QuarterInputResolution=>"copy",Kind::HalfBindingResolution|Kind::QuarterBindingResolution=>"binding-resolution",Kind::Padded=>"padded-combine",Kind::WrongRepeatedCrop=>"repeat-crop",Kind::WrongOutputResolution=>"wrong-resolution",_=>"combine"};
            let last_binds = if matches!(kind, Kind::HalfInputResolution | Kind::QuarterInputResolution) {
                bind("A", 0)
            } else {
                combined_binds("previous")
            };
            (format!("\"fbos\":[{{\"name\":\"A\",\"scale\":{scale},\"format\":\"rgba8888\"}}],"),vec![draw(first,Some("A"),&bind("previous",0)),draw(last,None,&last_binds)])
        }
    };
    format!("{{{fbos}\"passes\":[{}]}}", draws.join(","))
}

static NEXT: AtomicU64 = AtomicU64::new(0);
#[derive(Debug)]
pub struct Fixture {
    root: Option<PathBuf>,
}
impl Fixture {
    pub fn new(case: &Case) -> Result<Self, String> {
        let root = std::env::temp_dir().join(format!(
            "wlr-local-multipass-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        Self::at(root, case)
    }
    pub fn at(root: PathBuf, case: &Case) -> Result<Self, String> {
        directory(&root)?;
        let fixture = Self { root: Some(root) };
        fixture.write("project.json", br#"{"type":"scene","file":"scene.json"}"#)?;
        let image_extent = if case.extent == [4, 2] {
            [2, 2]
        } else {
            case.extent
        };
        fixture.write(
            "models/source0.json",
            format!(
                "{{\"material\":\"materials/source0.json\",\"width\":{},\"height\":{}}}",
                image_extent[0], image_extent[1]
            )
            .as_bytes(),
        )?;
        fixture.write(
            "models/source1.json",
            br#"{"material":"materials/source1.json","width":2,"height":2}"#,
        )?;
        for index in 0..2 {
            fixture.write(&format!("materials/source{index}.json"),format!("{{\"passes\":[{{\"shader\":\"genericimage2\",\"textures\":[\"source{index}\"]}}]}}").as_bytes())?;
        }
        fixture.write(
            "shaders/genericimage2.vert",
            include_bytes!("../fixtures/genericimage2.vert"),
        )?;
        fixture.write(
            "shaders/genericimage2.frag",
            include_bytes!("../fixtures/genericimage2.frag"),
        )?;
        let (storage, pixels) = if matches!(case.kind, Kind::Padded | Kind::WrongRepeatedCrop) {
            ([4, 2], bytes(&PADDED))
        } else if case.extent == [4, 4] {
            ([4, 4], bytes(&QUADRANTS))
        } else {
            ([2, 2], bytes(&SOURCE))
        };
        fixture.write(
            "materials/source0.tex",
            &tex(storage, image_extent, &pixels),
        )?;
        fixture.write(
            "materials/source1.tex",
            &tex([2, 2], [2, 2], &bytes(&SOURCE_PRIME)),
        )?;
        for shader in [
            "p",
            "q",
            "r",
            "sum",
            "half",
            "quarter",
            "input-resolution",
            "combine",
            "binding-resolution",
            "wrong-resolution",
            "padded-first",
            "padded-combine",
            "repeat-crop",
            "copy",
        ] {
            fixture.write(&format!("shaders/{shader}.vert"), VERTEX.as_bytes())?;
            fixture.write(
                &format!("shaders/{shader}.frag"),
                fragment(shader).as_bytes(),
            )?;
            // A scene alias token must be replaced by definition previous binding.
            let alias = if matches!(
                shader,
                "sum"
                    | "combine"
                    | "binding-resolution"
                    | "wrong-resolution"
                    | "padded-combine"
                    | "repeat-crop"
            ) {
                ",\"textures\":[null,null,\"_rt_imageLayerComposite_forbidden\"]"
            } else {
                ""
            };
            fixture.write(
                &format!("materials/{shader}.json"),
                format!("{{\"passes\":[{{\"shader\":\"{shader}\"{alias}}}]}}").as_bytes(),
            )?;
        }
        fixture.write("effects/local/effect.json", graph(case.kind).as_bytes())?;
        let reduced = matches!(
            case.kind,
            Kind::ReducedThenOrdinary | Kind::ReducedThenLocal
        );
        let overrides = vec!["{}"; if reduced { 1 } else { case.draw_count() }].join(",");
        let second = if reduced {
            let graph = if case.kind == Kind::ReducedThenOrdinary {
                format!("{{\"passes\":[{}]}}", draw("input-resolution", None, ""))
            } else {
                format!(
                    "{{\"fbos\":[{{\"name\":\"A\",\"scale\":2,\"format\":\"rgba8888\"}}],\"passes\":[{},{}]}}",
                    draw("input-resolution", Some("A"), &bind("previous", 0)),
                    draw("copy", None, &bind("A", 0))
                )
            };
            fixture.write("effects/second/effect.json", graph.as_bytes())?;
            if case.kind == Kind::ReducedThenOrdinary {
                ",{\"file\":\"effects/second/effect.json\",\"passes\":[{}]}"
            } else {
                ",{\"file\":\"effects/second/effect.json\",\"passes\":[{},{}]}"
            }
        } else {
            ""
        };
        let object = |index, origin_x| {
            format!(
                "{{\"image\":\"models/source{index}.json\",\"origin\":[{origin_x},{},0],\"size\":[{},{}],\"effects\":[{{\"file\":\"effects/local/effect.json\",\"passes\":[{overrides}]}}{second}]}}",
                image_extent[1] as f32 / 2.,
                image_extent[0],
                image_extent[1]
            )
        };
        let objects = if case.extent == [4, 2] {
            let left = object(0, 1.);
            let right = object(1, 3.);
            if case.kind == Kind::ScopesReverse {
                format!("{right},{left}")
            } else {
                format!("{left},{right}")
            }
        } else {
            object(0, image_extent[0] as f32 / 2.)
        };
        fixture.write("scene.json",format!("{{\"general\":{{\"orthogonalprojection\":{{\"width\":{},\"height\":{}}},\"clearcolor\":[0,0,0]}},\"objects\":[{objects}]}}",case.extent[0],case.extent[1]).as_bytes())?;
        Ok(fixture)
    }
    pub fn root(&self) -> &Path {
        self.root.as_deref().expect("owned fixture root")
    }
    pub fn write(&self, name: &str, bytes: &[u8]) -> Result<(), String> {
        let path = self.root().join(name);
        fs::create_dir_all(path.parent().expect("fixture parent")).map_err(|e| e.to_string())?;
        fs::write(path, bytes).map_err(|e| e.to_string())
    }
    pub fn load(
        &self,
        worker: &(dyn ShaderCompileHost + Sync),
        deadline: Instant,
    ) -> Result<Scene, wlr_content::ContentError> {
        let metadata = load_project(self.root())?;
        let options = SceneLoadOptions {
            shader_host: worker,
            deadline,
            cancel: &(|| false),
        };
        load_scene_with_options(self.root(), None, &metadata, &options)
    }
    pub fn preserve(mut self) -> PathBuf {
        self.root.take().expect("owned fixture root")
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        if let Some(root) = self.root.take() {
            let _ = fs::remove_dir_all(root);
        }
    }
}
pub fn tex(storage: [u32; 2], logical: [u32; 2], rgba: &[u8]) -> Vec<u8> {
    let mut bytes = b"TEXV0005\0TEXI0001\0".to_vec();
    for word in [0u32, 3, storage[0], storage[1], logical[0], logical[1], 0] {
        bytes.extend_from_slice(&word.to_le_bytes());
    }
    bytes.extend_from_slice(b"TEXB0001\0");
    for word in [
        1u32,
        1,
        storage[0],
        storage[1],
        u32::try_from(rgba.len()).expect("bounded fixture pixels"),
    ] {
        bytes.extend_from_slice(&word.to_le_bytes());
    }
    bytes.extend_from_slice(rgba);
    bytes
}
/// Exact trusted worker capability path for tests using this helper.
pub fn worker() -> Result<PathBuf, String> {
    let path = PathBuf::from(
        std::env::var_os("WLR_SHADER_WORKER")
            .ok_or("WLR_SHADER_WORKER exact capability path required")?,
    );
    if !path.is_absolute() {
        return Err("worker path must be absolute".into());
    }
    Ok(path)
}
pub fn directory(path: &Path) -> Result<(), String> {
    DirBuilder::new()
        .mode(0o700)
        .create(path)
        .map_err(|e| format!("{}: {e}", path.display()))
}
pub fn write_new(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let mut file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(path)
        .map_err(|e| e.to_string())?;
    file.write_all(bytes)
        .and_then(|()| file.sync_all())
        .map_err(|e| e.to_string())
}
pub fn check(deadline: Instant) -> Result<(), String> {
    if Instant::now() >= deadline {
        Err("local multipass proof deadline".into())
    } else {
        Ok(())
    }
}
pub fn difference(a: &[u8], b: &[u8]) -> u8 {
    if a.len() != b.len() {
        return 255;
    }
    a.iter()
        .zip(b)
        .map(|(a, b)| a.abs_diff(*b))
        .max()
        .unwrap_or(0)
}
pub fn literals() -> Result<(), String> {
    for kind in KINDS {
        let case = Case::new(kind);
        if case.expected.len() != case.extent[0] as usize * case.extent[1] as usize * 4
            || case
                .expected
                .as_chunks::<4>()
                .0
                .iter()
                .any(|pixel| pixel[3] != 255)
        {
            return Err(format!("{} literal shape/alpha", case.label));
        }
        if let Some(reference) = case.wrong_of {
            let positive = KINDS
                .into_iter()
                .map(Case::new)
                .find(|case| case.label == reference)
                .ok_or("missing literal counterpart")?;
            if difference(&case.expected, &positive.expected) <= 1 {
                return Err(format!("{} vacuous wrong counterpart", case.label));
            }
        }
    }
    if P[0] != [13, 25, 37, 255]
        || PQ[0] != [38, 25, 13, 255]
        || PQR[0] != [76, 26, 15, 255]
        || COMBINE[0] != [86, 46, 45, 255]
        || PADDED_EXPECTED[1] != [10, 24, 34, 255]
    {
        return Err("pinned literal witness mismatch".into());
    }
    Ok(())
}
pub const TIMES: [Duration; 2] = [Duration::ZERO, Duration::from_millis(375)];

/// Independent asymmetric canonical-prefix fixture, using the existing loader.
/// The two visible fullscreen consumers must execute, including the identity one.
pub fn snapshot_fixture(
    worker: &(dyn ShaderCompileHost + Sync),
    deadline: Instant,
) -> Result<(Fixture, Scene), String> {
    let fixture = Fixture::new(&Case::new(Kind::P))?;
    let source = [
        8, 16, 24, 255, 40, 48, 56, 255, 72, 80, 88, 255, 104, 112, 120, 17, 136, 144, 152, 255,
        168, 176, 184, 255, 200, 208, 216, 255, 232, 240, 248, 33,
    ];
    fixture.write("materials/source0.tex", &tex([4, 2], [4, 2], &source))?;
    fixture.write(
        "materials/source1.tex",
        &tex([1, 2], [1, 2], &[8, 16, 24, 255, 8, 16, 24, 255]),
    )?;
    for (name, body) in [
        (
            "prefix",
            "texSample2D(g_Texture0,vec2(1.125-uv.x,uv.y)).bgra",
        ),
        ("identity", "texSample2D(g_Texture0,uv)"),
    ] {
        fixture.write(&format!("models/{name}.json"),format!("{{\"material\":\"materials/{name}.json\",\"fullscreen\":true,\"passthrough\":true}}").as_bytes())?;
        fixture.write(&format!("materials/{name}.json"),format!("{{\"passes\":[{{\"shader\":\"{name}\",\"blending\":\"translucent\",\"textures\":[\"_rt_FullFrameBuffer\"]}}]}}").as_bytes())?;
        fixture.write(&format!("shaders/{name}.vert"),b"attribute vec3 a_Position;attribute vec2 a_TexCoord;varying vec2 uv;void main(){gl_Position=vec4(a_Position,1.0);uv=a_TexCoord;}")?;
        fixture.write(
            &format!("shaders/{name}.frag"),
            format!(
                "varying vec2 uv;uniform sampler2D g_Texture0;void main(){{gl_FragColor={body};}}"
            )
            .as_bytes(),
        )?;
    }
    fixture.write("scene.json",br#"{"general":{"orthogonalprojection":{"width":4,"height":2},"clearcolor":"0 0 0"},"objects":[{"image":"models/source0.json","size":"4 2","origin":"2 1 0"},{"image":"models/prefix.json","size":"973 547","origin":"0 0 0","copybackground":true},{"image":"models/source1.json","size":"1 2","origin":"3.5 1 0"},{"image":"models/identity.json","size":"973 547","origin":"0 0 0","copybackground":true}]}"#)?;
    let scene = fixture.load(worker, deadline).map_err(|e| e.to_string())?;
    Ok((fixture, scene))
}

/// First-party history protocol: exact definition aliases, two draws/one copy,
/// material overrides counted independently of operation ordinals.
pub fn history_fixture(
    worker: &(dyn ShaderCompileHost + Sync),
    deadline: Instant,
    mask: Option<u8>,
) -> Result<(Fixture, Scene), String> {
    let fixture = Fixture::new(&Case::new(Kind::P))?;
    fixture.write(
        "materials/source0.tex",
        &tex([2, 2], [2, 2], &[128, 0, 0, 128].repeat(4)),
    )?;
    fixture.write(
        "materials/history-mask.tex",
        &tex([2, 2], [2, 2], &[mask.unwrap_or(255), 0, 0, 255].repeat(4)),
    )?;
    fixture.write("history.json", br#"{"fbos":[{"name":"history-exact","scale":1,"format":"rgba8888","unique":true},{"name":"scratch-exact","scale":1,"format":"rgba8888"}],"passes":[{"material":"materials/history-accumulate.json","target":"scratch-exact","bind":[{"name":"previous","index":0},{"name":"history-exact","index":1}]},{"command":"copy","source":"scratch-exact","target":"history-exact"},{"material":"materials/history-combine.json","bind":[{"name":"scratch-exact","index":0}]}]}"#)?;
    fixture.write("materials/history-accumulate.json", br#"{"passes":[{"shader":"history-accumulate","textures":[null,"_rt_wrong_instance_alias"],"constantshadervalues":{"rate":0.5}}]}"#)?;
    fixture.write(
        "materials/history-combine.json",
        br#"{"passes":[{"shader":"history-combine","constantshadervalues":{"gain":0.125}}]}"#,
    )?;
    for name in ["history-accumulate", "history-combine"] {
        fixture.write(&format!("shaders/{name}.vert"), VERTEX.as_bytes())?;
    }
    fixture.write("shaders/history-accumulate.frag", br#"uniform sampler2D g_Texture0;
uniform sampler2D g_Texture1;
uniform sampler2D g_Texture2; // {"combo":"MASK","default":"util/white"}
uniform float g_Time;
uniform float amount; // {"material":"rate","default":0.75}
varying vec2 uv;
void main(){vec4 current=texSample2D(g_Texture0,uv);if(g_Time>=0.5){current=current.bgra;}float rate=amount;
#if MASK
rate=amount+(1.0-amount)*(1.0-texSample2D(g_Texture2,uv).r);
#endif
gl_FragColor=mix(texSample2D(g_Texture1,uv),current,rate);}"#)?;
    fixture.write(
        "shaders/history-combine.frag",
        br#"uniform sampler2D g_Texture0;
uniform float gain; // {"material":"gain","default":0.25}
varying vec2 uv;void main(){gl_FragColor=texSample2D(g_Texture0,uv)*gain;}"#,
    )?;
    let effect = |rate: f32| {
        let mut first = serde_json::json!({"constantshadervalues":{"rate":rate}});
        if mask.is_some() {
            first["textures"] = serde_json::json!([null, null, "history-mask"]);
        }
        serde_json::json!({"file":"history.json","passes":[first,{"constantshadervalues":{"gain":1.0}}]})
    };
    let data = serde_json::json!({"general":{"orthogonalprojection":{"width":4,"height":2}},"objects":[
        {"image":"models/source0.json","origin":"1 1 0","size":"2 2","effects":[effect(0.5)]},
        {"image":"models/source0.json","origin":"3 1 0","size":"2 2","effects":[effect(0.25)]}
    ]});
    fixture.write(
        "scene.json",
        &serde_json::to_vec(&data).map_err(|e| e.to_string())?,
    )?;
    let scene = fixture.load(worker, deadline).map_err(|e| e.to_string())?;
    Ok((fixture, scene))
}
