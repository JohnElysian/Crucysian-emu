//! GPU sky behind the UI (stars, nebula, planet limb, event pulses). One
//! full-screen triangle per frame; the CPU only writes a 240-byte uniform.
use eframe::{
    egui::{self, Pos2, Rect},
    egui_wgpu::{self, CallbackResources, CallbackTrait, ScreenDescriptor},
    wgpu,
};

pub const MAX_PULSES: usize = 8;

#[derive(Clone, Copy)]
pub struct Pulse {
    /// Points, relative to the sky rect.
    pub at: Pos2,
    pub age: f32,
    pub warning: bool,
}

/// Look of the sky. Distances are in points, relative to the sky rect.
#[derive(Clone, Copy)]
pub struct Sky {
    pub time: f32,
    pub base: [f32; 3],
    pub star_density: f32,
    pub star_brightness: f32,
    pub drift: f32,
    pub nebula: f32,
    pub nebula_tint: [f32; 3],
    /// Stars are full strength inside this band, `outside` elsewhere.
    pub band: Option<(f32, f32, f32)>,
    pub outside: f32,
    /// Planet limb: strength, top of the limb (points), radius / width.
    pub horizon: Option<(f32, f32, f32)>,
    pub vignette: f32,
    pub pulses: [Option<Pulse>; MAX_PULSES],
}

impl Default for Sky {
    fn default() -> Self {
        Self {
            time: 0.0,
            base: [0.012, 0.014, 0.022],
            star_density: 0.6,
            star_brightness: 1.0,
            drift: 0.6,
            nebula: 0.0,
            nebula_tint: [0.10, 0.16, 0.30],
            band: None,
            outside: 1.0,
            horizon: None,
            vignette: 0.6,
            pulses: [None; MAX_PULSES],
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct Uniform {
    rect: [f32; 4],
    a: [f32; 4],
    b: [f32; 4],
    c: [f32; 4],
    d: [f32; 4],
    base: [f32; 4],
    pulses: [[f32; 4]; MAX_PULSES],
}

struct Resources {
    pipeline: wgpu::RenderPipeline,
    buffer: wgpu::Buffer,
    bind_group: wgpu::BindGroup,
}

/// Creates the GPU pipeline once; call from the app constructor.
pub fn install(render_state: &egui_wgpu::RenderState) {
    let device = &render_state.device;
    let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some("client-logs-sky"),
        source: wgpu::ShaderSource::Wgsl(include_str!("sky.wgsl").into()),
    });
    let layout_entry = wgpu::BindGroupLayoutEntry {
        binding: 0,
        visibility: wgpu::ShaderStages::FRAGMENT,
        ty: wgpu::BindingType::Buffer {
            ty: wgpu::BufferBindingType::Uniform,
            has_dynamic_offset: false,
            min_binding_size: None,
        },
        count: None,
    };
    let group_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: Some("client-logs-sky"),
        entries: &[layout_entry],
    });
    let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
        label: Some("client-logs-sky"),
        bind_group_layouts: &[Some(&group_layout)],
        immediate_size: 0,
    });
    let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some("client-logs-sky"),
        layout: Some(&pipeline_layout),
        vertex: wgpu::VertexState {
            module: &shader,
            entry_point: Some("vs"),
            compilation_options: Default::default(),
            buffers: &[],
        },
        fragment: Some(wgpu::FragmentState {
            module: &shader,
            entry_point: Some("fs"),
            compilation_options: Default::default(),
            targets: &[Some(wgpu::ColorTargetState {
                format: render_state.target_format,
                blend: None,
                write_mask: wgpu::ColorWrites::ALL,
            })],
        }),
        primitive: wgpu::PrimitiveState::default(),
        depth_stencil: None,
        multisample: wgpu::MultisampleState::default(),
        multiview_mask: None,
        cache: None,
    });
    let buffer = device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("client-logs-sky"),
        size: std::mem::size_of::<Uniform>() as u64,
        usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    });
    let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("client-logs-sky"),
        layout: &group_layout,
        entries: &[wgpu::BindGroupEntry { binding: 0, resource: buffer.as_entire_binding() }],
    });
    render_state.renderer.write().callback_resources.insert(Resources { pipeline, buffer, bind_group });
}

struct Callback {
    rect: Rect,
    sky: Sky,
}

impl CallbackTrait for Callback {
    fn prepare(
        &self,
        _device: &wgpu::Device,
        queue: &wgpu::Queue,
        screen: &ScreenDescriptor,
        _encoder: &mut wgpu::CommandEncoder,
        resources: &mut CallbackResources,
    ) -> Vec<wgpu::CommandBuffer> {
        let Some(resources) = resources.get::<Resources>() else { return Vec::new() };
        let ppp = screen.pixels_per_point;
        let s = &self.sky;
        let (band_top, band_bottom, falloff) = s.band.unwrap_or((0.0, 0.0, 1.0));
        let (horizon, horizon_y, horizon_radius) = s.horizon.unwrap_or((0.0, 0.0, 1.35));
        let mut pulses = [[0.0f32; 4]; MAX_PULSES];
        for (slot, pulse) in pulses.iter_mut().zip(s.pulses) {
            if let Some(p) = pulse {
                *slot = [p.at.x, p.at.y, p.age, if p.warning { 2.0 } else { 1.0 }];
            }
        }
        let uniform = Uniform {
            rect: [self.rect.left() * ppp, self.rect.top() * ppp, self.rect.width() * ppp, self.rect.height() * ppp],
            a: [s.time, ppp, s.star_density, s.star_brightness],
            b: [s.nebula, s.drift, horizon, horizon_y * ppp],
            c: [s.nebula_tint[0], s.nebula_tint[1], s.nebula_tint[2], s.outside],
            d: [band_top * ppp, band_bottom * ppp, falloff * ppp, s.vignette],
            base: [s.base[0], s.base[1], s.base[2], horizon_radius],
            pulses,
        };
        queue.write_buffer(&resources.buffer, 0, bytemuck::bytes_of(&uniform));
        Vec::new()
    }

    fn paint(&self, _info: egui::PaintCallbackInfo, pass: &mut wgpu::RenderPass<'static>, resources: &CallbackResources) {
        let Some(resources) = resources.get::<Resources>() else { return };
        pass.set_pipeline(&resources.pipeline);
        pass.set_bind_group(0, &resources.bind_group, &[]);
        pass.draw(0..3, 0..1);
    }
}

/// Paints the sky into `rect` (call before anything drawn on top of it).
pub fn paint(painter: &egui::Painter, rect: Rect, sky: Sky) {
    painter.add(egui_wgpu::Callback::new_paint_callback(rect, Callback { rect, sky }));
}
