//! Canvas trend chart for the GPUI frontend.
use std::sync::Arc;

use gpui::prelude::*;
use gpui::{
    canvas, point, px, rgb, Font, PathBuilder, Pixels, ShapedLine, SharedString, TextRun, Window,
};

use crate::history::{self, History};

const GRID: u32 = 0x232730;
const MEAN: u32 = 0xf5c542;
const MIN: u32 = 0x4b8cf5;
const MAX: u32 = 0x7dd3fc;
const LABEL: u32 = 0x6b7280;

struct Prepared {
    channels: Vec<Vec<Vec<(f32, f32)>>>,
    rows: Vec<(f32, String)>,
    columns: Vec<(f32, String)>,
    unit: &'static str,
}

/// Renders mean/min/max polylines of the rolling history window.
pub fn trend_chart(history: Arc<History>, metric: usize, seconds: u32) -> impl IntoElement {
    canvas(
        move |bounds, _window, _cx| {
            let width = f32::from(bounds.size.width).max(1.0);
            let height = f32::from(bounds.size.height).max(1.0);
            let columns = ((width / 4.0) as usize).clamp(1, 2000);
            let mut series = history.series(metric, seconds, columns);
            let (scale, unit, ys) = history::axis(&series, metric);
            let (low, high) = (ys[0], ys[1]);
            let window = seconds.max(1) as f64;
            let mut channels = Vec::new();
            for series in series.iter_mut() {
                let mut channel = Vec::new();
                for points in [&mut series.min, &mut series.max, &mut series.mean] {
                    let mut line = Vec::new();
                    for &(x, y) in points.iter() {
                        line.push(map_point(x, y * scale, low, high, window, width, height));
                    }
                    channel.push(line);
                }
                channels.push(channel);
            }
            let rows = vec![
                (0.0, format!("{:.3}", high)),
                (0.5, format!("{:.3}", (high + low) / 2.0)),
                (1.0, format!("{:.3}", low)),
            ];
            let columns = vec![
                (0.0, format!("-{}s", seconds)),
                (0.5, format!("-{}s", seconds / 2)),
                (1.0, "0s".to_string()),
            ];
            Prepared {
                channels,
                rows,
                columns,
                unit,
            }
        },
        move |bounds, prepared, window, cx| {
            let width = f32::from(bounds.size.width).max(1.0);
            let height = f32::from(bounds.size.height).max(1.0);
            let mut grid = PathBuilder::stroke(px(1.0));
            for step in 0..=4 {
                let y = bounds.origin.y + px(height * step as f32 / 4.0);
                grid.move_to(point(bounds.origin.x, y));
                grid.line_to(point(bounds.origin.x + px(width), y));
            }
            if let Ok(path) = grid.build() {
                window.paint_path(path, rgb(GRID));
            }
            for channel in prepared.channels.iter() {
                for (index, line) in channel.iter().enumerate() {
                    if line.len() < 2 {
                        continue;
                    }
                    let color = match index {
                        0 => rgb(MIN),
                        1 => rgb(MAX),
                        _ => rgb(MEAN),
                    };
                    let mut builder = PathBuilder::stroke(px(if index == 2 { 1.6 } else { 1.0 }));
                    builder.move_to(point(
                        bounds.origin.x + px(line[0].0),
                        bounds.origin.y + px(line[0].1),
                    ));
                    for next in line.iter().skip(1) {
                        builder.line_to(point(
                            bounds.origin.x + px(next.0),
                            bounds.origin.y + px(next.1),
                        ));
                    }
                    if let Ok(path) = builder.build() {
                        window.paint_path(path, color);
                    }
                }
            }
            let style = window.text_style();
            let font_size = style.font_size.to_pixels(window.rem_size());
            let font = style.font();
            let line_height = window.line_height();
            let line_height_f32 = f32::from(line_height);
            for (index, (_, text)) in prepared.rows.iter().enumerate() {
                let Some(line) = shape_label(window, &font, font_size, text) else {
                    continue;
                };
                let y = match index {
                    0 => bounds.origin.y + px(4.0),
                    1 => bounds.origin.y + px(height * 0.5 - line_height_f32 * 0.5),
                    _ => bounds.origin.y + px(height - line_height_f32 * 2.0 - 2.0),
                };
                let _ = line.paint(point(bounds.origin.x + px(8.0), y), line_height, window, cx);
            }
            for (index, (_, text)) in prepared.columns.iter().enumerate() {
                let Some(line) = shape_label(window, &font, font_size, text) else {
                    continue;
                };
                let label_width = f32::from(line.width);
                let x = match index {
                    0 => bounds.origin.x + px(8.0),
                    1 => bounds.origin.x + px(width * 0.5 - label_width * 0.5),
                    _ => bounds.origin.x + px(width - label_width - 8.0),
                };
                let y = bounds.origin.y + px(height - line_height_f32 - 2.0);
                let _ = line.paint(point(x, y), line_height, window, cx);
            }
            if let Some(line) = shape_label(window, &font, font_size, prepared.unit) {
                let label_width = f32::from(line.width);
                let _ = line.paint(
                    point(
                        bounds.origin.x + px(width - label_width - 8.0),
                        bounds.origin.y + px(4.0),
                    ),
                    line_height,
                    window,
                    cx,
                );
            }
        },
    )
    .size_full()
}

fn shape_label(
    window: &mut Window,
    font: &Font,
    font_size: Pixels,
    text: &str,
) -> Option<ShapedLine> {
    if text.is_empty() {
        return None;
    }
    let run = TextRun {
        len: text.len(),
        font: font.clone(),
        color: rgb(LABEL).into(),
        background_color: None,
        underline: None,
        strikethrough: None,
    };
    Some(window.text_system().shape_line(
        SharedString::from(text.to_string()),
        font_size,
        &[run],
        None,
    ))
}

/// Maps a history point (seconds relative to now, already unit-scaled value) to chart pixels.
fn map_point(
    x: f64,
    y: f64,
    low: f64,
    high: f64,
    window: f64,
    width: f32,
    height: f32,
) -> (f32, f32) {
    let span = (high - low).max(f64::MIN_POSITIVE);
    let px_x = ((x + window) / window).clamp(0.0, 1.0) as f32 * width;
    let px_y = (1.0 - (y - low) / span).clamp(0.0, 1.0) as f32 * height;
    (px_x, px_y)
}

#[cfg(test)]
mod tests {
    use super::map_point;

    #[test]
    fn maps_window_edges_and_value_range_to_pixels() {
        assert_eq!(
            map_point(-30.0, 10.0, 0.0, 10.0, 30.0, 300.0, 200.0),
            (0.0, 0.0)
        );
        assert_eq!(
            map_point(0.0, 0.0, 0.0, 10.0, 30.0, 300.0, 200.0),
            (300.0, 200.0)
        );
        assert_eq!(
            map_point(-15.0, 5.0, 0.0, 10.0, 30.0, 300.0, 200.0),
            (150.0, 100.0)
        );
    }

    #[test]
    fn clamps_points_outside_the_window_and_range() {
        assert_eq!(
            map_point(-90.0, 50.0, 0.0, 10.0, 30.0, 100.0, 50.0),
            (0.0, 0.0)
        );
        assert_eq!(
            map_point(10.0, -50.0, 0.0, 10.0, 30.0, 100.0, 50.0),
            (100.0, 50.0)
        );
    }
}
