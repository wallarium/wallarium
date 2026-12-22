use std::{
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{Barrier, mpsc},
};

use super::*;

const SHADER: &str = "
@vertex fn vertex() -> @builtin(position) vec4<f32> { return vec4(0.); }
@fragment fn fragment() -> @location(0) vec4<f32> { return vec4(1.); }
";

fn gpu() -> Gpu {
    Gpu::new(Gpu::instance(), None).expect("offscreen GPU")
}

fn workers(threads: usize) -> WorkerSet {
    WorkerSet {
        threads,
        cpus: None,
    }
}

/// A pipeline of `shader`; anything but [`SHADER`] is a validation error.
fn build(gpu: &Gpu, shader: &'static str) -> wgpu::RenderPipeline {
    let module = gpu.create_shader_module("build", shader);
    let layout = gpu
        .device
        .create_pipeline_layout(&wgpu::PipelineLayoutDescriptor::default());
    crate::scene_pipeline(gpu, &module, &layout, wgpu::TextureFormat::Rgba8Unorm, None)
}

fn stage<T>(result: Result<T, RenderError>) -> &'static str {
    match result {
        Err(RenderError::Preparation { stage, .. }) => stage,
        Err(error) => panic!("not a preparation failure: {error}"),
        Ok(_) => panic!("a failed pipeline was published"),
    }
}

#[test]
fn pipelines_are_built_at_once_and_ready_after_the_scope() {
    let meet = Arc::new(Barrier::new(3));
    let pipelines = scope_on(&gpu(), &workers(3), |builds| {
        Ok([(); 3].map(|()| {
            let meet = Arc::clone(&meet);
            // Returns only when all three are being built.
            builds.request("scene", move |gpu| {
                meet.wait();
                build(gpu, SHADER)
            })
        }))
    })
    .unwrap();
    let [first, second, third] = pipelines.each_ref().map(BuiltPipeline::get);
    assert!(first != second && second != third && first != third);
}

#[test]
fn the_earliest_request_that_failed_is_reported_whichever_failed_first() {
    let (failed, wait) = mpsc::channel();
    let result = scope_on(&gpu(), &workers(3), |builds| {
        builds.request("built", |gpu| build(gpu, SHADER));
        builds.request("earliest", move |gpu| {
            wait.recv().unwrap();
            build(gpu, "not WGSL")
        });
        builds.request("later", move |gpu| {
            let pipeline = build(gpu, "not WGSL");
            failed.send(()).unwrap();
            pipeline
        });
        Ok(())
    });
    assert_eq!(stage(result), "earliest");
}

#[test]
fn the_calling_thread_alone_builds_in_order_and_stops_at_the_first_failure() {
    let caller = thread::current().id();
    let (built, order) = mpsc::channel();
    let result = scope_on(&gpu(), &workers(1), |builds| {
        for (index, shader) in [SHADER, "not WGSL", SHADER].into_iter().enumerate() {
            let built = built.clone();
            builds.request(["first", "second", "third"][index], move |gpu| {
                built.send((index, thread::current().id())).unwrap();
                build(gpu, shader)
            });
        }
        Ok(())
    });
    assert_eq!(stage(result), "second");
    drop(built);
    assert_eq!(order.iter().collect::<Vec<_>>(), [(0, caller), (1, caller)]);
}

/// Requests a pipeline of a module and a layout the preparation made itself.
fn request_from_parts(
    gpu: &Gpu,
    threads: usize,
    shader: &'static str,
    entries: &[wgpu::BindGroupLayoutEntry],
) -> Result<BuiltPipeline, RenderError> {
    let (built, wait) = mpsc::channel();
    scope_on(gpu, &workers(threads), |builds| {
        preparation::checked(gpu, "cause", || {
            let module = gpu.create_shader_module("module", shader);
            let bindings = gpu
                .device
                .create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                    label: None,
                    entries,
                });
            let layout = gpu
                .device
                .create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                    label: None,
                    bind_group_layouts: &[Some(&bindings)],
                    immediate_size: 0,
                });
            let pipeline = builds.request("consequence", move |gpu| {
                let pipeline = crate::scene_pipeline(
                    gpu,
                    &module,
                    &layout,
                    wgpu::TextureFormat::Rgba8Unorm,
                    None,
                );
                built.send(()).unwrap();
                pipeline
            });
            if threads > 1 {
                wait.recv().unwrap();
            }
            Ok(pipeline)
        })
    })
}

#[test]
fn a_refused_module_or_layout_is_reported_not_the_pipeline_it_breaks() {
    let gpu = gpu();
    let twice = [crate::texture_entry(1), crate::texture_entry(1)];
    for threads in [1, 3] {
        for (shader, entries) in [("not WGSL", &twice[..1]), (SHADER, &twice[..])] {
            assert_eq!(
                stage(request_from_parts(&gpu, threads, shader, entries)),
                "cause"
            );
        }
        request_from_parts(&gpu, threads, SHADER, &twice[..1])
            .unwrap()
            .get();
    }
}

#[test]
fn a_refused_preparation_builds_nothing_more() {
    let result = scope_on(&gpu(), &workers(1), |builds| {
        builds.request("scene", |_| panic!("built for a refused candidate"));
        Err::<(), _>(RenderError::Input("refused".into()))
    });
    assert!(matches!(result, Err(RenderError::Input(_))));
}

#[test]
fn a_panic_of_a_build_or_of_the_preparation_ends_the_scope() {
    let gpu = gpu();
    for threads in [1, 3] {
        for build_panics in [true, false] {
            let ended = catch_unwind(AssertUnwindSafe(|| {
                scope_on(&gpu, &workers(threads), |builds| {
                    builds.request("scene", move |gpu| {
                        assert!(!build_panics, "a build panics");
                        build(gpu, SHADER)
                    });
                    assert!(build_panics, "the preparation panics");
                    Ok(())
                })
            }));
            assert!(ended.is_err());
        }
    }
    // The device is usable and no error scope was left open.
    scope(&gpu, |builds| {
        Ok(builds.request("scene", |gpu| build(gpu, SHADER)))
    })
    .unwrap()
    .get();
}
