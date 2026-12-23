use super::invalid;
use wlr_render::{
    GPU_BUDGET_REPORT_ENV, RenderError, SCENE_GPU_PROFILE_BYTES, SCENE_GPU_PROFILE_MIB,
    shared_scene::Publication,
};

const MAX_OUTPUT_TEXELS: u64 = 32_000_000;

/// Admission estimate; safe wgpu does not expose the driver's WSI allocation count.
#[derive(Debug, Default)]
pub(crate) struct Budget {
    scene: u64,
    surfaces: [u64; 4],
}

impl Budget {
    /// The scene's admitted share, without surfaces: what a parked display
    /// keeps (decision `manager/output-change-parked-processes`).
    pub(crate) fn scene_bytes(&self) -> u64 {
        self.scene
    }

    /// Surface high-water reservations, admitted under the same GPU profile.
    pub(super) fn surface_bytes(&self) -> u64 {
        self.surfaces.iter().sum()
    }

    pub(super) fn scene(&mut self, bytes: u64) -> Result<(), RenderError> {
        self.total(bytes, self.surfaces)?;
        self.scene = bytes;
        Ok(())
    }

    pub(super) fn reserve(&mut self, output: usize, size: [u32; 2]) -> Result<(), RenderError> {
        validate_size(size)?;
        let bytes = u64::from(size[0])
            .checked_mul(u64::from(size[1]))
            .and_then(|pixels| pixels.checked_mul(4 * 4))
            .ok_or_else(|| invalid("surface reservation overflow"))?;
        let mut surfaces = self.surfaces;
        let reservation = surfaces
            .get_mut(output)
            .ok_or_else(|| invalid("shared output index exceeds four outputs"))?;
        // Retain the high-water reservation: a resize need not release old WSI storage.
        *reservation = (*reservation).max(bytes);
        self.total(self.scene, surfaces)?;
        self.surfaces = surfaces;
        Ok(())
    }

    /// Whether `bytes` more fit for a moment, beside everything reserved.
    pub(super) fn has_room(&self, bytes: u64) -> bool {
        self.scene
            .saturating_add(self.surface_bytes())
            .saturating_add(bytes)
            <= SCENE_GPU_PROFILE_BYTES
    }

    fn total(&self, scene: u64, surfaces: [u64; 4]) -> Result<u64, RenderError> {
        let total = surfaces.into_iter().try_fold(scene, |total, bytes| {
            total
                .checked_add(bytes)
                .ok_or_else(|| invalid("shared GPU reservation overflow"))
        });
        if gpu_budget_report_enabled() {
            let reported_total = match &total {
                Ok(total) => i128::from(*total),
                Err(_) => i128::from(scene) + surfaces.into_iter().map(i128::from).sum::<i128>(),
            };
            eprintln!(
                "{}",
                format_admission_report(scene, surfaces, reported_total, SCENE_GPU_PROFILE_BYTES)
            );
        }
        let total = total?;
        if total > SCENE_GPU_PROFILE_BYTES {
            return Err(invalid(&format!(
                "scene plus estimated surface storage exceeds {SCENE_GPU_PROFILE_MIB} MiB"
            )));
        }
        Ok(total)
    }
}

fn gpu_budget_report_enabled() -> bool {
    std::env::var_os(GPU_BUDGET_REPORT_ENV).is_some_and(|value| value == "1")
}

fn format_admission_report(scene: u64, surfaces: [u64; 4], total: i128, limit: u64) -> String {
    let total_minus_limit = total - i128::from(limit);
    format!(
        "gpu budget admission: scene={scene} surfaces={surfaces:?} total={total} limit={limit} \
         total_minus_limit={total_minus_limit:+}"
    )
}

pub(super) fn validate_size(size: [u32; 2]) -> Result<(), RenderError> {
    if size
        .into_iter()
        .any(|dimension| dimension == 0 || dimension > 8192)
    {
        return Err(invalid("shared surface extent must be within 1..=8192"));
    }
    if u64::from(size[0]) * u64::from(size[1]) > MAX_OUTPUT_TEXELS {
        return Err(invalid("shared surface area exceeds 32,000,000 texels"));
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Receipt {
    pub lifetime: u64,
    pub generation: u64,
    // A host invalidation sequence is not a source render or upload count.
    pub demand: u64,
    pub publication: Publication,
    pub measurement_source: Option<super::measurement::Source>,
}

#[derive(Debug, Default)]
pub(super) struct Progress {
    demand: u64,
    submitted: Option<Receipt>,
    composed: Option<(u64, u64, [u64; 2])>,
}

impl Progress {
    pub(super) fn invalidate(&mut self) -> Result<(), RenderError> {
        self.demand = self
            .demand
            .checked_add(1)
            .ok_or_else(|| invalid("shared source demand overflow"))?;
        Ok(())
    }
    pub(super) fn demand(&self) -> u64 {
        self.demand
    }
    pub(super) fn composition_pending(
        &self,
        lifetime: u64,
        generation: u64,
        render_sample: [u64; 2],
    ) -> bool {
        self.composed != Some((lifetime, generation, render_sample))
    }
    pub(super) fn composed(&mut self, lifetime: u64, generation: u64, render_sample: [u64; 2]) {
        // Actual composition identity only, independent of native present ACK and
        // stable source configuration. The complete producer+revision pair is used.
        self.composed = Some((lifetime, generation, render_sample));
    }
    pub(super) fn acknowledge(&mut self, receipt: Receipt, lifetime: u64, generation: u64) -> bool {
        if !current_receipt(
            lifetime,
            generation,
            self.demand,
            receipt.lifetime,
            receipt.generation,
            receipt.demand,
        ) {
            return false;
        }
        if self
            .submitted
            .is_some_and(|old| receipt.publication < old.publication)
        {
            return false;
        }
        self.submitted = Some(receipt);
        true
    }
}

fn current_receipt(
    lifetime: u64,
    generation: u64,
    demand: u64,
    received_lifetime: u64,
    received_generation: u64,
    received_demand: u64,
) -> bool {
    lifetime == received_lifetime && generation == received_generation && demand == received_demand
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scene_gpu_profile_is_1536_mib() {
        assert_eq!(SCENE_GPU_PROFILE_MIB, 1536);
    }

    #[test]
    fn admission_report_shows_positive_budget_deficit() {
        assert_eq!(
            format_admission_report(
                1_551_630_336,
                [82_944_000, 0, 0, 0],
                1_634_574_336,
                SCENE_GPU_PROFILE_BYTES,
            ),
            "gpu budget admission: scene=1551630336 surfaces=[82944000, 0, 0, 0] \
             total=1634574336 limit=1610612736 total_minus_limit=+23961600"
        );
    }

    #[test]
    fn admission_report_shows_negative_delta_for_available_budget() {
        assert_eq!(
            format_admission_report(
                1_551_630_336,
                [0, 0, 0, 33_177_600],
                1_584_807_936,
                SCENE_GPU_PROFILE_BYTES,
            ),
            "gpu budget admission: scene=1551630336 surfaces=[0, 0, 0, 33177600] \
             total=1584807936 limit=1610612736 total_minus_limit=-25804800"
        );
    }

    #[test]
    fn output_area_limit_accepts_exact_boundary_and_rejects_next_row() {
        validate_size([8000, 4000]).expect("exact 32,000,000-texel boundary");
        let error = validate_size([8000, 4001]).expect_err("next row exceeds area profile");
        assert!(error.to_string().contains("32,000,000 texels"));
        validate_size([4000, 8000]).expect("area limit is independent of orientation");
    }

    #[test]
    fn oversized_surface_reservation_preserves_old_output_and_healthy_neighbor() {
        let mut budget = Budget::default();
        budget.reserve(0, [1920, 1080]).expect("initial output");
        budget.reserve(1, [2880, 1800]).expect("healthy neighbor");
        let previous = budget.surfaces;
        let error = budget
            .reserve(0, [8000, 4001])
            .expect_err("oversized area rejected before changing reservations");
        assert!(error.to_string().contains("32,000,000 texels"));
        assert_eq!(
            budget.surfaces, previous,
            "rejected area must not replace either reservation"
        );
        budget
            .reserve(1, [2880, 1800])
            .expect("neighbor stays admitted after rejected resize");
        assert_eq!(budget.surfaces, previous);
    }

    #[test]
    fn reservations_reject_combined_cost_and_preserve_previous_admission() {
        let mut budget = Budget::default();
        let exact_fit_scene = SCENE_GPU_PROFILE_BYTES - (1920 * 1080 + 2880 * 1800) * 16;
        budget.scene(exact_fit_scene + 1).expect("scene admitted");
        budget.reserve(0, [1920, 1080]).expect("first output fits");
        let previous = budget.surfaces;
        assert!(
            budget.reserve(1, [2880, 1800]).is_err(),
            "combined estimate exceeds profile by one byte"
        );
        assert_eq!(budget.surfaces, previous);
        budget
            .reserve(1, [640, 480])
            .expect("failed admission is transactional");
        budget.scene(exact_fit_scene).expect("reduce by one byte");
        budget
            .reserve(1, [2880, 1800])
            .expect("combined estimate fits exactly");
        assert!(budget.scene(u64::MAX).is_err(), "sum overflow is rejected");
    }

    #[test]
    fn lucy_and_rebecca_fits_two_surfaces_and_oversized_scene_preserves_reservation() {
        let mut budget = Budget::default();
        budget.reserve(0, [2880, 1800]).expect("eDP surface fits");
        budget.reserve(1, [2560, 1440]).expect("HDMI surface fits");
        let scene = 1_014_759_424;
        budget
            .scene(scene)
            .expect("Lucy & Rebecca fits both surfaces");
        assert_eq!(budget.surfaces, [82_944_000, 58_982_400, 0, 0]);

        let previous = budget.surfaces;
        let error = budget
            .scene(SCENE_GPU_PROFILE_BYTES + 1)
            .expect_err("scene alone exceeds the profile");
        assert!(error.to_string().contains("exceeds 1536 MiB"));
        assert_eq!(budget.scene, scene);
        assert_eq!(budget.surfaces, previous);
    }

    #[test]
    fn resize_keeps_high_water_and_checks_profile_before_multiplication() {
        let mut budget = Budget::default();
        budget
            .reserve(0, [4096, 4096])
            .expect("256 MiB surface reservation");
        budget.reserve(0, [64, 64]).expect("resize down");
        assert_eq!(budget.surfaces[0], 256 * 1024 * 1024);
        assert!(budget.reserve(1, [u32::MAX, u32::MAX]).is_err());
        assert!(budget.reserve(4, [1, 1]).is_err());
        assert!(budget.reserve(1, [0, 10]).is_err());
    }

    #[test]
    fn early_acquisition_waits_for_new_publication_without_blocking_sibling_or_resize() {
        let mut left = Progress::default();
        let right = Progress::default();
        let publication = [7, 11];
        assert!(left.composition_pending(1, 1, publication));
        left.composed(1, 1, publication);
        assert!(!left.composition_pending(1, 1, publication));
        assert!(
            right.composition_pending(2, 1, publication),
            "sibling can consume the same preparation"
        );
        assert!(
            left.composition_pending(1, 1, [7, 12]),
            "next real preparation releases early acquisition"
        );
        assert!(
            left.composition_pending(1, 2, publication),
            "resize can repaint the same publication"
        );
        assert!(
            left.composition_pending(3, 1, publication),
            "new lifetime cannot alias old composition"
        );
        assert!(
            left.composition_pending(1, 1, [8, 11]),
            "new producer cannot alias old revision"
        );
        assert!(
            left.submitted.is_none(),
            "composition is not a native present ACK"
        );
    }

    #[test]
    fn late_ack_does_not_consume_new_source_or_surface_demand() {
        let mut progress = Progress::default();
        progress.invalidate().expect("first source change");
        let old = progress.demand();
        progress
            .invalidate()
            .expect("second source change while ACK in flight");
        assert!(!current_receipt(7, 3, progress.demand(), 7, 3, old));
        assert!(
            !current_receipt(7, 4, progress.demand(), 7, 3, progress.demand()),
            "resize invalidates old surface ACK"
        );
        assert!(current_receipt(
            7,
            4,
            progress.demand(),
            7,
            4,
            progress.demand()
        ));
    }

    #[test]
    fn recreated_output_index_cannot_alias_retired_lane_generation_one() {
        assert!(
            !current_receipt(12, 1, 5, 11, 1, 5),
            "same slot and generation do not identify the same surface lifetime"
        );
        assert!(
            !current_receipt(12, 0, 5, 12, 1, 5),
            "retired generation rejects an in-flight receipt"
        );
    }
}
