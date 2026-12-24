use super::*;

type Identity = [u64; 5];
type TestPublisher = Publisher<u32, Identity, u64>;

fn receipt(
    identity: Identity,
    sequence: u64,
    capture: Option<u64>,
) -> PublicationReceipt<Identity, u64> {
    PublicationReceipt {
        identity,
        sequence,
        capture,
    }
}

#[cfg(target_os = "linux")]
#[test]
fn gpu_paint_selection_requires_the_leased_slot() {
    assert!(
        gpu_paint_texture(None, |_| panic!("CPU paint has no GPU lease"))
            .unwrap()
            .is_none()
    );
    let slot = wlr_web::GpuSlot {
        view: wlr_web::CefViewId::FIRST.next().unwrap(),
        index: 3,
        extent: [2, 1],
    };
    assert!(matches!(
        gpu_paint_texture(Some(slot), |lookup| {
            assert_eq!(lookup, slot);
            None
        }),
        Err(RenderError::Input(_))
    ));
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires an offscreen Vulkan adapter"]
fn gpu_paint_publishes_the_canvas_used_by_capture() {
    let Ok(gpu) = Gpu::new(Gpu::instance(), None) else {
        eprintln!("skipped Web GPU capture test: no offscreen Vulkan device");
        return;
    };
    let mut renderer = FrameRenderer::new(&gpu, wgpu::TextureFormat::Rgba8Unorm).unwrap();
    let size = wgpu::Extent3d {
        width: 1,
        height: 1,
        depth_or_array_layers: 1,
    };
    let texture = gpu.device.create_texture(&wgpu::TextureDescriptor {
        label: Some("synthetic Web GPU slot"),
        size,
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Bgra8Unorm,
        usage: wgpu::TextureUsages::COPY_DST | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
    });
    gpu.queue.write_texture(
        texture.as_image_copy(),
        &[57, 31, 17, 255],
        wgpu::TexelCopyBufferLayout {
            offset: 0,
            bytes_per_row: Some(4),
            rows_per_image: Some(1),
        },
        size,
    );
    let slot = wlr_web::GpuSlot {
        view: wlr_web::CefViewId::FIRST.next().unwrap(),
        index: 3,
        extent: [1, 1],
    };
    assert!(renderer.publication().is_none());
    let bytes = upload_paint(
        &mut renderer,
        &gpu,
        || panic!("GPU paint must bypass the CPU upload"),
        None,
        Some(slot),
        |lookup| {
            assert_eq!(lookup, slot);
            Some((texture, slot.extent))
        },
    )
    .unwrap();
    assert_eq!(bytes, 4);
    assert!(renderer.publication().is_some());
    assert_eq!(
        renderer.capture(&gpu, slot.extent).unwrap(),
        [17, 31, 57, 255]
    );

    let paint = wlr_web::OwnedPaint {
        width: 1,
        height: 1,
        stride: 4,
        pixels: vec![15, 32, 60, 255].into(),
        timestamp: Duration::ZERO,
        sequence: 2,
        generation: 1,
    };
    let bytes = upload_paint(
        &mut renderer,
        &gpu,
        || crate::web::view(&paint),
        None,
        paint.gpu_slot(),
        |_| panic!("CPU paint must bypass the GPU slot lookup"),
    )
    .unwrap();
    assert_eq!(bytes, 4);
    assert_eq!(
        renderer.capture(&gpu, slot.extent).unwrap(),
        [60, 32, 15, 255]
    );
}

#[test]
fn duplicate_viewport_configure_preserves_capture_before_and_after_first_submit() {
    let identity = [1_u64, 2, 3, 4, 5];
    let capture = PagePublication::Capture {
        identity,
        sequence: 9,
        receipt: 700_u64,
    };
    let document = Some((identity, 5));
    let captured = receipt(identity, 9, Some(700));
    let mut publisher = TestPublisher::default();
    publisher.uploaded(Some(captured));
    publisher.surface_resized(false);
    assert!(publication_ready(
        publisher.publication(document, capture),
        publisher.uploaded
    ));
    publisher.presented(true, Some(captured));
    assert_eq!(publisher.activated, Some(700));
    publisher.surface_resized(false);
    assert!(publication_ready(
        publisher.publication(document, capture),
        Some(receipt(identity, 100, None))
    ));
    assert_eq!(publisher.uploaded.unwrap().sequence, 9);
    assert_eq!(publisher.activated, Some(700));
    publisher.surface_resized(true);
    assert!(publisher.uploaded.is_none() && publisher.activated.is_none());
}

#[test]
fn rejected_paint_preserves_valid_upload_and_allows_the_next_matching_upload() {
    let a = [1_u64, 2, 3, 4, 5];
    let b = [1_u64, 2, 3, 4, 0];
    let witness: PagePublication<_, u64> = PagePublication::Ordinary {
        identity: a,
        through_sequence: 9,
    };
    let mut publisher = TestPublisher::default();
    publisher.uploaded(Some(receipt(a, 10, None)));
    let mut rejected = Some(receipt(b, 100, None));
    let mut recycled = 0;
    assert!(!publication_ready(witness, rejected));
    reject_ineligible_paint(witness, &mut publisher.uploaded, || {
        assert!(rejected.take().is_some());
        recycled += 1;
        Ok(())
    })
    .unwrap();
    assert_eq!(recycled, 1);
    assert!(
        publication_ready(witness, publisher.uploaded),
        "the valid upload keeps the source presentable"
    );
    let matching = receipt(a, 101, None);
    assert!(publication_ready(witness, Some(matching)));
    publisher.uploaded(Some(matching));
    assert!(publication_ready(witness, publisher.uploaded));
    assert_eq!(publisher.uploaded.unwrap().sequence, 101);
}

#[test]
fn activation_capture_requires_exact_receipt_and_sequence_until_first_submit() {
    let identity = [1_u64, 2, 3, 4, 5];
    let capture = PagePublication::Capture {
        identity,
        sequence: 9,
        receipt: 700_u64,
    };
    let paint = |sequence, receipt| {
        Some(PublicationReceipt {
            identity,
            sequence,
            capture: receipt,
        })
    };
    assert!(!publication_ready(
        PagePublication::Pending,
        paint(9, Some(700))
    ));
    assert!(!publication_ready(capture, None));
    assert!(!publication_ready(capture, paint(100, Some(700))));
    assert!(!publication_ready(capture, paint(9, Some(701))));
    assert!(!publication_ready(capture, paint(9, None)));
    assert!(publication_ready(capture, paint(9, Some(700))));
    let after_submit = current_publication(Some((identity, 5)), capture, Some(700));
    assert!(publication_ready(after_submit, paint(100, None)));
    let new_capture = PagePublication::Capture {
        identity,
        sequence: 101,
        receipt: 701,
    };
    let reprepare = current_publication(Some((identity, 5)), new_capture, Some(700));
    assert!(!publication_ready(reprepare, paint(100, None)));
    assert!(publication_ready(reprepare, paint(101, Some(701))));
}

#[test]
fn qualifying_upload_is_pinned_through_first_submission_then_ordinary_stream_resumes() {
    let identity = [1_u64, 2, 3, 4, 5];
    let activation = PagePublication::Capture {
        identity,
        sequence: 9,
        receipt: 700_u64,
    };
    let document = Some((identity, 5));
    let captured = receipt(identity, 9, Some(700));
    let mut publisher = TestPublisher::default();
    let before = publisher.publication(document, activation);
    publisher.uploaded(Some(captured));
    let ordinary = Some(receipt(identity, 100, None));
    let mut recycled = 0;
    assert!(!publication_ready(before, ordinary));
    reject_ineligible_paint(before, &mut publisher.uploaded, || {
        recycled += 1;
        Ok(())
    })
    .unwrap();
    assert_eq!(recycled, 1);
    assert_eq!(publisher.uploaded.unwrap().sequence, 9);
    assert!(publication_ready(before, publisher.uploaded));
    assert_eq!(publisher.uploaded.unwrap().capture, Some(700));
    publisher.presented(true, Some(captured));
    let after = publisher.publication(document, activation);
    assert!(publication_ready(after, ordinary));
    assert!(!publication_ready(
        current_publication(None, activation, publisher.activated),
        ordinary
    ));
    assert!(!publication_ready(
        current_publication(Some(([9; 5], 5)), activation, publisher.activated),
        ordinary
    ));
}

#[test]
fn presentation_admission_compares_every_identity_component_before_sequence() {
    let identity = [1_u64, 2, 3, 4, 5];
    let fields = ["instance", "helper epoch", "viewport", "document", "user"];
    for (index, field) in fields.iter().enumerate() {
        let mut stale = identity;
        stale[index] += 1;
        assert!(
            !publication_ready(
                PagePublication::Ordinary {
                    identity,
                    through_sequence: 9
                },
                Some(PublicationReceipt {
                    identity: stale,
                    sequence: u64::MAX,
                    capture: None::<u64>,
                }),
            ),
            "a different {field} must not acquire the current publication identity",
        );
    }
}

/// The capture pin is released only by a present the manager accepted, of
/// the canvas holding exactly the current capture.
#[test]
fn activation_is_recorded_only_for_an_accepted_present_of_the_capture_upload() {
    let identity = [1_u64, 2, 3, 4, 5];
    let captured = receipt(identity, 9, Some(700));
    let mut publisher = TestPublisher::default();
    publisher.uploaded(Some(captured));
    publisher.presented(false, Some(captured));
    assert_eq!(publisher.activated, None, "the manager did not accept it");
    publisher.presented(true, None);
    assert_eq!(publisher.activated, None, "no capture to release");
    publisher.uploaded(Some(receipt(identity, 100, None)));
    publisher.presented(true, Some(captured));
    assert_eq!(publisher.activated, None, "the canvas holds another paint");
    publisher.uploaded(Some(receipt(identity, 9, Some(701))));
    publisher.presented(true, Some(captured));
    assert_eq!(publisher.activated, None, "another capture receipt");
    publisher.uploaded(Some(captured));
    publisher.presented(true, Some(captured));
    assert_eq!(publisher.activated, Some(700));
}

/// A new source identity and a desktop resume each start a new generation
/// (a new configure sequence); a repeated identity does not.
#[test]
fn source_generation_advances_on_identity_change_and_desktop_resume() {
    let identity = [1_u64, 2, 3, 4, 5];
    let captured = receipt(identity, 9, Some(700));
    let mut publisher = TestPublisher::default();
    let initial = publisher.generation();
    assert!(publisher.observe(1), "the first identity is a change");
    let first = publisher.generation();
    assert_ne!(first, initial);
    assert!(!publisher.observe(1));
    assert_eq!(publisher.generation(), first);

    publisher.uploaded(Some(captured));
    publisher.presented(true, Some(captured));
    assert!(publisher.observe(2));
    let navigated = publisher.generation();
    assert_ne!(navigated, first);
    assert!(publisher.uploaded.is_none() && publisher.activated.is_none());

    publisher.uploaded(Some(captured));
    publisher.presented(true, Some(captured));
    publisher.resumed();
    assert_ne!(publisher.generation(), navigated);
    assert_eq!(
        publisher.uploaded,
        Some(captured),
        "the page's last paint stays"
    );
    assert_eq!(publisher.activated, Some(700), "the capture stays released");
}

/// A physical-only resize keeps the canvas presentable; a new page viewport
/// empties it until a paint of that viewport is uploaded.
#[test]
fn viewport_change_empties_the_canvas_claim_but_physical_resize_keeps_it() {
    let identity = [1_u64, 2, 3, 4, 5];
    let publication: PagePublication<_, u64> = PagePublication::Ordinary {
        identity,
        through_sequence: 9,
    };
    let mut publisher = TestPublisher::default();
    publisher.uploaded(Some(receipt(identity, 10, None)));
    let next = Some(receipt(identity, 11, None));
    publisher.surface_resized(false);
    assert_eq!(publisher.showable(publication, next), Showable::Canvas);
    publisher.surface_resized(true);
    assert_eq!(publisher.showable(publication, None), Showable::No);
    assert_eq!(
        publisher.showable(publication, next),
        Showable::Staged,
        "a staged paint of the current publication makes it ready again"
    );
}

/// The activation capture is the only paint that shows its publication until it is in the
/// canvas; another capture, document or paint does not stand in for it.
#[test]
fn a_staged_capture_is_all_a_view_can_show_until_it_is_uploaded() {
    let identity = [1_u64, 2, 3, 4, 5];
    let capture = PagePublication::Capture {
        identity,
        sequence: 9,
        receipt: 700_u64,
    };
    let captured = receipt(identity, 9, Some(700));
    let mut publisher = TestPublisher::default();
    assert_eq!(
        publisher.showable(capture, Some(captured)),
        Showable::Staged
    );
    for other in [
        receipt(identity, 9, Some(701)),
        receipt([9; 5], 9, Some(700)),
        receipt(identity, 10, None),
    ] {
        assert_eq!(publisher.showable(capture, Some(other)), Showable::No);
    }
    assert_eq!(
        publisher.showable(PagePublication::Pending, Some(captured)),
        Showable::No
    );
    publisher.uploaded(Some(captured));
    assert_eq!(
        publisher.showable(capture, Some(receipt(identity, 10, None))),
        Showable::Canvas
    );
}

/// The canvas provenance labels every present of the paint (measurement): a
/// later document does not relabel an earlier upload, in either admission.
/// A managed source drops the claim on a new identity instead of taking the
/// new document's label; only the next upload labels the canvas again.
#[test]
fn uploaded_future_source_does_not_relabel_previous_submission() {
    let old = [1_u64, 2, 3, 4, 5];
    let new = [1_u64, 2, 3, 5, 5];
    let mut ordinary = Admission::<u32, Identity, u64>::new(false);
    assert_eq!(ordinary.canvas(), None, "nothing uploaded yet");
    ordinary.uploaded(Some(receipt(old, 9, None)));
    assert_eq!(ordinary.canvas().map(|canvas| canvas.identity), Some(old));
    ordinary.uploaded(Some(receipt(new, 1, None)));
    assert_eq!(ordinary.canvas().map(|canvas| canvas.identity), Some(new));

    let mut publisher = Box::<Publisher<u32, Identity, u64>>::default();
    publisher.observe(1);
    let mut managed = Admission::Managed(publisher);
    managed.uploaded(Some(receipt(old, 9, None)));
    // The browser reports the new document before its first paint is uploaded.
    assert_eq!(managed.canvas().map(|canvas| canvas.identity), Some(old));
    if let Admission::Managed(publisher) = &mut managed {
        publisher.observe(2);
    }
    assert_eq!(
        managed.canvas(),
        None,
        "a new identity is never the old label"
    );
    managed.uploaded(Some(receipt(new, 1, None)));
    assert_eq!(managed.canvas().map(|canvas| canvas.identity), Some(new));
}

/// The canvas claim of both admissions follows the same pause and viewport
/// rules: a new viewport empties it, a physical-only resize and a resume
/// keep it.
#[test]
fn canvas_claim_follows_pause_and_viewport_in_both_admissions() {
    let identity = [1_u64, 2, 3, 4, 5];
    for managed in [false, true] {
        let mut admission = Admission::<u32, Identity, u64>::new(managed);
        admission.uploaded(Some(receipt(identity, 9, None)));
        admission.surface_resized(false);
        assert!(admission.canvas().is_some(), "physical-only resize");
        admission.surface_resized(true);
        assert!(admission.canvas().is_none(), "new viewport");
        admission.uploaded(Some(receipt(identity, 10, None)));
        admission.resumed();
        assert!(admission.canvas().is_some(), "resume");
    }
}

/// A present of a publication no view's canvas holds any more releases no
/// capture. `WebProducer::presented` finds the view by the publication its
/// renderer holds, which needs a GPU and a browser; this covers what that
/// view's admission sees once its canvas no longer holds the capture: a
/// new viewport or another document emptied it, and a late present of the old
/// capture paint must not count as its first submission.
#[test]
fn a_present_of_a_capture_the_canvas_no_longer_holds_records_nothing() {
    let identity = [1_u64, 2, 3, 4, 5];
    let captured = receipt(identity, 9, Some(700));
    let emptied: [fn(&mut TestPublisher); 2] = [
        |publisher| publisher.surface_resized(true),
        |publisher| assert!(publisher.observe(2)),
    ];
    for empty in emptied {
        let mut publisher = TestPublisher::default();
        publisher.observe(1);
        publisher.uploaded(Some(captured));
        empty(&mut publisher);
        publisher.presented(true, Some(captured));
        assert_eq!(publisher.activated, None, "stale canvas presented");
        publisher.uploaded(Some(captured));
        publisher.presented(true, Some(captured));
        assert_eq!(
            publisher.activated,
            Some(700),
            "the capture uploaded again is released by its own present"
        );
    }
}

// The browser runtime and its retirement fixtures exist only on Linux.
#[cfg(target_os = "linux")]
/// Retires the browser of a managed Web source as an independent worker
/// does at the end of its run, without the source canvas: the surface
/// lifetime ends first (`OutputControl::final_retirement`, `retiring`,
/// `unbound`), then the browser stops as `WebProducer::shutdown` stops it
/// ([`retire_browser`]) and the run reports an unconfirmed retirement
/// (`group::independent_source_retired`). Returns the source result.
pub(crate) fn retire_managed_browser(
    playback: &mut crate::web::WebPlayback,
    control: &crate::manager::WorkerControl,
) -> anyhow::Result<()> {
    retire_surface(control);
    let cleanup = retire_browser(playback, None);
    super::super::group::independent_source_retired(
        control,
        Cleanup::retired(&cleanup),
        cleanup.as_ref().err().map(|cleanup| &cleanup.error),
    );
    cleanup.map_err(|cleanup| cleanup.error.into())
}

#[cfg(target_os = "linux")]
fn retire_surface(control: &crate::manager::WorkerControl) {
    use super::super::single::{OutputControl, SingleControl};
    let output = OutputControl::Single(SingleControl::new(control.clone(), false));
    output.final_retirement();
    output.retiring();
    output.unbound(true).expect("surface lifetime retired");
}

/// The whole independent retirement through the source core: the last
/// participant leaves (`SharedSource::leave` → `SourceCore::finish` →
/// `WebProducer::shutdown`). A browser stopped by memory exhaustion still
/// confirmed its retirement, so the receipt stays clean.
#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires an offscreen Vulkan adapter"]
fn source_core_retires_an_exhausted_browser_cleanly() {
    use super::super::{
        group,
        producer::GroupProducer,
        single::ClockPolicy,
        source::{SharedSource, SourceCore, SourceSetup, SourceSignals},
    };
    const FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8Unorm;
    let (control, events) = crate::manager::WorkerControl::for_test(crate::manager::Ticket {
        request: 1,
        connection: 0,
    });
    let (mut playback, page) = crate::web::memory_exhausted_playback_for_test();
    playback.report_analysis(&control);
    control.factory_enter().expect("source preparing");
    assert_eq!(
        events.try_recv().expect("entry")["event"],
        "preparing-source"
    );
    let gpu =
        Arc::new(Gpu::new(Gpu::instance(), None).expect("Vulkan adapter for the source canvas"));
    let viewport = CefViewport::new([640, 360], 120).expect("viewport");
    let source = SharedSource::new(SourceCore::new(SourceSetup {
        started: Instant::now(),
        mode: crate::presentation::Mode::Source,
        management: Some(control.clone()),
        control: None,
        properties: None,
        measurement: None,
        caps: vec![60],
        signals: Arc::new(SourceSignals::default()),
        rate: wlr_control::protocol::PlaybackRate::NORMAL,
        clock: ClockPolicy {
            hold_until_audio: true,
            reports_rate: false,
        },
    }));
    source.join(0).expect("the one participant");
    let renderer = FrameRenderer::new(&gpu, FORMAT).expect("source canvas renderer");
    let first = WebView::new(CanvasId::SOLE, page, renderer, Admission::new(true));
    let producer = WebProducer::new(&gpu, FORMAT, playback, first, viewport, None);
    source
        .lock()
        .install(FORMAT, GroupProducer::Web(Box::new(producer)), None)
        .expect("install the Web source");
    retire_surface(&control);
    let left = source.leave(0);
    let completion = source
        .take_completion()
        .expect("the last participant retired");
    assert!(left.is_err() && completion.cleanup_clean);
    group::independent_source_retired(
        &control,
        completion.cleanup_clean,
        completion.result.as_ref().err(),
    );
    control
        .finish(&completion.result.map_err(Into::into))
        .expect("worker retired");
    let receipt = events.try_recv().expect("retired receipt");
    assert_eq!(receipt["event"], "retired");
    assert_eq!(receipt["clean"], true);
    assert_eq!(receipt["ok"], false);
    assert_eq!(receipt["exhausted"], "memory");
}

/// A browser paints all views at one rate: the fastest configured cap of the
/// outputs, which for one output is its own.
#[test]
fn instance_frame_rate_is_the_fastest_member_cap() {
    use super::super::{
        single::ClockPolicy,
        source::{SourceCore, SourceSetup, SourceSignals},
    };
    let cap = |caps: Vec<u32>| {
        SourceCore::new(SourceSetup {
            started: Instant::now(),
            mode: crate::presentation::Mode::Source,
            management: None,
            control: None,
            properties: None,
            measurement: None,
            caps,
            signals: Arc::new(SourceSignals::default()),
            rate: wlr_control::protocol::PlaybackRate::NORMAL,
            clock: ClockPolicy::GROUP,
        })
        .frame_rate_cap()
    };
    assert_eq!(cap(vec![30]), 30);
    assert_eq!(cap(vec![30, 144, 60]), 144);
    assert_eq!(cap(vec![60, 60, 24, 60]), 60);
}

/// An output that stops composing a view (it left, or its move settled on
/// another view) cancels the interaction it left on that view's page, which
/// the view's other outputs still show; an interaction another output took
/// over since is not its to cancel.
#[test]
fn a_leaving_output_cancels_its_press_on_the_old_view() {
    let v = CanvasId::SOLE;
    let w = v.next().expect("second canvas");
    let mut pointers = Pointers::default();
    let on_v = |_: usize| Some(v);

    pointers.delivered(0, v);
    assert_eq!(pointers.released(on_v), [], "A still composes V");
    pointers.left(0).expect("slot of A");
    assert_eq!(
        pointers.released(|slot| (slot != 0).then_some(v)),
        [v],
        "A left with a press on V"
    );
    assert_eq!(pointers.released(on_v), [], "released once");

    pointers.delivered(0, v);
    pointers.delivered(1, v);
    assert_eq!(
        pointers.released(|slot| (slot != 0).then_some(v)),
        [],
        "B pressed V after A: the interaction is B's"
    );

    pointers.delivered(2, v);
    assert_eq!(
        pointers.released(|slot| Some(if slot == 2 { w } else { v })),
        [v],
        "C's move settled on W"
    );
    assert!(pointers.left(MAX_MEMBERS).is_err());
}

/// Fixture of [`web_views_follow_output_viewports_in_one_browser`].
#[cfg(target_os = "linux")]
mod views {
    pub(super) use super::super::super::{
        producer::{GroupProducer, GroupStart},
        single::ClockPolicy,
        source::{FrameTiming, SharedSource, SourceCore, SourceSetup, SourceSignals},
    };
    pub(super) use super::super::WebStart;
    pub(super) use std::{
        sync::Arc,
        time::{Duration, Instant},
    };
    pub(super) use wlr_platform::{PhysicalSize, StopToken, SurfaceSize};
    pub(super) use wlr_render::{Gpu, shared_scene::Publication};

    pub(super) const FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8Unorm;
    pub(super) const WAIT: Duration = Duration::from_secs(15);
    /// The page background of `fixtures/web/readiness/static.html`.
    pub(super) const BACKGROUND: [u8; 3] = [19, 79, 157];

    pub(super) fn readiness_project() -> std::path::PathBuf {
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/web/readiness")
    }

    /// `static.html` of `project` in the browser `WLR_CEF_*` names.
    pub(super) fn web_start<'source>(
        project: &'source std::path::Path,
        audio: &'source crate::audio::AudioOptions,
        stop: &'source StopToken,
    ) -> GroupStart<'source> {
        let helper = std::env::var_os("WLR_CEF_HELPER").expect("WLR_CEF_HELPER required");
        let runtime = std::env::var_os("WLR_CEF_RUNTIME").expect("WLR_CEF_RUNTIME required");
        let policy = crate::web::WebAudioPolicy::new(audio, "background", 0);
        let config = policy.configure(
            crate::web::CefConfig::new(
                std::path::Path::new(&helper),
                std::path::Path::new(&runtime),
            )
            .expect("CEF configuration")
            .with_timeout(WAIT)
            .expect("CEF timeout"),
        );
        GroupStart::Web(Box::new(WebStart {
            config,
            frame_path: crate::web::WebFramePath::default(),
            project,
            entry: "static.html",
            group: None,
            policy,
            completion: None,
            management: None,
            stop,
        }))
    }

    /// A project whose page paints all the time.
    pub(super) fn animated_project() -> tempfile::TempDir {
        let project = tempfile::tempdir().expect("project directory");
        std::fs::write(
            project.path().join("static.html"),
            "<!doctype html><style>body{margin:0}</style><script>let n=0;(function f(){\
             document.documentElement.style.background=`rgb(${n++%256},79,157)`;\
             requestAnimationFrame(f)})()</script>",
        )
        .expect("page");
        project
    }

    /// A running Web source with a participant for each surface of `sizes`.
    pub(super) fn web_source(
        gpu: &Arc<Gpu>,
        start: GroupStart<'_>,
        sizes: &[SurfaceSize],
    ) -> SharedSource {
        let source = SharedSource::new(SourceCore::new(SourceSetup {
            started: Instant::now(),
            mode: crate::presentation::Mode::Source,
            management: None,
            control: None,
            properties: None,
            measurement: None,
            caps: vec![120; sizes.len()],
            signals: Arc::new(SourceSignals::default()),
            rate: wlr_control::protocol::PlaybackRate::NORMAL,
            clock: ClockPolicy::GROUP,
        }));
        let frame_rate = source.lock().frame_rate_cap();
        let (producer, _) = GroupProducer::prepare(gpu, FORMAT, start, 0, sizes[0], frame_rate)
            .expect("the browser launches");
        let mut core = source.lock();
        core.install(FORMAT, producer, None)
            .expect("install the Web source");
        for (slot, &size) in sizes.iter().enumerate() {
            source.join(slot).expect("a free slot");
            let member = core.slot(slot);
            member.attached = true;
            member.active = true;
            core.surface_size(slot, size)
                .expect("the output's viewport");
        }
        drop(core);
        source
    }

    pub(super) fn surface(css_size: [u32; 2], scale120: u32) -> SurfaceSize {
        SurfaceSize {
            physical: PhysicalSize {
                width: css_size[0] * scale120 / 120,
                height: css_size[1] * scale120 / 120,
            },
            css_size,
            scale120,
        }
    }

    pub(super) fn output(gpu: &Gpu, surface: SurfaceSize) -> wgpu::Texture {
        gpu.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("web-views-output"),
            size: wgpu::Extent3d {
                width: surface.physical.width,
                height: surface.physical.height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: FORMAT,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        })
    }

    /// The colour at the centre of `texture`.
    pub(super) fn centre(gpu: &Gpu, texture: &wgpu::Texture) -> [u8; 3] {
        let buffer = gpu.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("web-views-readback"),
            size: 256,
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        let mut encoder = gpu.device.create_command_encoder(&Default::default());
        encoder.copy_texture_to_buffer(
            wgpu::TexelCopyTextureInfo {
                texture,
                mip_level: 0,
                origin: wgpu::Origin3d {
                    x: texture.width() / 2,
                    y: texture.height() / 2,
                    z: 0,
                },
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::TexelCopyBufferInfo {
                buffer: &buffer,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(256),
                    rows_per_image: Some(1),
                },
            },
            wgpu::Extent3d {
                width: 1,
                height: 1,
                depth_or_array_layers: 1,
            },
        );
        gpu.queue.submit([encoder.finish()]);
        let (sender, mapped) = std::sync::mpsc::sync_channel(1);
        buffer
            .slice(..)
            .map_async(wgpu::MapMode::Read, move |result| {
                let _ = sender.send(result);
            });
        gpu.device
            .poll(wgpu::PollType::Wait {
                submission_index: None,
                timeout: Some(Duration::from_secs(20)),
            })
            .expect("GPU idle");
        mapped
            .recv_timeout(Duration::from_secs(1))
            .expect("mapped")
            .expect("map");
        let bytes = buffer.slice(..).get_mapped_range().expect("range");
        [bytes[0], bytes[1], bytes[2]]
    }

    pub(super) fn near(actual: [u8; 3], expected: [u8; 3]) -> bool {
        actual
            .iter()
            .zip(expected)
            .all(|(actual, expected)| actual.abs_diff(expected) <= 2)
    }

    /// The pages open in the source's browser.
    pub(super) fn pages(core: &SourceCore) -> usize {
        match core.producer_for_test() {
            Some(GroupProducer::Web(producer)) => producer.playback.page_ids().count(),
            _ => panic!("a Web source"),
        }
    }

    /// The canvas renderer a publication comes from: one per view.
    pub(super) fn view(publication: Publication) -> u64 {
        publication.render_sample()[0]
    }

    /// Composes the canvas of output `slot` into `output` once it is ready.
    pub(super) fn compose(
        core: &mut SourceCore,
        gpu: &Gpu,
        slot: usize,
        output: &wgpu::Texture,
    ) -> Option<Publication> {
        if !core.ready(slot) {
            return None;
        }
        core.compose(
            slot,
            gpu,
            output,
            (slot as u64 + 1, 1),
            FrameTiming::default(),
            None,
        )
        .expect("composition")
        .map(|composed| composed.publication)
    }

    /// Services the source until `done` holds, at most [`WAIT`].
    pub(super) fn until(
        source: &SharedSource,
        what: &str,
        mut done: impl FnMut(&mut SourceCore) -> bool,
    ) {
        let deadline = Instant::now() + WAIT;
        loop {
            {
                let mut core = source.lock();
                core.service(Instant::now(), None, 0).expect("service");
                if done(&mut core) {
                    return;
                }
            }
            assert!(Instant::now() < deadline, "{what} within {WAIT:?}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

/// Three outputs of one Web source share one browser: outputs of one
/// viewport compose one view, another viewport paints its own, an output
/// joining an open view's viewport moves there, a scale change of a
/// shared view moves make-before-break, and the views nobody composes
/// close as the outputs leave. CPU frame path.
#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires WLR_CEF_HELPER/WLR_CEF_RUNTIME and a Vulkan adapter"]
fn web_views_follow_output_viewports_in_one_browser() {
    use views::*;
    let stop = StopToken::default();
    let audio = crate::audio::AudioOptions {
        volume: 0,
        ..Default::default()
    };
    let project = readiness_project();
    let (wide, square, dense) = (
        surface([256, 144], 120),
        surface([128, 128], 120),
        surface([128, 72], 240),
    );
    assert_eq!(dense.physical, wide.physical, "a scale change alone");
    let gpu = Arc::new(Gpu::new(Gpu::instance(), None).expect("Vulkan adapter"));
    let source = web_source(
        &gpu,
        web_start(&project, &audio, &stop),
        &[wide, wide, square],
    );
    let mut outputs = [wide, wide, square].map(|size| output(&gpu, size));
    let mut shown = [None; 3];
    until(&source, "every output shows its view", |core| {
        for (slot, shown) in shown.iter_mut().enumerate() {
            *shown = compose(core, &gpu, slot, &outputs[slot]).or(*shown);
        }
        shown.iter().all(Option::is_some)
    });
    let [a, b, c] = shown.map(|shown| view(shown.expect("shown")));
    assert_eq!(a, b, "outputs of one viewport compose one view");
    assert_ne!(a, c, "another viewport has its own view");
    {
        // One pass, without a service between: A and B show one publication.
        let mut core = source.lock();
        assert_eq!(pages(&core), 2);
        let [pa, pb, pc] = [0, 1, 2]
            .map(|slot| compose(&mut core, &gpu, slot, &outputs[slot]).expect("still shown"));
        assert_eq!(pa, pb, "outputs of one viewport show one publication");
        assert_ne!(pa, pc, "another viewport shows its own");
    }
    for (slot, output) in outputs.iter().enumerate() {
        let colour = centre(&gpu, output);
        assert!(near(colour, BACKGROUND), "output {slot}: {colour:?}");
    }

    outputs[2] = output(&gpu, wide);
    source
        .lock()
        .surface_size(2, wide)
        .expect("C takes the viewport of A");
    until(&source, "C composes the view of A alone", |core| {
        let shown = compose(core, &gpu, 2, &outputs[2]);
        pages(core) == 1 && shown.map(view) == Some(a)
    });

    source
        .lock()
        .surface_size(0, dense)
        .expect("A doubles its scale");
    {
        let mut core = source.lock();
        let shown = compose(&mut core, &gpu, 0, &outputs[0]).expect("A keeps composing");
        assert_eq!(
            view(shown),
            a,
            "A composes the old view until its own shows"
        );
        assert_eq!(pages(&core), 2, "the new view is open");
    }
    let mut moved = None;
    until(&source, "A composes its own view", |core| {
        moved = compose(core, &gpu, 0, &outputs[0]).map(view);
        moved.is_some_and(|moved| moved != a)
    });
    assert_eq!(pages(&source.lock()), 2);
    let colour = centre(&gpu, &outputs[0]);
    assert!(near(colour, BACKGROUND), "A at scale 240: {colour:?}");

    source.leave(1).expect("B leaves");
    source.leave(2).expect("C leaves");
    {
        let mut core = source.lock();
        assert_eq!(pages(&core), 1, "the old view closed with its last output");
        let shown = compose(&mut core, &gpu, 0, &outputs[0]).expect("A goes on");
        assert_eq!(Some(view(shown)), moved);
    }
    source.leave(0).expect("the source retires");
    let completion = source.take_completion().expect("completion");
    assert!(completion.result.is_ok(), "{:?}", completion.result.err());
    assert!(completion.cleanup_clean);
}

/// A page that paints all the time stays ready from its first paint on: a newer paint does
/// not take the only one away before an output has drawn it. The frame spans several copy
/// passes, so a replacement is never there at once. CPU frame path.
#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires WLR_CEF_HELPER/WLR_CEF_RUNTIME and a Vulkan adapter"]
fn an_animated_page_keeps_its_first_paint_until_it_is_drawn() {
    use views::*;
    let project = animated_project();
    let stop = StopToken::default();
    let audio = crate::audio::AudioOptions {
        volume: 0,
        ..Default::default()
    };
    let size = surface([1920, 1080], 120);
    let gpu = Arc::new(Gpu::new(Gpu::instance(), None).expect("Vulkan adapter"));
    let source = web_source(&gpu, web_start(project.path(), &audio, &stop), &[size]);
    until(&source, "the first paint", |core| core.ready(0));
    let mut away = 0;
    for _ in 0..400 {
        let mut core = source.lock();
        core.service(Instant::now(), None, 0).expect("service");
        away += u32::from(!core.ready(0));
        drop(core);
        std::thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(away, 0, "services without a paint to show, of 400");
    let shown = output(&gpu, size);
    assert!(compose(&mut source.lock(), &gpu, 0, &shown).is_some());
    let [_, green, blue] = centre(&gpu, &shown);
    assert!(near([0, green, blue], [0, 79, 157]));
    source.leave(0).expect("the source retires");
}

/// A group whose outputs are ready waits for the manager with its source paused. The page
/// rests meanwhile and is not started again, and every output shows the picture it was
/// ready with as soon as it may, before the page has woken up.
#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires WLR_CEF_HELPER/WLR_CEF_RUNTIME and a Vulkan adapter"]
fn outputs_ready_to_show_keep_their_picture_while_they_wait() {
    use views::*;
    let project = animated_project();
    let stop = StopToken::default();
    let audio = crate::audio::AudioOptions {
        volume: 0,
        ..Default::default()
    };
    let sizes = [surface([1920, 1080], 120), surface([1280, 720], 180)];
    let gpu = Arc::new(Gpu::new(Gpu::instance(), None).expect("Vulkan adapter"));
    let source = web_source(&gpu, web_start(project.path(), &audio, &stop), &sizes);
    let mut core = source.lock();
    let show = |core: &mut SourceCore, shown: bool| {
        for slot in 0..sizes.len() {
            let member = core.slot(slot);
            member.attached = shown;
            member.active = shown;
            member.bootstrap_candidate = true;
        }
    };
    // Nobody shows the source yet, both outputs are about to.
    show(&mut core, false);
    let turn = |core: &mut SourceCore| {
        let now = Instant::now();
        core.service(now, None, 0).expect("service");
        core.sync_pause(now).expect("pause");
        std::thread::sleep(Duration::from_millis(2));
    };
    let deadline = Instant::now() + WAIT;
    while !core.paused() {
        assert!(Instant::now() < deadline, "both pictures end the wait");
        turn(&mut core);
    }
    let mut lost = 0;
    for _ in 0..500 {
        turn(&mut core);
        lost += u32::from(!(core.paused() && core.ready(0) && core.ready(1)));
    }
    assert_eq!(lost, 0, "turns without the pictures or the rest, of 500");
    show(&mut core, true);
    core.sync_pause(Instant::now()).expect("resume");
    for (slot, size) in sizes.into_iter().enumerate() {
        let shown = output(&gpu, size);
        assert!(
            compose(&mut core, &gpu, slot, &shown).is_some(),
            "output {slot} shows at once"
        );
        let [_, green, blue] = centre(&gpu, &shown);
        assert!(near([0, green, blue], [0, 79, 157]));
    }
    drop(core);
    for slot in 0..sizes.len() {
        source.leave(slot).expect("an output leaves");
    }
}

/// A surface that goes and comes back shows the page's last paint, also when
/// the page never paints again: at once if the browser did not see the pause,
/// and after a pause it did see.
#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires WLR_CEF_HELPER/WLR_CEF_RUNTIME and a Vulkan adapter"]
fn a_static_page_is_shown_on_a_returning_surface() {
    use views::*;
    let stop = StopToken::default();
    let audio = crate::audio::AudioOptions {
        volume: 0,
        ..Default::default()
    };
    let project = readiness_project();
    let size = surface([256, 144], 120);
    let gpu = Arc::new(Gpu::new(Gpu::instance(), None).expect("Vulkan adapter"));
    let source = web_source(&gpu, web_start(&project, &audio, &stop), &[size]);
    let shown = output(&gpu, size);
    until(&source, "the page shows", |core| {
        compose(core, &gpu, 0, &shown).is_some()
    });
    let surface_leaves = |core: &mut SourceCore, leaves: bool| {
        let member = core.slot(0);
        member.attached = !leaves;
        member.active = !leaves;
        core.sync_pause(Instant::now()).expect("pause");
    };

    // Let the page's startup paints pass: only a page at rest tells.
    for _ in 0..200 {
        source
            .lock()
            .service(Instant::now(), None, 0)
            .expect("service");
        std::thread::sleep(Duration::from_millis(5));
    }
    let returned = output(&gpu, size);
    {
        let mut core = source.lock();
        surface_leaves(&mut core, true);
        surface_leaves(&mut core, false);
        // Nothing to wait for: the browser never paused and owes no paint.
        core.service(Instant::now(), None, 0).expect("service");
        assert!(
            compose(&mut core, &gpu, 0, &returned).is_some(),
            "the returned surface shows the last paint at once"
        );
    }
    let colour = centre(&gpu, &returned);
    assert!(near(colour, BACKGROUND), "back at once: {colour:?}");

    surface_leaves(&mut source.lock(), true);
    for _ in 0..400 {
        source
            .lock()
            .service(Instant::now(), None, 0)
            .expect("service");
        std::thread::sleep(Duration::from_millis(5));
    }
    surface_leaves(&mut source.lock(), false);
    let returned = output(&gpu, size);
    until(&source, "the surface is back after a pause", |core| {
        compose(core, &gpu, 0, &returned).is_some()
    });
    let colour = centre(&gpu, &returned);
    assert!(near(colour, BACKGROUND), "back after a pause: {colour:?}");
    source.leave(0).expect("the source retires");
    let completion = source.take_completion().expect("completion");
    assert!(completion.result.is_ok(), "{:?}", completion.result.err());
}

#[cfg(all(feature = "bench", target_os = "linux"))]
mod single_host {
    use crate::manager::{Ticket, WorkerControl};
    use crate::output_sink::Backend;
    use crate::shared_host::{GroupStart, WebStart, output::LastPresented, single};
    use serde_json::{Value, json};
    use std::{
        sync::Arc,
        time::{Duration, Instant},
    };
    use wlr_platform::sim::{SimConfig, SimDisplay};
    use wlr_platform::{FpsMode, OutputMode, PhysicalSize, PointerPolicy, StopReason};
    use wlr_render::Gpu;

    const SIZE: [u32; 2] = [320, 180];

    /// RGBA rows of the presented image.
    fn readback(gpu: &Gpu, texture: &wgpu::Texture) -> Vec<u8> {
        let [width, height] = [texture.width(), texture.height()];
        let stride = (width * 4).div_ceil(256) * 256;
        let buffer = gpu.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("web-single-host-readback"),
            size: u64::from(stride) * u64::from(height),
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        let mut encoder = gpu.device.create_command_encoder(&Default::default());
        encoder.copy_texture_to_buffer(
            texture.as_image_copy(),
            wgpu::TexelCopyBufferInfo {
                buffer: &buffer,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(stride),
                    rows_per_image: Some(height),
                },
            },
            wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
        );
        gpu.queue.submit([encoder.finish()]);
        let (sender, mapped) = std::sync::mpsc::sync_channel(1);
        buffer
            .slice(..)
            .map_async(wgpu::MapMode::Read, move |result| {
                let _ = sender.send(result);
            });
        gpu.device
            .poll(wgpu::PollType::Wait {
                submission_index: None,
                timeout: Some(Duration::from_secs(20)),
            })
            .expect("GPU idle");
        mapped
            .recv_timeout(Duration::from_secs(1))
            .expect("mapped")
            .expect("map");
        let bgra = matches!(
            texture.format(),
            wgpu::TextureFormat::Bgra8Unorm | wgpu::TextureFormat::Bgra8UnormSrgb
        );
        let bytes = buffer.slice(..).get_mapped_range().expect("range");
        bytes
            .chunks(stride as usize)
            .flat_map(|row| row[..width as usize * 4].chunks(4))
            .flat_map(|pixel| {
                if bgra {
                    [pixel[2], pixel[1], pixel[0], pixel[3]]
                } else {
                    [pixel[0], pixel[1], pixel[2], pixel[3]]
                }
            })
            .collect()
    }

    fn pixel(rgba: &[u8], x: u32, y: u32) -> [u8; 3] {
        let at = ((y * SIZE[0] + x) * 4) as usize;
        [rgba[at], rgba[at + 1], rgba[at + 2]]
    }

    fn near(actual: [u8; 3], expected: [u8; 3]) -> bool {
        actual
            .iter()
            .zip(expected)
            .all(|(actual, expected)| actual.abs_diff(expected) <= 2)
    }

    /// A managed Web page goes through the single-output Shared host:
    /// prepared at the surface size, activated, first present submitted at
    /// the prepared sequence, and the authored pixels reach the output.
    #[test]
    #[ignore = "requires WLR_CEF_HELPER/WLR_CEF_RUNTIME and a Vulkan adapter"]
    fn managed_web_presents_authored_pixels_through_the_single_host() {
        let helper = std::env::var_os("WLR_CEF_HELPER").expect("WLR_CEF_HELPER required");
        let runtime = std::env::var_os("WLR_CEF_RUNTIME").expect("WLR_CEF_RUNTIME required");
        let project =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/web/readiness");
        let audio = crate::audio::AudioOptions {
            volume: 0,
            ..Default::default()
        };
        let policy = crate::web::WebAudioPolicy::new(&audio, "background", 0);
        let config = policy.configure(
            crate::web::CefConfig::new(
                std::path::Path::new(&helper),
                std::path::Path::new(&runtime),
            )
            .expect("CEF configuration")
            .with_timeout(Duration::from_secs(15))
            .expect("CEF timeout"),
        );
        let (control, events) = WorkerControl::for_test(Ticket {
            request: 7,
            connection: 3,
        });
        let stop = control.stop_token();
        let start = GroupStart::Web(Box::new(WebStart {
            config,
            frame_path: crate::web::WebFramePath::default(),
            project: &project,
            entry: "static.html",
            group: None,
            policy,
            completion: None,
            management: Some(&control),
            stop: &stop,
        }));
        let [width, height] = SIZE;
        let display = SimDisplay::new(SimConfig {
            refresh_hz: 60.0,
            jitter: Duration::ZERO,
            acquire_delay: Duration::ZERO,
            idle_callback: None,
            callback_jitter: Duration::ZERO,
            size: PhysicalSize { width, height },
        });
        let timeout = Duration::from_secs(30);
        let (output, mut setup) = single::setup(
            &start,
            OutputMode::Background {
                output: "sim-web".into(),
            },
            single::Options {
                duration: Some(timeout),
                member: single::MemberOptions {
                    pointer_policy: PointerPolicy::Passthrough,
                    fps_mode: FpsMode::Cap,
                    max_fps: 60,
                },
                mode: crate::presentation::Mode::Source,
                properties: None,
                rate: wlr_control::protocol::PlaybackRate::NORMAL,
            },
            single::Adapter::process(|| None).expect("process GPU"),
            Backend::Sim(Arc::clone(&display)),
        );
        let last = LastPresented::default();
        setup.last_presented = Some(Arc::clone(&last));
        let test_manager = control.clone();
        let manager = std::thread::spawn(move || {
            let deadline = Instant::now() + timeout;
            let mut seen: Vec<Value> = Vec::new();
            let mut prepared = None;
            while let Ok(event) =
                events.recv_timeout(deadline.saturating_duration_since(Instant::now()))
            {
                match event["event"].as_str() {
                    Some("prepared") => {
                        assert!(
                            seen.iter().any(|seen| seen["event"] == "preparing-source"),
                            "factory entry must precede preparation"
                        );
                        test_manager
                            .command_for_test(
                                &json!({"command":"activate", "sequence":event["sequence"]}),
                            )
                            .expect("activate this prepared surface");
                        prepared = Some(event.clone());
                    }
                    Some("first-present-submitted") => {
                        test_manager
                            .command_for_test(&json!({"command":"stop"}))
                            .expect("stop after the first native submission");
                        seen.push(event.clone());
                        return (prepared, Some(event), seen, events);
                    }
                    _ => {}
                }
                seen.push(event);
            }
            test_manager.stop_token().stop();
            (prepared, None, seen, events)
        });
        let report = single::run_on(start, output, setup, None);
        let (prepared, presented, mut seen, events) = manager.join().expect("test manager");
        seen.extend(events.try_iter());
        let report = report.expect("independent Web run");
        let prepared = prepared.expect("single worker prepared receipt");
        assert_eq!(prepared["width"], width);
        assert_eq!(prepared["height"], height);
        assert_eq!(prepared["rgba_bytes"], width * height * 4);
        assert_eq!(
            presented.expect("first-present-submitted")["sequence"],
            prepared["sequence"]
        );
        assert!(
            seen.iter().all(|event| event["event"] != "playback-rate"),
            "a Web source has no media clock to report"
        );
        assert_eq!(report.reason, StopReason::Requested);
        assert!(report.frames_presented > 0);
        let (gpu, texture) = last
            .lock()
            .expect("last frame")
            .take()
            .expect("presented image");
        let rgba = readback(&gpu, &texture);
        if let Some(path) = std::env::var_os("WLR_WEB_PRODUCER_FRAME") {
            crate::save_png(std::path::Path::new(&path), &rgba, SIZE).expect("frame PNG");
        }
        let center = pixel(&rgba, width / 2, height / 2);
        assert!(near(center, [19, 79, 157]), "background {center:?}");
        for (x, y, expected) in [
            (2, 2, [255, 0, 0]),
            (width - 3, 2, [0, 255, 0]),
            (2, height - 3, [0, 0, 255]),
            (width - 3, height - 3, [255, 255, 0]),
        ] {
            let actual = pixel(&rgba, x, y);
            assert!(near(actual, expected), "corner ({x}, {y}) {actual:?}");
        }
    }
}
