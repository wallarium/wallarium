use std::{
    path::Path,
    time::{Duration, Instant},
};

use crate::{
    CefConfig, CefInstance, CefMediaPlayback, CefMediaProperties, CefMediaSnapshot,
    CefMediaThumbnail, CefPoll, Viewport, WebAssets, cef_preset_fixture::Fixture,
};

#[test]
#[ignore = "requires explicit WLR_CEF_HELPER/WLR_CEF_RUNTIME and Linux CEF sandbox"]
fn renderer_registers_all_media_listeners_and_decodes_the_cover() {
    let helper =
        std::env::var_os("WLR_CEF_HELPER").expect("set WLR_CEF_HELPER to built dedicated binary");
    let runtime =
        std::env::var_os("WLR_CEF_RUNTIME").expect("set WLR_CEF_RUNTIME to exact CEF158 directory");
    let config = CefConfig::new(Path::new(&helper), Path::new(&runtime)).unwrap();
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/fixtures/media-listeners");
    let assets = WebAssets::open(&root, "index.html").unwrap();
    let mut session =
        CefInstance::launch_project(&config, assets, Viewport::new(32, 32).unwrap()).unwrap();
    let png = Fixture::png([11, 29, 47, 255]);
    session
        .update_media_snapshot(CefMediaSnapshot {
            enabled: true,
            playback: CefMediaPlayback::Playing,
            properties: CefMediaProperties {
                title: "Track".into(),
                ..Default::default()
            },
            thumbnail: CefMediaThumbnail::from_png(&png, [[11, 29, 47]; 5]),
            position: 7.0,
            duration: 42.0,
        })
        .unwrap();

    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        assert!(
            Instant::now() < deadline,
            "media listener fixture: {}",
            session.diagnostics()
        );
        match session
            .view_mut(crate::CefViewId::FIRST)
            .unwrap()
            .poll_frame()
            .unwrap()
        {
            CefPoll::Frame(frame) => {
                let passed = frame
                    .pixels
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .all(|pixel| *pixel == [0, 255, 0, 255]);
                session
                    .view_mut(crate::CefViewId::FIRST)
                    .unwrap()
                    .recycle_paint(frame)
                    .unwrap();
                if passed {
                    break;
                }
            }
            CefPoll::Pending => std::thread::sleep(Duration::from_millis(3)),
            CefPoll::Stopped => panic!("CEF stopped before the media fixture passed"),
        }
    }
    session.stop().unwrap();
}
