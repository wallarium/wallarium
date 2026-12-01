//! Source-level regression coverage for wallpaper selection in the details preview.

const DETAILS: &str = include_str!("../ui/details.slint");

fn preview_component() -> &'static str {
    let (_, preview) = DETAILS
        .split_once("\ncomponent DetailsPreview inherits Rectangle {")
        .expect("details preview component");
    let (preview, _) = preview
        .split_once("\n}")
        .expect("end of details preview component");
    preview
}

#[test]
fn details_preview_fades_in_front_of_the_previous_image() {
    let preview = preview_component();
    for (slot, image, z, opacity, visible) in [
        (
            "slot-a",
            "image-a",
            "1 : 0",
            "root.progress : 1",
            "root.front-is-a",
        ),
        (
            "slot-b",
            "image-b",
            "0 : 1",
            "1 : root.progress",
            "!root.front-is-a",
        ),
    ] {
        let (_, layer) = preview
            .split_once(&format!("\n    {slot} := Rectangle {{"))
            .unwrap_or_else(|| panic!("permanent preview slot {slot}"));
        let (layer, _) = layer.split_once("\n    }").expect("end of preview slot");
        assert!(
            layer.contains("Image {") && layer.contains(&format!("source: root.{image};")),
            "{slot} retains its own image"
        );
        assert!(
            layer.contains(&format!("z: root.front-is-a ? {z};"))
                && layer.contains(&format!("opacity: root.front-is-a ? {opacity};")),
            "{slot} fades in above the previous image when it becomes the front layer"
        );
        assert!(
            layer.contains(&format!("visible: {visible} || root.progress < 1;")),
            "{slot} is hidden when it is dormant and the fade has finished"
        );
    }
    assert_eq!(preview.matches("Image {").count(), 2);
    assert!(
        preview.contains("animate progress { duration: root.fade-in ? Theme.normal : 0ms;"),
        "selection uses the standard fade duration and resets immediately"
    );
}

#[test]
fn details_preview_defers_selection_and_updates_frames_in_place() {
    let preview = preview_component();
    let (_, image_change) = preview
        .split_once("changed selected-image => {")
        .expect("frame and still update handler");
    let (image_change, _) = image_change
        .split_once("\n    }")
        .expect("end of frame and still update handler");
    assert!(
        image_change.contains("if root.selected-dir == root.shown-dir")
            && image_change.contains("root.update-front-image();")
            && !image_change.contains("fade-in"),
        "a source update only changes the front slot of the already displayed wallpaper"
    );

    assert!(
        preview.contains("changed selected-dir => {")
            && preview.contains("selection-delay.restart();"),
        "each new selection restarts the deferral"
    );
    let (_, timer) = preview
        .split_once("\n    selection-delay := Timer {")
        .expect("selection timer");
    let (timer, _) = timer.split_once("\n    }").expect("end of selection timer");
    assert!(
        timer.contains("interval: 16ms;")
            && timer.contains("running: root.pending-dir != root.shown-dir;")
            && timer.contains("root.pending-dir == root.selected-dir")
            && timer.contains("root.shown-dir = root.pending-dir;")
            && timer.contains("root.front-is-a = !root.front-is-a;")
            && timer.contains("root.fade-in = true;"),
        "the timer consumes the latest selection, starts its fade and stops itself"
    );
    assert!(
        DETAILS.contains("selected-dir: Backend.details.dir;")
            && DETAILS.contains(
                "selected-image: root.playing ? Backend.selected-frame : Backend.details.still;"
            ),
        "the preview uses wallpaper identity and its effective still or GIF frame"
    );
}
