//! Synchronous GPU preparation transaction. Never publish a candidate before all
//! error scopes have resolved. These scopes are thread-local in pinned wgpu30;
//! callers must not move part of a preparation to another thread or await inside
//! it. A pipeline built on another thread is a preparation of its own
//! (`pipeline_builds`).
use crate::{Gpu, RenderError, SceneRenderer};

/// Creates a buffer with initial contents. wgpu's `create_buffer_init` panics
/// when the buffer is invalid, preventing preparation from reporting the scoped
/// GPU error and retrying.
///
/// # Errors
/// Returns an initialization error if the mapped range cannot be obtained.
pub(crate) fn buffer_init(
    device: &wgpu::Device,
    desc: &wgpu::util::BufferInitDescriptor<'_>,
) -> Result<wgpu::Buffer, RenderError> {
    let mapped_at_creation = !desc.contents.is_empty();
    let size =
        (desc.contents.len() as wgpu::BufferAddress).next_multiple_of(wgpu::COPY_BUFFER_ALIGNMENT);
    let buffer = device.create_buffer(&wgpu::BufferDescriptor {
        label: desc.label,
        size,
        usage: desc.usage,
        mapped_at_creation,
    });
    if mapped_at_creation {
        buffer
            .get_mapped_range_mut(..)
            .map_err(|error| {
                let label = desc.label.unwrap_or("<unlabeled>");
                RenderError::Initialization(format!("failed to map buffer {label:?}: {error}"))
            })?
            .slice(..desc.contents.len())
            .copy_from_slice(desc.contents);
        buffer.unmap();
    }
    Ok(buffer)
}

pub(super) fn checked<T>(
    gpu: &Gpu,
    stage: &'static str,
    prepare: impl FnOnce() -> Result<T, RenderError>,
) -> Result<T, RenderError> {
    checked_with_scopes(
        gpu,
        stage,
        prepare,
        #[cfg(test)]
        |_| None,
    )
}

pub(super) fn checked_scene(
    gpu: &Gpu,
    prepare: impl FnOnce() -> Result<SceneRenderer, RenderError>,
) -> Result<SceneRenderer, RenderError> {
    checked_with_scopes(
        gpu,
        "scene",
        prepare,
        #[cfg(test)]
        |renderer| crate::gpu_budget::injected_image_oom(renderer.images.len()),
    )
}

fn checked_with_scopes<T>(
    gpu: &Gpu,
    stage: &'static str,
    prepare: impl FnOnce() -> Result<T, RenderError>,
    #[cfg(test)] inject_oom: impl FnOnce(&T) -> Option<wgpu::Error>,
) -> Result<T, RenderError> {
    let internal = gpu.device.push_error_scope(wgpu::ErrorFilter::Internal);
    let memory = gpu.device.push_error_scope(wgpu::ErrorFilter::OutOfMemory);
    let validation = gpu.device.push_error_scope(wgpu::ErrorFilter::Validation);
    let candidate = prepare();
    // Drain every scope, including on CPU Err. Do not short-circuit pop calls.
    // ErrorScopeGuard also pops on Drop during unwinding; we do not catch panic.
    let validation_error = pollster::block_on(validation.pop());
    let memory_error = pollster::block_on(memory.pop());
    let internal_error = pollster::block_on(internal.pop());
    #[cfg(test)]
    let memory_error = memory_error.or_else(|| candidate.as_ref().ok().and_then(inject_oom));
    finish(
        candidate,
        memory_error
            .or(internal_error)
            .or(validation_error)
            .map(|source| RenderError::Preparation { stage, source }),
    )
}

pub(super) fn finish<T>(
    candidate: Result<T, RenderError>,
    captured: Option<RenderError>,
) -> Result<T, RenderError> {
    match candidate {
        // A nested preparation already identified the originating stage, and a
        // failed upload flush is fatal for the device. Outer scope fallout must
        // not erase either or turn it into a retryable failure.
        Err(error @ (RenderError::Preparation { .. } | RenderError::UploadFlush(_))) => Err(error),
        candidate => match captured {
            Some(error) => Err(error), // Drops even a fully constructed candidate.
            None => candidate,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    struct Resource<'a>(&'a Cell<usize>);
    impl Drop for Resource<'_> {
        fn drop(&mut self) {
            self.0.set(self.0.get() + 1);
        }
    }

    #[test]
    fn preparation_failures_never_publish_partial_or_completed_candidates() {
        // A CPU refusal at each stage drops resources already owned by the
        // closure; a delayed scope failure drops the completed candidate too.
        for failed_stage in 0..3 {
            let dropped = Cell::new(0);
            let candidate = (|| {
                let mut owned = Vec::new();
                for stage in 0..3 {
                    owned.push(Resource(&dropped));
                    if stage == failed_stage {
                        return Err(RenderError::Input(format!("stage {stage}")));
                    }
                }
                Ok(owned)
            })();
            assert!(matches!(
                finish(candidate, None),
                Err(RenderError::Input(_))
            ));
            assert_eq!(dropped.get(), failed_stage + 1);
        }
        let dropped = Cell::new(0);
        let completed = Ok(vec![
            Resource(&dropped),
            Resource(&dropped),
            Resource(&dropped),
        ]);
        assert!(
            finish(
                completed,
                Some(RenderError::Initialization("delayed scope failure".into()))
            )
            .is_err()
        );
        assert_eq!(dropped.get(), 3);
        assert_eq!(finish(Ok(17), None).unwrap(), 17);
    }

    #[test]
    fn upload_flush_failure_survives_captured_scope_errors() {
        let captured = RenderError::Preparation {
            stage: "scene",
            source: wgpu::Error::OutOfMemory {
                source: Box::new(std::io::Error::other("submit fallout")),
            },
        };
        let result: Result<(), _> = finish(
            Err(RenderError::UploadFlush("wait: lost device".into())),
            Some(captured),
        );
        assert!(
            matches!(&result, Err(RenderError::UploadFlush(message)) if message == "wait: lost device"),
            "{result:?}"
        );
    }

    #[test]
    fn captured_categories_and_stage_survive_candidate_retirement() {
        for stage in [
            "scene",
            "authored",
            "global bloom",
            "CPU frame",
            "CPU frame input",
        ] {
            for category in 0..3 {
                let source = Box::new(std::io::Error::other("injected backend failure"));
                let source = match category {
                    0 => wgpu::Error::Validation {
                        source,
                        description: "validation control".into(),
                    },
                    1 => wgpu::Error::OutOfMemory { source },
                    _ => wgpu::Error::Internal {
                        source,
                        description: "internal control".into(),
                    },
                };
                let dropped = Cell::new(0);
                let result = finish(
                    Ok(Resource(&dropped)),
                    Some(RenderError::Preparation { stage, source }),
                );
                let Err(RenderError::Preparation {
                    stage: actual,
                    source,
                }) = result
                else {
                    panic!("typed GPU failure required")
                };
                assert_eq!(actual, stage);
                assert!(matches!(
                    (category, source),
                    (0, wgpu::Error::Validation { .. })
                        | (1, wgpu::Error::OutOfMemory { .. })
                        | (2, wgpu::Error::Internal { .. })
                ));
                assert_eq!(dropped.get(), 1);
            }
        }
    }

    #[test]
    fn nested_origin_is_not_replaced_by_outer_validation_fallout() {
        let source = Box::new(std::io::Error::other("inner OOM control"));
        let result: Result<(), _> = finish(
            Err(RenderError::Preparation {
                stage: "authored",
                source: wgpu::Error::OutOfMemory { source },
            }),
            Some(RenderError::Preparation {
                stage: "scene",
                source: wgpu::Error::Validation {
                    source: Box::new(std::io::Error::other("invalid dependent resource")),
                    description: "secondary validation".into(),
                },
            }),
        );
        assert!(matches!(
            result,
            Err(RenderError::Preparation {
                stage: "authored",
                source: wgpu::Error::OutOfMemory { .. }
            })
        ));
    }

    #[test]
    fn buffer_init_returns_scoped_validation_error_and_recovers() {
        let gpu = Gpu::new(Gpu::instance(), None).expect("offscreen Vulkan GPU");
        let invalid = wgpu::util::BufferInitDescriptor {
            label: Some("buffer control"),
            contents: &[0; 16],
            // Gpu does not enable MAPPABLE_PRIMARY_BUFFERS, so MAP_READ
            // cannot be combined with VERTEX.
            usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::VERTEX,
        };
        let result = checked(&gpu, "buffer control", || {
            let candidate = buffer_init(&gpu.device, &invalid);
            assert!(candidate.is_err());
            candidate
        });
        assert!(matches!(
            result,
            Err(RenderError::Preparation {
                stage: "buffer control",
                source: wgpu::Error::Validation { .. }
            })
        ));

        let valid = wgpu::util::BufferInitDescriptor {
            usage: wgpu::BufferUsages::VERTEX,
            ..invalid
        };
        checked(&gpu, "buffer control", || buffer_init(&gpu.device, &valid))
            .expect("valid vertex buffer after a scoped validation error");
    }

    #[test]
    #[ignore = "requires nominated offscreen Vulkan operator; no real OOM injection"]
    fn gpu_preparation_validation_fault_is_typed_and_nested_scopes_are_drained() {
        let gpu = Gpu::new(Gpu::instance(), None).expect("offscreen Vulkan GPU");
        let dropped = Cell::new(0);
        let result = checked(&gpu, "scene", || {
            checked(&gpu, "authored control", || {
                // A deterministic validation fault, without allocating texture memory.
                let _invalid = gpu
                    .device
                    .create_shader_module(wgpu::ShaderModuleDescriptor {
                        label: Some("preparation validation control"),
                        source: wgpu::ShaderSource::Wgsl("this is invalid WGSL".into()),
                    });
                Ok(Resource(&dropped))
            })
        });
        assert!(matches!(
            result,
            Err(RenderError::Preparation {
                stage: "authored control",
                source: wgpu::Error::Validation { .. }
            })
        ));
        assert_eq!(dropped.get(), 1);
        // A fresh outer and inner transaction must not inherit the old fault.
        assert_eq!(
            checked(&gpu, "scene", || checked(&gpu, "bloom", || Ok(17))).unwrap(),
            17
        );
    }
}
