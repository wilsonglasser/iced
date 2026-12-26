//! Terminal-shaped software rendering benchmark, ported from the fork's
//! `tiny_skia` bench when upstream replaced `tiny_skia` with `vello_cpu`.
//!
//! Reproduces the frame an embedded terminal pane (a `canvas` widget)
//! produces on every output batch: a full-window layer with per-row
//! background quads plus a few text runs per row, rendered whole (full
//! damage). The workloads:
//!
//! - "scrolling": every row's content changes every frame (build log
//!   at full speed), so text shaping runs cold each frame.
//! - "static": content is stable (idle screen redraw), so the text
//!   cache is hot and raster + clip costs dominate.
//! - "glyphs": one text per cell, on a canvas inset in the window, so
//!   every text is cut by the clip of the canvas.
//!
//! Canvas text reaches the renderer with INFINITE clip bounds, so every
//! run pushes a clip. On `tiny_skia` each of those rebuilt a full-window
//! mask (iced-rs/iced#3368, memoized in the fork); `vello_cpu` clips with
//! sparse strips, and this bench is how the two are compared:
//!
//! ```bash
//! cargo run --release -p iced_vello_cpu --example terminal_frame_bench --features geometry
//! ```
//!
//! The timed span is what a present costs: `Renderer::draw` (the scene
//! encode), `flush` and the rasterization into the frame buffer.

use std::time::{Duration, Instant};

use iced_graphics::Viewport;
use iced_graphics::core::renderer::{self, Quad, Renderer as _};
use iced_graphics::core::{Background, Color, Font, Pixels, Point, Rectangle, Size};
use iced_graphics::geometry::frame::Backend as _;
use iced_graphics::geometry::{self, Renderer as _};
use iced_vello_cpu::Renderer;

const WIDTH: u32 = 1200;
const HEIGHT: u32 = 750;
const ROWS: usize = 40;
const RUNS_PER_ROW: usize = 5;
const GLYPHS_PER_ROW: usize = 40;
const WARMUP: usize = 30;
const FRAMES: usize = 300;

fn main() {
    for (label, workload) in [
        ("scrolling", Workload::Scrolling),
        ("static", Workload::Static),
        ("one line", Workload::OneLine),
        ("glyphs", Workload::Glyphs),
    ] {
        let (per_frame, digest) = run_workload(workload);
        println!(
            "{label:>9}: {FRAMES} frames at {WIDTH}x{HEIGHT}, {ROWS} rows x {RUNS_PER_ROW} runs \
             + quads: avg {per_frame:.3} ms/frame ({:.1} fps possible), last frame {digest:016x}",
            1000.0 / per_frame
        );
    }
}

/// What changes between frames.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Workload {
    /// Every row reshapes every frame, full damage (build log at speed).
    Scrolling,
    /// Nothing changes, full damage (an idle full redraw).
    Static,
    /// One row changes per frame and only that row is damaged: the usual
    /// terminal frame (a prompt being typed, a progress line, the caret).
    OneLine,
    /// One text per cell on a canvas smaller than the window, full damage:
    /// how a terminal draws the characters outside ASCII (CJK, box drawing).
    Glyphs,
}

/// Renders the workload and returns the average time per frame in
/// milliseconds, plus a digest of the last frame's pixels (a patch that
/// claims identical output has to leave it unchanged).
fn run_workload(workload: Workload) -> (f64, u64) {
    let mut renderer = Renderer::new(renderer::Settings::default());
    let viewport = Viewport::with_physical_size(Size::new(WIDTH, HEIGHT), renderer::Scale::default());
    let bounds = Rectangle::with_size(Size::new(WIDTH as f32, HEIGHT as f32));

    let mut buffer = vec![0_u8; (WIDTH * HEIGHT * 4) as usize];
    let mut context = vello_cpu::RenderContext::new(WIDTH as u16, HEIGHT as u16);
    let mut resources = vello_cpu::Resources::new();

    let row_height = HEIGHT as f32 / ROWS as f32;
    let run_width = WIDTH as f32 / RUNS_PER_ROW as f32;

    let mut total = Duration::ZERO;
    let mut encode = Duration::ZERO;

    for frame_index in 0..(WARMUP + FRAMES) {
        renderer.reset(bounds);

        // Row backgrounds, like a selection, a prompt line, a status bar.
        for row in 0..ROWS {
            if row % 4 == 0 {
                renderer.fill_quad(
                    Quad {
                        bounds: Rectangle::new(
                            Point::new(0.0, row as f32 * row_height),
                            Size::new(WIDTH as f32, row_height),
                        ),
                        ..Quad::default()
                    },
                    Background::Color(Color::from_rgb(0.10, 0.12, 0.14)),
                );
            }
        }

        // The grid: a few styled runs per row.
        let live_row = frame_index % ROWS;
        let mut frame = renderer.new_frame(if workload == Workload::Glyphs {
            bounds.shrink(8.0)
        } else {
            bounds
        });
        for row in 0..ROWS {
            if workload == Workload::Glyphs {
                for column in 0..GLYPHS_PER_ROW {
                    frame.fill_text(geometry::Text {
                        content: String::from("\u{2588}"),
                        position: Point::new(
                            column as f32 * WIDTH as f32 / GLYPHS_PER_ROW as f32,
                            row as f32 * row_height,
                        ),
                        color: Color::WHITE,
                        size: Pixels(14.0),
                        font: Font::MONOSPACE,
                        ..geometry::Text::default()
                    });
                }

                continue;
            }

            let stamp = match workload {
                Workload::Scrolling => frame_index,
                Workload::Static | Workload::Glyphs => 0,
                Workload::OneLine if row == live_row => frame_index,
                Workload::OneLine => 0,
            };
            for run in 0..RUNS_PER_ROW {
                frame.fill_text(geometry::Text {
                    content: format!("{stamp:06} r{row:02}c{run} cargo check workspace ok"),
                    position: Point::new(run as f32 * run_width, row as f32 * row_height),
                    max_width: run_width,
                    color: Color::WHITE,
                    size: Pixels(14.0),
                    font: Font::MONOSPACE,
                    ..geometry::Text::default()
                });
            }
        }
        renderer.draw_geometry(frame.into_geometry());

        let started = Instant::now();
        context.reset();
        // The compositor clips the scene to the damage (`draw_to_buffer`).
        let damage = if workload == Workload::OneLine {
            Rectangle::new(
                Point::new(0.0, live_row as f32 * row_height),
                Size::new(WIDTH as f32, row_height),
            )
        } else {
            bounds
        };
        {
            use vello_cpu::kurbo::Shape as _;
            let rect = vello_cpu::kurbo::Rect::new(
                f64::from(damage.x),
                f64::from(damage.y),
                f64::from(damage.x + damage.width),
                f64::from(damage.y + damage.height),
            );
            context.push_clip_path(&rect.to_path(0.1));
        }
        renderer.draw(&mut context, &viewport, Color::BLACK);
        context.pop_clip();
        let encoded = started.elapsed();
        context.flush();
        let pixmap = vello_cpu::PixmapMut::new(WIDTH as u16, HEIGHT as u16, &mut buffer)
            .expect("Buffer size matches the frame");
        context.render(pixmap, &mut resources);
        let elapsed = started.elapsed();

        if frame_index >= WARMUP {
            total += elapsed;
            encode += encoded;
        }
    }

    if std::env::var_os("BENCH_SPLIT").is_some() {
        eprintln!(
            "  encode (Renderer::draw) {:.3} ms, raster (flush + render) {:.3} ms",
            encode.as_secs_f64() * 1e3 / FRAMES as f64,
            (total - encode).as_secs_f64() * 1e3 / FRAMES as f64
        );
    }

    (total.as_secs_f64() * 1e3 / FRAMES as f64, fnv1a(&buffer))
}

fn fnv1a(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
        (hash ^ u64::from(*byte)).wrapping_mul(0x0100_0000_01b3)
    })
}
