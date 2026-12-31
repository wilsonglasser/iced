//! Glyphs that go straight to the pixels of a frame.
//!
//! A glyph is an image in whole pixels that is only ever moved, so painting it
//! takes no path, no paint and no pass of the rasterizer: it is blended over
//! what is already in the buffer. A screen full of text is thousands of them.
use crate::core::Rectangle;

use std::sync::Arc;

/// The side of a tile of `vello_cpu`.
const TILE: i32 = 4;

/// A glyph on the screen, in physical pixels.
#[derive(Debug, Clone)]
pub struct Glyph {
    pub pixmap: Arc<vello_cpu::Pixmap>,
    /// Where the corner of the image goes.
    pub x: i32,
    pub y: i32,
    /// What shows of the image, on the screen.
    pub visible: Rectangle,
    pub opacity: f32,
}

impl Glyph {
    /// Draws the [`Glyph`] as one more image of a scene.
    pub fn draw(&self, renderer: &mut vello_cpu::RenderContext) {
        let position = vello_cpu::kurbo::Vec2::new(f64::from(self.x), f64::from(self.y));

        renderer.set_paint(vello_cpu::peniko::Brush::Image(
            vello_cpu::peniko::ImageBrush {
                image: vello_cpu::ImageSource::Pixmap(self.pixmap.clone()),
                sampler: vello_cpu::peniko::ImageSampler::new()
                    .with_alpha(self.opacity)
                    .with_quality(vello_cpu::peniko::ImageQuality::Low),
            },
        ));

        renderer.set_transform(vello_cpu::kurbo::Affine::translate(position));
        renderer.fill_rect(&(crate::into_rect(self.visible) - position));
        renderer.reset_transform();
    }

    /// Returns whether what shows of the [`Glyph`] ends between two pixels.
    ///
    /// Its edge has to be antialiased then, which [`blend`](Self::blend) does
    /// not do.
    pub fn is_cut_in_a_pixel(&self) -> bool {
        let Rectangle {
            x,
            y,
            width,
            height,
        } = self.visible;

        [x, y, width, height].iter().any(|n| n.fract() != 0.0)
    }

    /// Blends the [`Glyph`] over the pixels of the given areas, which may not
    /// overlap. The result is the one of [`draw`](Self::draw), to the bit.
    pub fn blend(&self, buffer: &mut [[u8; 4]], width: usize, areas: &[Area]) {
        let visible = Area {
            left: self.visible.x as i32,
            top: self.visible.y as i32,
            right: (self.visible.x + self.visible.width) as i32,
            bottom: (self.visible.y + self.visible.height) as i32,
        };

        // The tiles away from the edges, which `vello_cpu` rounds in another
        // way. The first and the last ones of a row always have an edge.
        let full = Area {
            left: tile(visible.left) + TILE,
            top: next_tile(visible.top),
            right: tile(visible.right),
            bottom: tile(visible.bottom),
        };

        let (image, _) = self.pixmap.data_as_u8_slice().as_chunks();
        let image_width = i32::from(self.pixmap.width());
        let opacity = (self.opacity.min(1.0) * 255.0 + 0.5) as u8;

        for area in areas {
            let Some(area) = visible.intersection(area) else {
                continue;
            };

            for y in area.top..area.bottom {
                let source = ((y - self.y) * image_width - self.x) as isize;
                let target = y as usize * width;

                let mut run = |left: i32, right: i32, blend: fn(&mut [[u8; 4]], &[[u8; 4]], u8)| {
                    if left < right {
                        let source = (source + left as isize) as usize;
                        let length = (right - left) as usize;

                        blend(
                            &mut buffer[target + left as usize..][..length],
                            &image[source..][..length],
                            opacity,
                        );
                    }
                };

                if y < full.top || y >= full.bottom || full.left >= full.right {
                    run(area.left, area.right, blend_edge);
                } else {
                    let left = full.left.clamp(area.left, area.right);
                    let right = full.right.clamp(left, area.right);

                    run(area.left, left, blend_edge);
                    run(left, right, blend_inside);
                    run(right, area.right, blend_edge);
                }
            }
        }
    }
}

fn tile(position: i32) -> i32 {
    position.div_euclid(TILE) * TILE
}

fn next_tile(position: i32) -> i32 {
    tile(position + TILE - 1)
}

/// The first and third channels of a pixel, with room above each to multiply
/// both at once.
const PAIR: u32 = 0x00ff_00ff;

/// Every channel of a pixel times `factor / 255`, rounded like `vello_cpu`.
#[inline(always)]
fn scale(pixel: u32, factor: u32) -> u32 {
    let even = (pixel & PAIR) * factor + PAIR;
    let odd = ((pixel >> 8) & PAIR) * factor + PAIR;

    ((even >> 8) & PAIR) | (odd & !PAIR)
}

/// Blends in a single step, as `vello_cpu` does where a shape has an edge.
///
/// No channel of a premultiplied pixel is over its alpha, so the sums fit.
#[inline(always)]
fn over_edge(target: u32, source: u32) -> u32 {
    let rest = 255 - (source >> 24);

    let add = |target: u32, source: u32| {
        (target * rest)
            .wrapping_add(source * 255)
            .wrapping_add(PAIR)
    };
    let even = add(target & PAIR, source & PAIR);
    let odd = add((target >> 8) & PAIR, (source >> 8) & PAIR);

    ((even >> 8) & PAIR) | (odd & !PAIR)
}

/// Scales what is behind and then adds, as `vello_cpu` does inside of a shape.
#[inline(always)]
fn over_inside(target: u32, source: u32) -> u32 {
    scale(target, 255 - (source >> 24)).wrapping_add(source)
}

fn blend_edge(target: &mut [[u8; 4]], source: &[[u8; 4]], opacity: u8) {
    blend(target, source, opacity, over_edge);
}

fn blend_inside(target: &mut [[u8; 4]], source: &[[u8; 4]], opacity: u8) {
    blend(target, source, opacity, over_inside);
}

#[inline(always)]
fn blend(target: &mut [[u8; 4]], source: &[[u8; 4]], opacity: u8, over: impl Fn(u32, u32) -> u32) {
    for (target, source) in target.iter_mut().zip(source) {
        let source = u32::from_le_bytes(*source);

        let source = if opacity == 255 {
            source
        } else {
            scale(source, u32::from(opacity))
        };

        *target = over(u32::from_le_bytes(*target), source).to_le_bytes();
    }
}

/// A rectangle of whole pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Area {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl Area {
    fn intersection(&self, other: &Self) -> Option<Self> {
        let area = Self {
            left: self.left.max(other.left),
            top: self.top.max(other.top),
            right: self.right.min(other.right),
            bottom: self.bottom.min(other.bottom),
        };

        (area.left < area.right && area.top < area.bottom).then_some(area)
    }

    /// The parts that are out of the other [`Area`].
    fn difference(self, other: &Self) -> impl Iterator<Item = Self> {
        let common = self.intersection(other);

        let parts = match common {
            None => [Some(self), None, None, None],
            Some(common) => [
                Some(Self {
                    bottom: common.top,
                    ..self
                }),
                Some(Self {
                    top: common.bottom,
                    ..self
                }),
                Some(Self {
                    left: self.left,
                    right: common.left,
                    ..common
                }),
                Some(Self {
                    left: common.right,
                    right: self.right,
                    ..common
                }),
            ],
        };

        parts
            .into_iter()
            .flatten()
            .filter(|area| area.left < area.right && area.top < area.bottom)
    }

    /// The same pixels in areas that do not overlap.
    pub fn apart(areas: impl IntoIterator<Item = Self>) -> Vec<Self> {
        let mut apart: Vec<Self> = Vec::new();

        for area in areas {
            let mut parts = vec![area];

            for other in &apart {
                parts = parts
                    .into_iter()
                    .flat_map(|part| part.difference(other))
                    .collect();
            }

            apart.append(&mut parts);
        }

        apart
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn area(left: i32, top: i32, right: i32, bottom: i32) -> Area {
        Area {
            left,
            top,
            right,
            bottom,
        }
    }

    #[test]
    fn areas_apart_hold_every_pixel_once() {
        let areas = [
            area(0, 0, 10, 10),
            area(5, 5, 15, 12),
            area(2, 2, 4, 4),
            area(-3, 6, 20, 8),
            area(30, 0, 32, 2),
        ];
        let apart = Area::apart(areas);

        let holds = |area: &Area, x, y| {
            x >= area.left && x < area.right && y >= area.top && y < area.bottom
        };

        for y in -5..20 {
            for x in -5..35 {
                let expected = usize::from(areas.iter().any(|area| holds(area, x, y)));
                let count = apart.iter().filter(|area| holds(area, x, y)).count();

                assert_eq!(count, expected, "at {x}, {y}");
            }
        }
    }
}
