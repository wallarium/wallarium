//! Output-local acknowledgements; dropping a ticket leaves demand pending.

use super::Publication;

/// Tracks only this output's last successful present, independent of sibling outputs.
///
/// One instance follows one logical producer stream through generation changes.
/// Rebinding to a different existing producer creates a fresh instance; surface
/// repaint alone uses [`Self::invalidate`] and preserves the freshness watermark.
#[derive(Debug, Default)]
pub struct OutputDemand {
    latest: Option<Publication>,
    submitted: Option<Publication>,
}

impl OutputDemand {
    /// Creates an output with no acknowledged publication, including after reattachment.
    pub fn new() -> Self {
        Self::default()
    }

    /// Requires repaint of retained content after a surface or geometry invalidation.
    ///
    /// A geometry incompatible with the shared target requires a separate render.
    pub fn invalidate(&mut self) {
        self.submitted = None;
    }

    /// Reserves an output-local acknowledgement when its image needs presentation.
    ///
    /// Hidden, paused or callback-blocked outputs need not request a ticket. A timeout
    /// drops its ticket without consuming demand; a fast output may still progress.
    /// The borrow prevents invalidation, detach or a second acknowledgement racing
    /// an in-flight ticket, and prevents acknowledging a ticket on another output.
    /// Older revisions or retired producer generations are ignored, including after
    /// an invalidation or a dropped acknowledgement of the latest publication.
    pub fn request(&mut self, publication: Publication) -> Option<Presentation<'_>> {
        if self.latest.is_some_and(|latest| publication < latest) {
            return None;
        }
        self.latest = Some(publication);
        (self.submitted != Some(publication)).then_some(Presentation {
            output: self,
            publication,
        })
    }
}

/// An output-local ticket; acknowledge only after successful queue.present.
#[derive(Debug)]
#[must_use = "dropping a presentation leaves this output pending"]
pub struct Presentation<'output> {
    output: &'output mut OutputDemand,
    publication: Publication,
}

impl Presentation<'_> {
    /// Records this output's successful presentation, without acknowledging siblings.
    pub fn submitted(self) {
        self.output.submitted = Some(self.publication);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn publication(producer: u64, revision: u64) -> Publication {
        Publication { producer, revision }
    }

    #[test]
    fn blocked_output_neither_consumes_nor_blocks_sibling_publications() {
        let mut fast = OutputDemand::new();
        let mut blocked = OutputDemand::new();
        let one = publication(1, 1);
        fast.request(one).expect("first fast present").submitted();
        assert!(
            fast.request(one).is_none(),
            "same frame needs no repeated present"
        );
        drop(
            blocked
                .request(one)
                .expect("timeout keeps this output pending"),
        );
        let two = publication(1, 2);
        fast.request(two)
            .expect("fast output advances independently")
            .submitted();
        blocked
            .request(two)
            .expect("blocked output skips stale frame")
            .submitted();
        assert!(
            blocked.request(two).is_none(),
            "ack belongs to blocked output"
        );
        assert!(
            fast.request(two).is_none(),
            "sibling ack did not invalidate fast output"
        );
    }

    #[test]
    fn invalidation_and_reattachment_repaint_only_the_affected_output() {
        let mut left = OutputDemand::new();
        let mut right = OutputDemand::new();
        let frame = publication(1, 1);
        left.request(frame).expect("left initial").submitted();
        right.request(frame).expect("right initial").submitted();
        left.invalidate();
        left.request(frame)
            .expect("surface recovery reuses retained image")
            .submitted();
        assert!(right.request(frame).is_none(), "right remains acknowledged");
        left = OutputDemand::new();
        assert!(
            left.request(frame).is_some(),
            "reattached surface must present"
        );
    }

    #[test]
    fn producer_recreation_cannot_alias_an_acknowledged_revision() {
        let mut output = OutputDemand::new();
        output
            .request(publication(7, 1))
            .expect("old producer")
            .submitted();
        output
            .request(publication(8, 1))
            .expect("new producer revision one")
            .submitted();
        assert!(output.request(publication(8, 1)).is_none());
        output.invalidate();
        assert!(
            output.request(publication(7, 99)).is_none(),
            "retired producer stays retired after invalidation"
        );
        output
            .request(publication(8, 1))
            .expect("repaint current generation")
            .submitted();
    }

    #[test]
    fn dropped_newer_ticket_still_rejects_stale_publications() {
        let mut output = OutputDemand::new();
        output
            .request(publication(1, 1))
            .expect("initial frame")
            .submitted();
        drop(
            output
                .request(publication(1, 3))
                .expect("latest frame times out"),
        );
        assert!(
            output.request(publication(1, 2)).is_none(),
            "never regress even without new ACK"
        );
        output
            .request(publication(1, 3))
            .expect("retry latest")
            .submitted();
    }

    #[test]
    fn late_ack_of_previous_frame_does_not_consume_next_publication() {
        let mut output = OutputDemand::new();
        let pending = output
            .request(publication(1, 1))
            .expect("in-flight old frame");
        let next = publication(1, 2);
        pending.submitted();
        output
            .request(next)
            .expect("next frame still needs present")
            .submitted();
        assert!(
            output.request(publication(1, 1)).is_none(),
            "old ACK cannot move output backwards"
        );
    }
}
