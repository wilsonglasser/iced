#![allow(missing_docs)]
#![allow(dead_code)]

use iced_graphics as graphics;
use iced_graphics::core;

mod glyph;
mod layer;
mod text;

#[cfg(feature = "image")]
mod raster;

#[cfg(feature = "svg")]
mod vector;

#[cfg(feature = "geometry")]
mod geometry;

use crate::core::backend;
use crate::core::border;
use crate::core::gradient;
use crate::core::image;
use crate::core::renderer;
use crate::core::{
    Background, Color, Font, Gradient, Point, Rectangle, Size, Transformation, Vector,
};
use crate::graphics::compositor;
use crate::graphics::mesh;
use crate::graphics::text::{Editor, Paragraph};
use crate::graphics::{Shell, Text, Viewport};

use glyph::Glyph;

use std::collections::VecDeque;
use std::num::NonZeroU32;

const ACCURACY: f64 = 0.1;

pub struct Renderer {
    settings: renderer::Settings,
    layers: layer::Stack,
    text: text::Pipeline,
    #[cfg(feature = "image")]
    raster: raster::Pipeline,
    #[cfg(feature = "svg")]
    vector: vector::Pipeline,
    scale: Option<renderer::Scale>,
    /// The glyphs of the last scene that nothing is painted over, for
    /// [`blend_glyphs`](Self::blend_glyphs).
    glyphs: Vec<Glyph>,
    partial_frames: usize,
}

impl Renderer {
    /// How many partial frames in a row go without trimming the caches.
    const TRIM_INTERVAL: usize = 20;

    pub fn new(settings: renderer::Settings) -> Self {
        Self {
            settings,
            layers: layer::Stack::new(),
            text: text::Pipeline::new(),
            #[cfg(feature = "image")]
            raster: raster::Pipeline::new(),
            #[cfg(feature = "svg")]
            vector: vector::Pipeline::new(),
            scale: None,
            glyphs: Vec::new(),
            partial_frames: 0,
        }
    }

    pub fn layers(&mut self) -> &[layer::Layer] {
        self.layers.flush();
        self.layers.as_slice()
    }

    pub fn draw(
        &mut self,
        renderer: &mut vello_cpu::RenderContext,
        viewport: &Viewport,
        background_color: Color,
    ) {
        self.draw_damaged(renderer, viewport, background_color, &Damage::full());

        for glyph in self.glyphs.drain(..) {
            glyph.draw(renderer);
        }
    }

    /// Draws the given area of a frame, in logical pixels, into the buffer that
    /// holds the last one, the way it is done to present it.
    pub fn draw_to_buffer(
        &mut self,
        renderer: &mut vello_cpu::RenderContext,
        resources: &mut vello_cpu::Resources,
        viewport: &Viewport,
        background_color: Color,
        buffer: &mut [u8],
        damage: Rectangle,
    ) {
        let damage: Vec<_> = physical_damage(vec![damage], viewport).collect();

        draw_to_buffer(
            self,
            renderer,
            resources,
            viewport,
            background_color,
            buffer,
            &damage,
        );
    }

    /// Draws what may paint inside of the given [`Damage`], but for the glyphs
    /// that are over everything else: those are left for
    /// [`blend_glyphs`](Self::blend_glyphs), once the scene is rasterized.
    ///
    /// The caller is the one that clips the scene to it.
    fn draw_damaged(
        &mut self,
        renderer: &mut vello_cpu::RenderContext,
        viewport: &Viewport,
        background_color: Color,
        damage: &Damage,
    ) {
        use vello_cpu::kurbo::Shape;

        let scale = vello_cpu::kurbo::Affine::scale(f64::from(viewport.scale_factor()));

        // A single region clips each layer by itself
        let screen = damage
            .single_region()
            .unwrap_or(Rectangle::with_size(Size::new(
                viewport.physical_width() as f32,
                viewport.physical_height() as f32,
            )));

        renderer.reset_transform();
        renderer.set_paint(into_color(background_color));
        renderer.fill_rect(&into_rect(screen));

        self.layers.merge();

        self.glyphs.clear();

        let layers: Vec<_> = self
            .layers
            .iter()
            .filter_map(|layer| {
                // What the layer clip below covers, in physical pixels: an inner
                // clip that holds all of it changes nothing and is not pushed.
                let layer_clip = (layer.bounds * viewport.scale_factor()).intersection(&screen)?;

                if !damage.reaches(layer_clip) {
                    return None;
                }

                let start = self.glyphs.len();

                layout_text(
                    &mut self.text,
                    layer,
                    layer_clip,
                    viewport,
                    damage,
                    &mut self.glyphs,
                );

                Some((layer, layer_clip, start..self.glyphs.len()))
            })
            .collect();

        let is_covered = covered_glyphs(&self.glyphs, &layers, screen, viewport);

        for (layer, layer_clip, glyphs) in layers {
            renderer.reset_transform();
            renderer.push_clip_path(&into_rect(layer_clip).to_path(ACCURACY));
            renderer.set_transform(scale);

            for (quad, background) in &layer.quads {
                if !damage.reaches(layer::painted_bounds(quad) * viewport.scale_factor()) {
                    continue;
                }

                let shadow = quad.shadow;

                if shadow.color.a > 0.0 {
                    let bounds = into_rect(quad.bounds) + into_vec2(shadow.offset);

                    let border_radius = quad
                        .border
                        .radius
                        .top_left
                        .max(quad.border.radius.top_right)
                        .max(quad.border.radius.bottom_right)
                        .max(quad.border.radius.bottom_left);

                    renderer.set_paint(into_color(shadow.color));
                    renderer.fill_blurred_rounded_rect(&bounds, border_radius, shadow.blur_radius);
                }

                renderer.set_paint(into_background(background, quad.bounds));

                if quad.border.radius == border::Radius::default() {
                    renderer.fill_rect(&into_rect(quad.bounds));

                    if quad.border.width > 0.0 && quad.border.color.a > 0.0 {
                        renderer.set_paint(into_color(quad.border.color));
                        renderer.set_stroke(vello_cpu::kurbo::Stroke::new(f64::from(
                            quad.border.width,
                        )));

                        renderer
                            .stroke_rect(&into_rect(quad.bounds.shrink(quad.border.width / 2.0)));
                    }
                } else {
                    renderer.fill_path(&into_rounded_rect(quad.bounds, quad.border.radius));

                    if quad.border.width > 0.0 && quad.border.color.a > 0.0 {
                        renderer.set_paint(into_color(quad.border.color));
                        renderer.set_stroke(vello_cpu::kurbo::Stroke::new(f64::from(
                            quad.border.width,
                        )));

                        let border_rect = into_rounded_rect(
                            quad.bounds.shrink(quad.border.width / 2.0),
                            quad.border.radius,
                        );

                        renderer.stroke_path(&border_rect);
                    }
                }
            }

            renderer.reset_transform();

            #[cfg(feature = "geometry")]
            for group in &layer.primitives {
                use vello_cpu::kurbo;

                let Some(clip_bounds) = group.clip_bounds().intersection(&layer.bounds) else {
                    continue;
                };

                if !damage.reaches(clip_bounds * viewport.scale_factor()) {
                    continue;
                }

                let clipped = push_inner_clip(
                    renderer,
                    clip_bounds * Transformation::scale(viewport.scale_factor()),
                    layer_clip,
                );
                let origin = core::Vector::new(clip_bounds.x, clip_bounds.y);

                renderer.set_transform(
                    kurbo::Affine::scale(f64::from(viewport.scale_factor())).pre_translate(
                        kurbo::Vec2 {
                            x: f64::from(clip_bounds.x),
                            y: f64::from(clip_bounds.y),
                        },
                    ),
                );

                for primitive in group.as_slice() {
                    if !damage
                        .reaches((primitive.painted_bounds() + origin) * viewport.scale_factor())
                    {
                        continue;
                    }

                    match primitive {
                        geometry::Primitive::Fill { path, paint, rule } => {
                            renderer.set_paint(paint.clone());
                            renderer.set_fill_rule(*rule);
                            renderer.fill_path(path);
                        }
                        geometry::Primitive::Stroke {
                            path,
                            paint,
                            stroke,
                        } => {
                            renderer.set_paint(paint.clone());
                            renderer.set_stroke(stroke.clone());
                            renderer.stroke_path(path);
                        }
                    }
                }

                renderer.reset_transform();

                if clipped {
                    renderer.pop_clip();
                }
            }

            for image in &layer.images {
                if !damage.reaches(image.bounds().expand(1.0) * viewport.scale_factor()) {
                    continue;
                }

                match image {
                    #[cfg(feature = "image")]
                    iced_graphics::Image::Raster {
                        image,
                        bounds,
                        clip_bounds,
                    } => {
                        renderer.push_clip_path(&into_rounded_rect(
                            *clip_bounds * viewport.scale_factor(),
                            image.border_radius * viewport.scale_factor(),
                        ));

                        self.raster
                            .draw(image, *bounds, renderer, viewport.scale_factor());

                        renderer.pop_clip();
                    }
                    #[cfg(feature = "svg")]
                    iced_graphics::Image::Vector {
                        svg,
                        bounds,
                        clip_bounds,
                    } => {
                        let clipped = push_inner_clip(
                            renderer,
                            *clip_bounds * Transformation::scale(viewport.scale_factor()),
                            layer_clip,
                        );

                        self.vector
                            .draw(svg, *bounds, renderer, viewport.scale_factor());

                        if clipped {
                            renderer.pop_clip();
                        }
                    }
                    #[cfg(not(feature = "image"))]
                    iced_graphics::Image::Raster { .. } => {}
                    #[cfg(not(feature = "svg"))]
                    iced_graphics::Image::Vector { .. } => {}
                }
            }

            // Glyphs are cut to the clip one by one, as they are rectangles in
            // whole pixels. A clip in place would cost a pass for each of them.
            renderer.pop_clip();

            for i in glyphs {
                if is_covered[i] {
                    self.glyphs[i].draw(renderer);
                }
            }
        }

        let mut is_covered = is_covered.into_iter();
        self.glyphs
            .retain(|_| !is_covered.next().unwrap_or_default());

        // What a partial frame skips is still on the screen, so it stays cached
        // for a while.
        if !damage.is_full() && self.partial_frames < Self::TRIM_INTERVAL {
            self.partial_frames += 1;
            return;
        }

        self.partial_frames = 0;
        self.text.trim_cache();

        #[cfg(feature = "image")]
        self.raster.trim_cache();

        #[cfg(feature = "svg")]
        self.vector.trim_cache();
    }

    /// Blends the glyphs that the last scene left out over its pixels.
    fn blend_glyphs(&mut self, buffer: &mut [u8], viewport: &Viewport, damage: &Damage) {
        let (buffer, _) = buffer.as_chunks_mut();
        let areas = damage.areas(viewport);

        for glyph in self.glyphs.drain(..) {
            glyph.blend(buffer, viewport.physical_width() as usize, &areas);
        }
    }
}

/// Finds the glyphs that have to be drawn along with the rest of the scene,
/// because something is painted over them.
fn covered_glyphs(
    glyphs: &[Glyph],
    layers: &[(&layer::Layer, Rectangle, std::ops::Range<usize>)],
    screen: Rectangle,
    viewport: &Viewport,
) -> Vec<bool> {
    const MAX_COVERS: usize = 48;

    let mut is_covered = vec![false; glyphs.len()];
    let mut covers: Vec<Rectangle> = Vec::new();

    // From the front to the back
    for (layer, layer_clip, range) in layers.iter().rev() {
        for i in range.clone().rev() {
            let glyph = &glyphs[i];

            // One that is cut in a pixel has an edge to be antialiased
            let is_cut = glyph.is_cut_in_a_pixel();

            is_covered[i] = is_cut || covers.iter().any(|cover| cover.intersects(&glyph.visible));

            if is_covered[i] {
                covers.push(glyph.visible.expand(if is_cut { 1.0 } else { 0.0 }));
            }

            if covers.len() > MAX_COVERS {
                covers = graphics::damage::group(covers, screen).collect();
            }
        }

        if range.start == 0 {
            break;
        }

        covers.extend(layer.painted_areas().filter_map(|bounds| {
            (bounds * viewport.scale_factor())
                .expand(1.0)
                .intersection(layer_clip)
        }));

        if covers.len() > MAX_COVERS {
            covers = graphics::damage::group(covers, screen).collect();
        }
    }

    is_covered
}

/// Lays out the text of a [`Layer`](layer::Layer) that may show in the given
/// [`Damage`].
fn layout_text(
    pipeline: &mut text::Pipeline,
    layer: &layer::Layer,
    layer_clip: Rectangle,
    viewport: &Viewport,
    damage: &Damage,
    glyphs: &mut Vec<Glyph>,
) {
    for item in &layer.text {
        for text in item.as_slice() {
            if !damage.is_full()
                && let Some(bounds) = layer::ink_bounds(text)
                && !damage.reaches(bounds * item.transformation() * viewport.scale_factor())
            {
                continue;
            }

            match text {
                Text::Paragraph {
                    paragraph,
                    position,
                    color,
                    clip_bounds,
                    transformation,
                } => {
                    let transformation =
                        Transformation::scale(viewport.scale_factor()) * *transformation;

                    let Some(clip) = (*clip_bounds * transformation).intersection(&layer_clip)
                    else {
                        continue;
                    };

                    pipeline.draw_paragraph(
                        paragraph,
                        *position,
                        *color,
                        glyphs,
                        transformation,
                        clip,
                    );
                }
                Text::Editor {
                    editor,
                    position,
                    color,
                    clip_bounds,
                    transformation,
                } => {
                    let transformation =
                        Transformation::scale(viewport.scale_factor()) * *transformation;

                    let Some(clip) = (*clip_bounds * transformation).intersection(&layer_clip)
                    else {
                        continue;
                    };

                    pipeline.draw_editor(editor, *position, *color, glyphs, transformation, clip);
                }
                Text::Cached {
                    content,
                    bounds,
                    color,
                    size,
                    line_height,
                    font,
                    align_x,
                    align_y,
                    shaping,
                    wrapping,
                    ellipsis,
                    clip_bounds,
                } => {
                    let transformation =
                        Transformation::scale(viewport.scale_factor()) * item.transformation();

                    let Some(clip) = (*clip_bounds * transformation).intersection(&layer_clip)
                    else {
                        continue;
                    };

                    pipeline.draw_cached(
                        content,
                        *bounds,
                        *color,
                        *size,
                        *line_height,
                        *font,
                        *align_x,
                        *align_y,
                        *shaping,
                        *wrapping,
                        *ellipsis,
                        glyphs,
                        transformation,
                        clip,
                    );
                }
                Text::Raw {
                    raw,
                    transformation,
                } => {
                    let Some(buffer) = raw.buffer.upgrade() else {
                        continue;
                    };

                    let transformation =
                        Transformation::scale(viewport.scale_factor()) * *transformation;

                    let (width, height) = buffer.size();

                    let clip_bounds = Rectangle::new(
                        raw.position,
                        Size::new(
                            width.unwrap_or(layer.bounds.width),
                            height.unwrap_or(layer.bounds.height),
                        ),
                    );

                    let Some(clip) = (clip_bounds * transformation).intersection(&layer_clip)
                    else {
                        continue;
                    };

                    pipeline.draw_raw(
                        &buffer,
                        raw.position,
                        raw.color,
                        glyphs,
                        transformation,
                        clip,
                    );
                }
            }
        }
    }
}

/// The regions of the screen a frame repaints, in physical pixels.
struct Damage {
    /// `None` is all of it.
    regions: Option<Vec<Rectangle>>,
}

impl Damage {
    fn full() -> Self {
        Self { regions: None }
    }

    fn partial(regions: &[softbuffer::Rect], viewport: &Viewport) -> Self {
        let is_full = regions.iter().any(|region| {
            region.x == 0
                && region.y == 0
                && region.width.get() >= viewport.physical_width()
                && region.height.get() >= viewport.physical_height()
        });

        if is_full {
            return Self::full();
        }

        Self {
            regions: Some(
                regions
                    .iter()
                    .map(|region| Rectangle {
                        x: region.x as f32,
                        y: region.y as f32,
                        width: region.width.get() as f32,
                        height: region.height.get() as f32,
                    })
                    .collect(),
            ),
        }
    }

    fn is_full(&self) -> bool {
        self.regions.is_none()
    }

    /// The region, when there is only one.
    fn single_region(&self) -> Option<Rectangle> {
        match self.regions.as_deref() {
            Some([region]) => Some(*region),
            _ => None,
        }
    }

    /// The regions in whole pixels, without the ones that they share.
    fn areas(&self, viewport: &Viewport) -> Vec<glyph::Area> {
        let screen = Rectangle::with_size(Size::new(
            viewport.physical_width() as f32,
            viewport.physical_height() as f32,
        ));

        glyph::Area::apart(
            self.regions
                .as_deref()
                .unwrap_or(&[screen])
                .iter()
                .map(|region| glyph::Area {
                    left: region.x as i32,
                    top: region.y as i32,
                    right: (region.x + region.width) as i32,
                    bottom: (region.y + region.height) as i32,
                }),
        )
    }

    /// Returns whether something painted in the given bounds, in physical
    /// pixels, may show in the [`Damage`].
    fn reaches(&self, bounds: Rectangle) -> bool {
        let Some(regions) = &self.regions else {
            return true;
        };

        // Written so that bounds that are not a number are drawn
        !regions.iter().all(|region| {
            bounds.x - 1.0 > region.x + region.width
                || bounds.y - 1.0 > region.y + region.height
                || bounds.x + bounds.width + 1.0 < region.x
                || bounds.y + bounds.height + 1.0 < region.y
        })
    }
}

fn into_color(Color { r, g, b, a }: Color) -> vello_cpu::color::AlphaColor<vello_cpu::color::Srgb> {
    // `softbuffer` expects BGRA
    vello_cpu::color::AlphaColor::<vello_cpu::color::Srgb>::new([b, g, r, a])
}

fn into_background(background: &Background, bounds: Rectangle) -> vello_cpu::PaintType {
    match background {
        Background::Color(color) => vello_cpu::PaintType::Solid(into_color(*color)),
        Background::Gradient(gradient) => vello_cpu::PaintType::Gradient(match gradient {
            Gradient::Linear(gradient) => {
                let (start, end) = bounds.chord(gradient.angle);

                into_gradient(start, end, &gradient.stops)
            }
        }),
    }
}

fn into_gradient(
    start: Point,
    end: Point,
    stops: &[Option<gradient::ColorStop>],
) -> vello_cpu::peniko::Gradient {
    vello_cpu::peniko::Gradient {
        kind: vello_cpu::peniko::GradientKind::Linear(
            vello_cpu::peniko::LinearGradientPosition::new((start.x, start.y), (end.x, end.y)),
        ),
        stops: vello_cpu::peniko::ColorStops(
            stops
                .iter()
                .copied()
                .filter_map(|stop| {
                    let stop = stop?;

                    Some(vello_cpu::peniko::ColorStop {
                        offset: stop.offset,
                        color: vello_cpu::color::DynamicColor {
                            cs: vello_cpu::color::ColorSpaceTag::Srgb,
                            flags: vello_cpu::color::Flags::default(),
                            components: [stop.color.b, stop.color.g, stop.color.r, stop.color.a],
                        },
                    })
                })
                .collect(),
        ),
        ..vello_cpu::peniko::Gradient::default()
    }
}

fn into_rect(rectangle: Rectangle) -> vello_cpu::kurbo::Rect {
    vello_cpu::kurbo::Rect {
        x0: f64::from(rectangle.x),
        y0: f64::from(rectangle.y),
        x1: f64::from(rectangle.x + rectangle.width),
        y1: f64::from(rectangle.y + rectangle.height),
    }
}

fn into_point(point: Point) -> vello_cpu::kurbo::Point {
    vello_cpu::kurbo::Point::new(f64::from(point.x), f64::from(point.y))
}

fn into_vec2(vector: Vector) -> vello_cpu::kurbo::Vec2 {
    vello_cpu::kurbo::Vec2::new(f64::from(vector.x), f64::from(vector.y))
}

fn into_rounded_rect(rectangle: Rectangle, radius: border::Radius) -> vello_cpu::kurbo::BezPath {
    use vello_cpu::kurbo::Shape;

    into_rect(rectangle)
        .to_rounded_rect((
            f64::from(radius.top_left),
            f64::from(radius.top_right),
            f64::from(radius.bottom_right),
            f64::from(radius.bottom_left),
        ))
        .to_path(ACCURACY)
}

impl core::Renderer for Renderer {
    fn start_layer(&mut self, bounds: Rectangle) {
        self.layers.push_clip(bounds);
    }

    fn end_layer(&mut self) {
        self.layers.pop_clip();
    }

    fn start_transformation(&mut self, transformation: Transformation) {
        self.layers.push_transformation(transformation);
    }

    fn end_transformation(&mut self) {
        self.layers.pop_transformation();
    }

    fn fill_quad(&mut self, quad: renderer::Quad, background: impl Into<Background>) {
        let (layer, transformation) = self.layers.current_mut();
        layer.draw_quad(quad, background.into(), transformation);
    }

    fn allocate_image(
        &self,
        _handle: &image::Handle,
        _callback: impl FnOnce(Result<image::Allocation, image::Error>) + Send + 'static,
    ) {
        // TODO: Concurrency
        #[cfg(feature = "image")]
        _callback(self.raster.load(_handle));
    }

    fn hint(&mut self, scale: renderer::Scale) {
        self.scale = Some(scale);
    }

    fn scale(&self) -> Option<renderer::Scale> {
        self.scale
    }

    fn reset(&mut self, new_bounds: Rectangle) {
        self.layers.reset(new_bounds);
    }

    fn settings(&self) -> renderer::Settings {
        self.settings
    }
}

impl core::text::Renderer for Renderer {
    type Paragraph = Paragraph;
    type Editor = Editor;

    const ICON_FONT: Font = Font::new("Iced-Icons");
    const CHECKMARK_ICON: char = '\u{f00c}';
    const ARROW_DOWN_ICON: char = '\u{e800}';
    const ICED_LOGO: char = '\u{e801}';
    const SCROLL_UP_ICON: char = '\u{e802}';
    const SCROLL_DOWN_ICON: char = '\u{e803}';
    const SCROLL_LEFT_ICON: char = '\u{e804}';
    const SCROLL_RIGHT_ICON: char = '\u{e805}';

    fn fill_paragraph(
        &mut self,
        paragraph: &Self::Paragraph,
        position: core::Point,
        color: core::Color,
        clip_bounds: Rectangle,
    ) {
        let (layer, transformation) = self.layers.current_mut();
        layer.draw_paragraph(paragraph, position, color, clip_bounds, transformation);
    }

    fn fill_editor(
        &mut self,
        editor: &Self::Editor,
        position: core::Point,
        color: core::Color,
        clip_bounds: Rectangle,
    ) {
        let (layer, transformation) = self.layers.current_mut();
        layer.draw_editor(editor, position, color, clip_bounds, transformation);
    }

    fn fill_text(
        &mut self,
        text: core::Text<String>,
        position: core::Point,
        color: core::Color,
        clip_bounds: Rectangle,
    ) {
        let (layer, transformation) = self.layers.current_mut();
        layer.draw_text(text, position, color, clip_bounds, transformation);
    }
}

#[cfg(feature = "geometry")]
impl graphics::geometry::Renderer for Renderer {
    type Geometry = geometry::Geometry;
    type Frame = geometry::Frame;

    fn new_frame(&self, bounds: Rectangle) -> Self::Frame {
        geometry::Frame::new(bounds)
    }

    fn draw_geometry(&mut self, geometry: Self::Geometry) {
        pub use geometry::Geometry;

        let (layer, transformation) = self.layers.current_mut();

        match geometry {
            Geometry::Live {
                primitives,
                images,
                text,
                clip_bounds,
            } => {
                layer.draw_primitive_group(primitives, clip_bounds, transformation);

                for image in images {
                    layer.draw_image(image, transformation);
                }

                layer.draw_text_group(text, clip_bounds, transformation);
            }
            Geometry::Cache(cache) => {
                layer.draw_primitive_cache(cache.primitives, cache.clip_bounds, transformation);

                for image in cache.images.iter() {
                    layer.draw_image(image.clone(), transformation);
                }

                layer.draw_text_cache(cache.text, cache.clip_bounds, transformation);
            }
        }
    }
}

#[cfg(feature = "image")]
impl image::Renderer for Renderer {
    type Handle = image::Handle;

    fn load_image(&self, handle: &image::Handle) -> Result<image::Allocation, image::Error> {
        self.raster.load(handle)
    }

    fn measure_image(&self, handle: &image::Handle) -> Option<core::Size<u32>> {
        self.raster.dimensions(handle)
    }

    fn draw_image(&mut self, image: core::Image, bounds: Rectangle, clip_bounds: Rectangle) {
        let (layer, transformation) = self.layers.current_mut();
        layer.draw_raster(image, bounds, clip_bounds, transformation);
    }
}

#[cfg(feature = "svg")]
impl core::svg::Renderer for Renderer {
    fn measure_svg(&self, handle: &core::svg::Handle) -> core::Size<u32> {
        self.vector.viewport_dimensions(handle)
    }

    fn draw_svg(&mut self, svg: core::Svg, bounds: Rectangle, clip_bounds: Rectangle) {
        let (layer, transformation) = self.layers.current_mut();
        layer.draw_svg(svg, bounds, clip_bounds, transformation);
    }
}

impl mesh::Renderer for Renderer {
    fn draw_mesh(&mut self, _mesh: mesh::Mesh) {
        log::warn!("iced_vello_cpu does not support drawing meshes");
    }

    fn draw_mesh_cache(&mut self, _cache: mesh::Cache) {
        log::warn!("iced_vello_cpu does not support drawing meshes");
    }
}

impl compositor::Default for Renderer {
    type Compositor = Compositor;
}

pub struct Compositor {
    context: softbuffer::Context<Box<dyn compositor::Display>>,
    settings: backend::Settings,
}

#[derive(Debug, Clone)]
struct Frame {
    background: Color,
    layers: Vec<layer::Layer>,
}

impl Frame {
    fn damage(&self, layers: &[layer::Layer]) -> Vec<Rectangle> {
        graphics::damage::diff(
            &self.layers,
            layers,
            |layer| vec![layer.bounds],
            layer::Layer::damage,
        )
    }
}

pub struct Surface {
    window: softbuffer::Surface<Box<dyn compositor::Display>, Box<dyn compositor::Window>>,
    renderer: vello_cpu::RenderContext,
    resources: vello_cpu::Resources,
    frames: VecDeque<Frame>,
    max_age: u8,
}

impl graphics::Compositor for Compositor {
    type Renderer = Renderer;
    type Surface = Surface;

    async fn new(
        settings: backend::Settings,
        display: impl compositor::Display + Clone,
        _compatible_window: impl compositor::Window + Clone,
        _shell: Shell,
    ) -> Result<Self, backend::Error> {
        if !settings.backend.is_software() && !settings.backend.matches("vello-cpu") {
            return Err(backend::Error::GraphicsAdapterNotFound {
                backend: "vello-cpu",
                reason: backend::Reason::DidNotMatch {
                    preferred_backend: settings.backend,
                },
            });
        }

        #[allow(unsafe_code)]
        let context =
            softbuffer::Context::new(Box::new(display) as _).expect("Create softbuffer context");

        Ok(Self { context, settings })
    }

    fn create_renderer(&self, settings: renderer::Settings) -> Renderer {
        Renderer::new(settings)
    }

    fn create_surface(&mut self, window: impl compositor::Window + Clone) -> Self::Surface {
        let window = softbuffer::Surface::new(&self.context, Box::new(window.clone()) as _)
            .expect("Create softbuffer surface for window");

        Surface {
            window,
            renderer: vello_cpu::RenderContext::new(1, 1),
            resources: vello_cpu::Resources::new(),
            frames: VecDeque::new(),
            max_age: 0,
        }
    }

    fn configure_surface(&mut self, surface: &mut Self::Surface, width: u32, height: u32) {
        surface
            .window
            .resize(
                NonZeroU32::new(width).expect("Non-zero width"),
                NonZeroU32::new(height).expect("Non-zero height"),
            )
            .expect("Resize surface");

        surface.renderer = vello_cpu::RenderContext::new(width as u16, height as u16);

        // The back buffers are reallocated, so all frame history is invalid.
        surface.frames.clear();
        surface.max_age = 0;
    }

    fn information(&self) -> compositor::Information {
        compositor::Information {
            adapter: String::from("CPU"),
            backend: String::from("vello-cpu"),
        }
    }

    fn present(
        &mut self,
        renderer: &mut Self::Renderer,
        surface: &mut Self::Surface,
        viewport: &iced_graphics::Viewport,
        background_color: core::Color,
        on_pre_present: impl FnOnce(),
    ) -> Result<(), compositor::SurfaceError> {
        let mut buffer = surface
            .window
            .buffer_mut()
            .map_err(|_| compositor::SurfaceError::Lost)?;

        let age = buffer.age();

        let old_frame = {
            surface.max_age = surface.max_age.max(age);
            surface.frames.truncate(surface.max_age as usize);

            if age > 0 {
                surface.frames.get(age as usize - 1)
            } else {
                None
            }
        };

        let damage = old_frame
            .and_then(|last_frame| {
                (last_frame.background == background_color)
                    .then(|| last_frame.damage(renderer.layers()))
            })
            .unwrap_or_else(|| vec![Rectangle::with_size(viewport.logical_size())]);

        let buffer_damage = if damage.is_empty() {
            vec![]
        } else {
            physical_damage(damage, viewport).collect()
        };

        let screen_damage = if age <= 1 {
            None
        } else {
            let damage = surface
                .frames
                .front()
                .and_then(|current_frame| {
                    (current_frame.background == background_color)
                        .then(|| current_frame.damage(renderer.layers()))
                })
                .unwrap_or_else(|| vec![Rectangle::with_size(viewport.logical_size())]);

            Some(physical_damage(damage, viewport).collect())
        };

        if screen_damage.as_ref().unwrap_or(&buffer_damage).is_empty() {
            return Ok(());
        }

        surface.frames.push_front(Frame {
            background: background_color,
            layers: renderer.layers().to_vec(),
        });

        draw_to_buffer(
            renderer,
            &mut surface.renderer,
            &mut surface.resources,
            viewport,
            background_color,
            bytemuck::cast_slice_mut(&mut buffer),
            &buffer_damage,
        );

        on_pre_present();
        buffer
            .present_with_damage(&screen_damage.unwrap_or(buffer_damage))
            .map_err(|_| compositor::SurfaceError::Lost)
    }

    fn screenshot(
        &mut self,
        renderer: &mut Self::Renderer,
        viewport: &iced_graphics::Viewport,
        background_color: core::Color,
    ) -> Vec<u8> {
        screenshot(renderer, viewport, background_color)
    }
}

impl renderer::Headless for Renderer {
    async fn new(settings: renderer::Settings, backend: Option<&str>) -> Option<Self>
    where
        Self: Sized,
    {
        if backend.is_some_and(|backend| !["vello-cpu", "vello_cpu", "software"].contains(&backend))
        {
            return None;
        }

        Some(Self::new(settings))
    }

    fn name(&self) -> String {
        "vello_cpu".to_owned()
    }

    fn screenshot(
        &mut self,
        size: core::Size<u32>,
        scale_factor: f32,
        background_color: core::Color,
    ) -> Vec<u8> {
        screenshot(
            self,
            &Viewport::with_physical_size(
                size,
                renderer::Scale {
                    window: 1.0,
                    application: scale_factor,
                },
            ),
            background_color,
        )
    }
}

fn draw_to_buffer(
    renderer: &mut Renderer,
    vello: &mut vello_cpu::RenderContext,
    resources: &mut vello_cpu::Resources,
    viewport: &Viewport,
    background_color: Color,
    buffer: &mut [u8],
    damage: &[softbuffer::Rect],
) {
    use vello_cpu::kurbo::Shape;

    if damage.is_empty() {
        return;
    }

    vello.reset();

    // A translucent background would composite over the old buffer
    // contents (`SrcOver` target init), so clear the damaged regions
    // to transparent first.
    if background_color.a < 1.0 {
        let width = viewport.physical_width() as usize;

        for region in damage {
            for y in region.y..(region.y + u32::from(region.height)) {
                let pixel = (y as usize) * width + (region.x as usize);
                let start = pixel * 4;
                let end = start + (u32::from(region.width) as usize) * 4;
                buffer[start..end].fill(0);
            }
        }
    }

    let regions = damage;
    let damage = Damage::partial(regions, viewport);
    let is_clipped = !damage.is_full() && damage.single_region().is_none();

    if is_clipped {
        let mut clip = vello_cpu::kurbo::BezPath::new();

        for region in regions {
            clip.extend(
                vello_cpu::kurbo::Rect {
                    x0: f64::from(region.x),
                    y0: f64::from(region.y),
                    x1: f64::from(region.x + u32::from(region.width)),
                    y1: f64::from(region.y + u32::from(region.height)),
                }
                .to_path(ACCURACY),
            );
        }

        vello.push_clip_path(&clip);
    }

    renderer.draw_damaged(vello, viewport, background_color, &damage);

    if is_clipped {
        vello.pop_clip();
    }

    vello.flush();

    // Rasterizing reads and writes back every row it is given, whatever the
    // clip, so it is given only the ones that are damaged.
    let row_bytes = viewport.physical_width() as usize * 4;

    for rows in damaged_rows(regions) {
        let pixmap = vello_cpu::PixmapMut::new(
            viewport.physical_width() as u16,
            (rows.end - rows.start) as u16,
            &mut buffer[rows.start as usize * row_bytes..rows.end as usize * row_bytes],
        )
        .expect("Buffer size matches renderer dimensions");

        vello.render_with(
            pixmap,
            resources,
            vello_cpu::RasterizerSettings {
                target_init: vello_cpu::TargetInit::SrcOver,
                offset: (0, -(rows.start as i32)),
                ..Default::default()
            },
        );
    }

    renderer.blend_glyphs(buffer, viewport, &damage);
}

/// The rows of pixels that hold the damage, in order and apart.
fn damaged_rows(damage: &[softbuffer::Rect]) -> Vec<std::ops::Range<u32>> {
    /// Every pass goes over the whole scene again, so rows this close
    /// together share one.
    const GAP: u32 = 32;

    let mut rows: Vec<_> = damage
        .iter()
        .map(|region| region.y..region.y + region.height.get())
        .collect();

    rows.sort_by_key(|rows| rows.start);
    rows.dedup_by(|next, rows| {
        let is_close = next.start <= rows.end + GAP;

        if is_close {
            rows.end = rows.end.max(next.end);
        }

        is_close
    });

    rows
}

fn physical_damage(
    damage: Vec<Rectangle>,
    viewport: &Viewport,
) -> impl Iterator<Item = softbuffer::Rect> {
    let to_rect = |rectangle: Rectangle<u32>| {
        Some(softbuffer::Rect {
            x: rectangle.x,
            y: rectangle.y,
            width: NonZeroU32::new(rectangle.width)?,
            height: NonZeroU32::new(rectangle.height)?,
        })
    };

    graphics::damage::physical(
        graphics::damage::group(damage, Rectangle::with_size(viewport.logical_size())),
        viewport,
    )
    .filter_map(to_rect)
}

fn screenshot(renderer: &mut Renderer, viewport: &Viewport, background_color: Color) -> Vec<u8> {
    let mut vello = vello_cpu::RenderContext::new(
        viewport.physical_width() as u16,
        viewport.physical_height() as u16,
    );

    renderer.draw_damaged(&mut vello, viewport, background_color, &Damage::full());
    vello.flush();

    let mut screenshot =
        vec![0; (viewport.physical_width() * viewport.physical_height()) as usize * 4];

    let pixmap = vello_cpu::PixmapMut::new(
        viewport.physical_width() as u16,
        viewport.physical_height() as u16,
        &mut screenshot,
    )
    .expect("Screenshot buffer size matches viewport dimensions");

    vello.render(pixmap, &mut vello_cpu::Resources::new());
    renderer.blend_glyphs(&mut screenshot, viewport, &Damage::full());

    for i in 0..screenshot.len() / 4 {
        screenshot.swap(i * 4, i * 4 + 2);
    }

    screenshot
}

#[cfg(test)]
mod damage_clip {
    use super::*;
    use iced_graphics::core::Renderer as _;
    use iced_graphics::core::renderer::Quad;

    fn scene() -> Renderer {
        let mut renderer = Renderer::new(renderer::Settings::default());

        renderer.start_layer(Rectangle {
            x: 0.0,
            y: 0.0,
            width: 100.0,
            height: 100.0,
        });

        // Red quad, top-left.
        renderer.fill_quad(
            Quad {
                bounds: Rectangle {
                    x: 10.0,
                    y: 10.0,
                    width: 30.0,
                    height: 30.0,
                },
                ..Default::default()
            },
            Background::Color(Color::from_rgb(1.0, 0.0, 0.0)),
        );

        // Green quad, bottom-right.
        renderer.fill_quad(
            Quad {
                bounds: Rectangle {
                    x: 60.0,
                    y: 60.0,
                    width: 30.0,
                    height: 30.0,
                },
                ..Default::default()
            },
            Background::Color(Color::from_rgb(0.0, 1.0, 0.0)),
        );

        renderer.end_layer();
        renderer
    }

    fn pixel(buffer: &[u8], width: u32, x: u32, y: u32) -> [u8; 4] {
        let i = ((y * width + x) as usize) * 4;
        [buffer[i], buffer[i + 1], buffer[i + 2], buffer[i + 3]]
    }

    fn assert_incremental(scale: f32, background: Color) {
        let physical = (100.0 * scale) as u32;
        let viewport = Viewport::with_physical_size(
            Size::new(physical, physical),
            renderer::Scale {
                window: 1.0,
                application: scale,
            },
        );

        let mut vello = vello_cpu::RenderContext::new(physical as u16, physical as u16);

        // Full render (ground truth).
        let mut full = vec![0; (physical * physical) as usize * 4];
        draw_to_buffer(
            &mut scene(),
            &mut vello,
            &mut vello_cpu::Resources::new(),
            &viewport,
            background,
            &mut full,
            &full_damage(&viewport),
        );

        // Back buffer holding a distinct previous frame.
        let mut back = vec![0; (physical * physical) as usize * 4];
        for chunk in back.as_chunks_mut::<4>().0 {
            *chunk = [0, 0, 255, 255];
        }

        // Incrementally render the region around the red quad. The damage is
        // specified in logical coordinates and converted to the physical rects
        // that `draw_to_buffer` clips to (via the same helper `present()` uses).
        let damage = vec![Rectangle {
            x: 5.0,
            y: 5.0,
            width: 50.0,
            height: 50.0,
        }];
        let regions: Vec<_> = physical_damage(damage, &viewport).collect();

        draw_to_buffer(
            &mut scene(),
            &mut vello,
            &mut vello_cpu::Resources::new(),
            &viewport,
            background,
            &mut back,
            &regions,
        );

        // Sample points, in physical coordinates.
        let red_center = (30.0 * scale) as u32; // inside the red quad
        let background_point = (8.0 * scale) as u32; // inside the clip, plain background
        let green_center = (75.0 * scale) as u32; // inside the green quad

        // The damaged region matches a full render.
        assert_eq!(
            pixel(&back, physical, red_center, red_center),
            pixel(&full, physical, red_center, red_center)
        );
        assert_eq!(
            pixel(&back, physical, background_point, background_point),
            pixel(&full, physical, background_point, background_point)
        );

        // The undamaged region (green quad) keeps the previous content.
        assert_eq!(
            pixel(&back, physical, green_center, green_center),
            [0, 0, 255, 255]
        );
    }

    #[test]
    fn incremental_render_preserves_undamaged_pixels() {
        let background = Color::from_rgb(0.1, 0.1, 0.1);
        assert_incremental(1.0, background);
        assert_incremental(2.0, background);
    }

    #[test]
    fn incremental_render_with_translucent_background() {
        // The damaged regions are cleared to transparent before the
        // translucent background composites over them, so the old buffer
        // contents must not bleed through.
        let background = Color::from_rgba(0.1, 0.1, 0.1, 0.5);
        assert_incremental(1.0, background);
        assert_incremental(2.0, background);
    }

    #[test]
    fn translucent_background_full_render_clears_old_contents() {
        // A full-viewport render with a translucent background clears the
        // damaged regions to transparent first, so the old buffer contents
        // must not bleed through.
        let physical = 100u32;
        let viewport = Viewport::with_physical_size(
            Size::new(physical, physical),
            renderer::Scale {
                window: 1.0,
                application: 1.0,
            },
        );
        let background = Color::from_rgba(0.1, 0.1, 0.1, 0.5);

        let mut vello = vello_cpu::RenderContext::new(physical as u16, physical as u16);

        // Ground truth: a full render into a fresh (zeroed) buffer.
        let mut full = vec![0; (physical * physical) as usize * 4];
        draw_to_buffer(
            &mut scene(),
            &mut vello,
            &mut vello_cpu::Resources::new(),
            &viewport,
            background,
            &mut full,
            &full_damage(&viewport),
        );

        // Back buffer holding a distinct, opaque previous frame.
        let mut back = vec![0; (physical * physical) as usize * 4];
        for chunk in back.as_chunks_mut::<4>().0 {
            *chunk = [0, 0, 255, 255];
        }

        // Render the same scene in full over the stale back buffer.
        draw_to_buffer(
            &mut scene(),
            &mut vello,
            &mut vello_cpu::Resources::new(),
            &viewport,
            background,
            &mut back,
            &full_damage(&viewport),
        );

        // A plain background point must match the clean full render, i.e. the
        // stale opaque contents were cleared rather than blended through.
        let background_point = 8u32;
        assert_eq!(
            pixel(&back, physical, background_point, background_point),
            pixel(&full, physical, background_point, background_point),
        );
    }

    #[test]
    fn empty_damage_is_a_no_op() {
        // An empty damage list must leave the buffer untouched, as
        // `Compositor::present` relies on it to skip re-rendering a buffer
        // that already holds the current scene
        let physical = 100u32;
        let viewport = Viewport::with_physical_size(
            Size::new(physical, physical),
            renderer::Scale {
                window: 1.0,
                application: 1.0,
            },
        );

        let mut vello = vello_cpu::RenderContext::new(physical as u16, physical as u16);
        let mut buffer = vec![0; (physical * physical) as usize * 4];
        for chunk in buffer.as_chunks_mut::<4>().0 {
            *chunk = [9, 9, 9, 255];
        }

        draw_to_buffer(
            &mut scene(),
            &mut vello,
            &mut vello_cpu::Resources::new(),
            &viewport,
            Color::from_rgb(0.1, 0.1, 0.1),
            &mut buffer,
            &[],
        );

        // The buffer is untouched.
        assert_eq!(pixel(&buffer, physical, 0, 0), [9, 9, 9, 255]);
        assert_eq!(pixel(&buffer, physical, 50, 50), [9, 9, 9, 255]);
    }

    #[test]
    fn physical_damage_scales_clamps_and_drops() {
        // 100x100 physical at scale 2.0 => 50x50 logical.
        let viewport = Viewport::with_physical_size(
            Size::new(100, 100),
            renderer::Scale {
                window: 1.0,
                application: 2.0,
            },
        );

        fn as_tuple(rects: impl Iterator<Item = softbuffer::Rect>) -> Vec<(u32, u32, u32, u32)> {
            rects
                .map(|r| (r.x, r.y, r.width.get(), r.height.get()))
                .collect()
        }

        // Scaled then expanded by the 2px margin: (10,10,20,20)*2 = (20,20,40,40),
        // expanded to (18,18,44,44).
        let damage = vec![Rectangle {
            x: 10.0,
            y: 10.0,
            width: 20.0,
            height: 20.0,
        }];
        assert_eq!(
            as_tuple(physical_damage(damage, &viewport)),
            vec![(18, 18, 44, 44)]
        );

        // Clamped at the top-left (the expand pushes it negative; the clipped
        // part is dropped, so the width shrinks accordingly).
        let damage = vec![Rectangle {
            x: 0.0,
            y: 0.0,
            width: 5.0,
            height: 5.0,
        }];
        assert_eq!(
            as_tuple(physical_damage(damage, &viewport)),
            vec![(0, 0, 12, 12)]
        );

        // Clamped at the bottom-right (extends past the viewport).
        let damage = vec![Rectangle {
            x: 45.0,
            y: 45.0,
            width: 20.0,
            height: 20.0,
        }];
        assert_eq!(
            as_tuple(physical_damage(damage, &viewport)),
            vec![(88, 88, 12, 12)]
        );

        // Entirely outside the viewport => dropped (zero area after clamping).
        let damage = vec![Rectangle {
            x: 55.0,
            y: 55.0,
            width: 10.0,
            height: 10.0,
        }];
        assert_eq!(physical_damage(damage, &viewport).count(), 0);
    }
}

#[cfg(test)]
mod shadow {
    use super::*;
    use iced_graphics::core::Renderer as _;
    use iced_graphics::core::renderer::Quad;

    fn shadowed_scene() -> Renderer {
        let mut renderer = Renderer::new(renderer::Settings::default());

        renderer.start_layer(Rectangle {
            x: 0.0,
            y: 0.0,
            width: 100.0,
            height: 100.0,
        });

        renderer.fill_quad(
            Quad {
                bounds: Rectangle {
                    x: 10.0,
                    y: 10.0,
                    width: 20.0,
                    height: 20.0,
                },
                shadow: core::Shadow {
                    color: Color::from_rgba(0.0, 0.0, 0.0, 0.8),
                    offset: core::Vector::new(5.0, 5.0),
                    blur_radius: 4.0,
                },
                ..Default::default()
            },
            Background::Color(Color::from_rgb(1.0, 1.0, 1.0)),
        );

        renderer.end_layer();
        renderer
    }

    fn pixel(buffer: &[u8], width: u32, x: u32, y: u32) -> [u8; 4] {
        let i = ((y * width + x) as usize) * 4;
        [buffer[i], buffer[i + 1], buffer[i + 2], buffer[i + 3]]
    }

    fn assert_shadow(scale: f32) {
        let physical = (100.0 * scale) as u32;
        let viewport = Viewport::with_physical_size(
            Size::new(physical, physical),
            renderer::Scale {
                window: 1.0,
                application: scale,
            },
        );
        let background = Color::from_rgb(0.1, 0.1, 0.1);

        let mut vello = vello_cpu::RenderContext::new(physical as u16, physical as u16);
        let mut buffer = vec![0; (physical * physical) as usize * 4];

        draw_to_buffer(
            &mut shadowed_scene(),
            &mut vello,
            &mut vello_cpu::Resources::new(),
            &viewport,
            background,
            &mut buffer,
            &full_damage(&viewport),
        );

        let at = |x: f32, y: f32| pixel(&buffer, physical, (x * scale) as u32, (y * scale) as u32);

        // The quad is drawn on top of its shadow.
        assert!(at(20.0, 20.0)[0] > 200);

        // The shadow extends past the quad, offset towards the bottom-right.
        let background_pixel = at(3.0, 8.0);
        let shadow_pixel = at(37.0, 37.0);
        assert!(shadow_pixel[0] < background_pixel[0]);

        // Far away from the shadow, the background is untouched.
        assert_eq!(at(90.0, 90.0), background_pixel);
    }

    #[test]
    fn shadow_is_rendered() {
        assert_shadow(1.0);
        assert_shadow(2.0);
    }
}

#[cfg(test)]
fn full_damage(viewport: &Viewport) -> Vec<softbuffer::Rect> {
    physical_damage(
        vec![Rectangle::with_size(viewport.logical_size())],
        viewport,
    )
    .collect()
}

/// Pushes `clip` (physical pixels) unless it holds all of `layer_clip`,
/// the clip already in place for the layer: intersecting with it would
/// change no pixel, and every push costs a clip pass (a flush of the
/// queued batch with `multithreading`). Returns whether it pushed, so the
/// caller pops only then.
fn push_inner_clip(
    renderer: &mut vello_cpu::RenderContext,
    clip: Rectangle,
    layer_clip: Rectangle,
) -> bool {
    use vello_cpu::kurbo::Shape;

    if layer_clip.is_within(&clip) {
        return false;
    }

    renderer.push_clip_path(&into_rect(clip).to_path(ACCURACY));

    true
}

/// Partial frames against whole ones: whatever a frame changes, the buffer has
/// to end up as if everything had been painted again.
#[cfg(all(test, feature = "geometry"))]
mod partial_frames {
    use super::*;
    use crate::geometry::Geometry;
    use iced_graphics::cache::{self, Cached as _};
    use iced_graphics::core::renderer::{Quad, Renderer as _};
    use iced_graphics::core::text::Renderer as _;
    use iced_graphics::core::{Font, Pixels, Shadow, Vector};
    use iced_graphics::geometry::frame::Backend as _;
    use iced_graphics::geometry::{self as canvas, Renderer as _};

    const WIDTH: f32 = 400.0;
    const HEIGHT: f32 = 240.0;
    const ROWS: usize = 12;

    struct Random(u64);

    impl Random {
        fn below(&mut self, limit: usize) -> usize {
            self.0 = self
                .0
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);

            (self.0 >> 33) as usize % limit
        }
    }

    /// A terminal in a window: runs of text over some cells with a background,
    /// and a floating card with a shadow.
    #[derive(Clone)]
    struct Screen {
        rows: Vec<Vec<(&'static str, usize)>>,
        cells: Vec<(usize, usize)>,
        card: Option<f32>,
    }

    impl Screen {
        const WORDS: [&'static str; 8] = [
            "jj ff",
            "cargo test",
            "W",
            "\u{4f60}\u{597d}",
            "\u{25a0}",
            "A\u{30a}\u{323}g",
            "one\ntwo",
            "_|_",
        ];

        fn change(&mut self, random: &mut Random) {
            match random.below(6) {
                0 => self.rows.rotate_left(1),
                1 => self.card = (random.below(2) == 0).then(|| random.below(200) as f32),
                2 => self.cells.push((random.below(20), random.below(ROWS))),
                3 if !self.cells.is_empty() => {
                    let _ = self.cells.remove(random.below(self.cells.len()));
                }
                4 => {
                    let row = random.below(ROWS);
                    let _ = self.rows[row].pop();
                }
                _ => {
                    let row = random.below(ROWS);
                    let at = random.below(self.rows[row].len() + 1);
                    let run = (Self::WORDS[random.below(8)], random.below(3));

                    self.rows[row].insert(at, run);
                    self.rows[row].truncate(6);
                }
            }
        }

        fn draw(&self, renderer: &mut Renderer, is_cached: bool) {
            let bounds = Rectangle::with_size(Size::new(WIDTH, HEIGHT));
            let colors = [
                Color::WHITE,
                Color::from_rgb(0.9, 0.3, 0.2),
                Color::from_rgba(0.6, 0.8, 1.0, 0.45),
            ];

            renderer.reset(bounds);
            renderer.start_layer(bounds);

            let mut frame = renderer.new_frame(bounds.shrink(7.0));

            for (column, row) in &self.cells {
                frame.fill_rectangle(
                    Point::new(*column as f32 * 19.3, *row as f32 * 18.0),
                    Size::new(19.3, 18.0),
                    Color::from_rgb(0.1, 0.4, 0.5),
                );
            }

            for (row, runs) in self.rows.iter().enumerate() {
                for (i, (word, color)) in runs.iter().enumerate() {
                    frame.fill_text(canvas::Text {
                        content: (*word).to_owned(),
                        position: Point::new(i as f32 * 62.0, row as f32 * 18.0),
                        color: colors[*color],
                        size: Pixels(14.0),
                        font: Font::MONOSPACE,
                        ..canvas::Text::default()
                    });
                }
            }

            // Like a canvas that redraws its cache, or one that has none
            let geometry = if is_cached {
                let cache = frame.into_geometry().cache(cache::Group::unique(), None);

                Geometry::load(&cache)
            } else {
                frame.into_geometry()
            };

            renderer.draw_geometry(geometry);
            renderer.end_layer();

            if let Some(x) = self.card {
                renderer.start_layer(bounds);
                renderer.fill_quad(
                    Quad {
                        bounds: Rectangle::new(Point::new(x, 60.0), Size::new(120.0, 70.0)),
                        border: iced_graphics::core::border::rounded(9),
                        shadow: Shadow {
                            color: Color::from_rgba(0.0, 0.0, 0.0, 0.6),
                            offset: Vector::new(3.0, 5.0),
                            blur_radius: 11.0,
                        },
                        ..Quad::default()
                    },
                    Background::Color(Color::from_rgb(0.2, 0.2, 0.3)),
                );
                renderer.fill_text(
                    core::Text {
                        content: String::from("Close the tab?"),
                        bounds: Size::new(100.0, 40.0),
                        size: Pixels(13.0),
                        line_height: core::text::LineHeight::default(),
                        font: Font::DEFAULT,
                        align_x: core::text::Alignment::default(),
                        align_y: core::alignment::Vertical::Top,
                        shaping: core::text::Shaping::default(),
                        wrapping: core::text::Wrapping::default(),
                        ellipsis: core::text::Ellipsis::default(),
                        hint_factor: None,
                    },
                    Point::new(x + 10.0, 66.0),
                    Color::WHITE,
                    bounds,
                );
                renderer.end_layer();
            }
        }
    }

    fn assert_partial_frames(scale: f32, is_cached: bool) {
        let physical = Size::new((WIDTH * scale) as u32, (HEIGHT * scale) as u32);
        let viewport = Viewport::with_physical_size(
            physical,
            renderer::Scale {
                window: 1.0,
                application: scale,
            },
        );
        let background = Color::from_rgb(0.07, 0.08, 0.1);
        let size = (physical.width * physical.height) as usize * 4;

        let mut random = Random(7);
        let mut renderer = Renderer::new(renderer::Settings::default());
        let mut vello =
            vello_cpu::RenderContext::new(physical.width as u16, physical.height as u16);
        let mut resources = vello_cpu::Resources::new();

        let mut screen = Screen {
            rows: vec![vec![("cargo test", 0), ("jj ff", 1)]; ROWS],
            cells: vec![(3, 4), (4, 4)],
            card: None,
        };
        let mut buffer = vec![0; size];
        let mut previous: Option<Frame> = None;
        let mut partial = 0;

        for i in 0..300 {
            for _ in 0..random.below(3) {
                screen.change(&mut random);
            }

            screen.draw(&mut renderer, is_cached);

            let regions: Vec<_> = previous
                .as_ref()
                .map(|previous| {
                    physical_damage(previous.damage(renderer.layers()), &viewport).collect()
                })
                .unwrap_or_else(|| full_damage(&viewport));

            if !Damage::partial(&regions, &viewport).is_full() {
                partial += 1;
            }

            previous = Some(Frame {
                background,
                layers: renderer.layers().to_vec(),
            });

            draw_to_buffer(
                &mut renderer,
                &mut vello,
                &mut resources,
                &viewport,
                background,
                &mut buffer,
                &regions,
            );

            let mut whole = vec![0; size];
            draw_to_buffer(
                &mut renderer,
                &mut vello,
                &mut resources,
                &viewport,
                background,
                &mut whole,
                &full_damage(&viewport),
            );

            // Rounding while blending may be off by one
            let wrong = buffer
                .iter()
                .zip(&whole)
                .position(|(a, b)| a.abs_diff(*b) > 1)
                .map(|at| {
                    (
                        at / 4 % physical.width as usize,
                        at / 4 / physical.width as usize,
                    )
                });

            assert_eq!(
                wrong, None,
                "frame {i} at scale {scale}, damage {regions:?}"
            );
        }

        assert!(partial > 200, "only {partial} partial frames");
    }

    /// The glyphs that are blended over the frame against the same ones drawn
    /// by the rasterizer: not a bit may change.
    #[test]
    fn blended_glyphs_match_rasterized_ones() {
        let background = Color::from_rgb(0.07, 0.08, 0.1);
        let mut random = Random(11);
        let mut renderer = Renderer::new(renderer::Settings::default());
        let mut screen = Screen {
            rows: vec![vec![("cargo test", 0), ("jj ff", 1)]; ROWS],
            cells: vec![(3, 4), (4, 4)],
            card: None,
        };

        for i in 0..40 {
            for _ in 0..4 {
                screen.change(&mut random);
            }

            let viewport = Viewport::with_physical_size(
                Size::new(WIDTH as u32, HEIGHT as u32),
                renderer::Scale {
                    window: 1.0,
                    application: [1.0, 1.1, 1.25, 1.5][i % 4],
                },
            );

            screen.draw(&mut renderer, i % 3 == 0);

            let blended = screenshot(&mut renderer, &viewport, background);

            let mut vello = vello_cpu::RenderContext::new(WIDTH as u16, HEIGHT as u16);
            let mut rasterized = vello_cpu::Pixmap::new(WIDTH as u16, HEIGHT as u16);

            renderer.draw(&mut vello, &viewport, background);
            vello.flush();
            vello.render(rasterized.as_mut(), &mut vello_cpu::Resources::new());

            let different = rasterized
                .data()
                .iter()
                .zip(blended.as_chunks::<4>().0)
                .filter(|(pixel, blended)| [pixel.b, pixel.g, pixel.r, pixel.a] != **blended)
                .count();

            assert_eq!(different, 0, "pixels in frame {i}");
        }
    }

    #[test]
    fn partial_frames_match_whole_ones() {
        for scale in [1.0, 1.25, 2.0] {
            assert_partial_frames(scale, false);
            assert_partial_frames(scale, true);
        }
    }

    #[test]
    fn only_damaged_rows_are_rasterized() {
        let rect = |y: u32, height: u32| softbuffer::Rect {
            x: 0,
            y,
            width: NonZeroU32::MIN,
            height: NonZeroU32::new(height).expect("Non-zero height"),
        };

        assert_eq!(
            damaged_rows(&[rect(500, 20), rect(0, 100), rect(10, 5), rect(110, 10)]),
            vec![0..120, 500..520]
        );
    }
}
