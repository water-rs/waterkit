//! Camera preview example with window display.
//!
//! Opens a window and displays the camera feed in real time. A worker thread
//! owns the camera and forwards its frames; each frame is converted upright on
//! the GPU and drawn to the window.

use futures::StreamExt;
use shaderloom::CompiledShader;
use std::pin::pin;
use std::sync::Arc;
use waterkit_camera::{Camera, Frame, FrameConverter};
use winit::application::ApplicationHandler;
use winit::event::WindowEvent;
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop};
use winit::window::{Window, WindowId};

const CAMERA_PREVIEW_SHADER: CompiledShader =
    include!(concat!(env!("OUT_DIR"), "/camera_preview.rs"));

struct App {
    window: Option<Arc<Window>>,
    surface: Option<wgpu::Surface<'static>>,
    device: Option<Arc<wgpu::Device>>,
    queue: Option<Arc<wgpu::Queue>>,
    surface_config: Option<wgpu::SurfaceConfiguration>,
    frames: Option<async_channel::Receiver<Frame>>,
    converter: Option<FrameConverter>,
    render_pipeline: Option<wgpu::RenderPipeline>,
    bind_group_layout: Option<wgpu::BindGroupLayout>,
    sampler: Option<wgpu::Sampler>,
    upright: Option<wgpu::Texture>,
    current_bind_group: Option<wgpu::BindGroup>,
}

impl App {
    const fn new() -> Self {
        Self {
            window: None,
            surface: None,
            device: None,
            queue: None,
            surface_config: None,
            frames: None,
            converter: None,
            render_pipeline: None,
            bind_group_layout: None,
            sampler: None,
            upright: None,
            current_bind_group: None,
        }
    }

    #[allow(clippy::too_many_lines)]
    fn create_render_pipeline(
        device: &wgpu::Device,
        surface_format: wgpu::TextureFormat,
    ) -> (wgpu::RenderPipeline, wgpu::BindGroupLayout, wgpu::Sampler) {
        let (vertex_shader, fragment_shader) =
            CAMERA_PREVIEW_SHADER.create_render_stages(device, "vs_main", "fs_main");

        let bind_group_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("Camera Bind Group Layout"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
            ],
        });

        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("Camera Pipeline Layout"),
            bind_group_layouts: &[Some(&bind_group_layout)],
            ..Default::default()
        });

        let render_pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("Camera Render Pipeline"),
            layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState {
                module: vertex_shader.module(),
                entry_point: Some(vertex_shader.entry_point()),
                buffers: &[],
                compilation_options: wgpu::PipelineCompilationOptions::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: fragment_shader.module(),
                entry_point: Some(fragment_shader.entry_point()),
                targets: &[Some(wgpu::ColorTargetState {
                    format: surface_format,
                    blend: Some(wgpu::BlendState::REPLACE),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
                compilation_options: wgpu::PipelineCompilationOptions::default(),
            }),
            primitive: wgpu::PrimitiveState {
                topology: wgpu::PrimitiveTopology::TriangleList,
                strip_index_format: None,
                front_face: wgpu::FrontFace::Ccw,
                cull_mode: None,
                polygon_mode: wgpu::PolygonMode::Fill,
                unclipped_depth: false,
                conservative: false,
            },
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            multiview_mask: None,
            cache: None,
        });

        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            address_mode_w: wgpu::AddressMode::ClampToEdge,
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            mipmap_filter: wgpu::MipmapFilterMode::Nearest,
            ..Default::default()
        });

        (render_pipeline, bind_group_layout, sampler)
    }

    /// Converts `frame` upright into the reused output texture, recreating it
    /// (and the bind group sampling it) when the upright size changes.
    fn show_frame(&mut self, frame: &Frame) {
        let (Some(device), Some(queue), Some(converter), Some(layout), Some(sampler)) = (
            &self.device,
            &self.queue,
            &mut self.converter,
            &self.bind_group_layout,
            &self.sampler,
        ) else {
            return;
        };
        let size = FrameConverter::upright_size(frame);
        if self
            .upright
            .as_ref()
            .is_none_or(|texture| texture.size() != size)
        {
            let upright = FrameConverter::create_output(device, frame);
            // The converted frame holds display-ready gamma values, and the
            // surface is not sRGB, so they reach the screen unchanged.
            let view = upright.create_view(&wgpu::TextureViewDescriptor::default());
            self.current_bind_group = Some(device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("Camera Bind Group"),
                layout,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: wgpu::BindingResource::TextureView(&view),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: wgpu::BindingResource::Sampler(sampler),
                    },
                ],
            }));
            self.upright = Some(upright);
        }
        let Some(upright) = &self.upright else {
            return;
        };
        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("Camera frame conversion"),
        });
        if let Err(error) = converter.encode(device, &mut encoder, frame, upright) {
            tracing::error!("could not convert camera frame: {error}");
            return;
        }
        queue.submit([encoder.finish()]);
    }

    fn render(&self) {
        let Some(surface) = &self.surface else { return };
        let Some(device) = &self.device else { return };
        let Some(queue) = &self.queue else { return };
        let Some(pipeline) = &self.render_pipeline else {
            return;
        };
        let Some(bind_group) = &self.current_bind_group else {
            return;
        };

        let output = match surface.get_current_texture() {
            wgpu::CurrentSurfaceTexture::Success(output)
            | wgpu::CurrentSurfaceTexture::Suboptimal(output) => output,
            wgpu::CurrentSurfaceTexture::Lost | wgpu::CurrentSurfaceTexture::Outdated => {
                if let Some(config) = &self.surface_config {
                    surface.configure(device, config);
                }
                return;
            }
            wgpu::CurrentSurfaceTexture::Timeout | wgpu::CurrentSurfaceTexture::Occluded => return,
            wgpu::CurrentSurfaceTexture::Validation => {
                panic!("camera preview surface acquisition failed validation")
            }
        };

        let view = output
            .texture
            .create_view(&wgpu::TextureViewDescriptor::default());

        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("Render Encoder"),
        });

        {
            let mut render_pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("Render Pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                        store: wgpu::StoreOp::Store,
                    },
                    depth_slice: None,
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });

            render_pass.set_pipeline(pipeline);
            render_pass.set_bind_group(0, bind_group, &[]);
            render_pass.draw(0..3, 0..1);
        }

        queue.submit(std::iter::once(encoder.finish()));
        queue.present(output);
    }
}

impl ApplicationHandler for App {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        let window_attrs = Window::default_attributes()
            .with_title("Camera Preview")
            .with_inner_size(winit::dpi::LogicalSize::new(1280, 720));

        let window = Arc::new(event_loop.create_window(window_attrs).unwrap());
        self.window = Some(window.clone());

        // Initialize wgpu
        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle());
        let surface = instance.create_surface(window.clone()).unwrap();

        let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::HighPerformance,
            compatible_surface: Some(&surface),
            force_fallback_adapter: false,
            apply_limit_buckets: false,
        }))
        .expect("Failed to find adapter");

        let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
            label: Some("Camera Device"),
            required_features: FrameConverter::required_features(adapter.features()),
            ..Default::default()
        }))
        .expect("Failed to create device");

        #[cfg_attr(
            target_arch = "wasm32",
            expect(
                clippy::arc_with_non_send_sync,
                reason = "`Camera::open` takes the device in an `Arc` on every platform; on wasm32 `wgpu::Device` is neither `Send` nor `Sync`"
            )
        )]
        let device = Arc::new(device);
        let queue = Arc::new(queue);

        let size = window.inner_size();
        let surface_caps = surface.get_capabilities(&adapter);
        let surface_format = surface_caps
            .formats
            .iter()
            .find(|f| !f.has_srgb_suffix())
            .copied()
            .expect("the window surface offers no non-sRGB format");

        let surface_config = wgpu::SurfaceConfiguration {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            format: surface_format,
            color_space: wgpu::SurfaceColorSpace::Auto,
            width: size.width,
            height: size.height,
            present_mode: wgpu::PresentMode::AutoVsync,
            alpha_mode: surface_caps.alpha_modes[0],
            view_formats: vec![],
            desired_maximum_frame_latency: 2,
        };
        surface.configure(&device, &surface_config);

        // Create render pipeline
        let (pipeline, bind_group_layout, sampler) =
            Self::create_render_pipeline(&device, surface_format);

        self.surface = Some(surface);
        self.device = Some(device.clone());
        self.queue = Some(queue.clone());
        self.surface_config = Some(surface_config);
        self.render_pipeline = Some(pipeline);
        self.bind_group_layout = Some(bind_group_layout);
        self.sampler = Some(sampler);
        self.converter = Some(FrameConverter::new(&device));

        // The camera runs off the event loop; the window keeps only the
        // newest frame it forwarded.
        let (frame_tx, frame_rx) = async_channel::bounded(1);
        let camera_loop = async move {
            let camera = Camera::open_default(device, queue)
                .await
                .expect("Failed to open camera");
            let resolution = camera.resolution();
            tracing::info!("camera opened: {}x{}", resolution.width, resolution.height);
            let mut frames = pin!(camera.frames());
            while let Some(frame) = frames.next().await {
                let frame = frame.expect("the camera stream failed");
                if frame_tx.force_send(frame).is_err() {
                    break;
                }
            }
        };
        // Natively the loop gets its own thread. On wasm32 WebGPU objects
        // cannot leave the thread that created them, so it runs as a task on
        // the browser's event loop instead.
        #[cfg(not(target_arch = "wasm32"))]
        std::thread::spawn(move || pollster::block_on(camera_loop));
        #[cfg(target_arch = "wasm32")]
        wasm_bindgen_futures::spawn_local(camera_loop);
        self.frames = Some(frame_rx);
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, _id: WindowId, event: WindowEvent) {
        match event {
            WindowEvent::CloseRequested => {
                event_loop.exit();
            }
            WindowEvent::Resized(size) => {
                if let (Some(surface), Some(device), Some(config)) =
                    (&self.surface, &self.device, &mut self.surface_config)
                {
                    config.width = size.width.max(1);
                    config.height = size.height.max(1);
                    surface.configure(device, config);
                }
            }
            WindowEvent::RedrawRequested => {
                let frame = self
                    .frames
                    .as_ref()
                    .and_then(|frames| frames.try_recv().ok());
                if let Some(frame) = frame {
                    self.show_frame(&frame);
                }

                self.render();

                if let Some(window) = &self.window {
                    window.request_redraw();
                }
            }
            _ => {}
        }
    }
}

fn main() {
    tracing_subscriber::fmt::init();
    let event_loop = EventLoop::new().unwrap();
    event_loop.set_control_flow(ControlFlow::Poll);

    let mut app = App::new();
    event_loop.run_app(&mut app).unwrap();
}
