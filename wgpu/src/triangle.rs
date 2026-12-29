//! Draw meshes of triangles.
mod msaa;

use crate::Buffer;
use crate::core::renderer::CRISP;
use crate::core::{Point, Rectangle, Size, Transformation, Vector};
use crate::graphics::Antialiasing;
use crate::graphics::mesh::{self, Mesh};
use crate::nudge;

use rustc_hash::FxHashMap;
use std::collections::hash_map;
use std::sync::Arc;

const INITIAL_INDEX_COUNT: usize = 1_000;
const INITIAL_VERTEX_COUNT: usize = 1_000;

pub type Batch = Vec<Item>;

#[derive(Debug)]
pub enum Item {
    Group {
        transformation: Transformation,
        meshes: Vec<Mesh>,
    },
    Cached {
        transformation: Transformation,
        cache: mesh::Cache,
    },
}

impl PartialEq for Item {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (
                Self::Group {
                    transformation: a,
                    meshes: meshes_a,
                },
                Self::Group {
                    transformation: b,
                    meshes: meshes_b,
                },
            ) => a == b && meshes_a == meshes_b,
            (
                Self::Cached {
                    transformation: a,
                    cache: cache_a,
                },
                Self::Cached {
                    transformation: b,
                    cache: cache_b,
                },
            ) => {
                a == b
                    && (Arc::ptr_eq(cache_a.batch(), cache_b.batch())
                        || cache_a.batch() == cache_b.batch())
            }
            _ => false,
        }
    }
}

#[derive(Debug)]
struct Upload {
    layer: Layer,
    projection: Transformation,
    transformation: Transformation,
    version: usize,
    batch: Arc<[Mesh]>,
}

#[derive(Debug, Default)]
pub struct Storage {
    uploads: FxHashMap<mesh::Id, Upload>,
}

impl Storage {
    pub fn new() -> Self {
        Self::default()
    }

    fn get(&self, cache: &mesh::Cache) -> Option<&Upload> {
        if cache.is_empty() {
            return None;
        }

        self.uploads.get(&cache.id())
    }

    /// Returns whether `cache` holds nothing but [`crisp`] meshes.
    ///
    /// The answer is known for the version that is already uploaded.
    fn is_crisp(&self, cache: &mesh::Cache) -> bool {
        match self.uploads.get(&cache.id()) {
            Some(upload) if upload.version == cache.version() => upload.layer.is_crisp,
            _ => cache.batch().iter().all(crisp::is_crisp),
        }
    }

    fn prepare(
        &mut self,
        device: &wgpu::Device,
        encoder: &mut wgpu::CommandEncoder,
        belt: &mut wgpu::util::StagingBelt,
        solid: &solid::Pipeline,
        gradient: &gradient::Pipeline,
        cache: &mesh::Cache,
        new_projection: Transformation,
        new_transformation: Transformation,
    ) {
        match self.uploads.entry(cache.id()) {
            hash_map::Entry::Occupied(entry) => {
                let upload = entry.into_mut();

                if upload.version != cache.version()
                    || upload.projection != new_projection
                    || upload.transformation != new_transformation
                {
                    if !cache.is_empty() {
                        upload.layer.prepare(
                            device,
                            encoder,
                            belt,
                            solid,
                            gradient,
                            cache.batch(),
                            new_projection,
                            new_transformation,
                        );
                    } else {
                        // Nothing left to smooth
                        upload.layer.is_crisp = true;
                    }

                    upload.batch = cache.batch().clone();
                    upload.version = cache.version();
                    upload.projection = new_projection;
                    upload.transformation = new_transformation;
                }
            }
            hash_map::Entry::Vacant(entry) => {
                let mut layer = Layer::new(device, solid, gradient);

                layer.prepare(
                    device,
                    encoder,
                    belt,
                    solid,
                    gradient,
                    cache.batch(),
                    new_projection,
                    new_transformation,
                );

                let _ = entry.insert(Upload {
                    layer,
                    projection: new_projection,
                    transformation: new_transformation,
                    version: 0,
                    batch: cache.batch().clone(),
                });

                log::debug!(
                    "New mesh upload: {:?} (total: {})",
                    cache.id(),
                    self.uploads.len()
                );
            }
        }
    }

    pub fn trim(&mut self) {
        self.uploads
            .retain(|_id, upload| Arc::strong_count(&upload.batch) > 1);
    }
}

#[derive(Debug, Clone)]
pub struct Pipeline {
    msaa: Option<msaa::Pipeline>,
    solid: solid::Pipeline,
    gradient: gradient::Pipeline,
}

pub struct State {
    msaa: Option<msaa::State>,
    layers: Vec<Layer>,
    prepare_layer: usize,
    storage: Storage,
}

impl State {
    pub fn new(device: &wgpu::Device, pipeline: &Pipeline) -> Self {
        Self {
            msaa: pipeline
                .msaa
                .as_ref()
                .map(|pipeline| msaa::State::new(device, pipeline)),
            layers: Vec::new(),
            prepare_layer: 0,
            storage: Storage::new(),
        }
    }

    pub fn prepare(
        &mut self,
        pipeline: &Pipeline,
        device: &wgpu::Device,
        belt: &mut wgpu::util::StagingBelt,
        encoder: &mut wgpu::CommandEncoder,
        items: &[Item],
        scale: Transformation,
        target_size: Size<u32>,
    ) {
        // Meshes with every edge on the pixel grid have nothing to smooth: they skip the
        // multisampled pass, which clears, resolves and blends the whole target however
        // little is drawn on it.
        let is_crisp = items.iter().all(|item| match item {
            Item::Group { meshes, .. } => meshes.iter().all(crisp::is_crisp),
            Item::Cached { cache, .. } => self.storage.is_crisp(cache),
        });

        let projection = match self.msaa.as_mut().zip(pipeline.msaa.as_ref()) {
            Some((state, pipeline)) if !is_crisp => {
                state.prepare(device, encoder, belt, pipeline, target_size)
            }
            _ => Transformation::orthographic(target_size.width, target_size.height),
        };

        for item in items {
            match item {
                Item::Group {
                    transformation,
                    meshes,
                } => {
                    if self.layers.len() <= self.prepare_layer {
                        self.layers
                            .push(Layer::new(device, &pipeline.solid, &pipeline.gradient));
                    }

                    let layer = &mut self.layers[self.prepare_layer];
                    layer.prepare(
                        device,
                        encoder,
                        belt,
                        &pipeline.solid,
                        &pipeline.gradient,
                        meshes,
                        projection,
                        scale * *transformation,
                    );

                    self.prepare_layer += 1;
                }
                Item::Cached {
                    transformation,
                    cache,
                } => {
                    self.storage.prepare(
                        device,
                        encoder,
                        belt,
                        &pipeline.solid,
                        &pipeline.gradient,
                        cache,
                        projection,
                        scale * *transformation,
                    );
                }
            }
        }
    }

    pub fn render(
        &mut self,
        pipeline: &Pipeline,
        encoder: &mut wgpu::CommandEncoder,
        target: &wgpu::TextureView,
        start: usize,
        batch: &Batch,
        bounds: Rectangle,
        screen_transformation: Transformation,
    ) -> usize {
        let mut layer_count = 0;

        let items = batch.iter().filter_map(|item| match item {
            Item::Group {
                transformation,
                meshes,
            } => {
                let layer = &self.layers[start + layer_count];
                layer_count += 1;

                Some((
                    layer,
                    meshes.as_slice(),
                    screen_transformation * *transformation,
                ))
            }
            Item::Cached {
                transformation,
                cache,
            } => {
                let upload = self.storage.get(cache)?;

                Some((
                    &upload.layer,
                    &upload.batch,
                    screen_transformation * *transformation,
                ))
            }
        });
        let items: Vec<_> = items.collect();

        let is_crisp = items.iter().all(|(layer, ..)| layer.is_crisp);

        render(
            encoder,
            target,
            self.msaa
                .as_ref()
                .zip(pipeline.msaa.as_ref())
                .filter(|_| !is_crisp),
            &pipeline.solid,
            &pipeline.gradient,
            bounds,
            items.into_iter(),
        );

        layer_count
    }

    pub fn trim(&mut self) {
        self.storage.trim();

        self.prepare_layer = 0;
    }
}

impl Pipeline {
    pub fn new(
        device: &wgpu::Device,
        format: wgpu::TextureFormat,
        antialiasing: Option<Antialiasing>,
    ) -> Pipeline {
        Pipeline {
            msaa: antialiasing.map(|a| msaa::Pipeline::new(device, format, a)),
            solid: solid::Pipeline::new(device, format, antialiasing),
            gradient: gradient::Pipeline::new(device, format, antialiasing),
        }
    }
}

fn render<'a>(
    encoder: &mut wgpu::CommandEncoder,
    target: &wgpu::TextureView,
    mut msaa: Option<(&msaa::State, &msaa::Pipeline)>,
    solid: &solid::Pipeline,
    gradient: &gradient::Pipeline,
    bounds: Rectangle,
    group: impl Iterator<Item = (&'a Layer, &'a [Mesh], Transformation)>,
) {
    {
        let mut render_pass = if let Some((_state, pipeline)) = &mut msaa {
            pipeline.render_pass(encoder)
        } else {
            encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("iced_wgpu.triangle.render_pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: target,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Load,
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            })
        };

        let solid = if msaa.is_some() {
            &solid.pipeline
        } else {
            &solid.direct
        };

        for (layer, meshes, transformation) in group {
            layer.render(
                solid,
                gradient,
                meshes,
                bounds,
                transformation,
                &mut render_pass,
            );
        }
    }

    if let Some((state, pipeline)) = msaa {
        state.render(pipeline, encoder, target, bounds);
    }
}

#[derive(Debug)]
pub struct Layer {
    index_buffer: Buffer<u32>,
    solid: solid::Layer,
    gradient: gradient::Layer,
    is_crisp: bool,
}

impl Layer {
    fn new(device: &wgpu::Device, solid: &solid::Pipeline, gradient: &gradient::Pipeline) -> Self {
        Self {
            index_buffer: Buffer::new(
                device,
                "iced_wgpu.triangle.index_buffer",
                INITIAL_INDEX_COUNT,
                wgpu::BufferUsages::INDEX | wgpu::BufferUsages::COPY_DST,
            ),
            solid: solid::Layer::new(device, &solid.constants_layout),
            gradient: gradient::Layer::new(device, &gradient.constants_layout),
            is_crisp: false,
        }
    }

    fn prepare(
        &mut self,
        device: &wgpu::Device,
        encoder: &mut wgpu::CommandEncoder,
        belt: &mut wgpu::util::StagingBelt,
        solid: &solid::Pipeline,
        gradient: &gradient::Pipeline,
        meshes: &[Mesh],
        projection: Transformation,
        screen_transformation: Transformation,
    ) {
        let transformation = projection * screen_transformation;

        self.is_crisp = meshes.iter().all(crisp::is_crisp);

        // Count the total amount of vertices & indices we need to handle
        let count = mesh::attribute_count_of(meshes);

        // Then we ensure the current attribute buffers are big enough, resizing if necessary.
        // We are not currently using the return value of these functions as we have no system in
        // place to calculate mesh diff, or to know whether or not that would be more performant for
        // the majority of use cases. Therefore we will write GPU data every frame (for now).
        let _ = self.index_buffer.resize(device, count.indices);
        let _ = self.solid.vertices.resize(device, count.solid_vertices);
        let _ = self
            .gradient
            .vertices
            .resize(device, count.gradient_vertices);

        if self.solid.uniforms.resize(device, count.solids) {
            self.solid.constants =
                solid::Layer::bind_group(device, &self.solid.uniforms.raw, &solid.constants_layout);
        }

        if self.gradient.uniforms.resize(device, count.gradients) {
            self.gradient.constants = gradient::Layer::bind_group(
                device,
                &self.gradient.uniforms.raw,
                &gradient.constants_layout,
            );
        }

        let mut solid_vertex_offset = 0;
        let mut solid_uniform_offset = 0;
        let mut gradient_vertex_offset = 0;
        let mut gradient_uniform_offset = 0;
        let mut index_offset = 0;

        for mesh in meshes {
            let clip_bounds = mesh.clip_bounds() * transformation;
            let snap_distance = nudge::snap(clip_bounds)
                .map(|snapped_bounds| {
                    Point::new(snapped_bounds.x as f32, snapped_bounds.y as f32)
                        - clip_bounds.position()
                })
                .unwrap_or(Vector::ZERO);

            let uniforms = Uniforms::new(
                transformation
                    * mesh.transformation()
                    * Transformation::translate(snap_distance.x, snap_distance.y),
            );

            let indices = mesh.indices();

            index_offset += self
                .index_buffer
                .write(encoder, belt, index_offset, indices);

            match mesh {
                Mesh::Solid { buffers, .. } if crisp::is_crisp(mesh) => {
                    // The vertices are already in physical pixels
                    solid_vertex_offset += self.solid.vertices.write(
                        encoder,
                        belt,
                        solid_vertex_offset,
                        &crisp::snap(
                            &buffers.vertices,
                            screen_transformation * mesh.transformation(),
                        ),
                    );

                    solid_uniform_offset += self.solid.uniforms.write(
                        encoder,
                        belt,
                        solid_uniform_offset,
                        &[Uniforms::new(projection)],
                    );
                }
                Mesh::Solid { buffers, .. } => {
                    solid_vertex_offset += self.solid.vertices.write(
                        encoder,
                        belt,
                        solid_vertex_offset,
                        &buffers.vertices,
                    );

                    solid_uniform_offset +=
                        self.solid
                            .uniforms
                            .write(encoder, belt, solid_uniform_offset, &[uniforms]);
                }
                Mesh::Gradient { buffers, .. } => {
                    gradient_vertex_offset += self.gradient.vertices.write(
                        encoder,
                        belt,
                        gradient_vertex_offset,
                        &buffers.vertices,
                    );

                    gradient_uniform_offset += self.gradient.uniforms.write(
                        encoder,
                        belt,
                        gradient_uniform_offset,
                        &[uniforms],
                    );
                }
            }
        }
    }

    fn render<'a>(
        &'a self,
        solid: &'a wgpu::RenderPipeline,
        gradient: &'a gradient::Pipeline,
        meshes: &[Mesh],
        bounds: Rectangle,
        transformation: Transformation,
        render_pass: &mut wgpu::RenderPass<'a>,
    ) {
        let mut num_solids = 0;
        let mut num_gradients = 0;
        let mut solid_offset = 0;
        let mut gradient_offset = 0;
        let mut index_offset = 0;
        let mut last_is_solid = None;

        for mesh in meshes {
            let Some(clip_bounds) = bounds
                .intersection(&(mesh.clip_bounds() * transformation))
                .and_then(nudge::snap)
            else {
                match mesh {
                    Mesh::Solid { buffers, .. } => {
                        solid_offset += buffers.vertices.len();
                        num_solids += 1;
                    }
                    Mesh::Gradient { buffers, .. } => {
                        gradient_offset += buffers.vertices.len();
                        num_gradients += 1;
                    }
                }
                index_offset += mesh.indices().len();
                continue;
            };

            render_pass.set_scissor_rect(
                clip_bounds.x,
                clip_bounds.y,
                clip_bounds.width,
                clip_bounds.height,
            );

            match mesh {
                Mesh::Solid { buffers, .. } => {
                    if !last_is_solid.unwrap_or(false) {
                        render_pass.set_pipeline(solid);

                        last_is_solid = Some(true);
                    }

                    render_pass.set_bind_group(
                        0,
                        &self.solid.constants,
                        &[(num_solids * std::mem::size_of::<Uniforms>()) as u32],
                    );

                    render_pass.set_vertex_buffer(
                        0,
                        self.solid
                            .vertices
                            .range(solid_offset, solid_offset + buffers.vertices.len()),
                    );

                    num_solids += 1;
                    solid_offset += buffers.vertices.len();
                }
                Mesh::Gradient { buffers, .. } => {
                    if last_is_solid.unwrap_or(true) {
                        render_pass.set_pipeline(&gradient.pipeline);

                        last_is_solid = Some(false);
                    }

                    render_pass.set_bind_group(
                        0,
                        &self.gradient.constants,
                        &[(num_gradients * std::mem::size_of::<Uniforms>()) as u32],
                    );

                    render_pass.set_vertex_buffer(
                        0,
                        self.gradient
                            .vertices
                            .range(gradient_offset, gradient_offset + buffers.vertices.len()),
                    );

                    num_gradients += 1;
                    gradient_offset += buffers.vertices.len();
                }
            };

            render_pass.set_index_buffer(
                self.index_buffer
                    .range(index_offset, index_offset + mesh.indices().len()),
                wgpu::IndexFormat::Uint32,
            );

            render_pass.draw_indexed(0..mesh.indices().len() as u32, 0, 0..1);

            index_offset += mesh.indices().len();
        }
    }
}

fn fragment_target(texture_format: wgpu::TextureFormat) -> wgpu::ColorTargetState {
    wgpu::ColorTargetState {
        format: texture_format,
        blend: Some(wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING),
        write_mask: wgpu::ColorWrites::ALL,
    }
}

fn primitive_state() -> wgpu::PrimitiveState {
    wgpu::PrimitiveState {
        topology: wgpu::PrimitiveTopology::TriangleList,
        front_face: wgpu::FrontFace::Cw,
        ..Default::default()
    }
}

fn multisample_state(antialiasing: Option<Antialiasing>) -> wgpu::MultisampleState {
    wgpu::MultisampleState {
        count: antialiasing.map(Antialiasing::sample_count).unwrap_or(1),
        mask: !0,
        alpha_to_coverage_enabled: false,
    }
}

#[derive(Debug, Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
#[repr(C)]
pub struct Uniforms {
    transform: [f32; 16],
    /// Uniform values must be 256-aligned;
    /// see: [`wgpu::Limits`] `min_uniform_buffer_offset_alignment`.
    _padding: [f32; 48],
}

impl Uniforms {
    pub fn new(transform: Transformation) -> Self {
        Self {
            transform: transform.into(),
            _padding: [0.0; 48],
        }
    }

    pub fn entry() -> wgpu::BindGroupLayoutEntry {
        wgpu::BindGroupLayoutEntry {
            binding: 0,
            visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
            ty: wgpu::BindingType::Buffer {
                ty: wgpu::BufferBindingType::Uniform,
                has_dynamic_offset: true,
                min_binding_size: wgpu::BufferSize::new(std::mem::size_of::<Self>() as u64),
            },
            count: None,
        }
    }

    pub fn min_size() -> Option<wgpu::BufferSize> {
        wgpu::BufferSize::new(std::mem::size_of::<Self>() as u64)
    }
}

/// Meshes made only of axis-aligned rectangles.
///
/// Their edges are snapped to the pixel grid like the ones of a quad (see [`nudge`]), when
/// [`CRISP`] is enabled.
mod crisp {
    use super::*;
    use crate::graphics::mesh::SolidVertex2D;

    const VERTICES: usize = 4;
    const INDICES: usize = 6;

    pub fn is_crisp(mesh: &Mesh) -> bool {
        let Mesh::Solid { buffers, .. } = mesh else {
            return false;
        };

        CRISP
            && buffers.vertices.len() / VERTICES == buffers.indices.len() / INDICES
            && buffers.vertices.len().is_multiple_of(VERTICES)
            && buffers.indices.len().is_multiple_of(INDICES)
            && buffers
                .vertices
                .as_chunks::<VERTICES>()
                .0
                .iter()
                .zip(buffers.indices.as_chunks::<INDICES>().0)
                .enumerate()
                .all(|(i, (vertices, indices))| {
                    is_rectangle(vertices, indices, (i * VERTICES) as u32)
                })
    }

    /// Returns whether `vertices` are the corners of a rectangle, in order, and `indices` the
    /// two triangles that fill it.
    fn is_rectangle(vertices: &[SolidVertex2D], indices: &[u32], first: u32) -> bool {
        let [[ax, ay], [bx, by], [cx, cy], [dx, dy]] =
            [0, 1, 2, 3].map(|i: usize| vertices[i].position);

        let corners = (ay == by && bx == cx && cy == dy && dx == ax)
            || (ax == bx && by == cy && cx == dx && dy == ay);

        // Each triangle uses three different corners, and they share one diagonal
        let used = |triangle: &[u32]| {
            triangle.iter().try_fold(0u8, |used, index| {
                let corner = index.checked_sub(first).filter(|corner| *corner < 4)?;
                Some(used | (1 << corner))
            })
        };

        corners
            && matches!(
                (used(&indices[..3]), used(&indices[3..])),
                (Some(0b0111), Some(0b1101))
                    | (Some(0b1101), Some(0b0111))
                    | (Some(0b1011), Some(0b1110))
                    | (Some(0b1110), Some(0b1011))
            )
    }

    /// Applies the `transformation` to the `vertices` of a mesh that [`is_crisp`], and snaps
    /// every rectangle to the pixel grid. None gets thinner than a pixel.
    pub fn snap(vertices: &[SolidVertex2D], transformation: Transformation) -> Vec<SolidVertex2D> {
        let round = |value: f32| (value + nudge::NUDGE).round();

        let edges = |a: f32, b: f32| {
            let (start, end) = (a.min(b), a.max(b));
            let snapped = round(start);

            if end > start {
                (start, snapped, round(end).max(snapped + 1.0))
            } else {
                (start, snapped, snapped)
            }
        };

        let mut snapped = Vec::with_capacity(vertices.len());

        for rectangle in vertices.as_chunks::<VERTICES>().0 {
            let corners = [0, 1, 2, 3].map(|i: usize| {
                let [x, y] = rectangle[i].position;
                Point::new(x, y) * transformation
            });

            // The first and the third corners are opposite
            let (left, snapped_left, snapped_right) = edges(corners[0].x, corners[2].x);
            let (top, snapped_top, snapped_bottom) = edges(corners[0].y, corners[2].y);

            for (vertex, corner) in rectangle.iter().zip(corners) {
                snapped.push(SolidVertex2D {
                    position: [
                        if corner.x == left {
                            snapped_left
                        } else {
                            snapped_right
                        },
                        if corner.y == top {
                            snapped_top
                        } else {
                            snapped_bottom
                        },
                    ],
                    color: vertex.color,
                });
            }
        }

        snapped
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use crate::graphics::color;
        use crate::graphics::mesh::Indexed;

        fn rectangles(rectangles: &[[f32; 4]]) -> Mesh {
            let mut vertices = Vec::new();
            let mut indices = Vec::new();

            for [x, y, width, height] in rectangles {
                let first = vertices.len() as u32;

                for position in [
                    [*x, *y],
                    [x + width, *y],
                    [x + width, y + height],
                    [*x, y + height],
                ] {
                    vertices.push(SolidVertex2D {
                        position,
                        color: color::pack(crate::core::Color::BLACK),
                    });
                }

                indices.extend([0, 1, 2, 0, 2, 3].map(|i| first + i));
            }

            Mesh::Solid {
                buffers: Indexed { vertices, indices },
                transformation: Transformation::IDENTITY,
                clip_bounds: Rectangle::INFINITE,
            }
        }

        fn positions(mesh: &Mesh, scale: f32) -> Vec<[f32; 2]> {
            let Mesh::Solid { buffers, .. } = mesh else {
                unreachable!()
            };

            snap(&buffers.vertices, Transformation::scale(scale))
                .into_iter()
                .map(|vertex| vertex.position)
                .collect()
        }

        #[test]
        fn only_rectangles_are_crisp() {
            let mut mesh = rectangles(&[[0.0, 0.0, 8.4, 18.0], [8.4, 0.0, 8.4, 18.0]]);
            assert_eq!(is_crisp(&mesh), CRISP);

            let Mesh::Solid { buffers, .. } = &mut mesh else {
                unreachable!()
            };
            buffers.vertices[5].position[1] += 1.0;
            assert!(!is_crisp(&mesh));
        }

        #[test]
        fn neighbours_share_the_snapped_edge() {
            let mesh = rectangles(&[[0.0, 0.0, 8.4, 18.0], [8.4, 0.0, 8.4, 18.0]]);
            let positions = positions(&mesh, 1.25);

            // 8.4 * 1.25 = 10.5
            assert_eq!(positions[1][0], 11.0);
            assert_eq!(positions[1], positions[4]);
        }

        #[test]
        fn a_thin_line_keeps_a_pixel() {
            let mesh = rectangles(&[[0.0, 0.6, 100.0, 0.5]]);
            let positions = positions(&mesh, 1.0);

            assert_eq!(positions[0][1], 1.0);
            assert_eq!(positions[2][1], 2.0);
        }
    }
}

mod solid {
    use crate::Buffer;
    use crate::graphics::Antialiasing;
    use crate::graphics::mesh;
    use crate::triangle;

    #[derive(Debug, Clone)]
    pub struct Pipeline {
        pub pipeline: wgpu::RenderPipeline,
        /// Draws straight to the target, with a single sample.
        pub direct: wgpu::RenderPipeline,
        pub constants_layout: wgpu::BindGroupLayout,
    }

    #[derive(Debug)]
    pub struct Layer {
        pub vertices: Buffer<mesh::SolidVertex2D>,
        pub uniforms: Buffer<triangle::Uniforms>,
        pub constants: wgpu::BindGroup,
    }

    impl Layer {
        pub fn new(device: &wgpu::Device, constants_layout: &wgpu::BindGroupLayout) -> Self {
            let vertices = Buffer::new(
                device,
                "iced_wgpu.triangle.solid.vertex_buffer",
                triangle::INITIAL_VERTEX_COUNT,
                wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
            );

            let uniforms = Buffer::new(
                device,
                "iced_wgpu.triangle.solid.uniforms",
                1,
                wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            );

            let constants = Self::bind_group(device, &uniforms.raw, constants_layout);

            Self {
                vertices,
                uniforms,
                constants,
            }
        }

        pub fn bind_group(
            device: &wgpu::Device,
            buffer: &wgpu::Buffer,
            layout: &wgpu::BindGroupLayout,
        ) -> wgpu::BindGroup {
            device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("iced_wgpu.triangle.solid.bind_group"),
                layout,
                entries: &[wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                        buffer,
                        offset: 0,
                        size: triangle::Uniforms::min_size(),
                    }),
                }],
            })
        }
    }

    impl Pipeline {
        pub fn new(
            device: &wgpu::Device,
            format: wgpu::TextureFormat,
            antialiasing: Option<Antialiasing>,
        ) -> Self {
            let constants_layout =
                device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                    label: Some("iced_wgpu.triangle.solid.bind_group_layout"),
                    entries: &[triangle::Uniforms::entry()],
                });

            let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some("iced_wgpu.triangle.solid.pipeline_layout"),
                bind_group_layouts: &[Some(&constants_layout)],
                immediate_size: 0,
            });

            let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some("iced_wgpu.triangle.solid.shader"),
                source: wgpu::ShaderSource::Wgsl(std::borrow::Cow::Borrowed(concat!(
                    include_str!("shader/triangle.wgsl"),
                    "\n",
                    include_str!("shader/triangle/solid.wgsl"),
                    "\n",
                    include_str!("shader/color.wgsl"),
                ))),
            });

            let pipeline = |antialiasing| {
                device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                    label: Some("iced_wgpu::triangle::solid pipeline"),
                    layout: Some(&layout),
                    vertex: wgpu::VertexState {
                        module: &shader,
                        entry_point: Some("solid_vs_main"),
                        buffers: &[Some(wgpu::VertexBufferLayout {
                            array_stride: std::mem::size_of::<mesh::SolidVertex2D>() as u64,
                            step_mode: wgpu::VertexStepMode::Vertex,
                            attributes: &wgpu::vertex_attr_array!(
                                // Position
                                0 => Float32x2,
                                // Color
                                1 => Float32x4,
                            ),
                        })],
                        compilation_options: wgpu::PipelineCompilationOptions::default(),
                    },
                    fragment: Some(wgpu::FragmentState {
                        module: &shader,
                        entry_point: Some("solid_fs_main"),
                        targets: &[Some(triangle::fragment_target(format))],
                        compilation_options: wgpu::PipelineCompilationOptions::default(),
                    }),
                    primitive: triangle::primitive_state(),
                    depth_stencil: None,
                    multisample: triangle::multisample_state(antialiasing),
                    multiview_mask: None,
                    cache: None,
                })
            };

            Self {
                pipeline: pipeline(antialiasing),
                direct: pipeline(None),
                constants_layout,
            }
        }
    }
}

mod gradient {
    use crate::Buffer;
    use crate::graphics::Antialiasing;
    use crate::graphics::mesh;
    use crate::triangle;

    #[derive(Debug, Clone)]
    pub struct Pipeline {
        pub pipeline: wgpu::RenderPipeline,
        pub constants_layout: wgpu::BindGroupLayout,
    }

    #[derive(Debug)]
    pub struct Layer {
        pub vertices: Buffer<mesh::GradientVertex2D>,
        pub uniforms: Buffer<triangle::Uniforms>,
        pub constants: wgpu::BindGroup,
    }

    impl Layer {
        pub fn new(device: &wgpu::Device, constants_layout: &wgpu::BindGroupLayout) -> Self {
            let vertices = Buffer::new(
                device,
                "iced_wgpu.triangle.gradient.vertex_buffer",
                triangle::INITIAL_VERTEX_COUNT,
                wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
            );

            let uniforms = Buffer::new(
                device,
                "iced_wgpu.triangle.gradient.uniforms",
                1,
                wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            );

            let constants = Self::bind_group(device, &uniforms.raw, constants_layout);

            Self {
                vertices,
                uniforms,
                constants,
            }
        }

        pub fn bind_group(
            device: &wgpu::Device,
            uniform_buffer: &wgpu::Buffer,
            layout: &wgpu::BindGroupLayout,
        ) -> wgpu::BindGroup {
            device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("iced_wgpu.triangle.gradient.bind_group"),
                layout,
                entries: &[wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                        buffer: uniform_buffer,
                        offset: 0,
                        size: triangle::Uniforms::min_size(),
                    }),
                }],
            })
        }
    }

    impl Pipeline {
        pub fn new(
            device: &wgpu::Device,
            format: wgpu::TextureFormat,
            antialiasing: Option<Antialiasing>,
        ) -> Self {
            let constants_layout =
                device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                    label: Some("iced_wgpu.triangle.gradient.bind_group_layout"),
                    entries: &[triangle::Uniforms::entry()],
                });

            let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some("iced_wgpu.triangle.gradient.pipeline_layout"),
                bind_group_layouts: &[Some(&constants_layout)],
                immediate_size: 0,
            });

            let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some("iced_wgpu.triangle.gradient.shader"),
                source: wgpu::ShaderSource::Wgsl(std::borrow::Cow::Borrowed(concat!(
                    include_str!("shader/triangle.wgsl"),
                    "\n",
                    include_str!("shader/triangle/gradient.wgsl"),
                    "\n",
                    include_str!("shader/color.wgsl"),
                    "\n",
                    include_str!("shader/color/linear_rgb.wgsl")
                ))),
            });

            let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some("iced_wgpu.triangle.gradient.pipeline"),
                layout: Some(&layout),
                vertex: wgpu::VertexState {
                    module: &shader,
                    entry_point: Some("gradient_vs_main"),
                    buffers: &[Some(wgpu::VertexBufferLayout {
                        array_stride: std::mem::size_of::<mesh::GradientVertex2D>() as u64,
                        step_mode: wgpu::VertexStepMode::Vertex,
                        attributes: &wgpu::vertex_attr_array!(
                            // Position
                            0 => Float32x2,
                            // Colors 1-2
                            1 => Uint32x4,
                            // Colors 3-4
                            2 => Uint32x4,
                            // Colors 5-6
                            3 => Uint32x4,
                            // Colors 7-8
                            4 => Uint32x4,
                            // Offsets
                            5 => Uint32x4,
                            // Direction
                            6 => Float32x4
                        ),
                    })],
                    compilation_options: wgpu::PipelineCompilationOptions::default(),
                },
                fragment: Some(wgpu::FragmentState {
                    module: &shader,
                    entry_point: Some("gradient_fs_main"),
                    targets: &[Some(triangle::fragment_target(format))],
                    compilation_options: wgpu::PipelineCompilationOptions::default(),
                }),
                primitive: triangle::primitive_state(),
                depth_stencil: None,
                multisample: triangle::multisample_state(antialiasing),
                multiview_mask: None,
                cache: None,
            });

            Self {
                pipeline,
                constants_layout,
            }
        }
    }
}
