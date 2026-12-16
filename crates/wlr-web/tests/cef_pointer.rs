//! Explicit native injection only: no Wayland/global source or desktop input policy.
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use wlr_content::{AlphaMode, ColorSpace, CpuFrameView, PixelFormat};
use wlr_render::{FrameRenderer, Gpu};
use wlr_web::{
    CefActivationState, CefConfig, CefDocumentState, CefInstance, CefLifetime, CefPointerAdmission,
    CefPointerEvent, CefPointerTarget, CefPoll, CefViewport, OwnedPaint, WebAssets,
};
const CELL_COLUMNS: usize = 64;
const CELL_ROWS: usize = 48;
const EVENT_WORDS: usize = 11;
#[derive(Debug, Default)]
struct Ledger {
    events: Vec<[u16; EVENT_WORDS]>,
    scroll: u16,
}
impl Ledger {
    fn add(&mut self, kind: u16, target: u16, x: u16, y: u16, offset: [u16; 2], buttons: u16) {
        self.events.push([
            kind,
            target,
            1,
            x,
            y,
            x,
            y + self.scroll,
            offset[0],
            offset[1],
            1,
            buttons,
        ]);
    }
    fn words(&self, view: CefViewport) -> Vec<u16> {
        let dom = view.dom_inner_size();
        let mut words = vec![
            0x5054,
            1,
            self.events.len() as u16,
            self.events.len().min(16) as u16,
            dom[0] as u16,
            dom[1] as u16,
            view.scale120() as u16,
            self.scroll,
        ];
        for record in &self.events[self.events.len().saturating_sub(16)..] {
            words.extend_from_slice(record);
        }
        words
    }
}
fn literal_pixels(view: CefViewport, words: &[u16]) -> Vec<u8> {
    let [w, h] = view.physical_size();
    let cell = view.scale120() as usize / 30;
    let mut pixels = vec![0; w as usize * h as usize * 4];
    for (y, row) in pixels.chunks_exact_mut(w as usize * 4).enumerate() {
        for (x, pixel) in row.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            *pixel = if x < CELL_COLUMNS * cell && y < CELL_ROWS * cell {
                let bit = (y / cell) * CELL_COLUMNS + x / cell;
                let white = (words.get(bit / 16).copied().unwrap_or(0) >> (15 - bit % 16)) & 1;
                let v = white as u8 * 255;
                [v, v, v, 255]
            } else {
                [157, 79, 19, 255]
            };
        }
    }
    pixels
}
fn gpu(gpu: &Gpu, renderer: &mut FrameRenderer, frame: &OwnedPaint) {
    renderer
        .upload(
            gpu,
            CpuFrameView {
                pixels: &frame.pixels,
                width: frame.width,
                height: frame.height,
                stride: frame.stride,
                timestamp: frame.timestamp,
                format: PixelFormat::Bgra8,
                alpha: AlphaMode::Opaque,
                color: ColorSpace::Srgb,
            },
        )
        .expect("shared uploader");
    let rgba = renderer
        .capture(gpu, [frame.width, frame.height])
        .expect("GPU readback");
    assert_eq!(rgba.len(), frame.pixels.len());
    for (a, b) in rgba
        .as_chunks::<4>()
        .0
        .iter()
        .zip(frame.pixels.as_chunks::<4>().0.iter())
    {
        assert_eq!(*a, [b[2], b[1], b[0], b[3]], "all BGRA/RGBA/alpha bytes");
    }
}
fn observed_words(frame: &OwnedPaint, view: CefViewport) -> Vec<u16> {
    let cell = view.scale120() as usize / 30;
    let mut words = vec![0u16; 184];
    for bit_index in 0..184 * 16 {
        let x = (bit_index % CELL_COLUMNS) * cell + cell / 2;
        let y = (bit_index / CELL_COLUMNS) * cell + cell / 2;
        let at = y * frame.stride + x * 4;
        let pixel = &frame.pixels[at..at + 4];
        if pixel == [255, 255, 255, 255] {
            words[bit_index / 16] |= 1 << (15 - bit_index % 16);
        } else if pixel != [0, 0, 0, 255] {
            words[bit_index / 16] = u16::MAX;
        }
    }
    words
}
fn await_ledger(
    session: &mut CefInstance,
    view: CefViewport,
    ledger: &Ledger,
    after: u64,
    gpu_device: &Gpu,
    renderer: &mut FrameRenderer,
) -> u64 {
    let expected = literal_pixels(view, &ledger.words(view));
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut last = None;
    while Instant::now() < deadline {
        match session
            .view_mut(wlr_web::CefViewId::FIRST)
            .unwrap()
            .poll_frame()
            .expect("bounded pointer session")
        {
            CefPoll::Pending => std::thread::sleep(Duration::from_millis(1)),
            CefPoll::Stopped => panic!("stopped before pointer ledger: {}", session.diagnostics()),
            CefPoll::Frame(frame) => {
                let valid = (frame.width, frame.height, frame.stride)
                    == (
                        view.physical_size()[0],
                        view.physical_size()[1],
                        view.physical_size()[0] as usize * 4,
                    )
                    && frame.generation
                        == session
                            .view(wlr_web::CefViewId::FIRST)
                            .unwrap()
                            .generation()
                    && frame.sequence > after
                    && matches!(session.view(wlr_web::CefViewId::FIRST).unwrap().document_state(),CefDocumentState::Ready{identity,through_sequence} if frame.source_identity()==Some(identity) && frame.sequence>=through_sequence)
                    && matches!(session.view(wlr_web::CefViewId::FIRST).unwrap().activation_state(),CefActivationState::NoListenerReady{identity,through_sequence} if frame.source_identity()==Some(identity) && frame.sequence>=through_sequence)
                    && frame.pixels.as_ref() == expected.as_slice();
                if valid {
                    gpu(gpu_device, renderer, &frame);
                    let seq = frame.sequence;
                    println!(
                        "POINTER_LEDGER count={} scroll={} sequence={seq} generation={} actualDOM={:?} dpr120={} trusted_literal=true",
                        ledger.events.len(),
                        ledger.scroll,
                        frame.generation,
                        view.dom_inner_size(),
                        view.scale120()
                    );
                    session
                        .view_mut(wlr_web::CefViewId::FIRST)
                        .unwrap()
                        .recycle_paint(frame)
                        .unwrap();
                    assert!(Instant::now() < deadline, "post-GPU ledger deadline");
                    return seq;
                }
                last = Some(observed_words(&frame, view));
                session
                    .view_mut(wlr_web::CefViewId::FIRST)
                    .unwrap()
                    .recycle_paint(frame)
                    .unwrap();
            }
        }
    }
    panic!(
        "exact native ledger timeout; expected={:?} observed={last:?}; {}",
        ledger.words(view),
        session.diagnostics()
    );
}
fn inject(session: &mut CefInstance, target: CefPointerTarget, event: CefPointerEvent) {
    assert!(matches!(
        session
            .view_mut(wlr_web::CefViewId::FIRST)
            .unwrap()
            .inject_pointer(target, event)
            .expect("explicit host admission"),
        CefPointerAdmission::Queued { .. }
    ));
}
fn trial(scale: u32, odd: bool) {
    let runtime =
        PathBuf::from(std::env::var_os("WLR_CEF_RUNTIME").expect("explicit accepted runtime"));
    let config = CefConfig::new(Path::new(env!("CARGO_BIN_EXE_wlr-cef-helper")), &runtime)
        .unwrap()
        .with_lifetime(CefLifetime::Bounded(Duration::from_secs(40)))
        .unwrap();
    let gpu_device = Gpu::new(Gpu::instance(), None).expect("reserved GPU slot before CEF");
    let mut renderer = FrameRenderer::new(&gpu_device, wgpu::TextureFormat::Rgba8Unorm).unwrap();
    let view = CefViewport::new(if odd { [701, 503] } else { [256, 192] }, scale).unwrap();
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/pointer");
    let mut session = CefInstance::launch_project_scaled(
        &config,
        WebAssets::open(&root, "index.html").unwrap(),
        view,
    )
    .unwrap();
    let mut ledger = Ledger::default();
    let mut seq = await_ledger(&mut session, view, &ledger, 0, &gpu_device, &mut renderer);
    let deadline = Instant::now() + Duration::from_secs(5);
    let target = loop {
        if let Some(t) = session
            .view(wlr_web::CefViewId::FIRST)
            .unwrap()
            .pointer_target()
        {
            break t;
        }
        assert!(Instant::now() < deadline, "pointer target readiness");
        if let CefPoll::Frame(frame) = session
            .view_mut(wlr_web::CefViewId::FIRST)
            .unwrap()
            .poll_frame()
            .unwrap()
        {
            session
                .view_mut(wlr_web::CefViewId::FIRST)
                .unwrap()
                .recycle_paint(frame)
                .unwrap();
        }
        std::thread::sleep(Duration::from_millis(1));
    };
    if odd {
        inject(
            &mut session,
            target,
            CefPointerEvent::Move { x: 700, y: 502 },
        );
        ledger.add(1, 0, 700, 502, [700, 502], 0);
        seq = await_ledger(&mut session, view, &ledger, seq, &gpu_device, &mut renderer);
        assert!(
            matches!(
                session
                    .view_mut(wlr_web::CefViewId::FIRST)
                    .unwrap()
                    .inject_pointer(target, CefPointerEvent::Move { x: 701, y: 502 })
                    .unwrap(),
                CefPointerAdmission::Cancelled { .. }
            ),
            "outside Move cancels an entered hover, never clamps into DOM702"
        );
        ledger.add(5, 0, 700, 502, [700, 502], 0);
        seq = await_ledger(&mut session, view, &ledger, seq, &gpu_device, &mut renderer);
    } else {
        for (region, x) in [(1, 32), (2, 128)] {
            inject(&mut session, target, CefPointerEvent::Move { x, y: 48 });
            ledger.add(1, region, x as u16, 48, [16, 16], 0);
            seq = await_ledger(&mut session, view, &ledger, seq, &gpu_device, &mut renderer);
            inject(&mut session, target, CefPointerEvent::LeftDown { x, y: 48 });
            ledger.add(2, region, x as u16, 48, [16, 16], 1);
            seq = await_ledger(&mut session, view, &ledger, seq, &gpu_device, &mut renderer);
            inject(&mut session, target, CefPointerEvent::LeftUp { x, y: 48 });
            ledger.add(3, region, x as u16, 48, [16, 16], 0);
            ledger.add(4, region, x as u16, 48, [16, 16], 0);
            if region == 2 {
                ledger.scroll = 32;
            }
            seq = await_ledger(&mut session, view, &ledger, seq, &gpu_device, &mut renderer);
        }
        inject(&mut session, target, CefPointerEvent::Move { x: 32, y: 16 });
        ledger.add(1, 1, 32, 16, [16, 16], 0);
        seq = await_ledger(&mut session, view, &ledger, seq, &gpu_device, &mut renderer);
        inject(
            &mut session,
            target,
            CefPointerEvent::LeftDown { x: 32, y: 16 },
        );
        ledger.add(2, 1, 32, 16, [16, 16], 1);
        seq = await_ledger(&mut session, view, &ledger, seq, &gpu_device, &mut renderer);
        inject(&mut session, target, CefPointerEvent::Leave);
        ledger.add(5, 0, 32, 16, [32, 48], 0);
        seq = await_ledger(&mut session, view, &ledger, seq, &gpu_device, &mut renderer);
        assert!(
            session
                .view_mut(wlr_web::CefViewId::FIRST)
                .unwrap()
                .inject_pointer(target, CefPointerEvent::LeftUp { x: 32, y: 16 })
                .is_err(),
            "trailing Up cannot create a click after cancel"
        );
        inject(&mut session, target, CefPointerEvent::Move { x: 32, y: 16 });
        ledger.add(1, 1, 32, 16, [16, 16], 0);
        seq = await_ledger(&mut session, view, &ledger, seq, &gpu_device, &mut renderer);
        inject(
            &mut session,
            target,
            CefPointerEvent::LeftDown { x: 32, y: 16 },
        );
        ledger.add(2, 1, 32, 16, [16, 16], 1);
        seq = await_ledger(&mut session, view, &ledger, seq, &gpu_device, &mut renderer);
        inject(
            &mut session,
            target,
            CefPointerEvent::LeftUp { x: 32, y: 16 },
        );
        ledger.add(3, 1, 32, 16, [16, 16], 0);
        ledger.add(4, 1, 32, 16, [16, 16], 0);
        seq = await_ledger(&mut session, view, &ledger, seq, &gpu_device, &mut renderer);
        inject(
            &mut session,
            target,
            CefPointerEvent::Move { x: 224, y: 16 },
        );
        ledger.add(1, 3, 224, 16, [16, 16], 0);
        seq = await_ledger(&mut session, view, &ledger, seq, &gpu_device, &mut renderer);
        inject(
            &mut session,
            target,
            CefPointerEvent::LeftDown { x: 224, y: 16 },
        );
        ledger.add(2, 3, 224, 16, [16, 16], 1);
        seq = await_ledger(&mut session, view, &ledger, seq, &gpu_device, &mut renderer);
        inject(
            &mut session,
            target,
            CefPointerEvent::LeftUp { x: 224, y: 16 },
        );
        // The authored click handler navigates; a gesture navigation is cancelled
        // (decision input/pointer-toggle) and the same document keeps its ledger.
        ledger.add(3, 3, 224, 16, [16, 16], 0);
        ledger.add(4, 3, 224, 16, [16, 16], 0);
        seq = await_ledger(&mut session, view, &ledger, seq, &gpu_device, &mut renderer);
        let same_target = session
            .view(wlr_web::CefViewId::FIRST)
            .unwrap()
            .pointer_target()
            .expect("the document survives its cancelled gesture navigation");
        assert_eq!(
            same_target.document_revision().get(),
            target.document_revision().get()
        );
        let resized = CefViewport::new([288, 192], scale).unwrap();
        session
            .view_mut(wlr_web::CefViewId::FIRST)
            .unwrap()
            .resize_viewport(resized)
            .unwrap();
        assert!(
            session
                .view(wlr_web::CefViewId::FIRST)
                .unwrap()
                .pointer_target()
                .is_none()
        );
        assert!(
            session
                .view_mut(wlr_web::CefViewId::FIRST)
                .unwrap()
                .inject_pointer(target, CefPointerEvent::LeftDown { x: 32, y: 16 })
                .is_err()
        );
        seq = await_ledger(
            &mut session,
            resized,
            &ledger,
            seq,
            &gpu_device,
            &mut renderer,
        );
    }
    println!(
        "POINTER_BOUNDARY completed scale120={scale} odd={odd} lastsequence={seq}; no compositor/global source proof"
    );
    session.stop().expect("bounded clean pointer retirement");
    assert!(
        session
            .view(wlr_web::CefViewId::FIRST)
            .unwrap()
            .pointer_target()
            .is_none()
    );
    assert!(
        session
            .view_mut(wlr_web::CefViewId::FIRST)
            .unwrap()
            .cancel_pointer()
            .is_err()
    );
    session.stop().unwrap();
}
#[test]
#[ignore = "explicit reserved native CEF/GPU window, no compositor integration"]
fn injected_native_handlers_buttons_order_cancel_scroll_and_full_gpu() {
    for scale in [120, 150] {
        trial(scale, false);
    }
}
#[test]
#[ignore = "separate odd fractional logical-coordinate oracle, no desktop"]
fn fractional_requested_css_bounds_are_not_dom_or_physical_bounds() {
    trial(150, true);
}
#[test]
fn independent_grid_oracle_checks_last_pixel_geometry_and_trusted_event_fields() {
    let view = CefViewport::new([701, 503], 150).unwrap();
    assert_eq!(view.dom_inner_size(), [702, 503]);
    let mut ledger = Ledger::default();
    ledger.add(1, 1, 32, 48, [16, 16], 0);
    let words = ledger.words(view);
    assert_eq!(&words[8..19], &[1, 1, 1, 32, 48, 32, 48, 16, 16, 1, 0]);
    let pixels = literal_pixels(view, &words);
    assert_eq!(pixels.len(), 877 * 629 * 4);
    assert_eq!(&pixels[pixels.len() - 4..], &[157, 79, 19, 255]);
}
