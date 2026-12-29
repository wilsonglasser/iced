//! Keep track of the last frame presented.
use crate::core::renderer::Scale;
use crate::core::time::{Duration, Instant};
use crate::core::{Color, Rectangle, Size};
use crate::graphics::Viewport;
use crate::graphics::text;
use crate::layer;

/// A frame requested this soon after the previous one is always presented.
///
/// Presenting is what makes the application wait for the display. Without it,
/// an animation that asks for a new frame as soon as it is done with the last
/// one would spin the processor.
const BURST: Duration = Duration::from_millis(10);

/// A frame is presented at least this often while frames are being requested.
///
/// If the system ever drops what the window shows without a word, it does not
/// stay wrong for long.
const REFRESH: Duration = Duration::from_secs(1);

/// The last frame presented by a renderer.
///
/// Presenting a frame redraws the whole window. When nothing in it changed,
/// that work can be skipped: the window is already showing it.
#[derive(Debug, Default)]
pub struct Presented {
    frame: Option<Frame>,
    layers: layer::Stack,
    are_layers_kept: bool,
    resources: Resources,
    last_request: Option<Instant>,
}

/// The state of the resources that change what a frame looks like without
/// changing its layers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Resources {
    /// Loading a font can change the shape of any text.
    pub fonts: text::Version,
    /// An image is only visible once it has finished loading.
    pub images: usize,
}

#[derive(Debug)]
struct Frame {
    size: Size<u32>,
    scale: Scale,
    background_color: Color,
    at: Instant,
}

impl Presented {
    /// Returns true if the given frame is identical to the last one presented,
    /// and there is no need to present it.
    pub fn can_skip(
        &mut self,
        layers: &layer::Stack,
        viewport: &Viewport,
        background_color: Color,
        resources: Resources,
        now: Instant,
    ) -> bool {
        let is_burst = self
            .last_request
            .replace(now)
            .is_some_and(|last| now.saturating_duration_since(last) < BURST);

        let Some(frame) = &self.frame else {
            return false;
        };

        !is_burst
            && self.are_layers_kept
            && now.saturating_duration_since(frame.at) < REFRESH
            && frame.size == viewport.physical_size()
            && frame.scale == viewport.scale()
            && frame.background_color == background_color
            && self.resources == resources
            && is_same(&self.layers, layers)
    }

    /// Records that the current layers of the renderer were just presented.
    pub fn record(&mut self, viewport: &Viewport, background_color: Color, now: Instant) {
        self.frame = Some(Frame {
            size: viewport.physical_size(),
            scale: viewport.scale(),
            background_color,
            at: now,
        });
        self.last_request = Some(now);
    }

    /// Takes the layers that were just presented, if any, before they are reset.
    pub fn keep(&mut self, layers: &mut layer::Stack) {
        if self.frame.is_some() && !self.are_layers_kept {
            std::mem::swap(&mut self.layers, layers);
            self.are_layers_kept = true;
        }
    }

    /// Forgets the last frame before drawing a new one, releasing everything it
    /// was using.
    ///
    /// The [`Resources`] must be the ones available before drawing. If any
    /// arrives in the meantime, the new frame may have missed it.
    pub fn forget(&mut self, resources: Resources) {
        self.resources = resources;
        self.frame = None;
        self.are_layers_kept = false;
        self.layers.reset(Rectangle::INFINITE);
    }
}

fn is_same(a: &layer::Stack, b: &layer::Stack) -> bool {
    let mut a = a.iter().filter(|layer| !layer.is_empty());
    let mut b = b.iter().filter(|layer| !layer.is_empty());

    loop {
        match (a.next(), b.next()) {
            (Some(a), Some(b)) if a.is_same(b) => {}
            (None, None) => return true,
            _ => return false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::renderer::Quad;
    use crate::core::{Background, Point};
    use crate::graphics::Mesh;
    use crate::graphics::mesh;

    use std::sync::Arc;

    struct Window {
        layers: layer::Stack,
        presented: Presented,
        viewport: Viewport,
        background_color: Color,
        resources: Resources,
        now: Instant,
    }

    impl Window {
        fn new() -> Self {
            Self {
                layers: layer::Stack::new(),
                presented: Presented::default(),
                viewport: viewport(800, 1.0),
                background_color: Color::BLACK,
                resources: Resources::default(),
                now: Instant::now(),
            }
        }

        /// Draws a frame after some time, and returns whether it was presented.
        fn draw(&mut self, after: u64, draw: impl FnOnce(&mut layer::Stack)) -> bool {
            self.now += Duration::from_millis(after);

            self.presented.keep(&mut self.layers);
            self.layers.reset(Rectangle::with_size(Size::INFINITE));
            draw(&mut self.layers);
            self.layers.merge();

            if self.presented.can_skip(
                &self.layers,
                &self.viewport,
                self.background_color,
                self.resources,
                self.now,
            ) {
                return false;
            }

            self.presented.forget(self.resources);
            self.presented
                .record(&self.viewport, self.background_color, self.now);

            true
        }
    }

    fn viewport(width: u32, scale: f32) -> Viewport {
        Viewport::with_physical_size(
            Size::new(width, 600),
            Scale {
                window: 1.0,
                application: scale,
            },
        )
    }

    fn quad(x: f32, color: Color) -> impl Fn(&mut layer::Stack) {
        move |layers| {
            let (layer, transformation) = layers.current_mut();

            layer.draw_quad(
                Quad {
                    bounds: Rectangle::new(Point::new(x, 0.0), Size::new(10.0, 10.0)),
                    ..Quad::default()
                },
                Background::Color(color),
                transformation,
            );
        }
    }

    fn mesh(x: f32) -> Arc<[Mesh]> {
        Arc::from([Mesh::Solid {
            buffers: mesh::Indexed {
                vertices: vec![mesh::SolidVertex2D {
                    position: [x, 0.0],
                    color: crate::graphics::color::pack(Color::WHITE),
                }],
                indices: vec![0, 0, 0],
            },
            transformation: crate::core::Transformation::IDENTITY,
            clip_bounds: Rectangle::INFINITE,
        }])
    }

    #[test]
    fn identical_frames_are_skipped() {
        let mut window = Window::new();

        assert!(window.draw(100, quad(0.0, Color::WHITE)));
        assert!(!window.draw(100, quad(0.0, Color::WHITE)));
        assert!(!window.draw(100, quad(0.0, Color::WHITE)));
    }

    #[test]
    fn any_change_is_presented() {
        let mut window = Window::new();

        assert!(window.draw(100, quad(0.0, Color::WHITE)));
        assert!(window.draw(100, quad(1.0, Color::WHITE)));
        assert!(window.draw(100, quad(1.0, Color::BLACK)));
        assert!(window.draw(100, |_| {}));
        assert!(!window.draw(100, |_| {}));

        window.background_color = Color::WHITE;
        assert!(window.draw(100, |_| {}));

        window.viewport = viewport(801, 1.0);
        assert!(window.draw(100, |_| {}));

        window.viewport = viewport(801, 2.0);
        assert!(window.draw(100, |_| {}));

        window.resources.images += 1;
        assert!(window.draw(100, |_| {}));
        assert!(!window.draw(100, |_| {}));
    }

    #[test]
    fn a_change_after_a_skipped_frame_is_presented() {
        let mut window = Window::new();

        assert!(window.draw(100, quad(0.0, Color::WHITE)));
        assert!(!window.draw(100, quad(0.0, Color::WHITE)));
        assert!(window.draw(100, quad(1.0, Color::WHITE)));
        assert!(window.draw(100, quad(0.0, Color::WHITE)));
    }

    #[test]
    fn moving_a_layer_is_a_change() {
        let mut window = Window::new();

        let clip = |x| {
            move |layers: &mut layer::Stack| {
                layers.push_clip(Rectangle::new(Point::new(x, 0.0), Size::new(50.0, 50.0)));
                quad(20.0, Color::WHITE)(layers);
                layers.pop_clip();
            }
        };

        assert!(window.draw(100, clip(0.0)));
        assert!(!window.draw(100, clip(0.0)));
        assert!(window.draw(100, clip(5.0)));
    }

    #[test]
    fn cached_meshes_are_compared_by_content() {
        let mut window = Window::new();
        let mut cache = mesh::Cache::new(mesh(0.0));

        let draw = |cache: &mesh::Cache| {
            let cache = cache.clone();

            move |layers: &mut layer::Stack| {
                let (layer, transformation) = layers.current_mut();
                layer.draw_mesh_cache(cache, transformation);
            }
        };

        assert!(window.draw(100, draw(&cache)));
        assert!(!window.draw(100, draw(&cache)));

        cache.update(mesh(0.0));
        assert!(!window.draw(100, draw(&cache)));

        cache.update(mesh(1.0));
        assert!(window.draw(100, draw(&cache)));
    }

    #[test]
    fn a_burst_of_frames_still_waits_for_the_display() {
        let mut window = Window::new();

        assert!(window.draw(100, |_| {}));
        assert!(window.draw(1, |_| {}));
        assert!(window.draw(1, |_| {}));
        assert!(!window.draw(20, |_| {}));
        assert!(window.draw(1, |_| {}));
    }

    #[test]
    fn a_window_is_refreshed_from_time_to_time() {
        let mut window = Window::new();

        let presented = (0..40).filter(|_| window.draw(250, |_| {})).count();

        assert_eq!(presented, 10);
    }

    #[test]
    fn a_forgotten_frame_keeps_nothing_alive() {
        let mut window = Window::new();
        let meshes = mesh(0.0);
        let cache = mesh::Cache::new(meshes.clone());

        assert!(window.draw(100, |layers| {
            let (layer, transformation) = layers.current_mut();
            layer.draw_mesh_cache(cache, transformation);
        }));
        assert_eq!(Arc::strong_count(&meshes), 2);

        assert!(window.draw(100, |_| {}));
        assert_eq!(Arc::strong_count(&meshes), 1);
    }
}
