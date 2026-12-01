use std::time::Instant;

use wlr_script::{MediaEvent, SceneTick, SceneWorkerError};

use crate::media::{Delivery, Event};

/// Submit the prepared batch without acknowledging it on a queue error.
pub(super) fn queue_tick(
    mut tick: SceneTick,
    delivery: Option<&mut Delivery>,
    now: Instant,
    queue: impl FnOnce(&SceneTick) -> Result<(), SceneWorkerError>,
) -> Result<(), SceneWorkerError> {
    let pending = delivery.map(|delivery| delivery.pending(now));
    if let Some(pending) = &pending {
        tick.media_events = pending.events().iter().map(script_event).collect();
    }
    queue(&tick)?;
    if let Some(pending) = pending {
        pending.commit();
    }
    Ok(())
}

fn script_event(event: &Event) -> MediaEvent {
    match event {
        Event::Status { enabled } => MediaEvent::Status { enabled: *enabled },
        Event::Properties(properties) => MediaEvent::Properties {
            title: properties.title.clone(),
            artist: properties.artist.clone(),
            sub_title: properties.sub_title.clone(),
            album_title: properties.album_title.clone(),
            album_artist: properties.album_artist.clone(),
            genres: properties.genres.clone(),
            content_type: properties.content_type.clone(),
        },
        Event::Thumbnail { has, colors } => {
            let [primary, secondary, tertiary, text, high_contrast] =
                colors.map(|color| color.map(f64::from));
            MediaEvent::Thumbnail {
                has_thumbnail: *has,
                primary,
                secondary,
                tertiary,
                text,
                high_contrast,
            }
        }
        Event::Playback(state) => MediaEvent::Playback {
            state: *state as u8,
        },
        Event::Timeline { position, duration } => MediaEvent::Timeline {
            position: *position,
            duration: *duration,
        },
    }
}
