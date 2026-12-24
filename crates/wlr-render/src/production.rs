//! Scene frame production owned by the renderer, composed into any number of outputs.
//!
//! [`SceneRenderer::produce`] runs the source-level work of one frame (clock-driven
//! image updates, effect passes, particle simulation, history) and keeps its result
//! inside the renderer. [`SceneRenderer::compose_current`] composes that result into
//! a destination view at the destination's own resolution and camera. Nothing here
//! borrows the renderer beyond a single call, so a host may hold the renderer in a
//! `Mutex` and let several output threads compose the same production.
//!
//! # Queue ordering
//!
//! Outputs share the renderer's uniform buffers (layer composite params, bloom,
//! particle poses). `Queue::write_buffer` is applied at the next `Queue::submit`,
//! so every call here writes its uniforms and submits its own command buffer
//! before returning: production effect stores are submitted before any output
//! uniform write, and each output's writes are submitted before the next output
//! overwrites the same buffers. `&mut self` serializes calls on one renderer; a
//! multi-threaded host must therefore call `produce` and `compose_current` under
//! one outer lock around the renderer and must not split a call's writes from
//! its submit. Surface acquisition and `present` stay outside that lock.
use std::time::Duration;

use wlr_content::SceneDraw;

use crate::{
    CameraOffset, Gpu, RenderError, SceneRenderer, VisibleCrop, begin_timed_pass, bloom,
    camera_origin, gpu_timing, particles::PreparedParticles, placement::Transform,
    shared_scene::Publication, visible_crop,
};

#[cfg(test)]
#[path = "production/shake_tests.rs"]
mod shake_tests;
#[cfg(test)]
mod tests;

/// Actual source-level work of one production across every output composed from it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct ProductionStatistics {
    /// Successful source production submissions, always one per production.
    pub productions: u64,
    /// Encoded Base/native/authored layer passes, independent of output count.
    pub effect_passes: u64,
    /// Previous-frame copies (decision `shared/history-localcopy-allowed`)
    /// and layer blend prefix copies, counted once per production.
    pub history_copies: u64,
    /// Identity image composites skipped during snapshot and output composition.
    /// Saturates at `u64::MAX` across output compositions.
    pub skipped_composites: u64,
    /// Simulation snapshots, including empty particle systems, sampled once each.
    pub particle_snapshots: u64,
    /// Clears and ordered full-scene layer/particle compositions.
    pub compositions: u64,
    /// Render passes for batches of image layers during output composition.
    /// Saturates at `u64::MAX` across output compositions.
    pub composite_passes: u64,
    /// Render passes that drew particle systems; neighbours without refraction
    /// share one. Saturates at `u64::MAX` across output compositions.
    pub particle_passes: u64,
    /// Runs of the four existing authored-size bloom processing passes.
    pub bloom_processings: u64,
    /// Output queue submissions; this is neither present nor scanout count.
    pub outputs: u64,
    /// Native passes redrawn by compositions for an output outside the
    /// production's visible crop (decision `render/visible-crop-native-chains`); not in `effect_passes`.
    pub redrawn_passes: u64,
}

/// The renderer-owned result of the latest successful [`SceneRenderer::produce`].
///
/// Effect outputs live in the renderer's targets; this holds only what the
/// composition needs besides them. It owns no image target of its own.
#[derive(Debug)]
pub(crate) struct Production {
    publication: Publication,
    particles: PreparedParticles,
    pub(super) shake_delta: [f64; 2],
    /// Camera of the scene-sized bloom composition already made from this production.
    bloom_camera: Option<CameraOffset>,
    statistics: ProductionStatistics,
    /// Source time, to redraw cropped chains for an output outside the crop.
    time: Duration,
    /// What the cropped chains of this production cover; `None` when every
    /// chain is whole.
    crop: Option<Crop>,
}

/// The visible region a production's native chains were cropped to (decision `render/visible-crop-native-chains`).
#[derive(Clone, Copy, Debug)]
struct Crop {
    /// Union of visible output rectangles, scene units with Y up.
    region: visible_crop::Rect,
    camera: CameraOffset,
    /// [`SceneRenderer::placement_revision`] the layer placements had.
    placement: u64,
}

impl SceneRenderer {
    /// Produces one scene frame and keeps it as the renderer's current production.
    ///
    /// One caller owns the common clock, properties, script/input state and audio
    /// sample. Outputs may then differ in physical resolution and camera
    /// displacement. Equal paths alone do not establish sharing eligibility; unknown
    /// per-output shader/script dependencies require separate renderers. Canonical
    /// snapshot scenes compose once into their bounded logical RGBA8 accumulator;
    /// ordinary scenes keep independent layer images for per-output composition.
    ///
    /// The previous production is retired before any work starts, so a failed
    /// attempt leaves no current production and its publication is rejected by
    /// [`compose_current`](Self::compose_current). See the module docs for the
    /// queue-ordering contract.
    ///
    /// # Errors
    /// Rejects formats outside encoded RGBA/BGRA8 UNORM, a shown video texture
    /// that has not yet received a frame through
    /// [`set_video_frame`](Self::set_video_frame) ("video texture N has no
    /// frame"), backward time for scenes with history, publication overflow and
    /// particle work-budget errors.
    pub fn produce(&mut self, gpu: &Gpu, time: Duration) -> Result<Publication, RenderError> {
        self.production = None;
        if !matches!(
            self.output_format,
            wgpu::TextureFormat::Rgba8Unorm | wgpu::TextureFormat::Bgra8Unorm
        ) {
            return Err(RenderError::Input(
                "scene production requires encoded RGBA/BGRA8 UNORM output".into(),
            ));
        }
        self.check_video_frames()?;
        self.sample_layer_animations(gpu, time);
        self.work.refresh(
            &self.images,
            &self.draw_order,
            #[cfg(test)]
            self.draw_identity_composites,
        );
        let shake_delta = self.shake.map_or([0.0; 2], |shake| shake.delta(time));
        let camera = self.camera.offset();
        let region = match self.crop_mode {
            VisibleCrop::Off => None,
            VisibleCrop::On | VisibleCrop::Poison => self.crop_outputs.region(
                self.scene_size,
                self.output_placement,
                self.camera_zoom,
                self.layer_revision,
            ),
        };
        let crop = (self.plan_crop(region, camera, shake_delta))
            .then(|| {
                region.map(|region| Crop {
                    region,
                    camera,
                    placement: self.placement_revision,
                })
            })
            .flatten();
        let mut timing = self.timing.take();
        // Specialize the encoder loops so the regular path has no per-pass timing checks.
        let produced = match timing.as_deref_mut() {
            Some(timing) => self.produce_layers::<true>(gpu, time, Some(timing)),
            None => self.produce_layers::<false>(gpu, time, None),
        };
        self.timing = timing;
        let (
            particles,
            [
                effect_passes,
                history_copies,
                skipped_composites,
                particle_passes,
            ],
            revision,
        ) = produced?;
        let publication = Publication::frame(self.layer_producer, revision);
        let particle_snapshots = particles.system_count() as u64;
        self.production = Some(Production {
            publication,
            particles,
            shake_delta,
            bloom_camera: None,
            time,
            crop,
            statistics: ProductionStatistics {
                productions: 1,
                effect_passes,
                history_copies,
                skipped_composites,
                particle_passes,
                particle_snapshots,
                compositions: u64::from(self.snapshot.is_some()),
                ..ProductionStatistics::default()
            },
        });
        Ok(publication)
    }

    /// Whether the current production drew any native chain cropped to the
    /// visible outputs (decision `render/visible-crop-native-chains`); diagnostics and identity tests.
    pub fn visible_crop_engaged(&self) -> bool {
        self.production
            .as_ref()
            .is_some_and(|production| production.crop.is_some())
    }

    /// Returns the publication that [`compose_current`](Self::compose_current) accepts, if any.
    pub fn current_publication(&self) -> Option<Publication> {
        self.production
            .as_ref()
            .map(|production| production.publication)
    }

    /// Returns the work counts of the current production and its output compositions.
    pub fn production_statistics(&self) -> Option<ProductionStatistics> {
        self.production
            .as_ref()
            .map(|production| production.statistics)
    }

    /// Returns the runtime camera displacement that [`render`](Self::render) composes with.
    pub fn camera_offset(&self) -> CameraOffset {
        self.camera.offset()
    }

    /// Composes the current production into `output` at its exact resolution and `camera`.
    ///
    /// The same production may be composed any number of times into outputs of
    /// different sizes and cameras; this never repeats particle simulation, and
    /// repeats effects only when the output shows more than the production's
    /// visible crop covers (or the camera or a live placement changed since):
    /// the cropped native chains are then redrawn for the wider region first and
    /// counted in [`ProductionStatistics::redrawn_passes`] (decision `render/visible-crop-native-chains`). Bloom reuses its scene-sized composition only for the camera it
    /// was last made with. The runtime camera is left unchanged.
    ///
    /// `output` must be a live texture of the production device with the renderer's
    /// output format. The call composes into its default view, so a view with a
    /// reinterpreted format, other mip/layer range or aspect cannot be passed in;
    /// creating that view is the same per-frame cost a caller would otherwise pay. Each call submits its own command buffer (see
    /// the module docs); the host owns acquisition, deadlines and present.
    ///
    /// # Errors
    /// [`RenderError::StalePublication`] when `publication` is not the current
    /// production (a newer or failed `produce` retired it). Incompatible output
    /// metadata, invalid layer origins and counter overflow are rejected before any
    /// uniform or image is changed, and leave the production composable.
    pub fn compose_current(
        &mut self,
        gpu: &Gpu,
        output: &wgpu::Texture,
        camera: CameraOffset,
        publication: Publication,
    ) -> Result<(), RenderError> {
        let mut timing = self.timing.take();
        let composed = match timing.as_deref_mut() {
            Some(timing) => {
                self.compose_timed::<true>(gpu, output, camera, publication, Some(timing))
            }
            None => self.compose_timed::<false>(gpu, output, camera, publication, None),
        };
        self.timing = timing;
        composed
    }

    fn compose_timed<const TIMED: bool>(
        &mut self,
        gpu: &Gpu,
        output: &wgpu::Texture,
        camera: CameraOffset,
        publication: Publication,
        timing: Option<&mut gpu_timing::Timing>,
    ) -> Result<(), RenderError> {
        let mut timing = if TIMED { timing } else { None };
        let current = self.current_publication();
        let production = match self.production.as_ref() {
            Some(production) if production.publication == publication => production,
            _ => {
                return Err(RenderError::StalePublication {
                    requested: publication,
                    current,
                });
            }
        };
        validate_output(self.output_format, output)?;
        // A prefix scene was composed once with the production camera; an
        // output-local camera would need its own composition.
        if self.snapshot.is_some() && camera != self.camera.offset() {
            return Err(RenderError::Input(
                "scene prefix composition requires the production camera on every output".into(),
            ));
        }
        // Keep output failure atomic: every potentially invalid layer origin is
        // checked before the first uniform write or image clear.
        // Stack storage for every admitted layer (4 KiB at the 512 bound): no
        // per-frame allocation. `check_scene_shape` guarantees the length.
        let mut origins = [[0.0; 2]; crate::MAX_SCENE_IMAGES];
        debug_assert!(self.images.len() <= origins.len());
        for (image, origin) in self.images.iter().zip(&mut origins) {
            *origin = camera_origin(
                camera,
                self.scene_size[0],
                image.base_origin,
                image.parallax,
            )?;
            *origin = crate::camera_shake::translated(
                *origin,
                production.shake_delta,
                image.shake_fixed,
            )?;
        }
        self.particles.validate_camera(camera)?;
        let particle_pose =
            crate::particles::RasterPose::new(camera, self.scene_size, production.shake_delta)?;
        let bloom = self.bloom.as_ref();
        let process_bloom = bloom.is_some() && production.bloom_camera != Some(camera);
        let compose = bloom.is_none_or(|bloom| process_bloom && bloom.composition_view().is_some());
        let mut statistics = production.statistics;
        statistics.outputs = increment(statistics.outputs)?;
        if compose {
            statistics.compositions = increment(statistics.compositions)?;
        }
        if process_bloom {
            statistics.bloom_processings = increment(statistics.bloom_processings)?;
        }
        let (shake_delta, time, produced_crop) =
            (production.shake_delta, production.time, production.crop);
        let view = &output.create_view(&wgpu::TextureViewDescriptor::default());
        let mut encoder = gpu
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("scene-output-composition"),
            });
        let span = timing.as_deref_mut().and_then(|timing| {
            timing.begin();
            timing.open(&mut encoder, "compose")
        });
        // Every composed size bounds later productions (decision `render/visible-crop-native-chains`). An
        // output this production's crop does not cover, or a camera or live
        // placement it was not planned for, gets the cropped chains redrawn
        // for the wider region first; native passes are pure functions of
        // their uploaded uniforms and inputs, so the redraw equals the
        // production's own draws wherever both wrote.
        let size = [output.width(), output.height()];
        let on_output = self.on_output(size);
        self.crop_outputs.touch(size, self.layer_revision);
        let shown = visible_crop::output_region(
            self.scene_size,
            size,
            self.output_placement,
            self.camera_zoom,
        );
        let mut crop = produced_crop;
        if let Some(produced) = produced_crop
            && !(produced.region.contains(shown)
                && produced.camera == camera
                && produced.placement == self.placement_revision)
        {
            let region = self
                .crop_outputs
                .region(
                    self.scene_size,
                    self.output_placement,
                    self.camera_zoom,
                    self.layer_revision,
                )
                .map_or(shown, |region| region.union(shown))
                .union(produced.region);
            crop = self
                .plan_crop(Some(region), camera, shake_delta)
                .then_some(Crop {
                    region,
                    camera,
                    placement: self.placement_revision,
                });
            // `history_copies` counts the production's own copies, once per
            // production; a redraw for one output does not add to it.
            let mut redrawn_copies = 0;
            let redraw_span = timing
                .as_deref_mut()
                .and_then(|timing| timing.open(&mut encoder, "redraw"));
            for (index, image) in self.images.iter().enumerate() {
                if self.work.needed[index] && image.crop.is_some() {
                    statistics.redrawn_passes += self.encode_image_effects::<TIMED>(
                        gpu,
                        &mut encoder,
                        index,
                        image,
                        time,
                        &mut redrawn_copies,
                        timing.as_deref_mut(),
                    );
                }
            }
            if let Some(timing) = timing.as_deref() {
                timing.close(&mut encoder, redraw_span);
            }
        }
        let production = self
            .production
            .as_mut()
            .expect("the production was found current above");
        if compose
            && let Some(composition) = self
                .bloom
                .as_ref()
                .map_or(Some(view), bloom::Bloom::composition_view)
        {
            {
                let _clear = begin_timed_pass(
                    &mut encoder,
                    composition,
                    wgpu::LoadOp::Clear(self.clear),
                    timing
                        .as_deref_mut()
                        .and_then(|timing| timing.pass("compose_clear")),
                );
            }
            // Bloom composes the whole scene at its own size and is placed and
            // zoomed by its present; otherwise the composition is the output.
            let placed = if self.bloom.is_some() {
                Transform::IDENTITY
            } else {
                on_output.transform()
            };
            if let Some(snapshot) = &self.snapshot {
                let mut params = snapshot.present.params;
                params.v[10] = placed.uniform();
                gpu.queue
                    .write_buffer(&snapshot.present.uniform, 0, bytemuck::bytes_of(&params));
                let mut draw = begin_timed_pass(
                    &mut encoder,
                    composition,
                    wgpu::LoadOp::Load,
                    timing
                        .as_deref_mut()
                        .and_then(|timing| timing.pass("snapshot_present")),
                );
                draw.set_pipeline(self.output_pipelines[0].get());
                draw.set_bind_group(0, &snapshot.present.bind, &[]);
                draw.draw(0..6, 0..1);
            } else {
                // Finish the image pass before handling a non-image command.
                for commands in self
                    .draw_order
                    .split_inclusive(|command| !matches!(command, SceneDraw::Image(_)))
                {
                    let mut images = commands
                        .iter()
                        .filter_map(|command| {
                            let SceneDraw::Image(index) = *command else {
                                return None;
                            };
                            let image = &self.images[index];
                            if !image.is_visible() {
                                return None;
                            }
                            if image.skips_composite(
                                #[cfg(test)]
                                self.draw_identity_composites,
                            ) {
                                statistics.skipped_composites =
                                    statistics.skipped_composites.saturating_add(1);
                                return None;
                            }
                            self.work.needed[index].then_some((index, image))
                        })
                        .peekable();
                    if let Some(&(first, _)) = images.peek() {
                        // One timed span covers the whole batch of this render pass.
                        let mut draw = begin_timed_pass(
                            &mut encoder,
                            composition,
                            wgpu::LoadOp::Load,
                            timing.as_deref_mut().and_then(|timing| {
                                timing.pass(&format!("compose_composite/batch_from_img{first}"))
                            }),
                        );
                        for (index, image) in images {
                            let composite = image.composite.prepared();
                            let mut params = composite.params;
                            params.v[7][..2].copy_from_slice(&origins[index]);
                            params.v[10] = placed.uniform();
                            gpu.queue.write_buffer(
                                &composite.uniform,
                                0,
                                bytemuck::bytes_of(&params),
                            );
                            draw.set_bind_group(0, &composite.bind, &[]);
                            if let Some(puppet) = &image.puppet {
                                draw.set_pipeline(self.puppet_pipelines[image.blend].get());
                                puppet.draw(&mut draw);
                            } else {
                                draw.set_pipeline(self.output_pipelines[image.blend].get());
                                draw.draw(0..6, 0..1);
                            }
                        }
                        // After the batch: its filter borrows `statistics`.
                        statistics.composite_passes = statistics.composite_passes.saturating_add(1);
                    }
                    match commands.last().copied() {
                        // Groups always compose inside the prefix composition.
                        Some(SceneDraw::GroupMember { .. }) => {
                            return Err(RenderError::Input(
                                "composition group outside snapshot composition".into(),
                            ));
                        }
                        Some(SceneDraw::Particles { start, len }) => {
                            let passes = self.particles.draw_range_with_camera::<TIMED>(
                                gpu,
                                &mut encoder,
                                composition,
                                &production.particles,
                                (start, len),
                                particle_pose,
                                placed,
                                timing.as_deref_mut(),
                            )?;
                            statistics.particle_passes =
                                statistics.particle_passes.saturating_add(passes);
                        }
                        Some(SceneDraw::Image(_)) | None => {}
                    }
                }
            }
        }
        if let Some(bloom) = &self.bloom {
            if process_bloom {
                bloom.process::<TIMED>(&mut encoder, timing.as_deref_mut());
            }
            bloom.present::<TIMED>(
                gpu,
                &mut encoder,
                view,
                on_output.transform(),
                timing.as_deref_mut(),
            )?;
        }
        // Every output gets its margins last, after composition or the bloom
        // present: layers may spill past the scene edges, and the zoomed scene
        // past the camera window, into contain margins.
        let margin_span = timing.as_deref_mut().and_then(|timing| {
            if on_output.content_pixels() == [0, 0, size[0], size[1]] {
                return None;
            }
            timing.open(&mut encoder, "margins")
        });
        self.margins.paint(&mut encoder, view, on_output);
        if let Some(timing) = timing.as_deref() {
            timing.close(&mut encoder, margin_span);
        }
        // Do not batch outputs behind one submit: writes to shared uniform buffers
        // must be flushed before the next output installs its own placement/camera.
        if let Some(timing) = timing.as_deref_mut() {
            timing.close(&mut encoder, span);
            timing.resolve(&mut encoder);
        }
        gpu.queue.submit([encoder.finish()]);
        if let Some(timing) = timing {
            timing.submitted(gpu);
        }
        if self.bloom.is_some() {
            production.bloom_camera = Some(camera);
        }
        // Only a submitted redraw widens what the production covers.
        production.crop = crop;
        production.statistics = statistics;
        Ok(())
    }
}

fn increment(value: u64) -> Result<u64, RenderError> {
    value
        .checked_add(1)
        .ok_or_else(|| RenderError::Input("scene production work counter overflow".into()))
}

fn validate_output(
    format: wgpu::TextureFormat,
    texture: &wgpu::Texture,
) -> Result<(), RenderError> {
    let extent = texture.size();
    if texture.format() != format
        || texture.dimension() != wgpu::TextureDimension::D2
        || extent.depth_or_array_layers != 1
        || texture.sample_count() != 1
        || texture.mip_level_count() != 1
        || !texture
            .usage()
            .contains(wgpu::TextureUsages::RENDER_ATTACHMENT)
        || extent.width == 0
        || extent.height == 0
        || extent.width > 8192
        || extent.height > 8192
        || u64::from(extent.width) * u64::from(extent.height) > 32_000_000
    {
        return Err(RenderError::Input(
            "scene output requires matching format and bounded single-sample D2 render attachment"
                .into(),
        ));
    }
    Ok(())
}

#[cfg(test)]
impl SceneRenderer {
    /// Makes the current production claim whole chains (negative control).
    pub(crate) fn forget_crop(&mut self) {
        if let Some(production) = &mut self.production {
            production.crop = None;
        }
    }

    /// Produces once, composes into every target with the runtime camera, and
    /// returns that production's statistics.
    pub(crate) fn produce_into(
        &mut self,
        gpu: &Gpu,
        time: Duration,
        targets: &[&crate::ImageTarget],
    ) -> Result<ProductionStatistics, RenderError> {
        let publication = self.produce(gpu, time)?;
        for target in targets {
            self.compose_current(gpu, &target.texture, self.camera_offset(), publication)?;
        }
        Ok(self
            .production_statistics()
            .expect("successful production stays current"))
    }
}
