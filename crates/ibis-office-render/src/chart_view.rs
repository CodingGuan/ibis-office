// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (c) ibis inc.
// Additional terms under AGPL-3.0 section 7(b): see NOTICE.
//! Drawing charts: bars, lines, areas, pies and doughnuts with their axes,
//! data labels and legend.
//!
//! Marks are painted on one canvas; text is laid out as elements so it uses
//! the same fonts as the rest of the slide.

use std::borrow::Cow;
use std::sync::Arc;

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use ibis_doc_model::{
    Axis, AxisKind, BlipFill, Chart, ChartDataTable, ChartEx, ChartGroup, ChartShape3D, ChartText, ChartType, Color, DispBlanksAs, EMU_PER_POINT, EmuRect, Fill,
    DataLabels, FractionRect, GradientStop, Grouping, Insets, LabelPiece, LabelPosition, LineAlignment, LineCap, LineCompound, LineJoin, MarkerSymbol, OfPieKind, OfPieSplit, Rgb, Series, Shadow, Side, Stroke, TextStyle, View3D,
    format_number, is_east_asian,
};

use crate::blur_shadow::Polygons;
use crate::picture_svg::Encoding;
use crate::shape_view::{Resources, background, blip_fill_image, hsla, polygon, shadow_anchor, shadow_transform, tile_fill_element, with_fill};
use crate::soft_edge;

/// A rectangle in pixels, relative to the chart frame.
#[derive(Clone, Copy, Debug)]
struct Area {
    x: f32,
    y: f32,
    w: f32,
    h: f32,
}

impl Area {
    fn right(&self) -> f32 {
        self.x + self.w
    }

    fn bottom(&self) -> f32 {
        self.y + self.h
    }

    fn centered_square(&self, radius: f32) -> Self {
        let diameter = 2.0 * radius;
        Self { x: self.x + (self.w - diameter) / 2.0, y: self.y + (self.h - diameter) / 2.0, w: diameter, h: diameter }
    }

    fn of(rect: FractionRect, w: f32, h: f32) -> Self {
        let f = |v: i32| v as f32 / 100_000.0;
        Self { x: f(rect.x) * w, y: f(rect.y) * h, w: f(rect.width) * w, h: f(rect.height) * h }
    }

    fn enclosing(points: &[(f32, f32)]) -> Option<Self> {
        let (&(x, y), rest) = points.split_first()?;
        let (l, t, r, b) = rest.iter().fold((x, y, x, y), |(l, t, r, b), &(x, y)| {
            (l.min(x), t.min(y), r.max(x), b.max(y))
        });
        Some(Self { x: l, y: t, w: r - l, h: b - t })
    }
}

struct PieProjection {
    radius: f32,
    center: (f32, f32),
    tilt: f32,
    thickness: f32,
    lens: f32,
    wall_lens: f32,
}

/// Projects the unlit slice and its material together onto the chart.
#[derive(Clone, Copy, Debug)]
struct PieFaceTransform {
    center: (f32, f32),
    tilt: f32,
    lens: f32,
    near_limit: f32,
}

impl PieFaceTransform {
    fn at(self, (x, y): (f32, f32), down: f32, depth_lens: f32) -> (f32, f32) {
        let k = (1.0 - self.lens * y + depth_lens * down).max(self.near_limit).recip();
        (self.center.0 + x * k, self.center.1 + (y * self.tilt + down) * k)
    }

    fn implicit_inside_label(
        self,
        origin: (f32, f32),
        (dx, dy): (f32, f32),
        radius: f32,
        text_size: (f32, f32),
        px_per_point: f32,
    ) -> (f32, f32) {
        // In Word charts with the default camera, the label at the inside
        // end follows the rim with weaker perspective than a center label.
        let face = Self { lens: self.lens * 0.5, ..self };
        let distance = 0.99 * radius;
        let center = face.at(origin, 0.0, 0.0);
        let rim = face.at((origin.0 + distance * dx, origin.1 + distance * dy), 0.0, 0.0);
        word_pie_inside_label(center, rim, text_size, (6.0 * px_per_point, 4.5 * px_per_point))
    }

    fn best_fit_label(
        self,
        (origin_x, origin_y): (f32, f32),
        radius: f32,
        (start, end): (f32, f32),
        (width, height): (f32, f32),
    ) -> Option<(f32, f32)> {
        if self.tilt <= f32::EPSILON || radius <= f32::EPSILON {
            return None;
        }
        let (sine, cosine) = ((start + end) / 2.0).sin_cos();
        let (cx, cy) = self.at((origin_x, origin_y), 0.0, 0.0);
        let (rim_x, rim_y) = self.at((origin_x + radius * cosine, origin_y + radius * sine), 0.0, 0.0);
        let (dx, dy) = (rim_x - cx, rim_y - cy);
        let (w, h) = (width.max(0.0) / 2.0, height.max(0.0) / 2.0);
        let corners = |fraction: f32| {
            [(-w, -h), (w, -h), (w, h), (-w, h)].map(|(x, y)| {
                let x = cx + fraction * dx + x - self.center.0;
                let y = cy + fraction * dy + y - self.center.1;
                // Undo the top-face perspective before testing the label against the circle.
                let denominator = self.tilt + self.lens * y;
                let inverse_w = self.tilt / denominator;
                (x * inverse_w - origin_x, y / denominator - origin_y, inverse_w)
            })
        };
        let radius_squared = radius * radius;
        let fits_disk = |fraction| corners(fraction).into_iter().all(|(x, y, inverse_w)| {
            inverse_w >= self.near_limit && x * x + y * y <= radius_squared
        });
        if !fits_disk(0.0) {
            return None;
        }
        // The feasible centers on the projected bisector form an interval.
        // Find its outer end, where an outer corner reaches the edge of the face.
        let (mut inner, mut outer) = (0.0, 1.0);
        for _ in 0..16 {
            let mid = (inner + outer) / 2.0;
            if fits_disk(mid) {
                inner = mid;
            } else {
                outer = mid;
            }
        }
        let sweep = end - start;
        if sweep < std::f32::consts::TAU - 1.0e-4 {
            let (start_y, start_x) = start.sin_cos();
            let (end_y, end_x) = end.sin_cos();
            let corners = corners(inner);
            let after_start = corners.iter().all(|&(x, y, _)| start_x * y - start_y * x >= 0.0);
            let before_end = corners.iter().all(|&(x, y, _)| x * end_y - y * end_x >= 0.0);
            let fits_sector = if sweep <= std::f32::consts::PI {
                after_start && before_end
            } else {
                after_start || before_end || corners.iter().all(|&(x, y, _)| x * cosine + y * sine >= 0.0)
            };
            if !fits_sector {
                return None;
            }
        }
        Some((cx + inner * dx, cy + inner * dy))
    }

    fn wall_tangents(self, (x, y): (f32, f32), radius: f32, depth_lens: f32) -> (f32, f32) {
        // At the camera down = -tilt * y, and the projection denominator is zero.
        // Measure the direction and distance from the translated slice to that camera.
        let inverse_camera_y = self.lens + self.tilt * depth_lens;
        let (vx, vy) = (-inverse_camera_y * x, 1.0 - inverse_camera_y * y);
        let phase = (-vx).atan2(vy);
        let cutoff = inverse_camera_y * radius / vx.hypot(vy).max(f32::EPSILON);
        (phase, cutoff)
    }
}

#[derive(Clone, Copy, Debug)]
struct PiePattern {
    tile: [u8; 8],
    area: Area,
    origin: (f32, f32),
    cell: f32,
    foreground: Color,
}

impl PiePattern {
    fn of(fill: &Fill, outline: &[(f32, f32)], cell: f32) -> Option<Self> {
        let Fill::Pattern { preset, foreground, .. } = fill else { return None };
        let tile = ibis_doc_model::pattern_tile(preset)?;
        let area = Area::enclosing(outline)?;
        if cell <= 0.0 || area.w <= 0.0 || area.h <= 0.0 {
            return None;
        }
        let (dx, dy) = word_chart_pattern_phase(preset);
        Some(Self { tile, area, origin: (area.x + dx * cell, area.y + dy * cell), cell, foreground: *foreground })
    }

    fn ink_at(self, (x, y): (f32, f32)) -> bool {
        let cell_index = |p: f32, origin: f32| (((p - origin) / self.cell).floor() as i64).rem_euclid(8) as usize;
        let row = self.tile[cell_index(y, self.origin.1)];
        row & (0x80 >> cell_index(x, self.origin.0)) != 0
    }

    fn cell_count(self) -> usize {
        let count = |size: f32| (size / self.cell).ceil() as usize;
        count(self.area.w).saturating_mul(count(self.area.h))
    }

    fn paint(self, outline: &[(f32, f32)], project: PieFaceTransform) -> Option<Painted> {
        let mut builder = PathBuilder::fill();
        let mut add = |polygon: &[(f32, f32)]| {
            let mut points = polygon.iter().map(|&p| {
                let (x, y) = project.at(p, 0.0, 0.0);
                point(px(x), px(y))
            });
            if let Some(start) = points.next() {
                builder.move_to(start);
                for p in points {
                    builder.line_to(p);
                }
                builder.close();
            }
        };
        let mut color = hsla(self.foreground);
        if self.cell_count() > CACHED_POINTS {
            let ink = self.tile.iter().map(|row| row.count_ones()).sum::<u32>();
            color.a *= ink as f32 / 64.0;
            add(outline);
        } else {
            let (ox, oy) = self.origin;
            let first = ((self.area.y - oy) / self.cell).floor() as i64;
            let last = ((self.area.bottom() - oy) / self.cell).ceil() as i64;
            for row in first..last {
                let bits = self.tile[row.rem_euclid(8) as usize];
                let y0 = oy + row as f32 * self.cell;
                let y1 = y0 + self.cell;
                crate::shape_view::pattern_runs(bits, self.area.x, self.area.right(), ox, self.cell, |x0, x1| {
                    let tile = [(x0, y0), (x1, y0), (x1, y1), (x0, y1)];
                    let polygon = crate::gradient::clip_convex(outline, &tile);
                    if polygon.len() >= 3 {
                        add(&polygon);
                    }
                });
            }
        }
        builder.build().ok().map(|path| Painted::Path(path, color.into()))
    }
}

fn word_pie_implicit_label_projection(plot: Area, label_space: f32, unit: f32) -> (f32, PieFaceTransform) {
    let height = (plot.h - 2.0 * label_space).max(0.0);
    // Fit the hidden face to the available height and its horizontal span
    // under the default camera. Center labels sit halfway along its radius.
    let aspect = (height / plot.w.max(f32::EPSILON)).clamp(0.0, 1.0);
    let span = height.min(plot.w) * (2.0 - 1.06 * aspect).max(1.0);
    let radius = span.min(height / 0.758) / 2.0;
    let center = (
        plot.x + (plot.w - unit) / 2.0,
        plot.y + (plot.h - unit) / 2.0 - radius * 3.0_f32.sqrt() / 12.0,
    );
    // The label projection uses a fixed focal distance in native pixels.
    let lens = (1.0 / (1120.0 * unit).max(f32::EPSILON)).min(0.45 / radius.max(f32::EPSILON));
    (radius, PieFaceTransform { center, tilt: 0.49, lens, near_limit: 0.25 })
}

fn word_pie_projection(plot: Area, view: View3D, offsets: impl IntoIterator<Item = (f32, f32)>) -> PieProjection {
    let center = (plot.x + plot.w / 2.0, plot.y + plot.h / 2.0);
    let (sine, cosine) = (view.rot_x.clamp(0, 90) as f32).to_radians().sin_cos();
    let cosine = cosine.max(0.0);
    // Measured against WPS Word's 3-D pie export. Its depth percentage and
    // right-angle-axes switch do not change the pie's extrusion or camera.
    let perspective = view.perspective.unwrap_or(30).min(240) as f32;
    // Fit the lens to the WPS outlines. In a portrait plot its strength is
    // reduced in proportion to the width relative to the height.
    let height_to_width = plot.h / plot.w.max(f32::EPSILON);
    let strength = perspective / 240.0;
    let base_camera = strength * (0.512 + 0.186 * strength.powi(4)) / height_to_width.max(1.0);
    // A gap enlarges the space the slice needs along each axis. A slice
    // moving away from the viewer needs less vertical space in perspective.
    let mut widest_offset = 0.0_f32;
    let mut tallest_offset = 0.0_f32;
    let mut separation = 0.0_f32;
    let rear_factor = 0.935 / (1.0 + 5.6 * base_camera);
    for (angle, explosion) in offsets.into_iter().filter(|&(_, explosion)| explosion > 0.0) {
        let (dy, dx) = angle.sin_cos();
        let y = dy.max(0.0) + dy.min(0.0) * rear_factor;
        widest_offset = widest_offset.max(explosion * (1.02 * dx).hypot(0.70 * dy));
        tallest_offset = tallest_offset.max(explosion * (0.42 * dx).hypot(y));
        separation = separation.max(explosion);
    }
    // WPS pulls the camera back as it opens the gaps between the slices.
    let camera = base_camera / (1.0 + separation);
    // The camera looks at the middle of the cylinder. Recenter the projection
    // on the nearer top face, one sixth of the radius above the middle.
    let face_scale = (1.0 - camera * sine / 6.0).recip();
    let lens = camera * cosine * face_scale;
    let tilt = sine - lens * cosine / 6.0;
    // WPS reduces the projected span in wide plots. The limit is at least
    // the shorter plot side projected in the plane of the near face.
    let chord_scale = (1.0 - lens * lens).max(0.0).sqrt();
    let aspect = height_to_width.clamp(0.0, 1.0);
    let fitted_span = plot.w * aspect * (2.0 - (1.0 + lens) * aspect);
    let width_radius = (fitted_span * chord_scale).max(plot.w.min(plot.h) * face_scale) / 2.0;
    // WPS's height limit has a floor for near-edge-on pies. As the face
    // tilts into view, the occupied height grows faster with perspective.
    let edge_on_fit = 0.597 + 0.12 * camera;
    let tilted_fit = 0.53 + sine * (0.342 + 0.148 * sine + 0.6 * camera);
    let vertical_fit = (edge_on_fit.max(tilted_fit) + 3.5 * camera.powi(4)).min(1.0);
    let height_radius = plot.h / 2.0 * face_scale / vertical_fit;
    let radius = (width_radius / (1.0 + widest_offset)).min(height_radius / (1.0 + tallest_offset));
    PieProjection {
        radius,
        center: (center.0, center.1 - radius * cosine / 6.0),
        tilt,
        thickness: radius * cosine * face_scale / 3.0,
        lens,
        wall_lens: camera * sine * face_scale / 3.0,
    }
}

fn word_pie_inside_label(
    center: (f32, f32),
    rim: (f32, f32),
    (text_w, text_h): (f32, f32),
    (gap_x, gap_y): (f32, f32),
) -> (f32, f32) {
    let (dx, dy) = (rim.0 - center.0, rim.1 - center.1);
    let length = dx.hypot(dy);
    if length <= f32::EPSILON {
        return center;
    }
    // The insets from the projected rim include the label's horizontal
    // and vertical padding plus the corresponding gap to the rim.
    let inset_x = (text_w / 2.0 + gap_x).min(length);
    let inset_y = (text_h / 2.0 + gap_y).min(length);
    (rim.0 - dx / length * inset_x, rim.1 - dy / length * inset_y)
}

/// Something painted on the chart's canvas, in frame-relative pixels.
enum Mark {
    Fill(Vec<(f32, f32)>, Background),
    RasterRect(Area, Hsla),
    Stroke(Vec<(f32, f32)>, f32, Hsla),
    /// One band of a compound outline. Its width may be a fraction of a device pixel.
    StrokeBand(Vec<(f32, f32)>, f32, Hsla, bool, LineCap, LineJoin),
    /// A dashed line: its points, width, colour, and the lengths of its dashes and gaps in turn (pixels). One path, and
    /// in a PDF one line with its dash pattern.
    Dashed(Vec<(f32, f32)>, f32, Hsla, Vec<f32>),
    GradientStroke(Vec<(f32, f32)>, f32, Stroke),
    PathFill(Vec<(f32, f32)>, Fill),
    PieGradient(Vec<(f32, f32)>, Fill, PieFaceTransform),
    PiePattern(Vec<(f32, f32)>, PiePattern, PieFaceTransform),
    /// The marks after this are cut to this rectangle (x, y, w, h), or not
    /// cut (`None`): the series are drawn inside the plot area, as Office
    /// cuts a line past the axis's maximum.
    Clip(Option<(f32, f32, f32, f32)>),
    /// The foreground cells of a pattern fill (`Fill::Pattern`), painted over the area's own fill (the pattern's background colour).
    Pattern(Vec<(f32, f32)>, Fill),
    Picture(Area, usize),
    /// A single shadow cast by the union of these faces.
    Shadow(Vec<Polygons>, f32, Hsla),
}

#[derive(Clone, Copy, PartialEq)]
enum Anchor {
    Center,
    /// Text starts at the point.
    Start,
    /// Text ends at the point.
    End,
}

struct Label {
    x: f32,
    y: f32,
    text: String,
    style: ChartText,
    anchor: Anchor,
    fill: Fill,
    border: Option<Stroke>,
    word_pie: Option<WordPieLabel>,
    line_height: Option<f32>,
}

struct WordPieLabel {
    insets: Option<Insets>,
    max_box_width: Option<f32>,
    rounded: bool,
    shadow: Option<Shadow>,
    soft_edge: Option<i64>,
}

impl Label {
    fn plain(x: f32, y: f32, text: String, style: ChartText, anchor: Anchor) -> Self {
        Self { x, y, text, style, anchor, fill: Fill::None, border: None, word_pie: None, line_height: None }
    }
}

/// The soft shadow of chart style 10: the second effect style of Office's default theme (theme1.xml effectStyleLst, as in the file of GitHub #22: outerShdw blurRad 40000, dist 23000, dir 5400000, black at alpha 35000; the blur radius is taken as 2 sigma)
/// under a rectangle, as layers of one translucent fill each, the widest first (`scale`: pixels per EMU).
fn soft_shadow(marks: &mut Vec<Mark>, corners: &[(f32, f32)], scale: f32) {
    const LAYERS: usize = 6;
    let (alpha, sigma) = (0.35f32, 20_000.0 * scale);
    let (dx, dy) = (0.0, 22_860.0 * scale);
    let (x0, x1) = corners.iter().fold((f32::MAX, f32::MIN), |(a, b), p| (a.min(p.0), b.max(p.0)));
    let (y0, y1) = corners.iter().fold((f32::MAX, f32::MIN), |(a, b), p| (a.min(p.1), b.max(p.1)));
    // The shadow's opacity at a distance `d` outside the edge: a Gaussian edge's tail.
    let tail = |d: f32| alpha * 0.5 * (1.0 - erf_approx(d / (sigma * std::f32::consts::SQRT_2)));
    let step = 2.0 * sigma / LAYERS as f32;
    let mut covered = 0.0f32;
    for k in (0..LAYERS).rev() {
        // Layer k reaches (k + 1) steps out and lies over the wider ones.
        let want = tail((k as f32 + 0.5) * step);
        let a = ((want - covered) / (1.0 - covered)).clamp(0.0, 1.0);
        covered = want.max(covered);
        let e = (k + 1) as f32 * step;
        let rect = vec![(x0 - e + dx, y0 - e + dy), (x1 + e + dx, y0 - e + dy), (x1 + e + dx, y1 + e + dy), (x0 - e + dx, y1 + e + dy)];
        marks.push(Mark::Fill(rect, Hsla { h: 0.0, s: 0.0, l: 0.0, a }.into()));
    }
}

/// The error function (Abramowitz and Stegun 7.1.26).
fn erf_approx(x: f32) -> f32 {
    let t = 1.0 / (1.0 + 0.327_591_1 * x.abs());
    let y = 1.0 - (((((1.061_405_4 * t - 1.453_152_1) * t) + 1.421_413_7) * t - 0.284_496_72) * t + 0.254_829_6) * t * (-x * x).exp();
    if x >= 0.0 { y } else { -y }
}

fn pie_shadow<'a>(marks: impl IntoIterator<Item = &'a Mark>, shadow: Shadow, scale: f32) -> Option<Mark> {
    let faces: Vec<Cow<'_, [(f32, f32)]>> = marks.into_iter().filter_map(|mark| match mark {
        Mark::Fill(face, fill) if !fill.is_transparent() => Some(Cow::Borrowed(face.as_slice())),
        Mark::PieGradient(face, Fill::Linear { stops, .. } | Fill::Path { stops, .. }, project)
            if stops.iter().any(|stop| stop.color.alpha > 0) => {
            Some(Cow::Owned(face.iter().map(|&p| project.at(p, 0.0, 0.0)).collect()))
        }
        _ => None,
    }).collect();
    chart_mark_shadow(faces, shadow, scale)
}

fn chart_mark_shadow(faces: Vec<Cow<'_, [(f32, f32)]>>, shadow: Shadow, scale: f32) -> Option<Mark> {
    let mut points = faces.iter().flat_map(|face| face.iter());
    let &(x, y) = points.next()?;
    let (left, top, right, bottom) = points.fold((x, y, x, y), |(l, t, r, b), &(x, y)| {
        (l.min(x), t.min(y), r.max(x), b.max(y))
    });
    let emu = f64::from(scale.recip());
    let anchor = shadow_anchor(shadow.align, f64::from(right - left) * emu, f64::from(bottom - top) * emu, 0.0);
    let transform = shadow_transform(&shadow, anchor);
    let outlines = faces.into_iter().map(|face| vec![face.iter().map(|&(x, y)| {
        let (x, y) = transform((f64::from(x - left) * emu, f64::from(y - top) * emu));
        (left + x as f32 * scale, top + y as f32 * scale)
    }).collect()]).collect();
    Some(Mark::Shadow(outlines, shadow.blur as f32 * scale / 3.0, hsla(shadow.color)))
}

/// A native pixel in WPS's 96 DPI HTML export.
pub const WORD_CHART_EMU_PER_PIXEL: i64 = ibis_doc_model::EMU_PER_INCH / 96;
const WORD_CHART_EMU_PER_TWIP: i64 = ibis_doc_model::EMU_PER_INCH / 1440;

fn word_chart_outline_width(stroke: &Stroke) -> f64 {
    let unit = WORD_CHART_EMU_PER_PIXEL as f64;
    ((stroke.width as f64 / unit).round().max(1.0)) * unit
}

fn outline_outset(border: Option<&Stroke>) -> f64 {
    border
        .filter(|stroke| stroke.alignment == LineAlignment::Center && stroke.color.alpha > 0)
        .map_or(0.0, |stroke| word_chart_outline_width(stroke) / 2.0)
}

fn chart_shadow_points(
    shadow: Shadow,
    w: f64,
    h: f64,
    outset: f64,
    radius: f64,
) -> Vec<(f64, f64)> {
    let transform = shadow_transform(&shadow, shadow_anchor(shadow.align, w, h, outset));
    chart_rect_outline(w, h, outset, radius).into_iter().map(transform).collect()
}

fn chart_rect_outline(w: f64, h: f64, outset: f64, radius: f64) -> Vec<(f64, f64)> {
    let (left, top, right, bottom) = (-outset, -outset, w + outset, h + outset);
    if radius <= 0.0 {
        return vec![(left, top), (right, top), (right, bottom), (left, bottom)];
    }
    let radius = radius.min((right - left).min(bottom - top) / 2.0);
    let corners = [(right - radius, bottom - radius), (left + radius, bottom - radius),
        (left + radius, top + radius), (right - radius, top + radius)];
    corners.into_iter().enumerate().flat_map(|(corner, (x, y))| {
        (0..=8).map(move |step| {
            let angle = (corner as f64 + step as f64 / 8.0) * std::f64::consts::FRAC_PI_2;
            (x + radius * angle.cos(), y + radius * angle.sin())
        })
    }).collect()
}

/// The crop of a standalone Word chart image, relative to its unadorned frame.
pub fn word_chart_png_area(chart: &Chart, frame: EmuRect) -> EmuRect {
    if chart.word_3d_default_frame {
        let unit = WORD_CHART_EMU_PER_PIXEL;
        // The default frame's crop includes four twips of extra extent before
        // rounding down to 96 DPI. It then adds two pixels and rounds to even.
        let padded = |extent: i64| {
            let pixels = extent.saturating_add(4 * WORD_CHART_EMU_PER_TWIP).div_euclid(unit) + 2;
            (pixels + pixels.rem_euclid(2)).saturating_mul(unit)
        };
        let leading = if chart.rounded_corners { unit * 11 / 20 } else { unit };
        return EmuRect::new(-leading, -leading, padded(frame.width), padded(frame.height));
    }
    let transparent = matches!(chart.background, Fill::None | Fill::Solid(Color { alpha: 0, .. }));
    let rounded_solid = chart.rounded_corners && matches!(chart.background, Fill::Solid(Color { alpha: 255, .. }));
    if (transparent || rounded_solid) && chart.border.as_ref().is_none_or(|stroke| stroke.color.alpha == 0)
        && chart.outer_shadow.is_none_or(|shadow| shadow.color.alpha == 0)
    {
        let unit = WORD_CHART_EMU_PER_PIXEL;
        let whole_pixels = |extent: i64| {
            let pixels = extent.div_euclid(unit) + i64::from(extent.rem_euclid(unit) > 0);
            pixels.saturating_mul(unit)
        };
        let (w, h) = (whole_pixels(frame.width), whole_pixels(frame.height));
        if rounded_solid {
            // WPS rounds the unoutlined, rounded frame to whole pixels
            // with surplus pixels on the far edges.
            return EmuRect::new(0, 0, w, h);
        }
        return EmuRect::new((frame.width - w) / 2, (frame.height - h) / 2, w, h);
    }
    let mut bounds = word_chart_png_bounds(frame, chart.border.as_ref(), chart.outer_shadow);
    if chart.is_word_3d_pie() && chart.groups[0].three_d.is_some_and(|view| view.implicit)
        && !chart.rounded_corners && matches!(chart.background, Fill::Solid(_) | Fill::None)
        && chart.outer_shadow.is_none_or(|shadow| shadow.color.alpha == 0)
    {
        // The even-pixel padding for a flat, square frame goes on the far edges.
        let origin = if let Some(stroke) = word_chart_square_outline(chart) {
            -((word_chart_outline_width(stroke) + WORD_CHART_EMU_PER_PIXEL as f64) / 2.0).round() as i64
        } else if chart.border.as_ref().is_none_or(|stroke| stroke.color.alpha == 0) {
            0
        } else {
            return bounds;
        };
        bounds.x = origin;
        bounds.y = origin;
    }
    bounds
}

fn word_chart_png_bounds(frame: EmuRect, border: Option<&Stroke>, shadow: Option<Shadow>) -> EmuRect {
    let (w, h) = (frame.width as f64, frame.height as f64);
    let outset = outline_outset(border);
    let unit = WORD_CHART_EMU_PER_PIXEL as f64;
    let (mut left, mut top, mut right, mut bottom) = (-outset, -outset, w + outset, h + outset);
    let even_pixels = |extent: f64| ((extent / (2.0 * unit)).ceil() as i64).saturating_mul(2 * WORD_CHART_EMU_PER_PIXEL);
    let centered_origin = |start: f64, end: f64, size: i64| start - (size as f64 - (end - start)) / 2.0;
    if let Some(shadow) = shadow.filter(|s| s.color.alpha > 0) {
        let collapsed = shadow.sx == 0 && shadow.sy == 0 && shadow.kx == 0 && shadow.ky == 0;
        let points = chart_shadow_points(shadow, w, h, if collapsed { 0.0 } else { outset }, 0.0);
        let (x0, y0, x1, y1) = points.into_iter().fold((f64::INFINITY, f64::INFINITY, f64::NEG_INFINITY, f64::NEG_INFINITY),
            |(x0, y0, x1, y1), (x, y)| (x0.min(x), y0.min(y), x1.max(x), y1.max(y)));
        let blur = shadow.blur.max(0) as f64;
        if collapsed {
            // A collapsed shadow reserves export padding at its anchor. At the
            // far edges WPS rounds that bound before rounding the PNG size up.
            let pad = blur / 2.0;
            let far_pad = if blur > 0.0 && border.is_some_and(|stroke| stroke.cap == LineCap::Round && stroke.color.alpha > 0) {
                pad.max(4.0 * unit)
            } else {
                pad
            };
            let base_width = even_pixels(right - left);
            let base_height = even_pixels(bottom - top);
            let left_pad = ((blur * 2.0 / 3.0 - x0.max(0.0)) / unit).round().max(0.0) * unit;
            let top_pad = ((pad - y0) / unit).round().max(0.0) * unit;
            let x = centered_origin(left, right, base_width) - left_pad;
            let y = centered_origin(top, bottom, base_height) - top_pad;
            let right = right.max(((x1 + far_pad) / unit).floor() * unit);
            let bottom = bottom.max(((y1 + far_pad) / unit).floor() * unit);
            let width = even_pixels((right - left).max(base_width as f64) + left_pad);
            let height = even_pixels((bottom - top).max(base_height as f64) + top_pad);
            return EmuRect::new(x.round() as i64, y.round() as i64, width, height);
        } else {
            // A blurred offset edge adds its blur on the sides it projects past.
            if x0 <= left { left = x0 - blur; }
            if y0 <= top { top = y0 - blur; }
            if x1 >= right { right = x1 + blur; }
            if y1 >= bottom { bottom = y1 + blur; }
        }
    }
    let (width, height) = (even_pixels(right - left), even_pixels(bottom - top));
    let x = centered_origin(left, right, width);
    let y = centered_origin(top, bottom, height);
    EmuRect::new(x.round() as i64, y.round() as i64, width, height)
}

fn word_chart_square_outline(chart: &Chart) -> Option<&Stroke> {
    let stroke = chart.border.as_ref()?;
    if chart.word_3d_default_frame || chart.rounded_corners
        || chart.background.media().is_some()
        || stroke.color.alpha == 0 || stroke.alignment != LineAlignment::Center || stroke.compound != LineCompound::Single
        || stroke.cap != LineCap::Flat || stroke.dashed || stroke.fill.is_some()
    {
        return None;
    }
    Some(stroke)
}

fn word_chart_square_frame(chart: &Chart, frame: EmuRect, crop: EmuRect, scale: f32) -> Option<(Area, Area)> {
    let stroke = word_chart_square_outline(chart)?;
    let unit = WORD_CHART_EMU_PER_PIXEL as f64;
    let stroke_width = word_chart_outline_width(stroke) / unit;
    // Desktop WPS rounds the left edge of a thin, unprojected frame to the
    // nearest pixel. The top edge and projected frames round outwards.
    let flat_frame = chart.groups.iter().all(|group| group.three_d.is_none_or(|view| view.implicit));
    let axis = |crop_start: i64, extent: i64, nearest_leading: bool| {
        let origin = -(crop_start as f64) / unit;
        let leading = origin - stroke_width / 2.0;
        let leading = if nearest_leading { leading.round() } else { leading.floor() };
        let trailing = (origin + extent as f64 / unit + (stroke_width - 1.0) / 2.0).ceil();
        ((leading * unit + crop_start as f64) as f32 * scale, ((trailing - leading) * unit) as f32 * scale)
    };
    let (x, w) = axis(crop.x, frame.width, flat_frame && stroke_width == 1.0);
    let (y, h) = axis(crop.y, frame.height, false);
    let width = (stroke_width * unit) as f32 * scale;
    if w < 2.0 * width || h < 2.0 * width {
        return None;
    }
    // An odd-width stroke covers one more pixel beyond the fill's far edges.
    let leading_inset = ((stroke_width / 2.0).floor() * unit) as f32 * scale;
    Some((Area { x, y, w, h }, Area { x: x + leading_inset, y: y + leading_inset, w: w - width, h: h - width }))
}

fn word_chart_outline_color(color: Color) -> Hsla {
    let mut rgba = Rgba::from(hsla(color));
    let alpha = f32::from(color.alpha.max(1));
    // WPS rounds the premultiplied RGB channels to bytes before blending.
    // Supply the equivalent straight RGB channels to GPUI's blend pipeline.
    let quantize = |channel: f32| (channel * alpha).round() / alpha;
    rgba.r = quantize(rgba.r);
    rgba.g = quantize(rgba.g);
    rgba.b = quantize(rgba.b);
    rgba.into()
}

fn word_chart_frame_shadow(chart: &Chart, w: f32, h: f32, scale: f32) -> Option<impl Element> {
    let outset = outline_outset(chart.border.as_ref());
    let radius = if chart.rounded_corners { f64::from(ROUNDED_CORNER_EMU) + outset } else { 0.0 };
    word_chart_rect_shadow(Area { x: 0.0, y: 0.0, w, h }, chart.outer_shadow?, outset, radius, scale)
}

fn word_chart_rect_shadow(area: Area, shadow: Shadow, outset: f64, radius: f64, scale: f32) -> Option<impl Element> {
    let shadow = visible_box_shadow(Some(shadow))?;
    Some(canvas(|_, _, _| {}, move |bounds, _, window, _| {
        paint_word_chart_rect_shadow(window, bounds, shadow, outset, radius, scale, true, None);
    }).absolute().left(px(area.x)).top(px(area.y)).w(px(area.w)).h(px(area.h)))
}

fn visible_box_shadow(shadow: Option<Shadow>) -> Option<Shadow> {
    shadow.filter(|s| s.color.alpha > 0 && (s.sx != 0 || s.sy != 0 || s.kx != 0 || s.ky != 0))
}

fn paint_word_chart_rect_shadow(
    window: &mut Window, bounds: Bounds<Pixels>, shadow: Shadow, outset: f64, radius: f64,
    scale: f32, cutout: bool, soft_radius: Option<f32>,
) {
    let emu = f64::from(scale.recip());
    let points = chart_shadow_points(shadow, f64::from(bounds.size.width) * emu, f64::from(bounds.size.height) * emu, outset, radius);
    let (x, y) = (f32::from(bounds.origin.x), f32::from(bounds.origin.y));
    let silhouette = soft_edge::Layer {
        outlines: vec![vec![points.into_iter().map(|(u, v)| (x + u as f32 * scale, y + v as f32 * scale)).collect()]],
        rgba: [0.0, 0.0, 0.0, 1.0],
        pattern: None,
        image: None,
    };
    let sigma = shadow.blur as f32 * scale / 3.0;
    let color = hsla(shadow.color);
    let paint = |window: &mut Window| {
        if let Some(rad) = soft_radius {
            soft_edge::paint_shadow(window, std::slice::from_ref(&silhouette), rad, window.scale_factor(),
                soft_edge::Shadow { dx: 0.0, dy: 0.0, sigma, color });
        } else {
            crate::blur_shadow::paint(window, &silhouette.outlines, sigma, color);
        }
    };
    if !cutout {
        paint(window);
        return;
    }
    let mask = window.content_mask().bounds;
    let bounds = bounds.dilate(px(outset as f32 * scale));
    let (left, top) = (bounds.origin.x, bounds.origin.y);
    let (right, bottom) = (bounds.right(), bounds.bottom());
    for rect in [
        Bounds::from_corners(mask.origin, point(mask.right(), top)),
        Bounds::from_corners(point(mask.origin.x, bottom), mask.bottom_right()),
        Bounds::from_corners(point(mask.origin.x, top), point(left, bottom)),
        Bounds::from_corners(point(right, top), point(mask.right(), bottom)),
    ] {
        if rect.size.width > px(0.0) && rect.size.height > px(0.0) {
            window.with_content_mask(Some(ContentMask { bounds: rect }), &paint);
        }
    }
}

/// The key of a line series in a legend: its line across `key_w`, whole or, of a dashed series (`a:prstDash`), in dashes.
fn key_line(stroke: Option<&ibis_doc_model::Stroke>, key_w: f32, size: f32, thickness: f32, color: Option<Hsla>) -> Vec<Div> {
    let pattern = stroke.map_or(&[][..], |s| s.dash.pattern());
    let top = size * 0.5 - thickness / 2.0;
    let bar = |left: f32, width: f32| div().absolute().left(px(left)).w(px(width)).top(px(top)).h(px(thickness)).when_some(color, |d, c| d.bg(c));
    if pattern.is_empty() {
        return vec![div().absolute().left_0().w_full().top(px(top)).h(px(thickness)).when_some(color, |d, c| d.bg(c))];
    }
    let mut out = Vec::new();
    let (mut at, mut i) = (0.0f32, 0usize);
    while at < key_w && out.len() < 64 {
        let length = (pattern[i % pattern.len()] * thickness).max(0.5);
        if i % 2 == 0 {
            out.push(bar(at, length.min(key_w - at)));
        }
        at += length;
        i += 1;
    }
    out
}

/// A line as a mark: whole, or, of a dashed stroke (`a:prstDash`), dashed as its pattern says (its lengths in line widths,
/// ECMA-376 §20.1.10.48; a line thinner than a pixel dashes as one of a pixel).
fn push_stroke(marks: &mut Vec<Mark>, points: Vec<(f32, f32)>, width: f32, stroke: &ibis_doc_model::Stroke) {
    if matches!(stroke.fill, Some(Fill::Linear { .. })) && points.len() >= 2 {
        marks.push(Mark::GradientStroke(points, width, stroke.clone()));
        return;
    }
    let pattern = stroke.dash.pattern();
    if pattern.is_empty() || points.len() < 2 {
        marks.push(Mark::Stroke(points, width, hsla(stroke.color)));
        return;
    }
    let unit = width.max(1.0);
    marks.push(Mark::Dashed(points, width, hsla(stroke.color), pattern.iter().map(|l| l * unit).collect()));
}

/// Rasterize a thin Word axis line as one fully covered row or column.
fn push_raster_axis_line(
    marks: &mut Vec<Mark>,
    a: (f32, f32),
    b: (f32, f32),
    stroke: &Stroke,
    scale: f32,
    crop: Option<EmuRect>,
) {
    let width = stroke.width as f32 * scale;
    if let Some(crop) = crop
        && (1..=WORD_CHART_EMU_PER_PIXEL).contains(&stroke.width)
        && stroke.compound == LineCompound::Single
        && stroke.alignment == LineAlignment::Center
        && stroke.cap == LineCap::Flat
        && stroke.fill.is_none()
        && stroke.dash.pattern().is_empty()
    {
        let width = WORD_CHART_EMU_PER_PIXEL as f32 * scale;
        let x = crop.x as f32 * scale;
        let y = crop.y as f32 * scale;
        let edge = |p: f32, origin: f32| origin + ((p - origin) / width).round() * width;
        let cell = |p: f32, origin: f32| origin + ((p - origin) / width).floor() * width;
        let (left, top, right, bottom) = if a.1 == b.1 {
            let top = cell(a.1, y);
            (edge(a.0, x), top, edge(b.0, x), top + width)
        } else {
            let left = cell(a.0, x);
            (left, edge(a.1, y), left + width, edge(b.1, y))
        };
        if left < right && top < bottom {
            marks.push(Mark::RasterRect(Area { x: left, y: top, w: right - left, h: bottom - top }, hsla(stroke.color)));
        }
        return;
    }
    push_stroke(marks, vec![a, b], width, stroke);
}

fn push_pie_slice_outline(marks: &mut Vec<Mark>, outline: &[(f32, f32)], stroke: &Stroke, scale: f32, use_compound: bool) {
    let width = stroke.width as f32 * scale;
    // WPS applies the compound bands to a solid color. Its gradient line fills the full width.
    if !use_compound || stroke.compound == LineCompound::Single || stroke.fill.is_some() {
        let mut closed = outline.to_vec();
        closed.extend(outline.first().copied());
        push_stroke(marks, closed, width, stroke);
        return;
    }

    let pixel = WORD_CHART_EMU_PER_PIXEL as f32 * scale;
    let width = width.max(pixel);
    let mut points: Vec<_> = outline.iter().map(|&(x, y)| point(px(x), px(y))).collect();
    // A full circle repeats the first point to within floating point precision.
    let same = |a: Point<Pixels>, b: Point<Pixels>| {
        f32::from(a.x - b.x).hypot(f32::from(a.y - b.y)) <= pixel * 0.001
    };
    points.dedup_by(|a, b| same(*a, *b));
    if points.len() > 1 && same(points[0], points[points.len() - 1]) {
        points.pop();
    }
    let color = hsla(stroke.color);
    let mut push_bands = |points: &[Point<Pixels>], closed| {
        if points.len() < 2 {
            return;
        }
        for &(start, end) in stroke.compound.bands() {
            let offset = ((start + end) / 2.0 - 0.5) * width;
            let band = crate::shape_view::offset_polyline(points, closed, offset);
            let band = band.into_iter().map(|p| (f32::from(p.x), f32::from(p.y))).collect();
            marks.push(Mark::StrokeBand(band, (end - start) * width, color, closed, stroke.cap, stroke.join));
        }
    };
    if stroke.dash.pattern().is_empty() {
        push_bands(&points, true);
    } else {
        for dash in crate::shape_view::dash_pieces(&points, true, stroke, width) {
            push_bands(&dash, false);
        }
    }
}

#[derive(Clone, Copy)]
struct WordPieOutline {
    width: f32,
    color: Hsla,
}

impl WordPieOutline {
    fn extruded(stroke: &Stroke, scale: f32) -> Option<Self> {
        // An extruded pie uses the first gradient stop for a single solid line.
        let color = match &stroke.fill {
            Some(Fill::Linear { stops, .. }) => stops.first().map_or(stroke.color, |stop| stop.color),
            _ => stroke.color,
        };
        (stroke.width > 0 && color.alpha > 0).then(|| Self { width: stroke.width as f32 * scale / 2.0, color: hsla(color) })
    }

    fn mark(self, points: Vec<(f32, f32)>, closed: bool) -> Mark {
        Mark::StrokeBand(points, self.width, self.color, closed, LineCap::Flat, LineJoin::Miter)
    }
}

fn visible_pie_wall_arcs(start: f32, end: f32, phase: f32, cutoff: f32) -> impl Iterator<Item = (f32, f32)> {
    use std::f32::consts::{PI, TAU};

    let tangent = cutoff.clamp(0.0, 1.0).asin();
    let first_turn = ((start - phase) / TAU).floor() as i32;
    let last_turn = ((end - phase) / TAU).floor() as i32;
    (first_turn..=last_turn).filter_map(move |turn| {
        let origin = phase + turn as f32 * TAU;
        let from = start.max(origin + tangent);
        let to = end.min(origin + PI - tangent);
        (from < to).then_some((from, to))
    })
}

/// The height of a row of the outer levels of a category axis of several levels: the labels' line, with the room
/// the lines that part the categories need above and below it.
fn level_row_height(axis: &Axis, px_per_point: f32) -> f32 {
    text_height(&axis.text, px_per_point) + 8.0 * px_per_point
}

/// Wraps a horizontal category label to `max_width`, breaking after hyphens or spaces first.
fn wrap_category_label(text: &str, max_width: f32, style: &ChartText, px_per_point: f32) -> String {
    if max_width <= 0.0 || text_width(text, style, px_per_point) <= max_width {
        return text.to_string();
    }
    let mut tokens: Vec<String> = Vec::new();
    let mut cur = String::new();
    for ch in text.chars() {
        cur.push(ch);
        if ch == '-' || ch == ' ' {
            tokens.push(std::mem::take(&mut cur));
        }
    }
    if !cur.is_empty() {
        tokens.push(cur);
    }
    if tokens.len() <= 1 {
        return text.to_string();
    }
    let mut lines: Vec<String> = Vec::new();
    let mut line = String::new();
    for tok in tokens {
        let candidate = format!("{line}{tok}");
        if !line.is_empty() && text_width(&candidate, style, px_per_point) > max_width {
            lines.push(std::mem::take(&mut line));
            line = tok;
        } else {
            line = candidate;
        }
    }
    if !line.is_empty() {
        lines.push(line);
    }
    lines.join("\n")
}

/// Shortens a horizontal-bar category label with `"…"` when it is wider than `max_width`.
fn ellipsize_category_label(text: &str, max_width: f32, style: &ChartText, px_per_point: f32, res: &Resources) -> String {
    let size = style.size as f32 / 100.0 * px_per_point;
    let font = chart_font(style, text, res);
    // The width of a text, with the character spacing (`spc`) added after each character.
    let spaced = |t: &str| res.text_width(t, &font, size) + style.spacing as f32 / 100.0 * px_per_point * t.chars().count() as f32;
    if max_width <= 0.0 || spaced(text) <= max_width {
        return text.to_string();
    }
    let words: Vec<&str> = text.split_whitespace().collect();
    if words.len() > 1 {
        for count in (1..words.len()).rev() {
            let candidate = format!("{}…", words[..count].join(" "));
            if spaced(&candidate) <= max_width {
                return candidate;
            }
        }
    }
    let chars: Vec<char> = text.chars().collect();
    for count in (1..chars.len()).rev() {
        let prefix: String = chars[..count].iter().collect();
        let candidate = format!("{}…", prefix.trim_end());
        if spaced(&candidate) <= max_width {
            return candidate;
        }
    }
    "…".to_string()
}

/// A horizontal-bar category label that does not fit `max_width`, in a place with room for `lines_fit` lines of its text. Measured on PowerPoint for Windows (a chart of its own, Arial and Meiryo UI
/// text, frames of 80 to 283.5 pt; `tasks/doc/requests/2026-11-18-098-chart-windows-result.md` 1-2): where more than one line fits (4 categories in 187 pt: about 40 pt each) the label is
/// wrapped, at a space when there is one, else in the middle of a word (a Japanese text anywhere), and when the lines do not fit the last one that does ends with "…" ("ABCDEFGHIJKLMNOPQ /
/// RSTUVWXYZABCDEFGH / IJKL" in three lines; "WXYZAB…" for what is left of a fourth); where one line fits (17 categories in 153 pt: 9 pt each) it is not wrapped but ends with "…" ("ゴー…", a
/// single character where even "…" does not fit).
fn fit_category_label(text: &str, max_width: f32, lines_fit: usize, style: &ChartText, px_per_point: f32, res: &Resources) -> String {
    let size = style.size as f32 / 100.0 * px_per_point;
    let font = chart_font(style, text, res);
    let spaced = |t: &str| res.text_width(t, &font, size) + style.spacing as f32 / 100.0 * px_per_point * t.chars().count() as f32;
    if lines_fit <= 1 || max_width <= 0.0 || spaced(text) <= max_width {
        return ellipsize_category_label(text, max_width, style, px_per_point, res);
    }
    let mut lines: Vec<String> = Vec::new();
    let mut rest: &str = text;
    while !rest.is_empty() && lines.len() + 1 < lines_fit {
        // The longest start of `rest` that fits; at the last space in it when there is one (and it is not the start).
        let chars: Vec<(usize, char)> = rest.char_indices().collect();
        let mut end = 0;
        for k in 1..=chars.len() {
            let upto = chars.get(k).map_or(rest.len(), |c| c.0);
            if spaced(&rest[..upto]) > max_width {
                break;
            }
            end = upto;
        }
        if end == 0 {
            end = chars.get(1).map_or(rest.len(), |c| c.0);
        }
        let mut cut = end;
        if end < rest.len()
            && let Some(space) = rest[..end].rfind(' ')
            && space > 0
        {
            cut = space + 1;
        }
        lines.push(rest[..cut].trim_end().to_string());
        rest = rest[cut..].trim_start();
    }
    if !rest.is_empty() {
        lines.push(ellipsize_category_label(rest, max_width, style, px_per_point, res));
    }
    lines.join("\n")
}

/// Wraps `text` onto lines of at most `max_width` using measured glyph widths.
fn wrap_text_to_width(text: &str, max_width: f32, style: &ChartText, px_per_point: f32, res: &Resources) -> String {
    let size = style.size as f32 / 100.0 * px_per_point;
    let font = chart_font(style, text, res);
    let measure = |text: &str| {
        res.text_width(text, &font, size) + style.spacing as f32 / 100.0 * px_per_point * text.chars().count() as f32
    };
    wrap_measured_text(text, max_width, measure)
}

fn wrap_measured_text(text: &str, max_width: f32, measure: impl Fn(&str) -> f32) -> String {
    if max_width <= 0.0 {
        return text.to_string();
    }
    let mut out_lines: Vec<String> = Vec::new();
    for raw_line in text.lines() {
        if measure(raw_line) <= max_width {
            out_lines.push(raw_line.to_string());
            continue;
        }
        let mut tokens: Vec<String> = Vec::new();
        let mut cur = String::new();
        for ch in raw_line.chars() {
            cur.push(ch);
            // A hyphen inside a year range or a CJK run is part of the text,
            // not a break: WPS wraps "2022年-2024年部分…" as one run, while
            // breaking after the hyphen leaves a one-word first line.
            if ch == ' ' {
                tokens.push(std::mem::take(&mut cur));
            }
        }
        if !cur.is_empty() {
            tokens.push(cur);
        }
        let mut line = String::new();
        for tok in tokens {
            let candidate = format!("{line}{tok}");
            if !line.is_empty() && measure(candidate.trim_end()) > max_width {
                out_lines.push(line.trim_end().to_string());
                line = tok.trim_start().to_string();
            } else {
                line = candidate;
            }
            // A title with no word breaks, such as a Chinese title, still
            // needs to fit. Never split a combining sequence.
            while measure(line.trim_end()) > max_width {
                let mut previous = None;
                let mut boundaries = line.char_indices().filter_map(|(i, ch)| {
                    let boundary = i != 0 && !crate::rich_text::joins_previous(previous, ch);
                    previous = Some(ch);
                    boundary.then_some(i)
                });
                let Some(first) = boundaries.next() else { break };
                let cut = std::iter::once(first).chain(boundaries)
                    .take_while(|&i| measure(line[..i].trim_end()) <= max_width)
                    .last().unwrap_or(first);
                out_lines.push(line[..cut].trim_end().to_string());
                line = line[cut..].trim_start().to_string();
            }
        }
        if !line.trim_end().is_empty() {
            out_lines.push(line.trim_end().to_string());
        }
    }
    if out_lines.is_empty() { text.to_string() } else { out_lines.join("\n") }
}

fn wrapped_title_text(chart: &Chart, title: &ibis_doc_model::ChartTitle, w: f32, px_per_point: f32, res: &Resources) -> String {
    let max_w = match title.at {
        Some((fx, _)) => w - fx as f32 / 100_000.0 * w - 6.0 * px_per_point,
        // Word doughnuts leave side margins around the automatic title box.
        // Use the same wrapping width when reserving the plot and legend bands.
        None if chart.word_layout && !chart.groups.is_empty()
            && chart.groups.iter().all(|group| matches!(group.kind, ChartType::Doughnut { .. })) => 0.8 * w,
        None => w - 2.0 * CHART_PADDING_PT * px_per_point,
    };
    wrap_text_to_width(&title.text, max_w.max(w * 0.2), &title.style, px_per_point, res)
}

fn data_table_row_height(chart: &Chart, px_per_point: f32) -> f32 {
    let cat_size = chart
        .axes
        .iter()
        .find(|a| a.kind == AxisKind::Category)
        .map_or(9.0 * px_per_point, |a| a.text.size as f32 / 100.0 * px_per_point);
    let word_line_table = chart.word_layout && chart.plot_area.is_none()
        && !chart.groups.is_empty()
        && chart.groups.iter().all(|group| group.kind == ChartType::Line && group.three_d.is_none());
    let minimum = if word_line_table { 13.35 } else { 13.0 };
    (cat_size * 1.35).max(minimum * px_per_point)
}

fn data_table_header_height(chart: &Chart, px_per_point: f32) -> f32 {
    let row = data_table_row_height(chart, px_per_point);
    if chart.word_layout && chart.plot_area.is_none() && chart.groups.iter().all(|group| {
        group.kind == ChartType::Line && group.three_d.is_none()
    }) {
        // The category header has a little more vertical padding than the data rows.
        row + 1.25 * px_per_point
    } else {
        row
    }
}

/// `color` made darker (a 3-D chart's sides) by `factor` of its lightness.
fn shaded(color: Hsla, factor: f32) -> Hsla {
    Hsla { l: (color.l * factor).clamp(0.0, 1.0), ..color }
}

fn pie_light(color: Color, gain: f32, white: f32) -> Color {
    let channel = |v: u8| (f32::from(v) * gain + white).round().clamp(0.0, 255.0) as u8;
    let rgb = color.rgb;
    Color { rgb: Rgb::from_rgb(channel(rgb.r()), channel(rgb.g()), channel(rgb.b())), ..color }
}

/// Neutral illumination on the top plane, measured on opaque solid slices.
fn word_pie_top_light(color: Color) -> Color {
    pie_light(color, 1.04, 6.16)
}

fn word_pie_top(fill: &Fill, flat: bool) -> Option<Background> {
    if flat {
        return background(fill);
    }
    if let Fill::Solid(color) = fill {
        return Some(hsla(word_pie_top_light(*color)).into());
    }
    if let Fill::Pattern { background, .. } = fill {
        return Some(hsla(word_pie_top_light(*background)).into());
    }
    let mut fill = fill.clone();
    if let Fill::Linear { stops, .. } | Fill::TileLinear { stops, .. } | Fill::Path { stops, .. } = &mut fill {
        for stop in stops {
            stop.color = word_pie_top_light(stop.color);
        }
    }
    background(&fill)
}

fn pie_gradient_top_stops(stops: &[GradientStop], lit: bool) -> Vec<GradientStop> {
    if lit {
        // Insert samples before lighting so that clamping a bright channel
        // does not reduce the light over the rest of the ramp.
        let mut ramp = Vec::with_capacity(stops.len() * 8);
        for pair in stops.windows(2) {
            ramp.push(GradientStop { color: word_pie_top_light(pair[0].color), ..pair[0] });
            let span = pair[1].position.saturating_sub(pair[0].position);
            for step in 1..8 {
                let position = pair[0].position + (u64::from(span) * step / 8) as u32;
                if position > pair[0].position {
                    let color = gradient_color(stops, position as f32 / 100_000.0);
                    ramp.push(GradientStop { position, color: word_pie_top_light(color) });
                }
            }
        }
        if let Some(&stop) = stops.last() {
            ramp.push(GradientStop { color: word_pie_top_light(stop.color), ..stop });
        }
        ramp
    } else {
        stops.to_vec()
    }
}

fn gradient_color(stops: &[GradientStop], t: f32) -> Color {
    let c = crate::gradient::rgba_at_mode(stops, t, false);
    let channel = |v: f32| (v * 255.0).round() as u8;
    Color { rgb: Rgb::from_rgb(channel(c.r), channel(c.g), channel(c.b)), alpha: channel(c.a), theme: None }
}

fn word_pie_wall_color(fill: &Fill) -> Option<Color> {
    match fill {
        Fill::Solid(color) => Some(*color),
        Fill::Linear { stops, .. } | Fill::TileLinear { stops, .. } | Fill::Path { stops, .. } => {
            stops.iter().max_by_key(|stop| stop.position).map(|stop| stop.color)
        }
        Fill::Pattern { background, .. } => Some(*background),
        _ => None,
    }
}

fn pie_fill_shows_interior(fill: &Fill) -> bool {
    match fill {
        Fill::None => true,
        Fill::Solid(color) => color.alpha < 255,
        Fill::Linear { stops, .. } | Fill::TileLinear { stops, .. } | Fill::Path { stops, .. } => {
            stops.iter().any(|stop| stop.color.alpha < 255)
        }
        Fill::Pattern { background, .. } => background.alpha < 255,
        _ => false,
    }
}

fn word_pie_side(color: Color, normal: (f32, f32), flat: bool) -> Hsla {
    let (x, front) = normal;
    let (gain, white) = if flat {
        ((4.0 * front - 0.3).clamp(0.0, 1.0), 0.0)
    } else {
        // The wall's diffuse light and narrow white highlight vary across
        // the cylinder, independently of the slice's own color and yaw.
        let diffuse = 0.78 * front - 0.20 * x - 0.15 * x * x + 0.26;
        let highlight = 9.0 * (-((x + 0.19) / 0.28).powi(2)).exp();
        (diffuse.max(0.0), highlight)
    };
    hsla(pie_light(color, gain, white))
}

/// The scale and translation of a plane at a fixed depth in the chart.
#[derive(Clone, Copy)]
struct ChartPlane {
    scale: f32,
    offset: (f32, f32),
}

impl ChartPlane {
    const FRONT: Self = Self { scale: 1.0, offset: (0.0, 0.0) };

    fn at(self, (x, y): (f32, f32)) -> (f32, f32) {
        (x * self.scale + self.offset.0, y * self.scale + self.offset.1)
    }

    /// Map a point already projected on this plane onto another depth plane.
    fn to(self, back: Self) -> Self {
        let scale = back.scale / self.scale;
        Self { scale, offset: (back.offset.0 - self.offset.0 * scale, back.offset.1 - self.offset.1 * scale) }
    }
}

#[derive(Clone, Copy)]
struct ChartProjection {
    center: (f32, f32),
    shift: (f32, f32),
    convergence: f32,
}

impl ChartProjection {
    fn plane(self, depth: f32) -> ChartPlane {
        let scale = (1.0 + self.convergence * depth).recip();
        let (cx, cy) = self.center;
        let (dx, dy) = self.shift;
        ChartPlane { scale, offset: (cx * (1.0 - scale) + dx * depth * scale, cy * (1.0 - scale) - dy * depth * scale) }
    }
}

fn perspective_tangent(view: View3D) -> f32 {
    // c:perspective uses half-degrees. The lens uses the tangent of half its field of view.
    let angle = view.perspective.filter(|_| !view.right_angle_axes).unwrap_or(0).min(240);
    (f32::from(angle) * 0.25).to_radians().tan()
}

/// Project a unit surface box and fit its eight corners to the plot.
fn surface_camera(plot: Area, view: View3D) -> impl Fn(f32, f32, f32) -> ((f32, f32), f32) {
    let (pitch_sin, pitch_cos) = (view.rot_x as f32).to_radians().sin_cos();
    let (yaw_sin, yaw_cos) = (view.rot_y as f32).to_radians().sin_cos();
    let depth = 0.65 * view.depth_percent as f32 / 100.0;
    let height = 0.60 * view.height_percent.unwrap_or(100) as f32 / 100.0;
    let lens = 0.5 * perspective_tangent(view) / (1.0 + depth + height);
    let camera = move |u: f32, v: f32, value: f32| {
        let z = v * depth;
        let y = value * height;
        let x = u * yaw_cos + z * yaw_sin;
        let z = -u * yaw_sin + z * yaw_cos;
        let camera_depth = z * pitch_cos - y * pitch_sin;
        let scale = (1.0 + lens * camera_depth).recip();
        ((x * scale, -(y * pitch_cos + z * pitch_sin) * scale), camera_depth)
    };
    let (mut left, mut right, mut top, mut bottom) = (f32::INFINITY, f32::NEG_INFINITY, f32::INFINITY, f32::NEG_INFINITY);
    for u in [-0.5, 0.5] {
        for v in [-0.5, 0.5] {
            for value in [-0.5, 0.5] {
                let ((x, y), _) = camera(u, v, value);
                (left, right, top, bottom) = (left.min(x), right.max(x), top.min(y), bottom.max(y));
            }
        }
    }
    let scale = 0.95 * (plot.w / (right - left)).min(plot.h / (bottom - top));
    let cx = plot.x + (plot.w - scale * (left + right)) / 2.0;
    let cy = plot.y + (plot.h - scale * (top + bottom)) / 2.0;
    move |u, v, height| {
        let ((x, y), depth) = camera(u, v, height);
        ((cx + x * scale, cy + y * scale), depth)
    }
}

/// `color` with each of its red, green and blue times `factor` (Excel's shading of a 3-D chart's faces).
fn rgb_scaled(color: Hsla, factor: f32) -> Hsla {
    let c = color.to_rgb();
    Rgba { r: (c.r * factor).clamp(0.0, 1.0), g: (c.g * factor).clamp(0.0, 1.0), b: (c.b * factor).clamp(0.0, 1.0), a: c.a }.into()
}

/// How much of its colour a face of an Excel 3-D chart shows: a face that looks up (a column's top, the floor) 0.76 and one that looks aside (a column's side, the side
/// wall) 0.64, whatever the chart's rotation and elevation (the front, facing the viewer, shows all of it). Excel 16's PDFs of a 3-D clustered column chart exported by
/// COM at rotX 0, 15, 30, 45 and rotY 0, 20, 40, 70 (16 charts; columns 8080FF, walls and floor C0C0C0): the columns' sides were always 5252A3 (0.640 of 8080FF, of
/// 255: 0.639), their tops 6262C1 (0.766, 0.757), the side wall 7C (0.645 of C0) and the floor 91 (0.755 of C0). `target/x249g/pdfs5` of `scripts/corpus/excel_chart_probe_win.ps1`.
const EXCEL_TOP_FACE: f32 = 0.76;
const EXCEL_SIDE_FACE: f32 = 0.64;

/// Connect the front polygon to its projection on the back plane.
fn side_faces(marks: &mut Vec<Mark>, front: &[(f32, f32)], back: ChartPlane, color: Hsla, excel: bool) {
    let n = front.len();
    for i in 0..n {
        let (p, q) = (front[i], front[(i + 1) % n]);
        let level = (q.1 - p.1).abs() <= (q.0 - p.0).abs();
        let quad = vec![p, q, back.at(q), back.at(p)];
        let face = if excel {
            rgb_scaled(color, if level { EXCEL_TOP_FACE } else { EXCEL_SIDE_FACE })
        } else {
            shaded(color, if level { 0.85 } else { 0.68 })
        };
        marks.push(Mark::Fill(quad, face.into()));
    }
}

/// A 3-D line's ribbon connects each segment to its projection on the back plane.
fn ribbon_faces(marks: &mut Vec<Mark>, line: &[(f32, f32)], back: ChartPlane, color: Hsla) {
    for pair in line.windows(2) {
        let (p, q) = (pair[0], pair[1]);
        let quad = vec![p, q, back.at(q), back.at(p)];
        marks.push(Mark::Fill(quad, shaded(color, 0.72).into()));
    }
}

/// The value range an axis shows and its tick spacing.
#[derive(Clone, Copy, Debug)]
struct Scale {
    min: f64,
    max: f64,
    step: f64,
    reversed: bool,
    log_base: Option<f64>,
}

impl Scale {
    /// Position of `v` along the axis, 0 at the start and 1 at the end.
    fn at(&self, v: f64) -> f32 {
        let t = if let Some(b) = self.log_base {
            let v_safe = v.max(self.min).max(1e-12);
            let min_log = self.min.max(1e-12).log(b);
            let max_log = self.max.max(1e-12).log(b);
            let span = max_log - min_log;
            if span.abs() > 1e-12 {
                ((v_safe.log(b) - min_log) / span) as f32
            } else {
                0.0
            }
        } else {
            ((v - self.min) / (self.max - self.min)) as f32
        };
        if self.reversed { 1.0 - t } else { t }
    }

    /// The range for values from `low` to `high`, with at most `intervals`
    /// ticks' intervals when the axis chooses its own step.
    fn fit(low: f64, high: f64, axis: Option<&Axis>, intervals: f64) -> Self {
        Self::fit_with_padding(low, high, axis, intervals, 0.05, true)
    }

    fn fit_with(low: f64, high: f64, axis: Option<&Axis>, intervals: f64, headroom: bool) -> Self {
        Self::fit_with_padding(low, high, axis, intervals, if headroom { 0.05 } else { 0.0 }, headroom)
    }

    fn fit_word_mixed(low: f64, high: f64, axis: Option<&Axis>, intervals: f64) -> Self {
        let mut scale = Self::fit_with_padding(low, high, axis, intervals, 0.05, false);
        if scale.log_base.is_none() && axis.is_none_or(|axis| axis.min.is_none()) {
            // WPS leaves a fraction of the range below the lowest value,
            // then rounds down to a major tick.
            let padded_low = low - (high - low) * 0.05;
            scale.min = scale.min.min((padded_low / scale.step).floor() * scale.step);
        }
        scale
    }

    fn fit_word_xy(low: f64, high: f64, axis: Option<&Axis>, intervals: f64) -> Self {
        let mut fitted = Self::fit(low, high, axis, intervals);
        if fitted.log_base.is_none() && axis.is_none_or(|axis| axis.min.is_none())
            && Self::narrow_positive_range(low, high)
        {
            // WPS uses the first tick below the data for a narrow positive
            // range. Keep a spare interval when the lowest point is on a tick.
            let first_tick = (low / fitted.step).floor() * fitted.step;
            if low - first_tick > fitted.step * 1e-6 && (fitted.min..fitted.max).contains(&first_tick) {
                fitted.min = first_tick;
            }
        }
        fitted
    }

    fn narrow_positive_range(low: f64, high: f64) -> bool {
        low > 0.0 && high > low && high - low < high / 6.0
    }

    fn fit_with_padding(low: f64, high: f64, axis: Option<&Axis>, intervals: f64, headroom: f64, extra_negative_tick: bool) -> Self {
        let fixed_min = axis.and_then(|a| a.min).map(|n| n.0);
        let fixed_max = axis.and_then(|a| a.max).map(|n| n.0);
        let log_base = axis.and_then(|a| a.log_base).map(|n| n.0).filter(|b| *b > 1.0);
        if let Some(b) = log_base {
            let low_pos = if low > 0.0 { low } else { 1.0 };
            let min = fixed_min.filter(|m| *m > 0.0).unwrap_or_else(|| b.powf(low_pos.log(b).floor()));
            let max = fixed_max.filter(|m| *m > min).unwrap_or_else(|| b.powf(high.max(min * b).log(b).ceil()));
            return Self { min, max, step: b, reversed: axis.is_some_and(|a| a.reversed), log_base: Some(b) };
        }
        let raw_low = low;
        // Microsoft KB214075: when all values are positive and the span is less
        // than 1/6 of the maximum (`low > high * 5 / 6`), the automatic axis
        // minimum does not drop to zero.
        let narrow_positive = fixed_min.is_none() && Self::narrow_positive_range(raw_low, high);
        let low = fixed_min.unwrap_or_else(|| if narrow_positive { raw_low } else { raw_low.min(0.0) });
        let high = fixed_max.unwrap_or(high + (high - low).abs() * headroom).max(low);
        // Values all zero (an empty template), with nothing fixed: Excel's axis goes 0 to 1 in 5 steps (0.2).
        let all_zero = fixed_max.is_none() && high == 0.0 && low == 0.0;
        let high = if all_zero { 1.0 } else { high };
        let range = if high > low { high - low } else { 1.0 };
        let intervals = if all_zero { intervals.min(5.0) } else { intervals };
        let step = axis.and_then(|a| a.major_unit).map(|n| n.0).filter(|s| *s > 0.0).unwrap_or_else(|| nice_step(range / intervals));
        // Below zero, PowerPoint leaves a whole step under the lowest value
        // (measured against its PDF output: -35 and -50 both go to -100).
        let min = fixed_min.unwrap_or_else(|| {
            if low < 0.0 {
                ((low / step).floor() - f64::from(extra_negative_tick)) * step
            } else if narrow_positive {
                let floored = (low / step).floor() * step;
                if low - floored < step * 0.5 { (floored - step).max(0.0) } else { floored }
            } else {
                (low / step).floor() * step
            }
        });
        let mut max = fixed_max.unwrap_or_else(|| (high / step).ceil() * step);
        if max <= min {
            max = min + step;
        }
        Self { min, max, step, reversed: axis.is_some_and(|a| a.reversed), log_base: None }
    }

    fn ticks(&self) -> Vec<f64> {
        if let Some(b) = self.log_base {
            let mut ticks = Vec::new();
            let min_exp = (self.min.max(1e-12).log(b)).floor() as i32;
            let max_exp = (self.max.max(1e-12).log(b)).ceil() as i32;
            for exp in min_exp..=max_exp {
                let val = b.powi(exp);
                if val >= self.min - 1e-9 && val <= self.max + 1e-9 {
                    ticks.push(val);
                }
            }
            if ticks.is_empty() {
                ticks.push(self.min);
                ticks.push(self.max);
            }
            ticks
        } else {
            // Only ticks within the range: a maximum set between steps (7.7
            // million in steps of a million) has none at its end.
            let count = ((self.max - self.min) / self.step + 1e-6).floor().max(0.0);
            // Keep dense ticks distributed across the entire axis, aligned
            // to the requested interval, even when the drawing budget is hit.
            let stride = (count / 50.0).ceil().max(1.0);
            if !stride.is_finite() {
                return vec![self.min, self.max];
            }
            let count = (count / stride).floor().clamp(0.0, 50.0) as usize;
            (0..=count).map(|i| self.min + (self.step * stride) * i as f64).collect()
        }
    }
}

/// How many intervals an axis `length` pixels long divides into at most
/// when it chooses its own step: PowerPoint leaves each tick label about
/// one and a half times its extent along the axis (its height on an upright axis, its
/// width on a horizontal one), and never more than ten intervals.
/// (Measured against its PDF output: slide 24's 0–90,000 in steps of
/// 10,000, slide 12's horizontal bar to 1.5, slide 19's 0–600 in 100s.)
fn word_compact_decimal_axis(chart: &Chart, axis: Option<&Axis>, low: f64, high: f64) -> bool {
    chart.word_layout && low >= 0.0 && high > 0.0 && high < 1.0
        && axis.is_some_and(|axis| axis.format == "General" && axis.major_unit.is_none())
        && chart.legend.as_ref().is_some_and(|legend| {
            legend.side == Side::Top && legend.layout.is_none() && legend.overlay != Some(true)
        })
}

fn tick_intervals(axis: Option<&Axis>, low: f64, high: f64, length: f32, horizontal: bool, px_per_point: f32, tight: bool, word: bool) -> f64 {
    let text = axis.map(|a| a.text.clone()).unwrap_or_default();
    let size = text.size as f32 / 100.0 * px_per_point;
    let extent = if horizontal {
        let unit = axis.and_then(|a| a.display_unit).map(|u| u.0).unwrap_or(1.0);
        let format = axis.map(|a| a.format.as_str()).unwrap_or("General");
        let widest = [low, high].iter().map(|v| number_width(&format_number(v / unit, format))).fold(0.0, f32::max);
        // The widest label and two ems of room (measured on PCHT's
        // horizontal bars: 0–6 in 2s, 0–100% in 50%s across 134 pt).
        widest * size + 2.0 * size
    } else if tight && word {
        // A Word plot whose labels are turned or whose axes are mixed has
        // its tick labels diagonally out of the way; WPS fits one per em
        // (a little under it on the 45° plots).
        size * 0.95
    } else {
        size * 1.2
    };
    if extent <= 0.0 {
        return 10.0;
    }
    // (Excel's own charts put the labels of an upright axis closer: 11 steps of -40..180 in a 119 pt plot, 9 pt text.)
    if !horizontal && !tight && !word {
        // PowerPoint's upright value axis (the PDFs of a 2-D line chart, automatic axis 0..20, 7, 10, 14 and 18 pt text, plots 10 to 254pt high): the
        // labels, a line (1.2 em) each, stacked one more than the intervals, fit the axis and half a label over; and at most ten intervals.
        // `intervals + 1` labels: `(intervals + 1) * line <= length + line / 2`; every one of the 32 axes' step is the smallest of 1, 2 and 5 times
        // a power of ten that makes at most that many intervals.
        return (((length / extent) - 0.5).floor() as f64).clamp(1.0, 10.0);
    }
    // Word layouts keep the wider default spacing unless their label bands are measured.
    let factor = if horizontal { 1.5 } else if tight { 1.0 } else { 1.4 };
    ((length / (extent * factor)).floor() as f64).clamp(2.0, 10.0)
}

/// How many intervals the value axis of an Excel 3-D chart divides into at most: the labels of the upright axis, a line (1.2 em) each, are stacked two more than the intervals
/// fit the back wall's height `length`: `floor(length / (1.2 em) - 2)`, at least 1 and at most 10 (Excel 16 by COM, the first chart of `x5a-bar3d-walls`, `hPercent` 30, 40
/// and 50 % (the back wall 71.2, 93.8 and 117.8 pt high in the PDF) and tick labels of 6, 8, 10, 12, 14 and 18 pt: the major units chosen were those of at most 3, 5 and 7
/// intervals at 10 pt, and 10, 5, 3, 1, 1, 1 at 30 %: all 18 fit offsets from 1.94 to 2.27, so 2).
fn tick_intervals_3d(axis: Option<&Axis>, length: f32, px_per_point: f32) -> f64 {
    let text = axis.map(|a| a.text.clone()).unwrap_or_default();
    let size = text.size as f32 / 100.0 * px_per_point;
    if size <= 0.0 {
        return 10.0;
    }
    ((length / (size * 1.2) - 2.0).floor() as f64).clamp(1.0, 10.0)
}

/// Horizontal bars use the labels of a preliminary axis to estimate
/// their spacing. A data maximum of 7.3 is labelled 8; the raw decimal
/// would unnecessarily reduce its axis to 0, 5 and 10. Scatter axes keep
/// their existing extent estimate until their independent layout is fitted.
fn bar_tick_intervals(axis: Option<&Axis>, low: f64, high: f64, length: f32, px_per_point: f32) -> f64 {
    let labels = Scale::fit(low, high, axis, 10.0);
    tick_intervals(axis, labels.min, labels.max, length, true, px_per_point, false, false)
}

/// 1, 2 or 5 times a power of ten, at least `raw`. With a tenth of the
/// range, this is the smallest such step that divides the axis into at
/// most ten intervals, as Excel chooses it.
fn nice_step(raw: f64) -> f64 {
    if raw <= 0.0 || !raw.is_finite() {
        return 1.0;
    }
    let magnitude = 10f64.powf(raw.log10().floor());
    [1.0, 2.0, 5.0, 10.0].into_iter().map(|m| m * magnitude).find(|s| *s >= raw).unwrap_or(10.0 * magnitude)
}

fn series_color(series: &Series) -> Option<Hsla> {
    match &series.fill {
        Fill::Solid(c) => Some(hsla(*c)),
        Fill::Linear { stops, .. } | Fill::TileLinear { stops, .. } => stops.first().map(|s| hsla(s.color)),
        Fill::Path { stops, .. } => stops.last().map(|s| hsla(s.color)),
        _ => series.stroke.as_ref().map(|s| hsla(s.color)),
    }
}

fn point_fill(series: &Series, index: usize) -> &Fill {
    series.point_fills.iter().find(|(i, _)| *i == index).map(|(_, f)| f).unwrap_or(&series.fill)
}

/// A point's explicit fill wins; otherwise use the marker's own fill.
/// The series fill belongs to the line/area and can differ from its marker.
fn marker_fill<'a>(series: &'a Series, index: usize, marker: &'a ibis_doc_model::Marker) -> &'a Fill {
    series.point_fills.iter().find(|(i, _)| *i == index).map(|(_, fill)| fill).unwrap_or(&marker.fill)
}

fn point_stroke(series: &Series, index: usize) -> Option<&Stroke> {
    match series.point_strokes.iter().find(|(i, _)| *i == index) {
        Some((_, stroke)) => stroke.as_ref(),
        None => series.stroke.as_ref(),
    }
}

fn pie_slice_has_contour(series: &Series, index: usize, point_shape: Option<&ChartShape3D>) -> bool {
    // A point that defines its own outline uses only its own contour.
    point_shape.is_some_and(|shape| shape.contour_width > 0)
        || (series.shape_3d.contour_width > 0 && !series.point_strokes.iter().any(|(point, _)| *point == index))
}

fn is_round(group: &ChartGroup) -> bool {
    matches!(group.kind, ChartType::Pie { .. } | ChartType::Doughnut { .. } | ChartType::OfPie { .. })
}

fn is_of_pie(group: &ChartGroup) -> bool {
    matches!(group.kind, ChartType::OfPie { .. })
}

fn is_radar(group: &ChartGroup) -> bool {
    matches!(group.kind, ChartType::Radar { .. })
}

fn is_word_xy(chart: &Chart) -> bool {
    chart.word_layout && !chart.groups.is_empty() && chart.groups.iter().all(is_scatter)
}

fn is_word_waterfall(chart: &Chart) -> bool {
    // Waterfalls are synthesized as stacked columns, including ones with their connectors hidden.
    chart.word_layout && matches!(chart.ex, Some(ChartEx::Synthesized { .. }))
        && chart.groups.first().is_some_and(|group| {
            group.grouping == Grouping::Stacked && matches!(group.kind, ChartType::Bar { horizontal: false, .. })
        })
}

fn is_surface(group: &ChartGroup) -> bool {
    matches!(group.kind, ChartType::Surface { .. })
}

fn surface_min_max(group: &ChartGroup) -> (f64, f64) {
    let mut min = f64::INFINITY;
    let mut max = f64::NEG_INFINITY;
    for ser in &group.series {
        for v in ser.values.iter().flatten() {
            if v.0 < min { min = v.0; }
            if v.0 > max { max = v.0; }
        }
    }
    if min.is_infinite() || max.is_infinite() {
        (0.0, 100.0)
    } else if (max - min).abs() < 1e-6 {
        (min, min + 10.0)
    } else {
        (min, max)
    }
}

fn surface_band_color(t: f32) -> Hsla {
    let t_clamped = t.clamp(0.0, 1.0);
    if t_clamped < 0.25 {
        hsla(ibis_doc_model::Color::opaque(ibis_doc_model::Rgb(0x5B9BD5)))
    } else if t_clamped < 0.50 {
        hsla(ibis_doc_model::Color::opaque(ibis_doc_model::Rgb(0xED7D31)))
    } else if t_clamped < 0.75 {
        hsla(ibis_doc_model::Color::opaque(ibis_doc_model::Rgb(0xA5A5A5)))
    } else {
        hsla(ibis_doc_model::Color::opaque(ibis_doc_model::Rgb(0xFFC000)))
    }
}

/// The radius of a chart area's rounded corners, in EMU.
const ROUNDED_CORNER_EMU: f32 = 8.0 * 12_700.0;

/// Draw `chart` filling `frame` (frame-relative, so x and y are ignored).
/// Where an axis sits follows where it crosses the axis it crosses (`crosses`: at that one's start, at its
/// end; the default is at zero, which is at the start for the axes drawn here), turned about when that
/// axis runs the other way round (a reversed category axis puts the value axis at the right, or at the top
/// of horizontal bars; a reversed value axis puts the category axis at the top). An axis that crosses at
/// the far end (`crosses` at the maximum, with the other axis the usual way round) is drawn on the far
/// side (right, or top) whatever its `axPos` says, as Excel and PowerPoint work it out from the crossing.
/// `None` if no axis moves.
fn crossing_adjusted(chart: &Chart) -> Option<Chart> {
    let moves = |a: &Axis| -> bool {
        if a.crosses_at.is_some() || a.deleted || !matches!(a.kind, AxisKind::Value | AxisKind::Category) {
            return false;
        }
        let Some(other) = a.cross_axis_id.and_then(|id| chart.axes.iter().find(|b| b.source_id == Some(id) || b.id == id)) else { return false };
        let far = (a.crosses == Some(ibis_doc_model::AxisCrosses::Maximum)) != other.reversed;
        let declared_far = matches!(a.side, Side::Right | Side::Top);
        far != declared_far
    };
    if !chart.axes.iter().any(|a| moves(a)) {
        return None;
    }
    let mut copy = chart.clone();
    for (axis, original) in copy.axes.iter_mut().zip(&chart.axes) {
        if moves(original) {
            axis.side = match axis.side {
                Side::Left => Side::Right,
                Side::Right => Side::Left,
                Side::Top => Side::Bottom,
                Side::Bottom => Side::Top,
            };
        }
    }
    Some(copy)
}

/// The value the bars (and areas) of `group` start from: where its category axis crosses the value axis
/// (zero by default, the scale's end for `crosses` at the minimum or maximum, or `crossesAt`).
fn base_value_of(chart: &Chart, group: &ChartGroup, s: &Scale) -> f64 {
    let at = group.axes.iter().filter_map(|id| chart.axis(*id)).find(|a| a.kind == AxisKind::Category);
    let value = match at {
        Some(a) => match (a.crosses_at, a.crosses) {
            (Some(v), _) => v.0,
            (None, Some(ibis_doc_model::AxisCrosses::Maximum)) => s.max,
            (None, Some(ibis_doc_model::AxisCrosses::Minimum)) => s.min,
            _ => 0.0,
        },
        None => 0.0,
    };
    value.clamp(s.min, s.max)
}

/// Whether a number format shows a percentage with no decimal digits (`0%`, `#0%`, `#,##0%`, `0 %`): its first section has a `%` and no `.` before it. Only `0%` was checked against PowerPoint.
fn percent_format_without_decimals(format: &str) -> bool {
    let first = format.split(';').next().unwrap_or("");
    let quoted_out: String = first.split('"').step_by(2).collect();
    quoted_out.contains('%') && !quoted_out.contains('.')
}

fn pie_magnitude(value: f64, signed_slices: bool) -> f64 {
    let magnitude = if signed_slices { value.abs() } else { value };
    magnitude.max(0.0)
}

/// The whole percentages of a pie's slices whose magnitudes add up to 100: each share rounded down, then the 1% that are missing given, one each, to the shares with the largest
/// fractions (the first of equals first). PowerPoint 16.0.20527.20088's PDF of nine pies (`chart-pie-percent-rounding`, labels `0%`): 8.2 3.2 1.4 1.2 0.9 is 55 22 9 8 6 (plain rounding:
/// 21 for the second, 99 in all) and three equal values are 34 33 33; a share with a decimal format (`0.0%`) is rounded alone (33.3 33.3 33.3).
/// WPS Word's projected pie includes negative magnitudes and retains the sign in the resulting labels.
fn whole_percentages(values: &[Option<ibis_doc_model::Number>], signed_slices: bool) -> Option<Vec<Option<i64>>> {
    let magnitudes: Vec<f64> = values.iter().map(|v| v.map_or(0.0, |n| pie_magnitude(n.0, signed_slices))).collect();
    let total: f64 = magnitudes.iter().sum();
    if total <= 0.0 {
        return None;
    }
    let shares: Vec<f64> = magnitudes.iter().map(|v| v / total * 100.0).collect();
    let mut whole: Vec<i64> = shares.iter().map(|s| (s + 1e-9).floor() as i64).collect();
    let mut missing = 100 - whole.iter().sum::<i64>();
    let mut order: Vec<usize> = (0..shares.len()).filter(|i| magnitudes[*i] > 0.0).collect();
    order.sort_by(|a, b| {
        let (fa, fb) = (shares[*a] - whole[*a] as f64, shares[*b] - whole[*b] as f64);
        fb.partial_cmp(&fa).unwrap_or(std::cmp::Ordering::Equal).then(a.cmp(b))
    });
    for i in order {
        if missing <= 0 {
            break;
        }
        whole[i] += 1;
        missing -= 1;
    }
    Some(whole.into_iter().zip(magnitudes).zip(values).map(|((whole, magnitude), value)| {
        let sign = if signed_slices && value.is_some_and(|n| n.0 < 0.0) { -1 } else { 1 };
        (magnitude > 0.0).then_some(whole * sign)
    }).collect())
}

/// Whether a pie's data label, with no `c:separator`, stands on two lines: a category name with the percentage and nothing else (PowerPoint 16.0.20527.20088's PDFs of every
/// pair and triple of category name, value, percentage and series name, at bestFit, outEnd and ctr: all the others are joined with ", ").
fn pie_label_on_two_lines(labels: &ibis_doc_model::DataLabels) -> bool {
    labels.separator.is_none() && labels.show_category && labels.show_percent && !labels.show_value && !labels.show_series_name
}

/// The front plane and the depth offsets (right, up) of a right-angle 3-D chart's box in a presentation, fitted into the plot area `inner`
/// (the `inner` manual layout, or the automatic plot area). From PowerPoint 16.0.20527.20088's PDFs of 3-D column charts (the front plane's ticks and
/// the back wall's edges in the wall bitmap; 25 charts: rotX 0, 15, 30, rotY 0, 20, 40, depth 50, 100, 200 %, hPercent 50 and 200, 1 to 3 series, 6 and 12
/// categories, gapWidth, gapDepth, `standard` and `clustered` grouping, and the plot area's size):
/// - the box is a front plane of `n_cat` bands, and a depth `D`; the depth goes right by D x sin(rotY) and up by D x sin(rotX) (0.342, 0.639, 0 of the
///   band for rotY 20, 40, 0 and 0.259, 0.503, 0 for rotX 15, 30, 0; measured 0.342, 0.639, 0.003 and 0.261, 0.503, 0.002);
/// - `D` is a band for each series in `standard` grouping (series one behind the other; gapWidth and gapDepth change nothing); in `clustered` grouping (the
///   series side by side in a row) it is a bar's width x (1 + gapDepth) where a bar's width is the band over (series - (series - 1) x overlap + gapWidth)
///   (a band for one series with the gaps at 150; 0.714, 0.556 of a band for 2 and 3 series, 0.714 for 3 series at gapWidth 50, 0.333 at gapDepth 50; measured
///   0.707, 0.547, 0.707, 0.33); times the depth percentage;
/// - the plane's height is its width times a ratio times the height percentage; when there is none (automatic), the height percentage is 100 x the plot area's
///   height over its width. For `clustered` grouping the ratio is 1, as ECMA-376 says (`c:hPercent` is the height as a percentage of the width: 0.7096 of the width in a
///   351.9 x 249.66pt plot area, for 1, 2 and 3 series, whatever the depth; hPercent 50 gives 0.5). For `standard` it is 0.5 (0.3548 of the width; hPercent 50 and 200 give
///   0.25 and 1.0) for one series, and PowerPoint's is 7/12 from two series on (0.4139 for 2 and for 3 series, 12 categories): the 0.5 and the 7/12 are as measured,
///   and why is not understood (not the depth: one series at depth 200% is 0.3548 as at 100%, and 2 and 3 series have 2 and 3 bands of depth and the same 0.4139), so only the
///   0.5 is used;
/// - the largest box that fits goes in the plot area, centred. (PowerPoint's boxes are about 2pt smaller on each side, 1.6% of the width: the front plane's left
///   edge is 1.97pt inside the plot area in all the charts, and 0 to 2.7pt short on the right; nothing about the walls' thickness or lines explains it, so it is left out.)
fn powerpoint_3d_box(inner: Area, view: &ibis_doc_model::View3D, n_cat: usize, n_ser: usize, gap_width: u32, overlap: i32, px_per_point: f32) -> (Area, f32, f32) {
    let _ = px_per_point;
    let (avail_w, avail_h) = (inner.w.max(10.0), inner.h.max(10.0));
    let series = n_ser.max(1) as f32;
    let depth_bands = if view.series_in_depth {
        series
    } else {
        let bar = 1.0 / (series - (series - 1.0) * overlap as f32 / 100.0 + gap_width as f32 / 100.0);
        bar * (1.0 + view.gap_depth as f32 / 100.0)
    } * view.depth_percent as f32 / 100.0;
    let deep = depth_bands / n_cat.max(1) as f32;
    let kx = deep * (view.rot_y as f32).to_radians().sin().abs();
    let ky = deep * (view.rot_x as f32).to_radians().sin().abs();
    let height_percent = view.height_percent.map_or(100.0 * inner.h / inner.w, |p| p as f32);
    let ratio = if view.series_in_depth { 0.5 } else { 1.0 };
    let kh = ratio * height_percent / 100.0;
    let front_w = (avail_w / (1.0 + kx)).min(avail_h / (kh + ky)).max(10.0);
    let (dx, dy, front_h) = (kx * front_w, ky * front_w, kh * front_w);
    let left = inner.x + (inner.w - (front_w + dx)) / 2.0;
    let top = inner.y + (inner.h - (front_h + dy)) / 2.0 + dy;
    (Area { x: left, y: top, w: front_w, h: front_h }, dx, dy)
}

pub fn chart_element(chart: &Chart, frame: EmuRect, scale: f32, res: &Resources) -> Div {
    if frame.width <= 0 || frame.height <= 0 {
        return div();
    }
    let supported = chart.axes.iter().any(|a| a.kind == AxisKind::Series).then(|| {
        let mut copy = chart.clone();
        copy.axes.retain(|a| a.kind != AxisKind::Series);
        copy
    });
    let chart = supported.as_ref().unwrap_or(chart);
    // A treemap and a sunburst have no groups or axes of their own (the
    // invisible ones they were read with are not drawn).
    let tree_only = matches!(chart.ex, Some(ChartEx::Treemap { .. } | ChartEx::Sunburst(_))).then(|| {
        let mut copy = chart.clone();
        copy.groups.clear();
        copy.axes.clear();
        copy
    });
    let chart = tree_only.as_ref().unwrap_or(chart);
    let fitted = fit_substitutes(chart, res);
    let chart = fitted.as_ref().unwrap_or(chart);
    let crossed = crossing_adjusted(chart);
    let chart = crossed.as_ref().unwrap_or(chart);
    let (w, h) = (frame.width as f32 * scale, frame.height as f32 * scale);
    let px_per_point = scale * EMU_PER_POINT as f32;
    let word_3d = chart.is_word_3d();
    let word_xy = is_word_xy(chart);
    let word_crop = chart.word_layout.then(|| word_chart_png_area(chart, frame));
    // These ChartEx layouts match Word's grid positions at native resolution.
    // Legacy charts still need plot-position corrections before snapping their gridlines.
    let raster_crop = word_crop.filter(|_| !VECTOR_EXPORT.with(|active| active.get()));
    let grid_crop = raster_crop.filter(|_| matches!(chart.ex, Some(ChartEx::Synthesized { .. } | ChartEx::Box { .. })));
    let axis_crop = grid_crop.or_else(|| raster_crop.filter(|_| matches!(chart.ex, Some(ChartEx::Funnel))));
    let word_pie = chart.is_word_3d_pie();
    let word_doughnut = chart.word_layout && !chart.groups.is_empty()
        && chart.groups.iter().all(|group| matches!(group.kind, ChartType::Doughnut { .. }));
    let plot = if tree_only.is_some() {
        tree_plot(chart, w, h, px_per_point, res)
    } else if let Some(rect) = chart.plot_area {
        Area::of(rect, w, h)
    } else if word_pie || word_doughnut {
        let plot = word_pie_plot(chart, w, h, px_per_point, res, WordPiePlot::LabelAnchors);
        let has_outer_labels = word_doughnut && chart.groups.iter().flat_map(|group| &group.series)
            .any(|series| word_pie_has_outer_labels(series, false));
        word_pie_label_inset(plot, has_outer_labels)
    } else {
        automatic_plot(chart, w, h, px_per_point, res)
    };
    let plot = side_axes_layout(chart, plot, w, px_per_point, res);
    let (mut plot, word_slanted_columns) = slanted_labels_layout(chart, plot, h, px_per_point, res);
    let column_crop = raster_crop.filter(|_| word_slanted_columns);
    let picture_column_em = (!word_slanted_columns)
        .then(|| word_picture_column_em(chart, px_per_point)).flatten();
    let picture_column_crop = raster_crop.filter(|_| picture_column_em.is_some());
    if let Some(em) = picture_column_em {
        // WPS leaves extra room above the plot for the values and below it for the categories.
        let left = plot.x + 0.4 * em;
        let right = plot.right() - 0.55 * em;
        let top = plot.y + 1.33 * em;
        let bottom = plot.bottom() - 0.5 * em;
        plot = Area { x: left, y: top, w: (right - left).max(1.0), h: (bottom - top).max(1.0) };
    }
    let unframed_picture_column = (!word_slanted_columns)
        .then(|| word_unframed_picture_column_category(chart)).flatten();
    if let Some(axis) = unframed_picture_column {
        // With no legend or plot outline, WPS places half a category em
        // above and below the automatic grid.
        let inset = 0.5 * axis.text.size as f32 / 100.0 * px_per_point;
        plot.y += inset;
        plot.h = (plot.h - 2.0 * inset).max(1.0);
    }
    let legacy_grid_crop = picture_column_crop.or_else(|| raster_crop.filter(|_| unframed_picture_column.is_some()));
    let grid_crop = grid_crop.or(legacy_grid_crop);
    let axis_crop = axis_crop.or(legacy_grid_crop);
    let data_table = chart.data_table.as_ref().filter(|_| !word_pie);
    let bottom_axis_title = chart.axes.iter().any(|axis| {
        axis.side == Side::Bottom && !axis.deleted && axis.title.is_some()
    });
    let low_category = chart.axes.iter().find(|axis| {
        axis.kind == AxisKind::Category && axis.side == Side::Bottom && !axis.deleted
            && axis.show_labels && axis.labels_low && axis.label_rotation == 0
    });
    let plain_line_chart = !chart.groups.is_empty() && chart.groups.iter().all(|group| group.kind == ChartType::Line);
    let compact_low_axis = chart.word_layout && plain_line_chart && chart.plot_area.is_some()
        && data_table.is_none() && low_category.is_some()
        && chart.legend.as_ref().is_some_and(|legend| {
            legend.side == Side::Bottom && legend.layout.is_none() && legend.overlay != Some(true)
        });
    let low_axis_gap = |axis: &Axis| {
        let offset = axis.label_offset as f32 / 100.0;
        (1.0 + if compact_low_axis { 1.5 } else { 3.0 } * offset) * px_per_point
    };
    let low_axis_clearance = if compact_low_axis { px_per_point } else { 2.0 * px_per_point };
    let reserved_legend = chart.legend.as_ref().filter(|legend| {
        chart.word_layout
            && match legend.side {
                Side::Top => plain_line_chart,
                Side::Bottom => data_table.is_some() || (legend.layout.is_some() && bottom_axis_title)
                    || (plain_line_chart && low_category.is_some()),
                _ => false,
            }
            && legend.overlay != Some(true)
            && legend.layout.is_none_or(|rect| {
                // A manually moved legend keeps its original legendPos.
                // Reserve the axis band only if its actual box is on that edge.
                let bounds = Area::of(rect, w, h);
                let legend_center_y = bounds.y + bounds.h / 2.0;
                let plot_center_y = plot.y + plot.h / 2.0;
                bounds.x < plot.right() && bounds.right() > plot.x
                    && match legend.side {
                        Side::Top => legend_center_y <= plot_center_y,
                        Side::Bottom => legend_center_y >= plot_center_y,
                        _ => false,
                    }
            })
    }).map(|legend| {
        let (element, mut bounds) = legend_element(chart, legend, w, h, px_per_point, res, word_pie, None, None);
        let mut offset = 0.0;
        if legend.side == Side::Bottom && legend.layout.is_none() && chart.plot_area.is_some()
            && plain_line_chart && data_table.is_none()
            && let Some(axis) = low_category
        {
            // Use spare room below an automatic legend before reducing a
            // manually sized plot to clear the category labels.
            let needed = plot.bottom() + low_axis_gap(axis) + low_axis_clearance
                + text_height(&axis.text, px_per_point) - bounds.y;
            offset = needed.max(0.0).min((h - bounds.bottom() - 3.0 * px_per_point).max(0.0));
            bounds.y += offset;
        }
        let element = if offset > 0.0 {
            div().absolute().left_0().top(px(offset)).w(px(w)).h(px(h)).child(element)
        } else {
            element
        };
        (legend.side, (element, bounds))
    });
    let bottom_legend_bounds = reserved_legend.as_ref().filter(|(side, _)| *side == Side::Bottom)
        .map(|(_, (_, bounds))| *bounds);
    let word_line_table = chart.word_layout && plain_line_chart && chart.plot_area.is_none();
    let word_table_left = data_table.filter(|_| {
        chart.word_layout && !chart.groups.iter().any(|group| {
            matches!(group.kind, ChartType::Bar { horizontal: true, .. })
        })
    }).and_then(|table| {
        let style = data_table_text(chart);
        let size = style.size as f32 / 100.0 * px_per_point;
        let name_inset = if word_line_table && table.show_keys { 3.0 }
            else if word_column_table_manual_title(chart) && table.show_keys { 2.75 }
            else { 2.5 };
        let left = (plot.x - name_inset * size).max(2.0 * px_per_point);
        let width = chart.groups.iter().flat_map(|group| &group.series)
            .map(|series| res.text_width(&series.name, &chart_font(&style, &series.name, res), size))
            .fold(0.0, f32::max);
        let keys = if table.show_keys { (data_table_key_width(chart) + 3.0) * px_per_point } else { 0.0 };
        let (leading, trailing) = data_table_name_padding(chart, table);
        let start = plot.x.max(left + width + keys + (leading + trailing) * px_per_point);
        let right = plot.right();
        if start < right - plot.w * 0.5 {
            plot.x = start;
            plot.w = right - start;
            Some(left)
        } else {
            None
        }
    });
    if data_table.is_some() {
        let count = chart.groups.iter().flat_map(|g| &g.series).count().max(1);
        let row_h = data_table_row_height(chart, px_per_point);
        let table_bottom = bottom_legend_bounds.map_or(h, |bounds| bounds.y);
        let gap = if chart.word_layout && bottom_legend_bounds.is_some() {
            row_h * if word_line_table { 0.65 } else if word_column_table_manual_title(chart) { 0.75 } else { 0.5 }
        } else {
            0.0
        };
        let header = data_table_header_height(chart, px_per_point);
        let gap = if word_line_table { (gap - (header - row_h)).max(0.0) } else { gap };
        let max_bottom = table_bottom - CHART_PADDING_PT * px_per_point - gap - header - count as f32 * row_h;
        if plot.bottom() > max_bottom {
            plot.h = (max_bottom - plot.y).max(20.0 * px_per_point);
        }
    } else if let Some(legend) = bottom_legend_bounds {
        // Axis titles follow the plot edge, so reserve their full height
        // before producing either the marks or the title labels.
        for axis in chart.axes.iter().filter(|axis| axis.side == Side::Bottom && !axis.deleted) {
            if let Some(title) = &axis.title {
                let size = axis.text.size as f32 / 100.0 * px_per_point;
                let offset = if axis.show_labels { size * 1.5 } else { 0.0 } + 4.0 * px_per_point;
                let height = label_line(&title.text, &title.style, px_per_point, res)
                    * title.text.lines().count().max(1) as f32;
                let bottom = legend.y - offset - height - 2.0 * px_per_point;
                plot.h = plot.h.min((bottom - plot.y).max(20.0 * px_per_point));
            }
        }
        if let Some(axis) = low_category {
            let gap = low_axis_gap(axis);
            let height = text_height(&axis.text, px_per_point);
            let bottom = legend.y - gap - height - low_axis_clearance;
            plot.h = plot.h.min((bottom - plot.y).max(20.0 * px_per_point));
        }
    }
    if let Some((Side::Top, (_, legend))) = &reserved_legend {
        // The highest value tick is centered on the top edge of the plot.
        let half_tick = chart.axes.iter()
            .filter(|axis| axis.kind == AxisKind::Value && !axis.deleted && axis.show_labels)
            .map(|axis| text_height(&axis.text, px_per_point) / 2.0)
            .fold(0.0, f32::max);
        let upright_label_em = chart.legend.as_ref()
            .filter(|source| source.layout.is_none() && chart.plot_area.is_none())
            .filter(|source| legend.h > 2.5 * source.text.size as f32 / 100.0 * px_per_point)
            .and_then(|_| chart.axes.iter().find(|axis| {
                axis.kind == AxisKind::Category && axis.side == Side::Bottom
                    && !axis.deleted && axis.show_labels
            }))
            .filter(|axis| {
                if axis.label_rotation.abs() >= 5_400_000 {
                    return true;
                }
                if axis.label_rotation != 0 || axis.fixed_label_rotation || axis.stagger_labels
                    || axis.date || !axis.category_levels.is_empty()
                {
                    return false;
                }
                let room = plot.w / category_count(chart).max(1) as f32 * axis.label_skip.max(1) as f32;
                crowded_rotation(&axis.text, room, px_per_point) == -5_400_000
                    && chart.groups.iter().flat_map(|group| &group.series)
                        .find(|series| !series.categories.is_empty())
                        .is_some_and(|series| series.categories.iter().any(|name| {
                            text_width(name, &axis.text, px_per_point) > room * CATEGORY_LABEL_FIT
                        }))
            })
            .map_or(0.0, |axis| axis.text.size as f32 / 100.0 * px_per_point);
        // A multiline top legend and upright bottom labels each need clearance
        // from the grid. Keep the clearance proportional to the axis font.
        let upright_margin = if upright_label_em > 0.0 { WORD_CHART_EMU_PER_PIXEL as f32 * scale } else { 0.0 };
        let bottom_clearance = (upright_label_em - upright_margin).max(0.0)
            .min((plot.h - 20.0 * px_per_point).max(0.0));
        plot.h -= bottom_clearance;
        let top = (legend.bottom() + half_tick + 2.0 * px_per_point + upright_label_em + 2.0 * upright_margin)
            .clamp(plot.y, plot.y.max(plot.bottom() - 20.0 * px_per_point));
        plot.h -= top - plot.y;
        plot.y = top;
        // Keep the default right margin clear of the outer upright category
        // label. The grid and its left value axis move together.
        let shift = (upright_label_em * 0.65).min((plot.x - CHART_PADDING_PT * px_per_point).max(0.0));
        plot.x -= shift;
        let inset = upright_margin.min((plot.w - 1.0).max(0.0) / 2.0);
        plot.x += inset;
        plot.w -= 2.0 * inset;
        if chart.plot_area.is_none() && chart.data_table.is_none() && chart.axes.iter().any(|axis| {
            if axis.kind != AxisKind::Value || axis.deleted || axis.side != Side::Left {
                return false;
            }
            let (low, high) = value_range(chart, axis.id);
            word_compact_decimal_axis(chart, Some(axis), low, high)
        }) {
            // Leave less side room for one-digit decimals, and reserve
            // clearance below the plot for the slanted category labels.
            let left = (2.25 * px_per_point).min((plot.x - CHART_PADDING_PT * px_per_point).max(0.0));
            plot.x -= left;
            plot.w += left;
            // Outside ticks already reserve this band in automatic_plot.
            let has_tick_clearance = chart.axes.iter().any(|axis| {
                axis.kind == AxisKind::Category && axis.side == Side::Bottom
                    && !axis.deleted && axis.show_labels && axis.ticks_outside
            });
            if !has_tick_clearance {
                plot.h -= (3.75 * px_per_point).min((plot.h - 20.0 * px_per_point).max(0.0));
            }
        }
    }

    // Bars, lines and areas use a common plot box. Pies and surfaces project their own geometry.
    let box_group = chart.groups.iter().find(|g| matches!(g.kind, ChartType::Bar { .. } | ChartType::Line | ChartType::Area) && g.three_d.is_some());
    let view3d = box_group.and_then(|g| g.three_d);
    // The series of a 3-D chart stand one behind the other for `standard` grouping; for `clustered` (in a presentation; a sheet's are as Excel's) side by side in a row.
    let series_behind_each_other = chart.excel_layout || view3d.is_none_or(|v| v.series_in_depth);
    let mut powerpoint_front: Option<Area> = None;
    let depth_offset = view3d.map(|v| {
        if chart.excel_layout || !v.right_angle_axes {
            let kx = (v.rot_y as f32).to_radians().sin() / 20f32.to_radians().sin();
            let ky = (v.rot_x as f32).to_radians().sin() / 15f32.to_radians().sin();
            let (kx, ky) = if chart.word_layout {
                (kx.clamp(-3.0, 3.0), ky.clamp(-3.0, 3.0))
            } else {
                (kx.abs().clamp(0.3, 3.0), ky.abs().clamp(0.3, 3.0))
            };
            let base = ((0.055 * plot.w).min(0.098 * plot.h) * v.depth_percent as f32 / 100.0)
                .min(0.25 * plot.w.min(plot.h));
            (base * kx, base * ky)
        } else {
            let series = box_group.filter(|g| g.grouping == Grouping::Standard).map_or(1, |g| g.series.len().max(1));
            let (gap_width, overlap) = match box_group.map(|g| g.kind) {
                Some(ChartType::Bar { gap_width, overlap, .. }) => (gap_width, overlap),
                _ => (150, 0),
            };
            let (front, dx, dy) = powerpoint_3d_box(plot, &v, category_count(chart).max(1), series, gap_width, overlap, px_per_point);
            powerpoint_front = Some(front);
            (dx, dy)
        }
    });
    let _box_plot = plot;
    let mut excel_3d_box = false;
    if let Some(front) = powerpoint_front {
        plot = front;
    } else if let Some((dx, dy)) = depth_offset {
        plot = Area { x: plot.x + (-dx).max(0.0), y: plot.y + dy.max(0.0), w: (plot.w - dx.abs()).max(10.0), h: (plot.h - dy.abs()).max(10.0) };
        excel_3d_box = chart.excel_layout;
        // With right-angle axes the back wall is `hPercent` per cent as high as wide (ECMA-376; Excel's PDF of `x5a-bar3d-walls`, hPercent 50: the back wall 239 x 119.8 pt; and
        // 20, 30, 40 and 50 % by COM export: 0.194, 0.300, 0.395 and 0.496 of the width). A box higher than the plot area allows is as wide as its height lets it be.
        if let Some(percent) = view3d.filter(|v| excel_3d_box && v.right_angle_axes).and_then(|v| v.height_percent) {
            let wanted = plot.w * percent as f32 / 100.0;
            if wanted < plot.h {
                plot.y += (plot.h - wanted) / 2.0;
                plot.h = wanted;
            } else {
                let width = (plot.h * 100.0 / percent as f32).max(10.0);
                plot.x += (plot.w - width) / 2.0;
                plot.w = width;
            }
        }
    }
    let depth = view3d.zip(depth_offset).map(|(view, shift)| ChartProjection {
        center: (plot.x + plot.w / 2.0, plot.y + plot.h / 2.0),
        shift,
        convergence: 0.2 * perspective_tangent(view) * (view.depth_percent as f32 / 100.0),
    });
    // In Word, a radar or doughnut's automatic plot fill and frame are
    // bounded by the square containing its web or outer ring.
    let word_plot_square = if chart.word_layout && chart.plot_area.is_none() && !chart.groups.is_empty() {
        if chart.groups.iter().all(is_radar) {
            Some(plot.centered_square(radar_radius(plot, px_per_point)))
        } else if word_doughnut {
            Some(plot.centered_square(round_chart_radius(chart, plot, 0.0, px_per_point)))
        } else {
            None
        }
    } else {
        None
    };
    let word_plot_style = word_pie || word_plot_square.is_some();
    let flat_word_plot = chart.word_layout && depth.is_none();
    let plot_gradient = flat_word_plot && crate::gradient::is_gradient(&chart.plot_background);
    let plot_pattern = flat_word_plot && matches!(chart.plot_background, Fill::Pattern { .. });
    let plot_shadow = chart.plot_outer_shadow.filter(|_| word_pie);
    let painted_plot = if word_pie
        && chart.plot_area.is_none()
        && (chart.plot_background != Fill::None || chart.plot_border.is_some() || plot_shadow.is_some())
    {
        word_pie_painted_plot(chart, frame, scale, res)
    } else {
        word_plot_square.map_or(plot, |area| snap_word_plot(chart, frame, scale, area))
    };
    let mut marks = Vec::new();
    // The bars with a shadow inside (`a:innerShdw` of the series): their rectangles (x, y, w, h) and the shadow.
    let mut inner_shadows: Vec<((f32, f32, f32, f32), ibis_doc_model::Shadow)> = Vec::new();
    let mut bar_pictures = Vec::new();
    let mut labels = Vec::new();
    let mut movable_line_labels = Vec::new();
    let mut rotated = Vec::new();
    if let Some(depth) = depth {
        // Floor, back wall and the visible side wall share the data's projection.
        let wall = hsla(ibis_doc_model::Color::opaque(ibis_doc_model::Rgb(0x868686)));
        let line_w = 0.75 * scale;
        let (l, r, t, b) = (plot.x, plot.right(), plot.y, plot.bottom());
        let back = depth.plane(1.0);
        let side_x = if depth.shift.0 < 0.0 { r } else { l };
        let floor = vec![(l, b), (r, b), back.at((r, b)), back.at((l, b))];
        // (The floor is Excel's light grey on a sheet; in a presentation, with no fill of its own, it is clear: PowerPoint's PDF.)
        // (An Excel chart whose walls have a fill: the floor shows 0.76 of it and the side wall 0.64, as the columns' tops and sides do: `EXCEL_TOP_FACE`.)
        let walls_solid = if chart.excel_layout { background_color(&chart.plot_background) } else { None };
        if chart.excel_layout {
            let floor_color = walls_solid.map_or_else(|| hsla(ibis_doc_model::Color::opaque(ibis_doc_model::Rgb(0xF2F2F2))), |c| rgb_scaled(c, EXCEL_TOP_FACE));
            marks.push(Mark::Fill(floor.clone(), floor_color.into()));
        }
        // (Walls with no fill of their own are Excel's grey on a sheet; in a presentation a wall with `a:noFill` is clear and has no outline: PowerPoint's PDF of
        // a chart whose floor and walls are `a:noFill` with no line shows only the bars.)
        let wall_fill = background(&chart.plot_background).or_else(|| chart.excel_layout.then(|| hsla(ibis_doc_model::Color::opaque(ibis_doc_model::Rgb(0xC0C0C0))).into()));
        let walls_shown = wall_fill.is_some();
        if let Some(bg) = wall_fill {
            let side_wall = walls_solid.map_or_else(|| bg.clone(), |c| rgb_scaled(c, EXCEL_SIDE_FACE).into());
            marks.push(Mark::Fill(vec![(side_x, t), back.at((side_x, t)), back.at((side_x, b)), (side_x, b)], side_wall));
            marks.push(Mark::Fill(vec![back.at((l, t)), back.at((r, t)), back.at((r, b)), back.at((l, b))], bg));
        }
        if walls_shown || chart.excel_layout {
            let mut floor_outline = floor;
            floor_outline.push((l, b));
            marks.push(Mark::Stroke(floor_outline, line_w, wall));
            marks.push(Mark::Stroke(vec![(side_x, b), (side_x, t), back.at((side_x, t)), back.at((side_x, b))], line_w, wall));
            marks.push(Mark::Stroke(vec![back.at((l, t)), back.at((r, t))], line_w, wall));
        }
    } else if !plot_gradient && !plot_pattern && let Some(bg) = background(&chart.plot_background) {
        let (l, t, r, b) = (painted_plot.x, painted_plot.y, painted_plot.right(), painted_plot.bottom());
        marks.push(Mark::Fill(vec![(l, t), (r, t), (r, b), (l, b)], bg));
    }

    let horizontal = chart.groups.iter().any(|g| matches!(g.kind, ChartType::Bar { horizontal: true, .. }));
    let categories = category_count(chart).max(1);
    let category_names: Vec<String> =
        chart.groups.iter().flat_map(|g| &g.series).map(|s| s.categories.clone()).find(|c| !c.is_empty()).unwrap_or_default();
    let category_axis = chart.axes.iter().find(|a| a.kind == AxisKind::Category && !a.deleted);
    let title = title_label(chart, w, h, px_per_point, res);
    let short_combo_label_top = (chart.word_layout && chart.ex.is_none() && chart.plot_area.is_none()
        && chart.data_table.is_none() && plot.h < h * 0.2
        && chart.groups.iter().any(|group| group.kind == ChartType::Line)
        && chart.groups.iter().all(|group| group.three_d.is_none()
            && matches!(group.kind, ChartType::Line | ChartType::Bar { horizontal: false, .. })))
        .then(|| title.as_ref().map(|label| label_bounds(label, px_per_point, res).bottom() + px_per_point))
        .flatten().filter(|&top| top < plot.y);
    let combo_bottom_legend = category_axis
        .filter(|axis| word_mixed_column_line(chart, axis) && axis.title.is_none())
        .and_then(|_| chart.legend.as_ref())
        .filter(|legend| legend.side == Side::Bottom && legend.layout.is_none())
        .map(|legend| legend_element(chart, legend, w, h, px_per_point, res,
            false, None, Some(plot.bottom())));
    // Below-point line labels may use the open band above the legend.
    let combo_label_bottom = combo_bottom_legend.as_ref()
        .map(|(_, bounds)| (bounds.y - px_per_point).max(plot.bottom()));
    let reversed_categories = chart.axes.iter().find(|a| a.kind == AxisKind::Category).is_some_and(|a| a.reversed);

    // A date axis places its categories by their dates, a slot of its base
    // unit each, from its minimum to its maximum.
    let time = category_axis.filter(|_| !horizontal).and_then(|a| {
        let t = a.time.as_ref()?;
        let units: Vec<Option<f64>> = t.dates.iter().map(|d| d.map(|d| time_index(d.0, t.base))).collect();
        let known = units.iter().flatten().copied();
        let lo = a.min.map(|m| time_index(m.0, t.base)).or_else(|| known.clone().reduce(f64::min))?;
        let hi = a.max.map(|m| time_index(m.0, t.base)).or_else(|| known.reduce(f64::max))?.max(lo);
        Some((t, units, lo, hi))
    });
    // Where category `i` sits along the category direction: its band's start and width.
    let centered_axis_crossing = chart.word_layout && !horizontal && categories > 1
        && chart.data_table.is_none() && !chart.groups.is_empty()
        && chart.groups.iter().all(|group| {
            group.kind == ChartType::Line && group.three_d.is_none()
                && value_axis(chart, group).is_some_and(|axis| axis.cross_between == Some(false))
        });
    let band_len = match &time {
        Some((_, _, lo, hi)) => plot.w / (hi - lo + 1.0) as f32,
        None if centered_axis_crossing => plot.w / (categories - 1) as f32,
        None => (if horizontal { plot.h } else { plot.w }) / categories as f32,
    };
    let time_x = |unit: f64| time.as_ref().map_or(0.0, |(_, _, lo, _)| plot.x + ((unit - lo) as f32) * band_len);
    let band = |i: usize| {
        if let Some((_, units, _, _)) = &time {
            // Off the axis when the category has no date.
            let u = units.get(i).copied().flatten().unwrap_or(f64::NAN);
            return (time_x(u), band_len);
        }
        let i = if reversed_categories != horizontal { categories - 1 - i } else { i };
        if centered_axis_crossing {
            return (plot.x + band_len * (i as f32 - 0.5), band_len);
        }
        (if horizontal { plot.y } else { plot.x } + band_len * i as f32, band_len)
    };

    // Value scales per value axis.
    let mut scales: Vec<(u32, Scale)> = Vec::new();
    for group in chart.groups.iter().filter(|g| !is_round(g)) {
        let axis_id = value_axis(chart, group).map(|a| a.id).unwrap_or(0);
        if scales.iter().any(|(id, _)| *id == axis_id) {
            continue;
        }
        let (low, high) = value_range(chart, axis_id);
        let word_narrow_dual_line = chart.word_layout && !horizontal
            && group.kind == ChartType::Line && group.three_d.is_none()
            && Scale::narrow_positive_range(low, high)
            && chart.axis(axis_id).is_some_and(|axis| {
                axis.side == Side::Left && axis.min.is_none() && axis.max.is_none()
                    && axis.major_unit.is_none() && axis.log_base.is_none()
            })
            && chart.groups.iter().any(|other| {
                other.kind == ChartType::Line && other.three_d.is_none()
                    && value_axis(chart, other).is_some_and(|axis| axis.side == Side::Right)
            });
        let word_mixed = chart.word_layout && !horizontal && chart.ex.is_none()
            && group.three_d.is_none() && low < 0.0 && high > 0.0
            && chart.groups.iter().any(|series_group| {
                matches!(series_group.kind, ChartType::Line | ChartType::Area)
                    && series_group.three_d.is_none()
                    && value_axis(chart, series_group).map_or(0, |axis| axis.id) == axis_id
            });
        let intervals = if horizontal {
            bar_tick_intervals(chart.axis(axis_id), low, high, plot.w, px_per_point)
        } else if excel_3d_box {
            tick_intervals_3d(chart.axis(axis_id), plot.h, px_per_point)
        } else if chart.word_layout && chart.data_table.is_some()
            && chart.groups.iter().all(|group| matches!(group.kind, ChartType::Bar { .. } | ChartType::Line))
        {
            // WPS packs value ticks when a Word column or line chart's
            // data table leaves a short plot band.
            let size = chart.axis(axis_id).map_or(9.0 * px_per_point, |axis| axis.text.size as f32 / 100.0 * px_per_point);
            (plot.h / (size * 0.80)).floor().clamp(2.0, 10.0) as f64
        } else {
            let word_right_axis = chart.word_layout && !horizontal
                && chart.axis(axis_id).is_some_and(|axis| axis.side == Side::Right);
            let compact_decimal_axis = plain_line_chart && word_compact_decimal_axis(chart, chart.axis(axis_id), low, high);
            let tight = chart.excel_layout || word_slanted_columns || word_mixed || word_right_axis
                || word_narrow_dual_line || compact_decimal_axis;
            tick_intervals(chart.axis(axis_id), low, high, plot.h, false, px_per_point, tight, chart.word_layout)
        };
        let word_secondary_combo_line = chart.word_layout
            && chart.groups.iter().any(|g| matches!(g.kind, ChartType::Bar { horizontal: false, .. }))
            && chart.axis(axis_id).is_some_and(|axis| axis.side == Side::Right)
            && chart.groups.iter().any(|g| g.kind == ChartType::Line
                && value_axis(chart, g).is_some_and(|axis| axis.id == axis_id));
        let mut scale = if word_secondary_combo_line && Scale::narrow_positive_range(low, high)
            && chart.axis(axis_id).is_some_and(|axis| axis.min.is_none() && axis.log_base.is_none())
        {
            // WPS starts the automatic secondary combo scale at zero even
            // when the positive line data have a narrow spread.
            Scale::fit(0.0, high, chart.axis(axis_id), intervals)
        } else if word_xy {
            Scale::fit_word_xy(low, high, chart.axis(axis_id), intervals)
        } else if chart.word_layout && is_radar(group) {
            // WPS allows the highest value to sit on the outermost radar gridline.
            Scale::fit_with_padding(low, high, chart.axis(axis_id), intervals, 0.0, true)
        } else if chart.word_layout && matches!(&chart.ex, Some(ChartEx::Box { .. })) {
            // WPS rounds the lowest box-plot value down to a tick, with no extra interval below it.
            Scale::fit_with_padding(low, high, chart.axis(axis_id), intervals, 0.05, false)
        } else if word_mixed {
            Scale::fit_word_mixed(low, high, chart.axis(axis_id), intervals)
        } else if excel_3d_box {
            Scale::fit_with(low, high, chart.axis(axis_id), intervals, false)
        } else if chart.word_layout && !horizontal && chart.data_table.is_some()
            && chart.groups.iter().all(|group| {
                group.three_d.is_none() && matches!(group.kind, ChartType::Bar { horizontal: false, .. })
            })
        {
            // The first tick below the data is sufficient for the compact
            // value axis above a Word column chart's data table.
            Scale::fit_with_padding(low, high, chart.axis(axis_id), intervals, 0.05, false)
        } else {
            Scale::fit(low, high, chart.axis(axis_id), intervals)
        };
        if word_xy && matches!(group.kind, ChartType::Bubble { .. })
            && scale.log_base.is_none() && low >= 0.0 && high > low
            && chart.axis(axis_id).is_some_and(|axis| axis.max.is_none())
            && scale.max - high < 0.75 * scale.step
        {
            // Leave room for a bubble's radius above its center on an automatic value axis.
            scale.max += scale.step;
        }
        if word_narrow_dual_line {
            // For two scales sharing a plot, WPS gives a narrow positive
            // primary series room below its data before selecting the step.
            let span = high - low;
            let bottom = low - span * 0.5;
            let top = high + span * 0.05;
            let step = nice_step((top - bottom) / intervals);
            scale.min = (bottom / step).floor() * step;
            scale.max = (top / step).ceil() * step;
            scale.step = step;
        }
        if word_secondary_combo_line && low >= 0.0 && high > 0.0
            && chart.axis(axis_id).is_some_and(|axis| axis.max.is_none())
            && scale.log_base.is_none()
        {
            // A small overflow from automatic headroom should not introduce
            // a whole extra interval on the secondary axis of a combo chart.
            let previous = scale.max - scale.step;
            if previous > scale.min && previous >= high && high * 1.05 - previous <= scale.step * 0.05 {
                scale.max = previous;
            }
        }
        // 100% stacked goes to 100% exactly (no room above, as PowerPoint and Excel).
        if percent_axis(chart, axis_id) && chart.axis(axis_id).is_none_or(|a| a.max.is_none()) && high <= 1.0 {
            scale.max = 1.0;
        }
        scales.push((axis_id, scale));
    }
    let scale_for = |group: &ChartGroup| {
        let id = value_axis(chart, group).map(|a| a.id).unwrap_or(0);
        scales.iter().find(|(i, _)| *i == id).map(|(_, s)| *s).unwrap_or(Scale { min: 0.0, max: 1.0, step: 0.2, reversed: false, log_base: None })
    };
    // Pixel position of a value along the value direction.
    let value_px = |s: &Scale, v: f64| {
        let t = s.at(v).clamp(-0.5, 1.5);
        if horizontal { plot.x + t * plot.w } else { plot.bottom() - t * plot.h }
    };
    let value_grid = |marks: &mut Vec<Mark>, p, grid: &Stroke| {
        let (a, b) = if horizontal { ((p, plot.y), (p, plot.bottom())) } else { ((plot.x, p), (plot.right(), p)) };
        let width = grid.width as f32 * scale;
        if let Some(depth) = depth {
            // Across the back wall and down to the front on the visible side or floor.
            let back = depth.plane(1.0);
            let side = if horizontal || depth.shift.0 < 0.0 { b } else { a };
            push_stroke(marks, vec![back.at(a), back.at(b)], width, grid);
            push_stroke(marks, vec![side, back.at(side)], width, grid);
        } else {
            push_raster_axis_line(marks, a, b, grid, scale, grid_crop);
        }
    };

    // In this Word layout the category axis replaces the value gridline at the crossing.
    let picture_column_baseline = category_axis
        .filter(|axis| (picture_column_em.is_some() || unframed_picture_column.is_some())
            && axis.line.as_ref().is_some_and(|line| line.color.alpha > 0))
        .and_then(|_| chart.groups.first())
        .map(|group| {
            let scale = scale_for(group);
            value_px(&scale, base_value_of(chart, group, &scale))
        });

    // Gridlines and value axis labels, behind the marks: the minor ones
    // first, between the major ones.
    if !chart.groups.iter().any(is_radar) {
        for (id, s) in &scales {
        let Some(axis) = chart.axis(*id) else { continue };
        if let Some(grid) = &axis.minor_gridlines {
            let minor = axis.minor_unit.map_or(s.step / 5.0, |u| u.0);
            let count = ((s.max - s.min) / minor + 1e-6).floor().clamp(0.0, 500.0) as usize;
            for i in 0..=count {
                let v = s.min + minor * i as f64;
                let on_major = ((v - s.min) / s.step - ((v - s.min) / s.step).round()).abs() < 1e-6;
                if on_major && axis.gridlines.is_some() {
                    continue;
                }
                value_grid(&mut marks, value_px(s, v), grid);
            }
        }
    }
    for (id, s) in &scales {
        let Some(axis) = chart.axis(*id) else { continue };
        for tick in s.ticks() {
            let p = value_px(s, tick);
            if let Some(grid) = &axis.gridlines
                && picture_column_baseline.is_none_or(|base| (base - p).abs() > 1e-4)
            {
                value_grid(&mut marks, p, grid);
            }
            let single_label = chart.word_layout && !horizontal && depth.is_none() && axis.major_unit.is_none()
                && plot.h < text_height(&axis.text, px_per_point);
            if !axis.deleted && axis.show_labels && (!single_label || s.at(tick) >= 1.0 - 1e-6) {
                let unit = axis.display_unit.map(|u| u.0).unwrap_or(1.0);
                // A 100% stacked chart's General axis shows percentages.
                let format = if axis.format == "General" && percent_axis(chart, *id) { "0%" } else { axis.format.as_str() };
                let text = format_number(tick / unit, format);
                let em = axis.text.size as f32 / 100.0 * px_per_point;
                // Word's labels for this compact scale sit slightly above the
                // tick position and closer to the axis.
                let inset = if word_slanted_columns { 0.15 * em } else { 0.0 };
                let p = p - inset;
                // Tick marks reaching out of the axis push the labels away
                // by their length (measured against PowerPoint's PDF output).
                let gap = ((4.0 + if axis.ticks_outside { 3.75 } else { 0.0 }) * px_per_point - inset).max(0.0);
                // PowerPoint leaves out tick labels that do not fit in the frame.
                let width = number_width(&text) * em;
                let side = axis_label_side(chart, axis, horizontal);
                let fits = match (horizontal, side) {
                    (true, _) => true,
                    (false, Side::Right) => plot.right() + gap + width <= w,
                    (false, _) => plot.x - gap - width >= 0.0,
                };
                if !fits {
                    continue;
                }
                labels.push(match (horizontal, side) {
                    (true, Side::Top) => Label::plain(p, plot.y - gap - text_height(&axis.text, px_per_point) / 2.0, text, axis.text.clone(), Anchor::Center),
                    (true, _) => Label::plain(p, plot.bottom() + gap + text_height(&axis.text, px_per_point) / 2.0, text, axis.text.clone(), Anchor::Center),
                    (false, Side::Right) => Label::plain(plot.right() + gap, p, text, axis.text.clone(), Anchor::Start),
                    (false, _) => Label::plain(plot.x - gap, p, text, axis.text.clone(), Anchor::End),
                });
            }
        }
    }

    // Category axis gridlines, behind the marks.
    if let Some(axis) = category_axis {
        if let Some(grid) = &axis.gridlines {
            let bottom = plot.bottom() + picture_column_crop.map_or(0.0, |_| WORD_CHART_EMU_PER_PIXEL as f32 * scale);
            for i in 0..categories {
                let (start, len) = band(i);
                let p = if centered_axis_crossing && time.is_none() { start + len / 2.0 } else { start };
                let (a, b) = if horizontal { ((plot.x, p), (plot.right(), p)) } else { ((p, plot.y), (p, bottom)) };
                push_raster_axis_line(&mut marks, a, b, grid, scale, grid_crop);
            }
            if picture_column_em.is_some() {
                let x = plot.right();
                push_raster_axis_line(&mut marks, (x, plot.y), (x, bottom), grid, scale, grid_crop);
            }
        }
    }
    }

    // A scatter's x axis: a value scale across the plot, its gridlines and
    // labels as an upright value axis's but level.
    let mut x_scales: Vec<(u32, Scale)> = Vec::new();
    for group in chart.groups.iter().filter(|g| is_scatter(g)) {
        let id = x_axis(chart, group).map(|a| a.id).unwrap_or(u32::MAX);
        if x_scales.iter().any(|(i, _)| *i == id) {
            continue;
        }
        let xs = chart.groups.iter().filter(|g| is_scatter(g)).flat_map(|g| &g.series).flat_map(|s| (0..s.values.len()).map(move |i| x_value(s, i)));
        let (low, high) = xs.fold((f64::MAX, f64::MIN), |(lo, hi), v| (lo.min(v), hi.max(v)));
        let (low, high) = if low > high { (0.0, 1.0) } else { (low, high) };
        let axis = chart.axis(id);
        let intervals = tick_intervals(axis, low, high, plot.w, true, px_per_point, false, false);
        let fitted = if word_xy && matches!(group.kind, ChartType::Bubble { .. })
            && low > 0.0 && high > low
            && axis.is_some_and(|axis| {
                axis.min.is_none() && axis.max.is_none() && axis.log_base.is_none()
                    && axis.major_unit.is_some_and(|unit| unit.0 > 0.0 && (high - low) / unit.0 > 50.0)
            })
        {
            // On a zero-based bubble axis with fine explicit units, WPS
            // adds headroom based on the spread of the x coordinates.
            let headroom = if Scale::narrow_positive_range(low, high) { 0.05 } else { 0.05 * (high - low) / high };
            Scale::fit_with_padding(low, high, axis, intervals, headroom, true)
        } else if word_xy {
            Scale::fit_word_xy(low, high, axis, intervals)
        } else {
            Scale::fit(low, high, axis, intervals)
        };
        x_scales.push((id, fitted));
    }
    for (id, s) in &x_scales {
        let Some(axis) = chart.axis(*id) else { continue };
        let dense = (s.max - s.min) / s.step > 50.0 && s.log_base.is_none();
        let mut last_label_edge = f32::NEG_INFINITY;
        for tick in s.ticks() {
            let p = plot.x + s.at(tick) * plot.w;
            if let Some(grid) = &axis.gridlines {
                push_raster_axis_line(&mut marks, (p, plot.y), (p, plot.bottom()), grid, scale, grid_crop);
            }
            if !axis.deleted && axis.show_labels {
                let unit = axis.display_unit.map(|u| u.0).unwrap_or(1.0);
                let text = format_number(tick / unit, &axis.format);
                if dense {
                    let size = axis.text.size as f32 / 100.0 * px_per_point;
                    let half_width = res.text_width(&text, &chart_font(&axis.text, &text, res), size) / 2.0;
                    let along = if s.reversed { -p } else { p };
                    if p - half_width < 0.0 || p + half_width > w
                        || along - half_width < last_label_edge + px_per_point
                    {
                        continue;
                    }
                    last_label_edge = along + half_width;
                }
                let gap = (4.0 + if axis.ticks_outside { 3.75 } else { 0.0 }) * px_per_point;
                let y = if axis.side == Side::Top { plot.y - gap - text_height(&axis.text, px_per_point) / 2.0 } else { plot.bottom() + gap + text_height(&axis.text, px_per_point) / 2.0 };
                labels.push(Label::plain(p, y, text, axis.text.clone(), Anchor::Center));
            }
        }
    }
    let x_scale_for = |group: &ChartGroup| {
        let id = x_axis(chart, group).map(|a| a.id).unwrap_or(u32::MAX);
        x_scales.iter().find(|(i, _)| *i == id).map(|(_, s)| *s).unwrap_or(Scale { min: 0.0, max: 1.0, step: 0.2, reversed: false, log_base: None })
    };

    let cut = !chart.groups.iter().any(is_round) && !chart.groups.iter().any(is_radar) && depth.is_none();
    if cut {
        marks.push(Mark::Clip(Some((plot.x, plot.y, plot.w, plot.h))));
    }
    let shadow_start = marks.len();
    let mut bar_shadows = Vec::new();
    for group in &chart.groups {
        match group.kind {
            ChartType::Radar { style } => {
                let s = scale_for(group);
                let (cx, cy) = (plot.x + plot.w / 2.0, plot.y + plot.h / 2.0);
                let max_r = radar_radius(plot, px_per_point);
                let n_cats = categories.max(3);
                let angle = |i: usize| -> f32 {
                    -std::f32::consts::FRAC_PI_2 + 2.0 * std::f32::consts::PI * (i as f32) / (n_cats as f32)
                };
                let span = (s.max - s.min).max(1e-9);
                let val_to_r = |v: f64| -> f32 {
                    let ratio = if chart.word_layout {
                        s.at(v).clamp(0.0, 1.0)
                    } else {
                        ((v - s.min) / span).clamp(0.0, 1.0) as f32
                    };
                    ratio * max_r
                };

                // Radial spokes from center to each category vertex.
                let category_line = category_axis.and_then(|axis| axis.line.as_ref());
                let category_grid = category_axis.and_then(|axis| axis.gridlines.as_ref());
                for i in 0..n_cats {
                    let a = angle(i);
                    let pt = (cx + max_r * a.cos(), cy + max_r * a.sin());
                    if chart.word_layout {
                        if let Some(line) = category_grid.or(category_line) {
                            push_stroke(&mut marks, vec![(cx, cy), pt], line.width as f32 * scale, line);
                        }
                    } else {
                        marks.push(Mark::Stroke(vec![(cx, cy), pt], 1.0 * scale, hsla(ibis_doc_model::Color::opaque(ibis_doc_model::Rgb(0xD0D0D0)))));
                    }
                }

                // Concentric web / polygon gridlines for ticks.
                let val_axis = value_axis(chart, group);
                let radar_grid = val_axis.and_then(|axis| axis.gridlines.as_ref());
                for tick in s.ticks() {
                    let r = val_to_r(tick);
                    if r > 1.0 && (!chart.word_layout || radar_grid.is_some()) {
                        let ring: Vec<(f32, f32)> = (0..=n_cats)
                            .map(|i| {
                                let a = angle(i % n_cats);
                                (cx + r * a.cos(), cy + r * a.sin())
                            })
                            .collect();
                        if chart.word_layout {
                            if let Some(line) = radar_grid {
                                push_stroke(&mut marks, ring, line.width as f32 * scale, line);
                            }
                        } else {
                            marks.push(Mark::Stroke(ring, 1.0 * scale, hsla(ibis_doc_model::Color::opaque(ibis_doc_model::Rgb(0xD9D9D9)))));
                        }
                    }
                    if (chart.word_layout || r > 1.0) && val_axis.is_none_or(|a| !a.deleted && a.show_labels) {
                        let val_axis_fmt = val_axis.map(|a| a.format.as_str()).unwrap_or("General");
                        let val_axis_text = val_axis.map(|a| a.text.clone()).unwrap_or(ChartText { size: 800, ..Default::default() });
                        let text = format_number(tick, val_axis_fmt);
                        let (x, anchor) = if chart.word_layout {
                            (cx - 4.5 * px_per_point, Anchor::End)
                        } else {
                            (cx + 3.0 * px_per_point, Anchor::Start)
                        };
                        labels.push(Label::plain(x, cy - r, text, val_axis_text, anchor));
                    }
                }

                // Category labels around the perimeter.
                for (ci, name) in category_names.iter().enumerate().take(n_cats) {
                    let a = angle(ci);
                    let r_cat = max_r + 8.0 * px_per_point;
                    let lx = cx + r_cat * a.cos();
                    let ly = cy + r_cat * a.sin();
                    let anchor = if a.cos().abs() < 0.25 {
                        Anchor::Center
                    } else if a.cos() > 0.0 {
                        Anchor::Start
                    } else {
                        Anchor::End
                    };
                    let cat_text = category_axis.map(|ax| ax.text.clone()).unwrap_or_default();
                    labels.push(Label::plain(lx, ly, name.clone(), cat_text, anchor));
                }

                // Series polygons, fills, strokes, and markers.
                for series in &group.series {
                    let points: Vec<(f32, f32)> = (0..n_cats)
                        .map(|ci| {
                            let raw_val = series.values.get(ci).and_then(|v| *v).map(|n| n.0);
                            let val = match raw_val {
                                Some(v) => v,
                                None if chart.disp_blanks_as == Some(DispBlanksAs::Zero) => 0.0,
                                None => s.min,
                            };
                            let r = val_to_r(val);
                            let a = angle(ci);
                            (cx + r * a.cos(), cy + r * a.sin())
                        })
                        .collect();

                    if points.is_empty() {
                        continue;
                    }

                    if style == Some(ibis_doc_model::RadarStyle::Filled) {
                        let fill_c = series_color(series).unwrap_or_else(|| hsla(ibis_doc_model::Color::opaque(ibis_doc_model::Rgb(0x4472C4))));
                        let bg: Background = background(&series.fill).unwrap_or_else(|| {
                            let mut c = fill_c;
                            c.a = 0.35;
                            c.into()
                        });
                        marks.push(Mark::Fill(points.clone(), bg));
                    }

                    let stroke_w = series.stroke.as_ref().map_or(2.0 * scale, |st| (st.width as f32 * scale).max(1.0));
                    let stroke_c = series.stroke.as_ref().map_or_else(
                        || series_color(series).unwrap_or_else(|| hsla(ibis_doc_model::Color::opaque(ibis_doc_model::Rgb(0x4472C4)))),
                        |st| hsla(st.color),
                    );
                    let mut outline = points.clone();
                    if let Some(first) = points.first() {
                        outline.push(*first);
                    }
                    if let Some(stroke) = &series.stroke {
                        push_stroke(&mut marks, outline, stroke_w, stroke);
                    } else {
                        marks.push(Mark::Stroke(outline, stroke_w, stroke_c));
                    }

                    let has_markers = style == Some(ibis_doc_model::RadarStyle::Marker)
                        || series.marker.as_ref().is_some_and(|m| m.symbol != MarkerSymbol::None);
                    if has_markers {
                        let symbol = series.marker.as_ref().map_or(MarkerSymbol::Circle, |m| {
                            if m.symbol == MarkerSymbol::None {
                                MarkerSymbol::Circle
                            } else {
                                m.symbol
                            }
                        });
                        let marker_r = series.marker.as_ref().map_or(3.0 * px_per_point, |m| (m.size as f32 * px_per_point / 2.0).max(2.0));
                        let marker_bg: Background = series.marker.as_ref().and_then(|m| background(&m.fill)).unwrap_or_else(|| stroke_c.into());
                        for &(px, py) in &points {
                            marks.push(Mark::Fill(marker_shape(symbol, px, py, marker_r), marker_bg.clone()));
                        }
                    }

                    if series.labels.is_some() {
                        for (ci, &(px, py)) in points.iter().enumerate() {
                            if let Some(val) = series.values.get(ci).and_then(|v| *v).map(|n| n.0) {
                                let text = format_number(val, "General");
                                labels.push(Label::plain(
                                    px,
                                    py - 6.0 * px_per_point,
                                    text,
                                    ChartText { size: 800, ..Default::default() },
                                    Anchor::Center,
                                ));
                            }
                        }
                    }
                }
            }
            ChartType::Bar { gap_width, overlap, .. } => {
                let s = scale_for(group);
                let k = group.series.len().max(1) as f32;
                let stacked = group.grouping != Grouping::Standard;
                let is_3d_series_depth = depth.is_some() && group.grouping == Grouping::Standard && series_behind_each_other;
                // WPS stacks the values and applies the overlap independently for Word's 2-D bars.
                let word_bar = chart.word_layout && group.three_d.is_none();
                let overlap = if is_3d_series_depth || (stacked && !word_bar) { 1.0 } else { overlap as f32 / 100.0 };
                let lanes = k - (k - 1.0) * overlap;
                let gap = gap_width as f32 / 100.0;
                let bar = band_len / (lanes + gap);
                let gap_margin = bar * gap / 2.0;
                let base_value = base_value_of(chart, group, &s);
                // WPS leaves one raster row between waterfall columns and the bottom axis.
                let waterfall_bottom = grid_crop.filter(|_| {
                    !horizontal && s.at(base_value) == 0.0
                        && category_axis.is_some_and(|axis| axis.line.is_some())
                        && matches!(&chart.ex, Some(ChartEx::Synthesized { links }) if !links.is_empty())
                }).map(|crop| {
                    let pixel = WORD_CHART_EMU_PER_PIXEL as f32 * scale;
                    let origin = crop.y as f32 * scale;
                    origin + (((plot.bottom() - origin) / pixel).floor() - 1.0) * pixel
                });
                let transparent_column_crop = raster_crop.filter(|_| {
                    word_bar && !horizontal && depth.is_none() && chart.ex.is_none()
                        && matches!(chart.background, Fill::None | Fill::Solid(Color { alpha: 0, .. }))
                        && matches!(chart.plot_background, Fill::None | Fill::Solid(Color { alpha: 0, .. }))
                });
                let column_pixels = column_crop.or(transparent_column_crop).filter(|_| !stacked && s.at(base_value) == 0.0).map(|crop| {
                    let native = WORD_CHART_EMU_PER_PIXEL as f32 * scale;
                    let x = crop.x as f32 * scale;
                    let y = crop.y as f32 * scale;
                    let edge = move |value: f32, origin: f32| origin + ((value - origin) / native).round() * native;
                    let bottom = y + ((plot.bottom() - y) / native).floor() * native;
                    (move |value| edge(value, x), move |value| edge(value, y), bottom)
                });
                let totals = category_totals(group, categories);
                let mut stack_pos = vec![0f64; categories];
                let mut stack_neg = vec![0f64; categories];
                let mut bar_edges: Vec<Vec<Option<(f32, f32, f32)>>> = vec![vec![None; categories]; group.series.len()];
                let series_order: Vec<usize> = if is_3d_series_depth {
                    (0..group.series.len()).rev().collect()
                } else {
                    (0..group.series.len()).collect()
                };
                for si in series_order {
                    let series = &group.series[si];
                    // Horizontal bars start with the first series nearest the axis's start.
                    let order = if horizontal != reversed_categories { group.series.len() - 1 - si } else { si };
                    let offset = (order as f32 * (1.0 - overlap)) * bar;
                    for (ci, value) in series.values.iter().enumerate() {
                        let effective_value = match value.map(|n| n.0) {
                            Some(v) => Some(v),
                            None if chart.disp_blanks_as == Some(DispBlanksAs::Zero) => Some(0.0),
                            None => None,
                        };
                        let Some(value) = effective_value else { continue };
                        let plotted = if group.grouping == Grouping::PercentStacked && totals[ci] != 0.0 { value / totals[ci] } else { value };
                        let (start, end) = if stacked {
                            let stack = if plotted >= 0.0 { &mut stack_pos[ci] } else { &mut stack_neg[ci] };
                            let start = *stack;
                            *stack += plotted;
                            (start, *stack)
                        } else {
                            (base_value, plotted)
                        };
                        let (band_start, _) = band(ci);
                        let a = band_start + gap_margin + offset;
                        let b = a + bar;
                        let (mut v0, mut v1) = (value_px(&s, start), value_px(&s, end));
                        if let Some(bottom) = waterfall_bottom {
                            if start == base_value && end > base_value {
                                v0 = bottom.max(v1);
                            } else if end == base_value && start > base_value {
                                v1 = bottom.max(v0);
                            }
                        }
                        if ci < categories {
                            bar_edges[si][ci] = Some((a, b, v1));
                        }
                        let corners = if horizontal {
                            vec![(v0, a), (v1, a), (v1, b), (v0, b)]
                        } else {
                            vec![(a, v0), (b, v0), (b, v1), (a, v1)]
                        };
                        // A 3-D bar stands a little back from the front plane, with sides.
                        let (near, thickness) = if is_3d_series_depth {
                            ((si as f32 + 0.15) / k, 0.55 / k)
                        } else {
                            (0.25, 0.45)
                        };
                        let front = depth.map_or(ChartPlane::FRONT, |depth| depth.plane(near));
                        let corners: Vec<(f32, f32)> = if depth.is_some() {
                            corners.into_iter().map(|point| front.at(point)).collect()
                        } else {
                            corners
                        };
                        let fill = point_fill(series, ci);
                        if let (Some(depth), Some(color)) = (depth, background_color(fill)) {
                            side_faces(&mut marks, &corners, front.to(depth.plane(near + thickness)), color, chart.excel_layout);
                        }
                        // Chart style 10 draws the bars with a soft shadow and a thin white outline (measured on Excel's PDF of GitHub #22; the other styles are not checked).
                        let styled = depth.is_none() && chart.style == Some(10);
                        let background = background(fill);
                        let stroke = point_stroke(series, ci);
                        let shadow = series.point_outer_shadows.iter().find(|(index, _)| *index == ci)
                            .map_or(series.outer_shadow, |(_, shadow)| *shadow);
                        if word_bar && depth.is_none() && chart.ex.is_none() && v0 != v1
                            && (background.as_ref().is_some_and(|bg| !bg.is_transparent()) || fill.media().is_some())
                            && let Some(shadow) = visible_box_shadow(shadow)
                        {
                            bar_shadows.extend(chart_mark_shadow(vec![Cow::Borrowed(&corners)], shadow, scale));
                        } else if styled && background.is_some() {
                            soft_shadow(&mut marks, &corners, scale);
                        }
                        if let Some(bg) = background {
                            // Native Word export fills solid column interiors on the pixel grid.
                            if let Some((snap_x, snap_y, bottom)) = column_pixels
                                && let Fill::Solid(color) = fill
                                && color.alpha == 255 && !styled && stroke.is_none() && series.inner_shadow.is_none()
                                && (column_crop.is_some() || visible_box_shadow(shadow).is_none())
                                && v1 >= plot.y && v1 <= v0
                            {
                                let (left, right, top) = (snap_x(a), snap_x(b), snap_y(v1).max(plot.y));
                                if left < right && top < bottom {
                                    marks.push(Mark::RasterRect(Area { x: left, y: top, w: right - left, h: bottom - top }, hsla(*color)));
                                }
                            } else if word_bar && depth.is_none() && matches!(fill, Fill::Path { .. }) {
                                marks.push(Mark::PathFill(corners.clone(), fill.clone()));
                            } else {
                                marks.push(Mark::Fill(corners.clone(), bg));
                            }
                            if matches!(fill, Fill::Pattern { .. }) {
                                marks.push(Mark::Pattern(corners.clone(), fill.clone()));
                            }
                            if let Some(shadow) = series.inner_shadow {
                                let (x0, x1) = corners.iter().fold((f32::MAX, f32::MIN), |(a, b), p| (a.min(p.0), b.max(p.0)));
                                let (y0, y1) = corners.iter().fold((f32::MAX, f32::MIN), |(a, b), p| (a.min(p.1), b.max(p.1)));
                                inner_shadows.push(((x0, y0, x1 - x0, y1 - y0), shadow));
                            }
                        } else if depth.is_none() && fill.media().is_some()
                            && let Some(area) = Area::enclosing(&corners).filter(|area| area.w > 0.0 && area.h > 0.0)
                            && let Some(image) = bar_picture_source(fill, area, scale, res)
                        {
                            marks.push(Mark::Picture(area, bar_pictures.len()));
                            bar_pictures.push(image);
                        }
                        if let Some(stroke) = stroke {
                            let mut outline = corners.clone();
                            outline.push(corners[0]);
                            push_stroke(&mut marks, outline, stroke.width as f32 * scale, stroke);
                        } else if styled && series.stroke.is_none() && background.is_some() {
                            let mut outline = corners.clone();
                            outline.push(corners[0]);
                            marks.push(Mark::Stroke(outline, 9_525.0 * scale, hsla(ibis_doc_model::Color::opaque(ibis_doc_model::Rgb(0xffffff)))));
                        }
                        let default = if stacked { LabelPosition::Center } else { LabelPosition::OutsideEnd };
                        let (mid, end_px, start_px) = ((a + b) / 2.0, v1, v0);
                        let grows = if horizontal { end_px >= start_px } else { end_px <= start_px };
                        let label_kind = if word_bar && chart.ex.is_none() {
                            if stacked { DataLabelKind::WordStackedBar }
                            else if !horizontal { DataLabelKind::WordColumn { grows_up: grows } }
                            else { DataLabelKind::Standard }
                        } else {
                            DataLabelKind::Standard
                        };
                        let picture_column = picture_column_em.is_some() && !stacked && fill.media().is_some();
                        let path_filled_word_bar = word_bar && depth.is_none() && matches!(fill, Fill::Path { .. });
                        let place = move |pos: LabelPosition, text_h: f32, (text, style): (&str, &ChartText), _: f32| -> (f32, f32, Anchor) {
                            let dir = if grows { 1.0 } else { -1.0 };
                            let along = |d: f32| if horizontal { (end_px + d * dir, mid) } else { (mid, end_px - d * dir) };
                            let pad = BAR_LABEL_PADDING;
                            let half = if horizontal { text_width(text, style, px_per_point) } else { text_h } / 2.0;
                            let (x, y) = match pos {
                                LabelPosition::InsideEnd => {
                                    // WPS insets the value from the end of a path-filled bar.
                                    let inset = if path_filled_word_bar {
                                        0.45 * style.size as f32 / 100.0 * px_per_point
                                    } else {
                                        0.0
                                    };
                                    along(-half - pad - inset)
                                }
                                LabelPosition::InsideBase => {
                                    let d = half + pad;
                                    if horizontal { (start_px + d * dir, mid) } else { (mid, start_px - d * dir) }
                                }
                                LabelPosition::Center => {
                                    if horizontal { ((start_px + end_px) / 2.0, mid) } else { (mid, (start_px + end_px) / 2.0) }
                                }
                                // Beyond the bar's bottom edge / top edge (a waterfall's decreases stand under their bars).
                                LabelPosition::Below if !horizontal => (mid, start_px.max(end_px) + text_h / 2.0 + pad),
                                LabelPosition::Above if !horizontal => (mid, start_px.min(end_px) - text_h / 2.0 - pad),
                                _ => {
                                    let clearance = if picture_column {
                                        (7.0 / 12.0) * style.size as f32 / 100.0 * px_per_point
                                    } else {
                                        0.0
                                    };
                                    along(half + pad + clearance)
                                }
                            };
                            let (x, y) = front.at((x, y));
                            (x, y, Anchor::Center)
                        };
                        let flip = if grows { 1.0 } else { -1.0 };
                        let moves = if horizontal { (w * flip, h) } else { (w, h * flip) };
                        let label_area = if grows && series.labels.as_ref().is_some_and(|settings| {
                            settings.position == Some(LabelPosition::OutsideEnd)
                                && settings.points.iter().all(|point| point.index != ci)
                        }) {
                            short_combo_label_top.map_or(plot, |y| Area { y, h: plot.bottom() - y, ..plot })
                        } else {
                            plot
                        };
                        push_label(&mut labels, series, ci, value, totals[ci], default, (moves.0, moves.1, label_area), px_per_point, res, label_kind, place);
                    }
                    if let Some(tl) = &series.trendline {
                        let raw_points: Vec<(f64, f64, f32, f32)> = series.values.iter().enumerate().filter_map(|(ci, v)| {
                            let val = v.as_ref()?.0;
                            let (band_start, _) = band(ci);
                            let mid = band_start + gap_margin + offset + bar / 2.0;
                            let v_px = value_px(&s, val);
                            let (x_val, y_val) = ((ci + 1) as f64, val);
                            let (sx, sy) = if horizontal { (v_px, mid) } else { (mid, v_px) };
                            Some((x_val, y_val, sx, sy))
                        }).collect();
                        draw_trendline(&mut marks, &mut labels, tl, series, &raw_points, plot, scale, chart.word_layout);
                    }
                    if let Some(eb) = &series.error_bars {
                        let pts: Vec<(usize, f64, f32, f32)> = series.values.iter().enumerate().filter_map(|(ci, v)| {
                            let val = v.as_ref()?.0;
                            let (band_start, _) = band(ci);
                            let mid = band_start + gap_margin + offset + bar / 2.0;
                            let v_px = value_px(&s, val);
                            let (sx, sy) = if horizontal { (v_px, mid) } else { (mid, v_px) };
                            Some((ci, val, sx, sy))
                        }).collect();
                        draw_error_bars(&mut marks, eb, series, &pts, plot, scale, &s, horizontal);
                    }
                }
                if stacked
                    && depth.is_none()
                    && let Some(connector) = group.of_pie.as_ref().and_then(|op| op.connector.as_ref())
                {
                    let ser_stroke = connector
                        .clone()
                        .unwrap_or_else(|| ibis_doc_model::Stroke::solid(ibis_doc_model::Color::opaque(ibis_doc_model::Rgb(0x595959)), 9_525));
                    let stroke_w = ser_stroke.width as f32 * scale;
                    for si in 0..group.series.len() {
                        for ci in 0..categories.saturating_sub(1) {
                            if let (Some((a0, b0, v0_end)), Some((a1, b1, v1_end))) = (bar_edges[si][ci], bar_edges[si][ci + 1]) {
                                let (p0, p1) = if b0 <= a1 { (b0, a1) } else { (a0, b1) };
                                let seg = if horizontal {
                                    vec![(v0_end, p0), (v1_end, p1)]
                                } else {
                                    vec![(p0, v0_end), (p1, v1_end)]
                                };
                                push_stroke(&mut marks, seg, stroke_w, &ser_stroke);
                            }
                        }
                    }
                }
            }
            ChartType::Line | ChartType::Area => {
                let s = scale_for(group);
                let base = value_px(&s, 0f64.clamp(s.min, s.max));
                let totals = category_totals(group, categories);
                let mut stack = vec![0f64; categories];
                // A 3-D chart of series side by side (not stacked) puts each series in a row of its own
                // along the depth, the first at the front, drawn from the back; the others share one row.
                let rows = if depth.is_some() && group.grouping == Grouping::Standard && series_behind_each_other { group.series.len().max(1) } else { 1 };
                let mut order: Vec<(usize, &Series)> = group.series.iter().enumerate().collect();
                if rows > 1 {
                    order.reverse();
                }
                for (si, series) in order {
                    let (shift_f, ext_f) = if rows > 1 {
                        ((si as f32 + 0.15) / rows as f32, 0.55 / rows as f32)
                    } else if group.kind == ChartType::Area {
                        (0.2, 0.5)
                    } else {
                        (0.3, 0.2)
                    };
                    // A 3-D area or line stands back from the front plane: the base moves with it.
                    let front = depth.map_or(ChartPlane::FRONT, |depth| depth.plane(shift_f));
                    let back = depth.map(|depth| front.to(depth.plane(shift_f + ext_f)));
                    let (base_x, base_y) = front.at((base, base));
                    let base = if horizontal { base_x } else { base_y };
                    // A stacked area is the band between the series below
                    // and this one; a missing value adds nothing.
                    if group.kind == ChartType::Area && group.grouping != Grouping::Standard {
                        let at = |ci: usize, v: f64| {
                            let (start, len) = band(ci);
                            // Clipped to the plot area, as PowerPoint draws it.
                            let (lo, hi) = (s.min.min(s.max), s.max.max(s.min));
                            let (along, p) = (start + len / 2.0, value_px(&s, v.clamp(lo, hi)));
                            front.at(if horizontal { (p, along) } else { (along, p) })
                        };
                        let lower: Vec<(f32, f32)> = (0..categories).map(|ci| at(ci, stack[ci])).collect();
                        let upper: Vec<(f32, f32)> = (0..categories)
                            .map(|ci| {
                                let value = series.values.get(ci).copied().flatten().map(|n| n.0).unwrap_or(0.0);
                                let v = if group.grouping == Grouping::PercentStacked && totals[ci] != 0.0 { value / totals[ci] } else { value };
                                at(ci, stack[ci] + v)
                            })
                            .collect();
                        if let Some(bg) = background(&series.fill) {
                            let outline: Vec<(f32, f32)> = upper.iter().copied().chain(lower.iter().rev().copied()).collect();
                            if let (Some(back), Some(color)) = (back, background_color(&series.fill)) {
                                side_faces(&mut marks, &outline, back, color, chart.excel_layout);
                            }
                            marks.push(Mark::Fill(outline, bg));
                        }
                    }
                    let mut points: Vec<(usize, f32, f32, f64)> = Vec::new();
                    for (ci, value) in series.values.iter().enumerate() {
                        let effective_value = match value.map(|n| n.0) {
                            Some(v) => Some(v),
                            None if chart.disp_blanks_as == Some(DispBlanksAs::Zero) => Some(0.0),
                            None => None,
                        };
                        let Some(value) = effective_value else { continue };
                        let mut v = if group.grouping == Grouping::PercentStacked && totals[ci] != 0.0 { value / totals[ci] } else { value };
                        if group.grouping != Grouping::Standard {
                            stack[ci] += v;
                            v = stack[ci];
                        }
                        let (start, len) = band(ci);
                        let along = start + len / 2.0;
                        let p = value_px(&s, v);
                        let (x, y) = front.at(if horizontal { (p, along) } else { (along, p) });
                        points.push((ci, x, y, value));
                    }
                    if points.is_empty() {
                        continue;
                    }
                    if group.kind == ChartType::Area && group.grouping == Grouping::Standard {
                        let mut outline: Vec<(f32, f32)> = points.iter().map(|p| (p.1, p.2)).collect();
                        let (first, last) = (points[0], points[points.len() - 1]);
                        if horizontal {
                            outline.push((base, last.2));
                            outline.push((base, first.2));
                        } else {
                            outline.push((last.1, base));
                            outline.push((first.1, base));
                        }
                        if let (Some(back), Some(color)) = (back, background_color(&series.fill)) {
                            side_faces(&mut marks, &outline, back, color, chart.excel_layout);
                        }
                        if let Some(bg) = background(&series.fill) {
                            marks.push(Mark::Fill(outline, bg));
                        }
                    }
                    if group.kind == ChartType::Line && series.smooth && back.is_none() {
                        let span = chart.disp_blanks_as == Some(DispBlanksAs::Span);
                        for run in points.chunk_by(|a, b| span || b.0 == a.0 + 1).filter(|run| run.len() >= 2) {
                            let coordinates: Vec<_> = run.iter().map(|p| (p.1, p.2)).collect();
                            let curve = smooth_curve(&coordinates);
                            if series.point_strokes.is_empty() {
                                if let Some(stroke) = &series.stroke {
                                    push_stroke(&mut marks, curve, stroke.width as f32 * scale, stroke);
                                }
                            } else if series.stroke.is_some() {
                                let samples = (curve.len() - 1) / (run.len() - 1);
                                for (i, point) in run.iter().skip(1).enumerate() {
                                    if let Some(stroke) = point_stroke(series, point.0) {
                                        let segment = curve[i * samples..=(i + 1) * samples].to_vec();
                                        push_stroke(&mut marks, segment, stroke.width as f32 * scale, stroke);
                                    }
                                }
                            }
                        }
                    } else if group.kind == ChartType::Line && !series.point_strokes.is_empty() && series.stroke.is_some() {
                        // Colours by point: each segment in the colour of the
                        // point it leads to.
                        for pair in points.windows(2) {
                            if pair[1].0 != pair[0].0 + 1 && chart.disp_blanks_as != Some(DispBlanksAs::Span) {
                                continue;
                            }
                            if let Some(stroke) = point_stroke(series, pair[1].0) {
                                if let Some(back) = back {
                                    ribbon_faces(&mut marks, &[(pair[0].1, pair[0].2), (pair[1].1, pair[1].2)], back, hsla(stroke.color));
                                }
                                push_stroke(&mut marks, vec![(pair[0].1, pair[0].2), (pair[1].1, pair[1].2)], stroke.width as f32 * scale, stroke);
                            }
                        }
                    } else if let Some(stroke) = &series.stroke {
                        let stroke_w = stroke.width as f32 * scale;
                        let stroke_c = hsla(stroke.color);
                        if chart.disp_blanks_as == Some(DispBlanksAs::Span) {
                            let line: Vec<(f32, f32)> = points.iter().map(|p| (p.1, p.2)).collect();
                            if let Some(back) = back {
                                ribbon_faces(&mut marks, &line, back, stroke_c);
                            }
                            push_stroke(&mut marks, line, stroke_w, stroke);
                        } else {
                            let mut segment: Vec<(f32, f32)> = Vec::new();
                            let mut last_ci: Option<usize> = None;
                            for &(ci, x, y, _) in &points {
                                if let Some(last) = last_ci {
                                    if ci != last + 1 {
                                        if segment.len() >= 2 {
                                            if let Some(back) = back {
                                                ribbon_faces(&mut marks, &segment, back, stroke_c);
                                            }
                                            push_stroke(&mut marks, segment.clone(), stroke_w, stroke);
                                        }
                                        segment.clear();
                                    }
                                }
                                segment.push((x, y));
                                last_ci = Some(ci);
                            }
                            if segment.len() >= 2 {
                                if let Some(back) = back {
                                    ribbon_faces(&mut marks, &segment, back, stroke_c);
                                }
                                push_stroke(&mut marks, segment, stroke_w, stroke);
                            }
                        }
                    }
                    let marker = series.marker.as_ref().filter(|m| m.symbol != MarkerSymbol::None && group.kind == ChartType::Line);
                    let marker_r = marker.map(|m| m.size as f32 * px_per_point / 2.0).unwrap_or(0.0);
                    let word_table_above = word_line_table && chart.data_table.is_some()
                        && chart.title.is_none()
                        && chart.legend.as_ref().is_none_or(|legend| legend.side != Side::Top)
                        && group.three_d.is_none();
                    for &(ci, x, y, value) in &points {
                        if let Some(m) = marker {
                            let fill = marker_fill(series, ci, m);
                            if let Some(color) = background_color(fill) {
                                let end_marker = cut && centered_axis_crossing && time.is_none()
                                    && (ci == 0 || ci + 1 == categories);
                                if end_marker {
                                    marks.push(Mark::Clip(Some((0.0, plot.y, w, plot.h))));
                                }
                                marks.extend(marker_marks(m, si, x, y, marker_r, color, background(fill), px_per_point));
                                if end_marker {
                                    marks.push(Mark::Clip(Some((plot.x, plot.y, plot.w, plot.h))));
                                }
                            }
                        }
                        let above_plot = word_table_above && series.labels.as_ref().is_some_and(|settings| {
                            settings.position == Some(LabelPosition::Above)
                                && settings.points.iter().all(|point| point.index != ci)
                        });
                        let place = move |pos: LabelPosition, text_h: f32, _: (&str, &ChartText), _: f32| -> (f32, f32, Anchor) {
                            let gap = marker_r + 3.0;
                            match pos {
                                LabelPosition::Above => {
                                    let extra = if above_plot { text_h * 0.5 } else { 0.0 };
                                    (x, y - gap - text_h / 2.0 - extra, Anchor::Center)
                                }
                                LabelPosition::Below => (x, y + gap + text_h / 2.0, Anchor::Center),
                                LabelPosition::Left => (x - gap, y, Anchor::End),
                                LabelPosition::Center => (x, y, Anchor::Center),
                                _ => (x + gap, y, Anchor::Start),
                            }
                        };
                        let label_index = labels.len();
                        let mut label_area = plot;
                        if above_plot {
                            // The empty band above the plot can hold the top labels.
                            label_area.h = plot.bottom();
                            label_area.y = 0.0;
                        }
                        if let Some(bottom) = combo_label_bottom
                            && let Some(settings) = &series.labels
                            && settings.position == Some(LabelPosition::Below)
                            && settings.points.iter().all(|point| point.index != ci)
                        {
                            label_area.h = bottom - plot.y;
                        }
                        push_label(&mut labels, series, ci, value, totals[ci], LabelPosition::Right, (w, h, label_area), px_per_point, res, DataLabelKind::Standard, place);
                        if chart.word_layout && group.kind == ChartType::Line && group.three_d.is_none()
                            && labels.len() > label_index
                            && let Some(settings) = &series.labels
                            && settings.points.iter().all(|point| point.index != ci)
                        {
                            match settings.position.unwrap_or(LabelPosition::Right) {
                                LabelPosition::Above | LabelPosition::Below => movable_line_labels.push((label_index, true)),
                                LabelPosition::Left | LabelPosition::Right | LabelPosition::BestFit => movable_line_labels.push((label_index, false)),
                                _ => {}
                            }
                        }
                    }
                    if let Some(tl) = &series.trendline {
                        let raw_points: Vec<(f64, f64, f32, f32)> = points.iter().map(|&(ci, x, y, val)| {
                            ((ci + 1) as f64, val, x, y)
                        }).collect();
                        draw_trendline(&mut marks, &mut labels, tl, series, &raw_points, plot, scale, chart.word_layout);
                    }
                    if let Some(eb) = &series.error_bars {
                        let pts: Vec<(usize, f64, f32, f32)> = points.iter().map(|&(ci, x, y, val)| {
                            (ci, val, x, y)
                        }).collect();
                        draw_error_bars(&mut marks, eb, series, &pts, plot, scale, &s, false);
                    }
                }
            }
            ChartType::Scatter { smooth } => {
                let (sx, sy) = (x_scale_for(group), scale_for(group));
                for (si, series) in group.series.iter().enumerate() {
                    let points: Vec<(usize, f32, f32, f64)> = (0..series.values.len())
                        .filter_map(|i| {
                            let v = match series.values.get(i).copied().flatten().map(|n| n.0) {
                                Some(v) => Some(v),
                                None if chart.disp_blanks_as == Some(DispBlanksAs::Zero) => Some(0.0),
                                None => None,
                            }?;
                            // (A scatter's y is always up the plot, also beside horizontal bars.)
                            Some((i, plot.x + sx.at(x_value(series, i)) * plot.w, plot.bottom() - sy.at(v).clamp(-0.5, 1.5) * plot.h, v))
                        })
                        .collect();
                    if let Some(stroke) = &series.stroke
                        && points.len() > 1
                    {
                        let stroke_w = stroke.width as f32 * scale;
                        if chart.disp_blanks_as == Some(DispBlanksAs::Span) {
                            let line: Vec<(f32, f32)> = points.iter().map(|p| (p.1, p.2)).collect();
                            let line = if smooth { smooth_curve(&line) } else { line };
                            push_stroke(&mut marks, line, stroke_w, stroke);
                        } else {
                            let mut segment: Vec<(f32, f32)> = Vec::new();
                            let mut last_i: Option<usize> = None;
                            for &(i, x, y, _) in &points {
                                if let Some(last) = last_i {
                                    if i != last + 1 {
                                        if segment.len() >= 2 {
                                            let line = if smooth { smooth_curve(&segment) } else { segment.clone() };
                                            push_stroke(&mut marks, line, stroke_w, stroke);
                                        }
                                        segment.clear();
                                    }
                                }
                                segment.push((x, y));
                                last_i = Some(i);
                            }
                            if segment.len() >= 2 {
                                let line = if smooth { smooth_curve(&segment) } else { segment };
                                push_stroke(&mut marks, line, stroke_w, stroke);
                            }
                        }
                    }
                    let marker = series.marker.as_ref().filter(|m| m.symbol != MarkerSymbol::None);
                    let marker_r = marker.map(|m| m.size as f32 * px_per_point / 2.0).unwrap_or(0.0);
                    for &(i, x, y, value) in &points {
                        if let Some(m) = marker {
                            let fill = marker_fill(series, i, m);
                            if let Some(color) = background_color(fill) {
                                marks.extend(marker_marks(m, si, x, y, marker_r, color, background(fill), px_per_point));
                            }
                        }
                        let place = move |pos: LabelPosition, text_h: f32, _: (&str, &ChartText), _: f32| -> (f32, f32, Anchor) {
                            let gap = marker_r + 3.0;
                            match pos {
                                LabelPosition::Above => (x, y - gap - text_h / 2.0, Anchor::Center),
                                LabelPosition::Below => (x, y + gap + text_h / 2.0, Anchor::Center),
                                LabelPosition::Left => (x - gap, y, Anchor::End),
                                LabelPosition::Center => (x, y, Anchor::Center),
                                _ => (x + gap, y, Anchor::Start),
                            }
                        };
                        push_label(&mut labels, series, i, value, value, LabelPosition::Right, (w, h, plot), px_per_point, res, DataLabelKind::Standard, place);
                    }
                    if let Some(tl) = &series.trendline {
                        let raw_points: Vec<(f64, f64, f32, f32)> = points.iter().map(|&(i, x, y, val)| {
                            (x_value(series, i), val, x, y)
                        }).collect();
                        draw_trendline(&mut marks, &mut labels, tl, series, &raw_points, plot, scale, chart.word_layout);
                    }
                    if let Some(eb) = &series.error_bars {
                        let is_x = eb.direction == ibis_doc_model::ErrorBarDirection::X;
                        let pts: Vec<(usize, f64, f32, f32)> = points.iter().map(|&(i, x, y, val)| {
                            let data_v = if is_x { x_value(series, i) } else { val };
                            (i, data_v, x, y)
                        }).collect();
                        let s_used = if is_x { &sx } else { &sy };
                        draw_error_bars(&mut marks, eb, series, &pts, plot, scale, s_used, is_x);
                    }
                }
            }
            ChartType::Bubble { scale: bubble_scale } => {
                let (sx, sy) = (x_scale_for(group), scale_for(group));
                // The largest bubble is a quarter of the plot's smaller side
                // across (at 100%), the others by their area.
                let biggest = group.series.iter().flat_map(|s| s.bubble_sizes.iter().flatten()).map(|n| n.0.abs()).fold(0.0, f64::max);
                let max_r = plot.w.min(plot.h) * 0.25 / 2.0 * bubble_scale as f32 / 100.0;
                for series in &group.series {
                    for (i, v) in series.values.iter().enumerate() {
                        let Some(v) = v else { continue };
                        let size = series.bubble_sizes.get(i).copied().flatten().map_or(0.0, |n| n.0.abs());
                        if biggest <= 0.0 || size <= 0.0 {
                            continue;
                        }
                        let r = max_r * (size / biggest).sqrt() as f32;
                        let (x, y) = (plot.x + sx.at(x_value(series, i)) * plot.w, value_px(&sy, v.0));
                        let circle: Vec<(f32, f32)> = (0..48).map(|k| {
                            let a = k as f32 / 48.0 * std::f32::consts::TAU;
                            (x + r * a.cos(), y + r * a.sin())
                        }).collect();
                        let word_sphere = (chart.word_layout && series.bubble_3d)
                            .then(|| background_color(point_fill(series, i))).flatten()
                            .filter(|color| color.a == 1.0);
                        if let Some(color) = word_sphere {
                            let shade = |t: f32| Hsla {
                                l: (color.l * (0.44 + 0.80 * t) + 0.15 * t.powi(5)).min(1.0),
                                ..color
                            };
                            marks.push(Mark::Fill(circle.clone(), shade(0.0).into()));
                            // Blend toward a small upper-left highlight with steps
                            // finer than a pixel at ordinary chart sizes.
                            let steps = (r * 0.85).ceil().clamp(12.0, 48.0) as usize;
                            for step in 1..=steps {
                                let t = step as f32 / steps as f32;
                                let cr = r * (1.0 - 0.90 * t);
                                let cx = x - r * 0.24 * t;
                                let cy = y - r * 0.27 * t;
                                let disc = (0..48).map(|j| {
                                    let a = j as f32 / 48.0 * std::f32::consts::TAU;
                                    (cx + cr * a.cos(), cy + cr * a.sin())
                                }).collect();
                                marks.push(Mark::Fill(disc, shade(t).into()));
                            }
                        } else if let Some(bg) = background(point_fill(series, i)) {
                            marks.push(Mark::Fill(circle.clone(), bg));
                        }
                        // A sphere: the edge shaded, and a highlight of lighter discs, each smaller than the
                        // one before and further up and to the left.
                        if series.bubble_3d && word_sphere.is_none()
                            && let Some(color) = background_color(point_fill(series, i))
                        {
                            for k in 1..=4 {
                                let f = k as f32;
                                let (cr, cx, cy) = (r * (1.0 - 0.17 * f), x - r * 0.07 * f, y - r * 0.07 * f);
                                let disc: Vec<(f32, f32)> = (0..32).map(|j| {
                                    let a = j as f32 / 32.0 * std::f32::consts::TAU;
                                    (cx + cr * a.cos(), cy + cr * a.sin())
                                }).collect();
                                let lighter = Hsla { l: (color.l + (1.0 - color.l) * 0.17 * f).min(1.0), a: color.a * 0.75, ..color };
                                marks.push(Mark::Fill(disc, lighter.into()));
                            }
                        }
                        if let Some(stroke) = point_stroke(series, i) {
                            let mut outline = circle.clone();
                            outline.push(circle[0]);
                            push_stroke(&mut marks, outline, stroke.width as f32 * scale, stroke);
                        }
                        let place = move |_: LabelPosition, _: f32, _: (&str, &ChartText), _: f32| -> (f32, f32, Anchor) { (x, y, Anchor::Center) };
                        push_label(&mut labels, series, i, v.0, v.0, LabelPosition::Center, (w, h, plot), px_per_point, res, DataLabelKind::Standard, place);
                    }
                }
            }
            ChartType::Pie { first_angle } | ChartType::Doughnut { first_angle, .. } => {
                let ring_count = if matches!(group.kind, ChartType::Doughnut { .. }) { group.series.len() } else { 1 };
                for (ring, series) in group.series.iter().take(ring_count).enumerate() {
                    // With no separator named, PowerPoint joins a pie label's parts with ", " (its PDFs of every pair and triple of category name, value, percentage and series
                    // name, at bestFit, outEnd and ctr) except a category name with the percentage and nothing else, which stand on two lines.
                    let broken;
                    let series = if series.labels.as_ref().is_some_and(pie_label_on_two_lines) {
                        let mut copy = series.clone();
                        if let Some(l) = copy.labels.as_mut() {
                            l.separator = Some("
".to_string());
                        }
                        broken = copy;
                        &broken
                    } else {
                        series
                    };
                    let hole = match group.kind {
                        ChartType::Doughnut { hole, .. } => hole as f32 / 100.0,
                        _ => 0.0,
                    };
                    let (cx, cy) = (plot.x + plot.w / 2.0, plot.y + plot.h / 2.0);
                    let label_radius = plot.w.min(plot.h) / 2.0;
                    // Automatic outside/best-fit pie labels need room around the
                    // slices; keep their anchors while reserving a text line.
                    let reserve = if chart.plot_area.is_none() && matches!(group.kind, ChartType::Pie { .. }) {
                        series.labels.as_ref().filter(|l| l.show_value || l.show_category || l.show_series_name || l.show_percent)
                            .filter(|l| matches!(l.position, None | Some(LabelPosition::OutsideEnd | LabelPosition::BestFit)))
                            .map_or(0.0, |l| text_height(&l.style, px_per_point))
                    } else { 0.0 };
                    let radius = round_chart_radius(chart, plot, reserve, px_per_point);
                    // Each doughnut series is a concentric ring, first innermost.
                    // Share the radial space from the hole to the plot edge evenly.
                    let inner = radius * hole;
                    let (radius, inner) = if matches!(group.kind, ChartType::Doughnut { .. }) {
                        let thickness = (radius - inner) / ring_count as f32;
                        (inner + thickness * (ring + 1) as f32, inner + thickness * ring as f32)
                    } else { (radius, inner) };
                    let pie = matches!(group.kind, ChartType::Pie { .. });
                    let view = group.three_d.filter(|v| pie && !v.implicit);
                    let tilted = view.is_some();
                    let word_3d = word_pie && tilted;
                    let total: f64 = series.values.iter().flatten().map(|n| pie_magnitude(n.0, word_3d)).sum();
                    if total <= 0.0 {
                        continue;
                    }
                    let flat_plot = (chart.word_layout && pie && !tilted && chart.plot_area.is_none()).then(|| {
                        word_pie_flat_plot(
                            chart,
                            word_pie_plot(chart, w, h, px_per_point, res, WordPiePlot::Painted),
                            word_pie_has_outer_labels(series, false),
                            WORD_CHART_EMU_PER_PIXEL as f32 * scale,
                        )
                    });
                    let (face_x, face_y, flat_radius) = flat_plot.map_or((cx, cy, radius), |area| {
                        (area.x + area.w / 2.0, area.y + area.h / 2.0, area.w.min(area.h) / 2.0)
                    });
                    // WPS projects the label anchors with the default 3-D camera
                    // even when a Word pie without c:view3D has a flat face.
                    let implicit_label_projection = group.three_d.filter(|v| word_pie && v.implicit)
                        .map(|_| word_pie_implicit_label_projection(plot, reserve, WORD_CHART_EMU_PER_PIXEL as f32 * scale));
                    let explosion_of = |ci: usize| {
                        series.point_explosions.iter().find(|(i, _)| *i == ci)
                            .map_or(series.explosion, |(_, e)| *e) as f32 / 100.0
                    };
                    #[derive(Clone, Copy)]
                    struct Slice<'a> {
                        index: usize,
                        value: f64,
                        start: f32,
                        end: f32,
                        steps: usize,
                        explosion: f32,
                        full_circle: bool,
                        fill: &'a Fill,
                        transparent: bool,
                    }
                    // Keep the slice angle used by older files alongside the 3-D view's rotation.
                    let mut angle = first_angle as f32 + view.map_or(0.0, |v| v.rot_y as f32);
                    let mut slices = Vec::new();
                    for (ci, value) in series.values.iter().enumerate() {
                        let Some(value) = value.map(|n| n.0) else { continue };
                        let magnitude = pie_magnitude(value, word_3d);
                        // Zero-width Word slices affect the fit and can expose a radial wall across a gap.
                        if magnitude == 0.0 && !(value == 0.0 && (word_3d || word_doughnut)) {
                            continue;
                        }
                        let sweep = (magnitude / total) as f32 * 360.0;
                        let start = (angle - 90.0).to_radians();
                        let end = (angle + sweep - 90.0).to_radians();
                        let explosion = if pie { explosion_of(ci) } else { 0.0 };
                        let fill = point_fill(series, ci);
                        slices.push(Slice {
                            index: ci, value, start, end,
                            steps: ((sweep / 3.0).ceil() as usize).max(2),
                            explosion,
                            full_circle: magnitude == total,
                            fill,
                            transparent: word_3d && pie_fill_shows_interior(fill),
                        });
                        angle += sweep;
                    }
                    let most = if word_3d {
                        slices.iter().map(|s| s.explosion).fold(0.0, f32::max)
                    } else if pie {
                        (0..series.values.len()).map(explosion_of).fold(0.0, f32::max)
                    } else {
                        0.0
                    };
                    let projection = match view {
                        Some(view) if word_pie => {
                            let plot = if chart.plot_area.is_none() {
                                word_pie_tilted_plot(
                                    word_pie_plot(chart, w, h, px_per_point, res, WordPiePlot::Projected),
                                    word_pie_has_outer_labels(series, true),
                                    WORD_CHART_EMU_PER_PIXEL as f32 * scale,
                                )
                            } else {
                                plot
                            };
                            let offsets = slices.iter().map(|s| ((s.start + s.end) / 2.0, s.explosion));
                            word_pie_projection(plot, view, offsets)
                        }
                        Some(view) => {
                            let (sin, cos) = (view.rot_x as f32).to_radians().sin_cos();
                            let yk = (sin.abs() * 0.87).clamp(0.1, 1.0);
                            let tk = 0.2 * view.depth_percent as f32 / 100.0;
                            let lens = 0.2 * perspective_tangent(view) * cos.abs();
                            let rx = (plot.w / 2.0).min(plot.h / (2.0 * yk + tk));
                            PieProjection {
                                radius: rx * (1.0 - lens),
                                center: (cx, cy - rx * tk / 2.0),
                                tilt: yk,
                                thickness: rx * tk * (1.0 - lens),
                                lens,
                                wall_lens: 0.0,
                            }
                        }
                        None => PieProjection { radius: flat_radius, center: (face_x, face_y), tilt: 1.0, thickness: 0.0, lens: 0.0, wall_lens: 0.0 },
                    };
                    let PieProjection { radius, center: (face_x, cy), tilt: yk, thickness: thick, lens, wall_lens } = projection;
                    let lens_per_pixel = lens / radius.max(1.0);
                    let lens_per_depth = if thick > f32::EPSILON { wall_lens / thick } else { 0.0 };
                    let near_limit = if word_pie { 0.25 } else { 0.5 };
                    let word_exploded = word_3d && most > 0.0;
                    let fit = if word_3d { 1.0 } else { 1.0 / (1.0 + most) };
                    let project = PieFaceTransform { center: (face_x, cy), tilt: yk, lens: lens_per_pixel, near_limit };
                    let radius = radius * fit;
                    let label_radius = if tilted { radius } else { label_radius / (1.0 + most) };
                    let mut order: Vec<usize> = (0..slices.len()).collect();
                    let word_translucent = slices.iter().any(|s| s.transparent);
                    let separate_faces = word_exploded || word_translucent;
                    if tilted && (most > 0.0 || word_translucent) {
                        let depth = |s: &Slice| {
                            let half = ((s.end - s.start) / 2.0).max(f32::EPSILON);
                            let centroid = radius * (2.0 / 3.0) * half.sin() / half;
                            (s.explosion * radius + centroid) * ((s.start + s.end) / 2.0).sin()
                        };
                        order.sort_by(|&a, &b| depth(&slices[a]).total_cmp(&depth(&slices[b])));
                    }
                    let first_mark = marks.len();
                    // In an opaque exploded pie, the front rim can hide a
                    // neighboring slice's cut face.
                    let rim_in_front = if word_translucent { most == 0.0 } else { word_exploded };
                    let mut outer_walls = Vec::new();
                    let mut top_faces = Vec::new();
                    let mut round_labels = Vec::new();
                    let mut movable_round_labels = Vec::new();
                    let mut shadows = Vec::new();
                    let whole_series_shadow = word_pie && series.point_outer_shadows.is_empty();
                    let slice_glow = series.glow.filter(|(color, radius)| word_pie && !tilted && color.alpha > 0 && *radius > 0);
                    let project_shadow = |shadow: Shadow| {
                        if tilted {
                            // WPS's extruded pie projects its shadow under the
                            // pie; changing a:outerShdw dist or dir leaves it there.
                            Shadow { distance: 0, direction: 0, ..shadow }
                        } else {
                            shadow
                        }
                    };
                    let label_kind = if word_3d {
                        DataLabelKind::WordPie3D
                    } else if word_pie {
                        DataLabelKind::WordPie
                    } else {
                        DataLabelKind::Standard
                    };
                    for i in order {
                        let Slice { index: ci, value, start: a0, end: a1, steps, explosion, full_circle, fill, transparent } = slices[i];
                        // A zero-valued doughnut point can have a label at the sector seam.
                        let zero_label = word_doughnut && value == 0.0;
                        let has_arc = (!word_3d && !zero_label) || a1 > a0;
                        let full_circle = if word_3d || word_doughnut { full_circle } else { slices.len() == 1 };
                        let pull = explosion * radius;
                        let first_side = marks.len();
                        let first_outer = outer_walls.len();
                        let first_top = top_faces.len();
                        let mid = (a0 + a1) / 2.0;
                        let (pull_y, pull_x) = mid.sin_cos();
                        let local = move |r: f32, angle: f32| (pull * pull_x + r * angle.cos(), pull * pull_y + r * angle.sin());
                        let at = move |r: f32, angle: f32, down: f32| project.at(local(r, angle), down, lens_per_depth);
                        let angle_at = |i: usize| a0 + (a1 - a0) * i as f32 / steps as f32;
                        let arc = |r: f32| (0..=steps).map(move |i| local(r, angle_at(i)));
                        let stroke = point_stroke(series, ci);
                        let extruded_outline = if word_pie && tilted {
                            stroke.and_then(|stroke| WordPieOutline::extruded(stroke, scale))
                        } else {
                            None
                        };
                        let mut outline: Vec<_> = arc(radius).collect();
                        if inner > 0.0 {
                            outline.extend(arc(inner).rev());
                        } else if !tilted || !full_circle {
                            outline.push(local(0.0, mid));
                        }
                        let point_3d = series.point_shapes_3d.iter().find(|(index, _)| *index == ci)
                            .map(|(_, shape)| shape);
                        let flat = point_3d.and_then(|shape| shape.flat_material)
                            .or(series.shape_3d.flat_material).unwrap_or(false);
                        // The extruded slice uses one point per texture cell,
                        // with a separate tile origin for each slice.
                        let pattern = (word_pie && tilted).then(|| PiePattern::of(fill, &outline, px_per_point)).flatten();
                        let top_pattern = pattern.map(|mut pattern| {
                            if !flat {
                                pattern.foreground = word_pie_top_light(pattern.foreground);
                            }
                            Mark::PiePattern(outline.clone(), pattern, project)
                        });
                        let (gradient, top_gradient) = match fill {
                            Fill::Linear { angle, scaled, stops } if word_pie && !stops.is_empty() => {
                                Area::enclosing(&outline).filter(|area| area.w > 0.0 && area.h > 0.0).map(|area| {
                                    let stops = word_chart_gradient_stops(stops);
                                    let top = Fill::Linear {
                                        angle: *angle,
                                        scaled: *scaled,
                                        stops: pie_gradient_top_stops(&stops, tilted && !flat),
                                    };
                                    let range = crate::gradient::linear_range(*angle, *scaled, area.w, area.h);
                                    ((stops, area, range), Mark::PieGradient(outline.clone(), top, project))
                                })
                            }
                            _ => None,
                        }.unzip();
                        let top_gradient = top_gradient.or_else(|| {
                            let Fill::Path { path, focus, stops } = fill else { return None };
                            if !word_pie || stops.is_empty() {
                                return None;
                            }
                            let top = Fill::Path {
                                path: *path,
                                focus: *focus,
                                stops: pie_gradient_top_stops(&word_chart_gradient_stops(stops), tilted && !flat),
                            };
                            Some(Mark::PieGradient(outline.clone(), top, project))
                        });
                        for p in &mut outline {
                            *p = project.at(*p, 0.0, 0.0);
                        }
                        if tilted {
                            let wall = word_pie.then(|| word_pie_wall_color(fill)).flatten();
                            let base = wall.map(hsla).or_else(|| background_color(fill));
                            let wall_outline = extruded_outline.filter(|_| thick > f32::EPSILON);
                            let side = |normal, sample_radius, angle| {
                                let color = base?;
                                let material = if let Some((stops, area, ((nx, ny), t0, t1))) = &gradient {
                                    let (x, y) = local(sample_radius, angle);
                                    let t = (nx * (x - area.x) + ny * (y - area.y) - t0) / (t1 - t0);
                                    Some(gradient_color(stops, t))
                                } else if let Some(pattern) = pattern.filter(|p| p.ink_at(local(sample_radius, angle))) {
                                    Some(pattern.foreground)
                                } else {
                                    wall
                                };
                                Some(material.map_or_else(|| shaded(color, 0.7), |c| word_pie_side(c, normal, flat)))
                            };
                            let opaque_wall = wall.is_some() && !transparent;
                            // The front rim masks the cuts visible through a translucent
                            // cylinder or behind the adjacent rim across a gap.
                            let outer = if rim_in_front { &mut outer_walls } else { &mut marks };
                            let pattern_steps = |length: f32, minimum: usize| {
                                pattern.map_or(minimum, |p| ((2.0 * length / p.cell).ceil() as usize).clamp(minimum, 4_096))
                            };
                            let arc_length = (a1 - a0) * radius;
                            let wall_steps = if opaque_wall && pattern.is_none() {
                                // Sample the changing surface normal at roughly two pixels along the rim.
                                ((arc_length / 2.0).ceil() as usize).clamp(steps, steps * 4)
                            } else {
                                pattern_steps(arc_length, steps)
                            };
                            let wall_angle = |i| a0 + (a1 - a0) * i as f32 / wall_steps as f32;
                            let tangents = (opaque_wall && lens > 0.0 && thick > f32::EPSILON)
                                .then(|| project.wall_tangents(local(0.0, mid), radius, lens_per_depth));
                            let clipped_arcs = tangents.into_iter()
                                .flat_map(|(phase, cutoff)| visible_pie_wall_arcs(a0, a1, phase, cutoff));
                            let step_at = |angle| (angle - a0) / (a1 - a0) * wall_steps as f32;
                            for (from, to) in clipped_arcs.chain(tangents.is_none().then_some((a0, a1))).filter(|(from, to)| from < to) {
                                let first = step_at(from).floor() as usize;
                                let last = (step_at(to).ceil() as usize).min(wall_steps);
                                for j in first..last {
                                    let start = wall_angle(j).max(from);
                                    let mut end = wall_angle(j + 1).min(to);
                                    let angle = (start + end) * 0.5;
                                    let (front, x) = angle.sin_cos();
                                    if start < end && (tangents.is_some() || front >= 0.0)
                                        && let Some(color) = side((x, front), radius, angle)
                                    {
                                        // Opaque patches overlap slightly to cover their antialiased joins.
                                        if opaque_wall {
                                            let overlap = if pattern.is_some() { 0.25 } else { 0.5 };
                                            end = (end + overlap / radius.max(1.0)).min(to);
                                        }
                                        outer.push(Mark::Fill(
                                            vec![at(radius, start, 0.0), at(radius, end, 0.0), at(radius, end, thick), at(radius, start, thick)],
                                            color.into(),
                                        ));
                                    }
                                }
                            }
                            if let Some(line) = wall_outline.filter(|_| has_arc) {
                                // The side's lower rim runs between the two viewing tangents.
                                let (phase, cutoff) = tangents.unwrap_or((0.0, lens_per_pixel * radius));
                                for (start, end) in visible_pie_wall_arcs(a0, a1, phase, cutoff) {
                                    let points = std::iter::once(start)
                                        .chain((1..steps).map(angle_at).filter(|&angle| angle > start && angle < end))
                                        .chain(std::iter::once(end))
                                        .map(|angle| at(radius, angle, thick))
                                        .collect();
                                    outer.push(line.mark(points, false));
                                }
                                if full_circle {
                                    if (a0 - phase).sin() > cutoff {
                                        let mut points = Vec::with_capacity(4);
                                        if transparent {
                                            points.extend([at(0.0, a0, 0.0), at(0.0, a0, thick)]);
                                        }
                                        points.extend([at(radius, a0, thick), at(radius, a0, 0.0)]);
                                        outer.push(line.mark(points, false));
                                    }
                                } else {
                                    for (angle, inward) in [(a0, 1.0), (a1, -1.0)] {
                                        let (sin, cos) = (angle - phase).sin_cos();
                                        // At a shared seam the more front-facing wall owns the line.
                                        if sin > cutoff && cos * inward > 0.0 {
                                            outer.push(line.mark(vec![at(radius, angle, 0.0), at(radius, angle, thick)], false));
                                        }
                                    }
                                }
                            }
                            // A front-facing radial wall is exposed across a gap or through the adjacent translucent slice.
                            if !full_circle && slices.len() > 1 {
                                let previous = &slices[(i + slices.len() - 1) % slices.len()];
                                let next = &slices[(i + 1) % slices.len()];
                                for (angle, sign, neighbor) in [(a0, -1.0, previous), (a1, 1.0, next)] {
                                    let (sin, cos) = angle.sin_cos();
                                    let normal = (-sign * sin, sign * cos);
                                    if normal.1 > 0.0 && (pull > 0.0 || neighbor.explosion * radius > 0.0 || neighbor.transparent) {
                                        let steps = pattern_steps(radius, 1);
                                        for j in 0..steps {
                                            let r0 = radius * j as f32 / steps as f32;
                                            let r1 = radius * (j + 1) as f32 / steps as f32;
                                            if let Some(color) = side(normal, (r0 + r1) / 2.0, angle) {
                                                marks.push(Mark::Fill(
                                                    vec![at(r0, angle, 0.0), at(r1, angle, 0.0), at(r1, angle, thick), at(r0, angle, thick)],
                                                    color.into(),
                                                ));
                                            }
                                        }
                                        if let Some(line) = wall_outline {
                                            marks.push(line.mark(vec![
                                                at(0.0, angle, 0.0), at(0.0, angle, thick),
                                                at(radius, angle, thick), at(radius, angle, 0.0),
                                            ], false));
                                        }
                                    }
                                }
                            }
                        }
                        // Viewed from below, an opaque slice hides its top face.
                        if has_arc && (yk >= 0.0 || transparent) {
                            let top = top_gradient.or_else(|| {
                                let fill = if tilted && word_pie { word_pie_top(fill, flat) } else { background(fill) };
                                fill.map(|bg| Mark::Fill(outline.clone(), bg))
                            });
                            // Top surfaces are painted over the walls they cover at a gap or through a translucent fill.
                            let top_marks = if separate_faces { &mut top_faces } else { &mut marks };
                            if let Some(top) = top {
                                if let Some((color, radius)) = slice_glow {
                                    let radius = radius as f32 * scale;
                                    // WPS paints the blurred edge behind each slice, over previous slices.
                                    let mut silhouette = crate::blur_shadow::round_grow(&outline, 0.41 * radius);
                                    silhouette.push(vec![outline.clone()]);
                                    top_marks.push(Mark::Shadow(silhouette, radius / 7.0, hsla(color)));
                                }
                                top_marks.push(top);
                            }
                            top_marks.extend(top_pattern);
                            if word_pie && !tilted && matches!(fill, Fill::Pattern { .. }) {
                                top_marks.push(Mark::Pattern(outline.clone(), fill.clone()));
                            }
                            if word_pie && tilted {
                                if let Some(line) = extruded_outline {
                                    if full_circle {
                                        // The single slice closes the circle and retains its starting radial seam.
                                        top_marks.push(line.mark(vec![outline[0], at(0.0, mid, 0.0)], false));
                                        top_marks.push(line.mark(outline[..outline.len() - 1].to_vec(), true));
                                    } else {
                                        top_marks.push(line.mark(outline.clone(), true));
                                    }
                                }
                            } else if let Some(stroke) = stroke {
                                // A contour flattens the compound bands.
                                let contour = pie_slice_has_contour(series, ci, point_3d);
                                push_pie_slice_outline(top_marks, &outline, stroke, scale, word_pie && !contour);
                            }
                        }
                        if word_pie && !whole_series_shadow
                            && let Some(shadow) = series.point_outer_shadows.iter().find(|(index, _)| *index == ci)
                                .map_or(series.outer_shadow, |(_, shadow)| *shadow)
                            && let Some(mark) = pie_shadow(
                                marks[first_side..].iter().chain(&outer_walls[first_outer..]).chain(&top_faces[first_top..]),
                                project_shadow(shadow),
                                scale,
                            )
                        {
                            shadows.push(mark);
                        }
                        if !has_arc && !zero_label {
                            continue;
                        }
                        // A label moved by hand (`c:manualLayout`) is a move from the place Excel would put it outside the pie, not from
                        // inside the slice: Excel's PDFs of a pie whose first label is moved by (-0.1, 0.1), (0.1, 0) and not at all
                        // (the same label in the same chart) put it at the best fit's outside place plus the move (to within 1 % of the
                        // chart's width). A label of the series' own position keeps that position.
                        let moved = series.labels.as_ref().and_then(|l| l.points.iter().find(|p| p.index == ci)).is_some_and(|p| p.offset != (0, 0) && p.position.is_none());
                        let label_projection = implicit_label_projection;
                        let place = move |pos: LabelPosition, text_h: f32, (text, style): (&str, &ChartText), width_delta: f32| -> (f32, f32, Anchor) {
                            let word_label_width = || {
                                text.lines().map(|line| word_pie_label_width(line, style, px_per_point, res))
                                    .fold(0.0, f32::max) + width_delta
                            };
                            if word_pie && tilted && (matches!(pos, LabelPosition::InsideEnd | LabelPosition::OutsideEnd)
                                || (pos == LabelPosition::BestFit && !moved))
                            {
                                let width = word_label_width();
                                let center = at(0.0, mid, 0.0);
                                let rim = at(radius, mid, 0.0);
                                if pos == LabelPosition::InsideEnd {
                                    let gap = (6.75 * px_per_point, 4.0 * px_per_point);
                                    let (x, y) = word_pie_inside_label(center, rim, (width, text_h), gap);
                                    return (x, y, Anchor::Center);
                                }
                                let insets = DataLabels::WORD_DEFAULT_INSETS;
                                let unit = px_per_point / EMU_PER_POINT as f32;
                                let box_width = width + (insets.left + insets.right) as f32 * unit;
                                let box_height = text_h + (insets.top + insets.bottom) as f32 * unit;
                                if pos == LabelPosition::BestFit
                                    && let Some((x, y)) = project.best_fit_label(local(0.0, mid), radius, (a0, a1), (box_width, box_height))
                                {
                                    return (x, y, Anchor::Center);
                                }
                                let (x, y) = at(radius, mid, if pull_y > 0.0 { thick } else { 0.0 });
                                let (dx, dy) = (rim.0 - center.0, rim.1 - center.1);
                                let horizontal = dx / dx.hypot(dy).max(f32::EPSILON);
                                // Project the label width, then add the radial gap and the clearance below the front wall.
                                let x = x + horizontal * (width / 2.0 + 0.75 * px_per_point) + pull_x * 7.75 * px_per_point;
                                let clearance = if pull_y > 0.0 { 3.0 } else { 0.75 };
                                let y = y + pull_y * (0.4 * box_height + (1.25 + 5.0 * yk) * px_per_point)
                                    + clearance * px_per_point;
                                return (x, y, Anchor::Center);
                            }
                            let text_w = text_width(text, style, px_per_point) + width_delta;
                            if let Some((radius, face)) = label_projection {
                                if pos == LabelPosition::InsideEnd {
                                    let (x, y) = face.implicit_inside_label(
                                        local(0.0, mid), (pull_x, pull_y), radius * fit, (word_label_width(), text_h), px_per_point,
                                    );
                                    return (x, y, Anchor::Center);
                                }
                                let across = pull_y.abs() * text_w + pull_x.abs() * text_h;
                                let best_fit = 0.78 * radius * fit;
                                let distance = match pos {
                                    LabelPosition::Center => Some(0.5 * radius * fit),
                                    LabelPosition::BestFit if !moved && best_fit * (a1 - a0).abs() >= across => Some(best_fit),
                                    _ => None,
                                };
                                if let Some(distance) = distance {
                                    let (x, y) = face.at(local(distance, mid), 0.0, 0.0);
                                    return (x, y, Anchor::Center);
                                }
                            }
                            let r = match pos {
                                LabelPosition::OutsideEnd => label_radius * 1.15,
                                LabelPosition::InsideEnd => radius * 0.8,
                                LabelPosition::Center if inner == 0.0 => radius * 0.5,
                                _ if inner > 0.0 => (radius + inner) / 2.0,
                                // Best fit: inside while the label fits across the slice there, else outside
                                // the pie, close to its edge (PowerPoint puts a small slice's label out).
                                // Office does not publish how it places a best-fit label: the inner radius (0.65 of the
                                // pie's) and the 4 pt gap are our choices, compared by eye with one PowerPoint PDF only.
                                LabelPosition::BestFit if !tilted => {
                                    let inside = label_radius * 0.65;
                                    let across = mid.sin().abs() * text_w + mid.cos().abs() * text_h;
                                    if !moved && inside * (a1 - a0).abs() >= across {
                                        inside
                                    } else {
                                        label_radius + 4.0 * px_per_point + mid.cos().abs() * text_w / 2.0 + mid.sin().abs() * text_h / 2.0
                                    }
                                }
                                _ => label_radius * 0.65,
                            };
                            let (x, y) = at(r, mid, 0.0);
                            (x, y, Anchor::Center)
                        };
                        // Outside labels can extend beyond the plot, up to the edge of the chart.
                        let label_area = if word_pie && tilted { Area { x: 0.0, y: 0.0, w, h } } else { plot };
                        let before = labels.len();
                        push_label(&mut labels, series, ci, value, total, LabelPosition::BestFit, (w, h, label_area), px_per_point, res, label_kind, place);
                        if chart.word_layout && !tilted && labels.len() > before
                            && let Some(settings) = &series.labels
                        {
                            let label = &labels[before];
                            let outer = at(radius, mid, 0.0);
                            let center = at(0.0, mid, 0.0);
                            let distance = (label.x - center.0).hypot(label.y - center.1);
                            if distance > radius + px_per_point {
                                if settings.points.iter().all(|point| point.index != ci)
                                    && matches!(settings.position, None | Some(LabelPosition::OutsideEnd | LabelPosition::BestFit))
                                {
                                    movable_round_labels.push((before, false));
                                }
                                if has_arc && matches!(group.kind, ChartType::Doughnut { .. }) && settings.leader_line.is_some() {
                                    round_labels.push((before, outer, at((inner + radius) / 2.0, mid, 0.0)));
                                }
                            }
                        }
                    }
                    if !movable_round_labels.is_empty() {
                        place_chart_labels(&mut labels, &movable_round_labels, &[], plot, px_per_point, res, Some(face_x));
                    }
                    let mut label_leaders = Vec::new();
                    if let Some(stroke) = series.labels.as_ref().and_then(|labels| labels.leader_line.as_ref()) {
                        for (index, outer, start) in round_labels {
                            let label = &labels[index];
                            let bounds = label_bounds(label, px_per_point, res);
                            let edge = if outer.0 < bounds.x {
                                (bounds.x - px_per_point, label.y)
                            } else if outer.0 > bounds.right() {
                                (bounds.right() + px_per_point, label.y)
                            } else {
                                (outer.0, outer.1.clamp(bounds.y, bounds.bottom()))
                            };
                            if (outer.0 - edge.0).hypot(outer.1 - edge.1) > px_per_point {
                                let mut points = vec![start];
                                if edge.0 < bounds.x || edge.0 > bounds.right() {
                                    let tail = (edge.0 - outer.0).clamp(-4.0 * px_per_point, 4.0 * px_per_point);
                                    points.push((edge.0 - tail, edge.1));
                                }
                                points.push(edge);
                                push_stroke(&mut label_leaders, points, stroke.width as f32 * scale, stroke);
                            }
                        }
                    }
                    marks.extend(outer_walls);
                    marks.extend(top_faces);
                    if whole_series_shadow
                        && let Some(shadow) = series.outer_shadow
                        && let Some(mark) = pie_shadow(&marks[first_mark..], project_shadow(shadow), scale)
                    {
                        shadows.push(mark);
                    }
                    marks.splice(first_mark..first_mark, shadows);
                    marks.extend(label_leaders);
                }
            }
            ChartType::OfPie { kind } => {
                let Some(series) = group.series.first() else { continue };
                let op = group.of_pie.as_ref();
                let word_monochrome = chart.word_layout && op.is_some_and(|settings| settings.vary_colors == Some(false));
                let total: f64 = series.values.iter().flatten().map(|n| n.0.max(0.0)).sum();
                if total <= 0.0 {
                    continue;
                }

                let valid_count = series.values.iter().filter(|v| v.is_some_and(|n| n.0 > 0.0)).count();
                let mut secondary_mask = vec![false; series.values.len()];
                let split_kind = op.and_then(|o| o.split).unwrap_or(OfPieSplit::Position);
                let split_pos = op.and_then(|o| o.split_position);

                match split_kind {
                    OfPieSplit::Position => {
                        let n_sec = split_pos.map(|n| n.0 as usize).unwrap_or(2).clamp(1, valid_count.saturating_sub(1).max(1));
                        let mut marked = 0;
                        for (ci, val) in series.values.iter().enumerate().rev() {
                            if val.is_some_and(|n| n.0 > 0.0) && marked < n_sec {
                                secondary_mask[ci] = true;
                                marked += 1;
                            }
                        }
                    }
                    OfPieSplit::Value => {
                        let threshold = split_pos.map(|n| n.0).unwrap_or(0.0);
                        for (ci, val) in series.values.iter().enumerate() {
                            if let Some(v) = val.map(|n| n.0).filter(|v| *v > 0.0) {
                                if v < threshold {
                                    secondary_mask[ci] = true;
                                }
                            }
                        }
                    }
                    OfPieSplit::Percent => {
                        let pct_thresh = split_pos.map(|n| n.0).unwrap_or(10.0);
                        for (ci, val) in series.values.iter().enumerate() {
                            if let Some(v) = val.map(|n| n.0).filter(|v| *v > 0.0) {
                                if (v / total * 100.0) < pct_thresh {
                                    secondary_mask[ci] = true;
                                }
                            }
                        }
                    }
                    OfPieSplit::Custom => {
                        if let Some(pts) = op.and_then(|o| o.custom_points.as_ref()) {
                            for (ci, _) in series.values.iter().enumerate() {
                                if pts.iter().flatten().any(|&p| p as usize == ci) {
                                    secondary_mask[ci] = true;
                                }
                            }
                        }
                    }
                }

                let sec_count = secondary_mask.iter().copied().enumerate().filter(|(i, m)| *m && series.values[*i].is_some_and(|n| n.0 > 0.0)).count();
                if sec_count == 0 && valid_count >= 2 {
                    if let Some((last_idx, _)) = series.values.iter().enumerate().rfind(|(_, v)| v.is_some_and(|n| n.0 > 0.0)) {
                        secondary_mask[last_idx] = true;
                    }
                } else if sec_count == valid_count && valid_count >= 2 {
                    if let Some((first_idx, _)) = series.values.iter().enumerate().find(|(_, v)| v.is_some_and(|n| n.0 > 0.0)) {
                        secondary_mask[first_idx] = false;
                    }
                }

                let secondary_total: f64 = series.values.iter().enumerate()
                    .filter(|(i, _)| secondary_mask[*i])
                    .filter_map(|(_, v)| v.as_ref().map(|n| n.0.max(0.0)))
                    .sum();

                let second_size_pct = op.and_then(|o| o.second_size).unwrap_or(75).clamp(30, 200) as f32;
                let size_ratio = second_size_pct / 100.0;
                let gap_pct = op.and_then(|o| o.gap_width).unwrap_or(100).clamp(20, 400) as f32;
                let gap_ratio = gap_pct / 100.0;

                let is_bar = matches!(kind, Some(OfPieKind::Bar));
                let cy = plot.y + plot.h / 2.0;

                let width_factor = if is_bar {
                    2.0 + gap_ratio * 0.7 + 0.75 * size_ratio
                } else {
                    2.0 + gap_ratio * 0.7 + 2.0 * size_ratio
                };
                let height_limit = plot.h * 0.45;
                let width_limit = (plot.w * 0.95) / width_factor;
                let r1 = height_limit.min(width_limit).max(10.0);
                let r2 = r1 * size_ratio;
                let gap = r1 * gap_ratio * 0.7;

                let bar_w = (r1 * 0.75 * size_ratio).max(12.0);
                let bar_h = 2.0 * r2;

                let total_used_w = if is_bar {
                    2.0 * r1 + gap + bar_w
                } else {
                    2.0 * r1 + gap + 2.0 * r2
                };
                let start_x = plot.x + (plot.w - total_used_w).max(0.0) / 2.0;
                let cx1 = start_x + r1;

                let (cx2, bar_x, bar_y) = if is_bar {
                    let bx = start_x + 2.0 * r1 + gap;
                    let by = cy - bar_h / 2.0;
                    (bx + bar_w / 2.0, bx, by)
                } else {
                    let c2 = start_x + 2.0 * r1 + gap + r2;
                    (c2, c2 - r2, cy - r2)
                };

                let sweep_comp = if total > 0.0 { (secondary_total / total) as f32 * 360.0 } else { 0.0 };
                let half_sweep = sweep_comp / 2.0;
                let comp_a0 = (-half_sweep).to_radians();
                let comp_a1 = half_sweep.to_radians();

                let conn_p_top = (cx1 + r1 * comp_a0.cos(), cy + r1 * comp_a0.sin());
                let conn_s_top = if is_bar { (bar_x, bar_y) } else { (cx2, cy - r2) };

                let conn_p_bot = (cx1 + r1 * comp_a1.cos(), cy + r1 * comp_a1.sin());
                let conn_s_bot = if is_bar { (bar_x, bar_y + bar_h) } else { (cx2, cy + r2) };

                // 1. Draw composite slice in primary pie
                if secondary_total > 0.0 {
                    let steps = ((sweep_comp / 3.0).ceil() as usize).max(2);
                    let arc = (0..=steps).map(|i| {
                        let t = comp_a0 + (comp_a1 - comp_a0) * i as f32 / steps as f32;
                        (cx1 + r1 * t.cos(), cy + r1 * t.sin())
                    });
                    let mut outline: Vec<(f32, f32)> = arc.collect();
                    outline.push((cx1, cy));

                    if chart.word_layout {
                        let index = series.values.len();
                        let fill = point_fill(series, index);
                        if let Some(bg) = background(fill) {
                            marks.push(Mark::Fill(outline.clone(), bg));
                        }
                        if matches!(fill, Fill::Pattern { .. }) {
                            marks.push(Mark::Pattern(outline.clone(), fill.clone()));
                        }
                        if let Some(stroke) = point_stroke(series, index) {
                            outline.push(outline[0]);
                            push_stroke(&mut marks, outline, stroke.width as f32 * scale, stroke);
                        }
                        let place = |_: LabelPosition, _: f32, _: (&str, &ChartText), _: f32| {
                            (cx1 + r1 * 0.65, cy, Anchor::Center)
                        };
                        push_label(&mut labels, series, index, secondary_total, total, LabelPosition::BestFit, (w, h, plot), px_per_point, res, DataLabelKind::Standard, place);
                    } else {
                        let comp_bg = Hsla { h: 0.0, s: 0.0, l: 0.75, a: 1.0 };
                        marks.push(Mark::Fill(outline.clone(), comp_bg.into()));
                        outline.push(outline[0]);
                        marks.push(Mark::Stroke(outline, 1.0 * scale, hsla(ibis_doc_model::Color::WHITE)));
                        labels.push(Label::plain(
                            cx1 + (r1 * 0.65),
                            cy,
                            format!("{} ({:.1}%)", ibis_office_base::i18n::text("_shell.more"), secondary_total / total * 100.0),
                            ChartText { size: 900, ..ChartText::default() },
                            Anchor::Center,
                        ));
                    }
                }

                // 2. Draw remaining primary slices
                let mut curr_angle = half_sweep;
                for (ci, value) in series.values.iter().enumerate() {
                    if secondary_mask[ci] { continue; }
                    let Some(val) = value.map(|n| n.0).filter(|v| *v > 0.0) else { continue };
                    let sweep = (val / total) as f32 * 360.0;
                    let (a0, a1) = (curr_angle.to_radians(), (curr_angle + sweep).to_radians());
                    let steps = ((sweep / 3.0).ceil() as usize).max(2);
                    let arc = (0..=steps).map(|i| {
                        let t = a0 + (a1 - a0) * i as f32 / steps as f32;
                        (cx1 + r1 * t.cos(), cy + r1 * t.sin())
                    });
                    let mut outline: Vec<(f32, f32)> = arc.collect();
                    outline.push((cx1, cy));
                    if let Some(bg) = background(point_fill(series, ci)) {
                        marks.push(Mark::Fill(outline.clone(), bg));
                    }
                    if let Some(stroke) = point_stroke(series, ci) {
                        let mut closed = outline.clone();
                        closed.push(outline[0]);
                        push_stroke(&mut marks, closed, stroke.width as f32 * scale, stroke);
                    } else if !word_monochrome {
                        let mut closed = outline.clone();
                        closed.push(outline[0]);
                        marks.push(Mark::Stroke(closed, 1.0 * scale, hsla(ibis_doc_model::Color::opaque(ibis_doc_model::Rgb(0xFFFFFF)))));
                    }
                    let mid = (a0 + a1) / 2.0;
                    let place = move |_pos: LabelPosition, _: f32, _: (&str, &ChartText), _: f32| -> (f32, f32, Anchor) {
                        (cx1 + (r1 * 0.65) * mid.cos(), cy + (r1 * 0.65) * mid.sin(), Anchor::Center)
                    };
                    push_label(&mut labels, series, ci, val, total, LabelPosition::BestFit, (w, h, plot), px_per_point, res, DataLabelKind::Standard, place);
                    curr_angle += sweep;
                }

                // 3. Draw secondary plot
                if is_bar {
                    let mut seg_y = bar_y;
                    for (ci, value) in series.values.iter().enumerate() {
                        if !secondary_mask[ci] { continue; }
                        let Some(val) = value.map(|n| n.0).filter(|v| *v > 0.0) else { continue };
                        let seg_h = if secondary_total > 0.0 { (val / secondary_total) as f32 * bar_h } else { 0.0 };
                        let rect_pts = vec![
                            (bar_x, seg_y),
                            (bar_x + bar_w, seg_y),
                            (bar_x + bar_w, seg_y + seg_h),
                            (bar_x, seg_y + seg_h),
                        ];
                        if let Some(bg) = background(point_fill(series, ci)) {
                            marks.push(Mark::Fill(rect_pts.clone(), bg));
                        }
                        if let Some(stroke) = point_stroke(series, ci) {
                            let mut closed = rect_pts.clone();
                            closed.push(rect_pts[0]);
                            push_stroke(&mut marks, closed, stroke.width as f32 * scale, stroke);
                        } else if !word_monochrome {
                            let mut closed = rect_pts.clone();
                            closed.push(rect_pts[0]);
                            marks.push(Mark::Stroke(closed, 1.0 * scale, hsla(ibis_doc_model::Color::opaque(ibis_doc_model::Rgb(0xFFFFFF)))));
                        }
                        let place = move |_pos: LabelPosition, _: f32, _: (&str, &ChartText), _: f32| -> (f32, f32, Anchor) {
                            (bar_x + bar_w / 2.0, seg_y + seg_h / 2.0, Anchor::Center)
                        };
                        push_label(&mut labels, series, ci, val, total, LabelPosition::BestFit, (w, h, plot), px_per_point, res, DataLabelKind::Standard, place);
                        seg_y += seg_h;
                    }
                } else {
                    let mut sec_angle = -90.0f32;
                    for (ci, value) in series.values.iter().enumerate() {
                        if !secondary_mask[ci] { continue; }
                        let Some(val) = value.map(|n| n.0).filter(|v| *v > 0.0) else { continue };
                        let sweep = if secondary_total > 0.0 { (val / secondary_total) as f32 * 360.0 } else { 0.0 };
                        let (a0, a1) = (sec_angle.to_radians(), (sec_angle + sweep).to_radians());
                        let steps = ((sweep / 3.0).ceil() as usize).max(2);
                        let arc = (0..=steps).map(|i| {
                            let t = a0 + (a1 - a0) * i as f32 / steps as f32;
                            (cx2 + r2 * t.cos(), cy + r2 * t.sin())
                        });
                        let mut outline: Vec<(f32, f32)> = arc.collect();
                        outline.push((cx2, cy));
                        if let Some(bg) = background(point_fill(series, ci)) {
                            marks.push(Mark::Fill(outline.clone(), bg));
                        }
                        if let Some(stroke) = point_stroke(series, ci) {
                            let mut closed = outline.clone();
                            closed.push(outline[0]);
                            push_stroke(&mut marks, closed, stroke.width as f32 * scale, stroke);
                        } else if !word_monochrome {
                            let mut closed = outline.clone();
                            closed.push(outline[0]);
                            marks.push(Mark::Stroke(closed, 1.0 * scale, hsla(ibis_doc_model::Color::opaque(ibis_doc_model::Rgb(0xFFFFFF)))));
                        }
                        let mid = (a0 + a1) / 2.0;
                        let place = move |_pos: LabelPosition, _: f32, _: (&str, &ChartText), _: f32| -> (f32, f32, Anchor) {
                            (cx2 + (r2 * 0.65) * mid.cos(), cy + (r2 * 0.65) * mid.sin(), Anchor::Center)
                        };
                        push_label(&mut labels, series, ci, val, total, LabelPosition::BestFit, (w, h, plot), px_per_point, res, DataLabelKind::Standard, place);
                        sec_angle += sweep;
                    }
                }

                // 4. Draw connector lines
                let connector = op.and_then(|settings| settings.connector.as_ref()?.as_ref());
                if connector.is_some() || !word_monochrome {
                    let gray = Hsla { h: 0.0, s: 0.0, l: 0.5, a: 1.0 };
                    let color = connector.map_or(gray, |stroke| hsla(stroke.color));
                    let width = connector.map_or(px_per_point, |stroke| stroke.width as f32 * scale);
                    marks.push(Mark::Stroke(vec![conn_p_top, conn_s_top], width, color));
                    marks.push(Mark::Stroke(vec![conn_p_bot, conn_s_bot], width, color));
                }
            }
            ChartType::Stock { up_down_bars, hi_low_lines, drop_lines } => {
                let s = scale_for(group);
                let n_ser = group.series.len();
                let (open_series, high_series, low_series, close_series) = if n_ser >= 4 {
                    (Some(&group.series[0]), Some(&group.series[1]), Some(&group.series[2]), Some(&group.series[3]))
                } else if n_ser >= 3 {
                    (None, Some(&group.series[0]), Some(&group.series[1]), Some(&group.series[2]))
                } else if n_ser == 2 {
                    (None, Some(&group.series[0]), Some(&group.series[1]), None)
                } else if n_ser == 1 {
                    (None, None, None, Some(&group.series[0]))
                } else {
                    (None, None, None, None)
                };

                for ci in 0..categories {
                    let (start, len) = band(ci);
                    let cx = start + len / 2.0;
                    let half_bar_w = (len * 0.25).clamp(2.0 * px_per_point, 24.0 * px_per_point);

                    let open_val = open_series.and_then(|ser| ser.values.get(ci).copied().flatten().map(|n| n.0));
                    let high_val = high_series.and_then(|ser| ser.values.get(ci).copied().flatten().map(|n| n.0));
                    let low_val = low_series.and_then(|ser| ser.values.get(ci).copied().flatten().map(|n| n.0));
                    let close_val = close_series.and_then(|ser| ser.values.get(ci).copied().flatten().map(|n| n.0));

                    // 1. Drop lines: vertical line from lowest value down to category axis / plot bottom
                    if drop_lines {
                        let min_v = low_val.or(close_val).or(open_val).or(high_val);
                        if let Some(v) = min_v {
                            let y_low = value_px(&s, v);
                            let y_base = if horizontal { plot.x } else { plot.bottom() };
                            let pts = if horizontal { vec![(y_low, cx), (y_base, cx)] } else { vec![(cx, y_low), (cx, y_base)] };
                            marks.push(Mark::Stroke(pts, 1.0 * scale, hsla(ibis_doc_model::Color::opaque(ibis_doc_model::Rgb(0x808080)))));
                        }
                    }

                    // 2. High-Low lines: line connecting high to low
                    if hi_low_lines {
                        if let (Some(h), Some(l)) = (high_val, low_val) {
                            let y_high = value_px(&s, h);
                            let y_low = value_px(&s, l);
                            let stroke_color = high_series.and_then(|ser| ser.stroke.as_ref()).map(|st| hsla(st.color))
                                .unwrap_or_else(|| hsla(ibis_doc_model::Color::opaque(ibis_doc_model::Rgb(0x000000))));
                            let stroke_width = high_series.and_then(|ser| ser.stroke.as_ref()).map(|st| st.width as f32 * scale).unwrap_or(1.0 * px_per_point);
                            let pts = if horizontal { vec![(y_low, cx), (y_high, cx)] } else { vec![(cx, y_high), (cx, y_low)] };
                            marks.push(Mark::Stroke(pts, stroke_width, stroke_color));
                        }
                    }

                    // 3. Up-Down bars (candlesticks)
                    if up_down_bars && open_val.is_some() && close_val.is_some() {
                        let o = open_val.unwrap();
                        let c = close_val.unwrap();
                        let y_o = value_px(&s, o);
                        let y_c = value_px(&s, c);
                        let (y_top, y_bot) = if y_o < y_c { (y_o, y_c) } else { (y_c, y_o) };
                        let is_up = c >= o;
                        let (bg, border_color) = if is_up {
                            (background(&ibis_doc_model::Fill::Solid(ibis_doc_model::Color::opaque(ibis_doc_model::Rgb(0xFFFFFF)))),
                             hsla(ibis_doc_model::Color::opaque(ibis_doc_model::Rgb(0x000000))))
                        } else {
                            (background(&ibis_doc_model::Fill::Solid(ibis_doc_model::Color::opaque(ibis_doc_model::Rgb(0x000000)))),
                             hsla(ibis_doc_model::Color::opaque(ibis_doc_model::Rgb(0x000000))))
                        };
                        let rect_pts = if horizontal {
                            vec![(y_top, cx - half_bar_w), (y_bot, cx - half_bar_w), (y_bot, cx + half_bar_w), (y_top, cx + half_bar_w)]
                        } else {
                            vec![(cx - half_bar_w, y_top), (cx + half_bar_w, y_top), (cx + half_bar_w, y_bot), (cx - half_bar_w, y_bot)]
                        };
                        if let Some(bg) = bg {
                            marks.push(Mark::Fill(rect_pts.clone(), bg));
                        }
                        let mut closed = rect_pts.clone();
                        closed.push(rect_pts[0]);
                        marks.push(Mark::Stroke(closed, 1.0 * scale, border_color));
                    } else {
                        // Tick marks for Open and Close when not using up_down_bars (e.g. HLC or OHLC bar chart)
                        if let Some(c) = close_val {
                            let y_close = value_px(&s, c);
                            let pts = if horizontal { vec![(y_close, cx), (y_close, cx + half_bar_w)] } else { vec![(cx, y_close), (cx + half_bar_w, y_close)] };
                            marks.push(Mark::Stroke(pts, 1.0 * scale, hsla(ibis_doc_model::Color::opaque(ibis_doc_model::Rgb(0x000000)))));
                        }
                        if let Some(o) = open_val {
                            let y_open = value_px(&s, o);
                            let pts = if horizontal { vec![(y_open, cx - half_bar_w), (y_open, cx)] } else { vec![(cx - half_bar_w, y_open), (cx, y_open)] };
                            marks.push(Mark::Stroke(pts, 1.0 * scale, hsla(ibis_doc_model::Color::opaque(ibis_doc_model::Rgb(0x000000)))));
                        }
                    }

                    // 4. Data labels
                    for ser in &group.series {
                        if let Some(val) = ser.values.get(ci).copied().flatten().map(|n| n.0) {
                            let y_val = value_px(&s, val);
                            let place = move |_pos: LabelPosition, _: f32, _: (&str, &ChartText), _: f32| -> (f32, f32, Anchor) {
                                if horizontal {
                                    (y_val, cx, Anchor::Center)
                                } else {
                                    (cx, y_val, Anchor::Center)
                                }
                            };
                            push_label(&mut labels, ser, ci, val, val, LabelPosition::BestFit, (w, h, plot), px_per_point, res, DataLabelKind::Standard, place);
                        }
                    }
                }
            }
            ChartType::Surface { is_3d, wireframe } => {
                let num_series = group.series.len();
                let num_cats = group.series.iter().map(|s| s.values.len()).max().unwrap_or(0);
                if num_series > 0 && num_cats > 0 {
                    let (min_val, max_val) = surface_min_max(group);
                    let mut grid: Vec<Vec<f64>> = Vec::with_capacity(num_series);
                    for ser in &group.series {
                        let mut row = Vec::with_capacity(num_cats);
                        for ci in 0..num_cats {
                            let v = ser.values.get(ci).copied().flatten().map(|n| n.0).unwrap_or(min_val);
                            row.push(v);
                        }
                        grid.push(row);
                    }

                    let norm_z = |val: f64| -> f32 {
                        if (max_val - min_val).abs() < 1e-6 {
                            0.5
                        } else {
                            ((val - min_val) / (max_val - min_val)).clamp(0.0, 1.0) as f32
                        }
                    };

                    if is_3d {
                        let camera = group.three_d.map(|view| surface_camera(plot, view));
                        // Documents without an explicit view use the existing isometric layout.
                        let cx = plot.x + plot.w * 0.5;
                        let cy = plot.y + plot.h * 0.54;
                        let box_w = plot.w * 0.65;
                        let box_d = plot.h * 0.32;
                        let box_h = plot.h * 0.40;

                        let project = |s_idx: usize, c_idx: usize| {
                            let u = if num_cats > 1 { c_idx as f32 / (num_cats - 1) as f32 - 0.5 } else { 0.0 };
                            let v = if num_series > 1 { s_idx as f32 / (num_series - 1) as f32 - 0.5 } else { 0.0 };
                            let z = norm_z(grid[s_idx][c_idx]);
                            if let Some(camera) = &camera {
                                camera(u, v, z - 0.5)
                            } else {
                                let px = cx + (u - v) * box_w * 0.707;
                                let py = cy + (u + v) * box_d * 0.5 - z * box_h;
                                ((px, py), -(s_idx as f32 / num_series as f32 + c_idx as f32 / num_cats as f32))
                            }
                        };

                        if num_series >= 2 && num_cats >= 2 {
                            let projected: Vec<Vec<_>> = (0..num_series).map(|s| (0..num_cats).map(|c| project(s, c)).collect()).collect();
                            let mut quads = Vec::with_capacity((num_series - 1) * (num_cats - 1));
                            for s_idx in 0..(num_series - 1) {
                                for c_idx in 0..(num_cats - 1) {
                                    let near = &projected[s_idx];
                                    let far = &projected[s_idx + 1];
                                    let depth = (near[c_idx].1 + near[c_idx + 1].1 + far[c_idx].1 + far[c_idx + 1].1) * 0.25;
                                    quads.push((depth, s_idx, c_idx));
                                }
                            }
                            quads.sort_by(|a, b| b.0.total_cmp(&a.0));

                            for (_, s_idx, c_idx) in quads {
                                let p00 = projected[s_idx][c_idx].0;
                                let p01 = projected[s_idx][c_idx + 1].0;
                                let p11 = projected[s_idx + 1][c_idx + 1].0;
                                let p10 = projected[s_idx + 1][c_idx].0;

                                let avg_z = (norm_z(grid[s_idx][c_idx])
                                    + norm_z(grid[s_idx][c_idx + 1])
                                    + norm_z(grid[s_idx + 1][c_idx + 1])
                                    + norm_z(grid[s_idx + 1][c_idx]))
                                    * 0.25;
                                let color = surface_band_color(avg_z);

                                if !wireframe {
                                    let fill_pts = vec![p00, p01, p11, p10];
                                    let rgb_val = match (avg_z * 4.0) as usize {
                                        0 => 0x5B9BD5,
                                        1 => 0xED7D31,
                                        2 => 0xA5A5A5,
                                        _ => 0xFFC000,
                                    };
                                    let fill_bg = background(&ibis_doc_model::Fill::Solid(ibis_doc_model::Color::opaque(ibis_doc_model::Rgb(rgb_val))));
                                    if let Some(bg) = fill_bg {
                                        marks.push(Mark::Fill(fill_pts, bg));
                                    }
                                    let stroke_pts = vec![p00, p01, p11, p10, p00];
                                    marks.push(Mark::Stroke(stroke_pts, 0.75 * scale, hsla(ibis_doc_model::Color::opaque(ibis_doc_model::Rgb(0x595959)))));
                                } else {
                                    let stroke_pts = vec![p00, p01, p11, p10, p00];
                                    marks.push(Mark::Stroke(stroke_pts, 1.0 * scale, color));
                                }
                            }
                        } else {
                            for s_idx in 0..num_series {
                                let mut pts = Vec::with_capacity(num_cats);
                                for c_idx in 0..num_cats {
                                    pts.push(project(s_idx, c_idx).0);
                                }
                                marks.push(Mark::Stroke(pts, 1.5 * scale, surface_band_color(s_idx as f32 / num_series.max(1) as f32)));
                            }
                        }
                    } else {
                        // 2D Contour Map
                        let pad_x = 10.0 * px_per_point;
                        let pad_y = 10.0 * px_per_point;
                        let left = plot.x + pad_x;
                        let right = plot.right() - pad_x;
                        let top = plot.y + pad_y;
                        let bottom = plot.bottom() - pad_y;

                        let project_2d = |s_idx: usize, c_idx: usize| -> (f32, f32) {
                            let px = if num_cats > 1 {
                                left + c_idx as f32 / (num_cats - 1) as f32 * (right - left)
                            } else {
                                (left + right) * 0.5
                            };
                            let py = if num_series > 1 {
                                bottom - s_idx as f32 / (num_series - 1) as f32 * (bottom - top)
                            } else {
                                (top + bottom) * 0.5
                            };
                            (px, py)
                        };

                        if num_series >= 2 && num_cats >= 2 {
                            for s_idx in 0..(num_series - 1) {
                                for c_idx in 0..(num_cats - 1) {
                                    let p00 = project_2d(s_idx, c_idx);
                                    let p01 = project_2d(s_idx, c_idx + 1);
                                    let p11 = project_2d(s_idx + 1, c_idx + 1);
                                    let p10 = project_2d(s_idx + 1, c_idx);

                                    let avg_z = (norm_z(grid[s_idx][c_idx])
                                        + norm_z(grid[s_idx][c_idx + 1])
                                        + norm_z(grid[s_idx + 1][c_idx + 1])
                                        + norm_z(grid[s_idx + 1][c_idx]))
                                        * 0.25;
                                    let color = surface_band_color(avg_z);

                                    if !wireframe {
                                        let fill_pts = vec![p00, p01, p11, p10];
                                        let rgb_val = match (avg_z * 4.0) as usize {
                                            0 => 0x5B9BD5,
                                            1 => 0xED7D31,
                                            2 => 0xA5A5A5,
                                            _ => 0xFFC000,
                                        };
                                        let fill_bg = background(&ibis_doc_model::Fill::Solid(ibis_doc_model::Color::opaque(ibis_doc_model::Rgb(rgb_val))));
                                        if let Some(bg) = fill_bg {
                                            marks.push(Mark::Fill(fill_pts, bg));
                                        }
                                        let stroke_pts = vec![p00, p01, p11, p10, p00];
                                        marks.push(Mark::Stroke(stroke_pts, 0.75 * scale, hsla(ibis_doc_model::Color::opaque(ibis_doc_model::Rgb(0x8C8C8C)))));
                                    } else {
                                        let stroke_pts = vec![p00, p01, p11, p10, p00];
                                        marks.push(Mark::Stroke(stroke_pts, 1.0 * scale, color));
                                    }
                                }
                            }
                        } else {
                            for s_idx in 0..num_series {
                                let mut pts = Vec::with_capacity(num_cats);
                                for c_idx in 0..num_cats {
                                    pts.push(project_2d(s_idx, c_idx));
                                }
                                marks.push(Mark::Stroke(pts, 1.5 * scale, surface_band_color(s_idx as f32 / num_series.max(1) as f32)));
                            }
                        }
                    }
                }
            }
        }
    }

    // A projected shadow belongs to the plot and goes behind every series,
    // including columns whose pictures are painted after the shadow.
    if !bar_shadows.is_empty() {
        marks.splice(shadow_start..shadow_start, bar_shadows);
    }

    match &chart.ex {
        Some(ChartEx::Box { series }) => {
            if let Some(group) = chart.groups.first() {
                let s = scale_for(group);
                let gap = match group.kind {
                    ChartType::Bar { gap_width, .. } => gap_width as f32 / 100.0,
                    _ => 1.0,
                };
                let cluster_width = band_len / (1.0 + gap);
                let width = cluster_width / series.len().max(1) as f32;
                let half = if chart.word_layout { (width / 2.0 - 0.75 * px_per_point).max(width * 0.25) } else { width / 2.0 };
                let cap_half = if chart.word_layout { (3.0 * px_per_point).min(half * 0.5) } else { half * 0.5 };
                let y = |v: f64| value_px(&s, v);
                let thin = px_per_point * 0.75;
                for (slot, series) in series.iter().enumerate() {
                    let color = background_color(&series.fill).unwrap_or_else(|| hsla(ibis_doc_model::Color::opaque(ibis_doc_model::Rgb(0x4472C4))));
                    // Excel draws the whiskers, the box's outline, the median and the mean in the fill's darker shade (80 %).
                    let whisker = if chart.word_layout {
                        shaded(color, 0.8)
                    } else {
                        let rgb = match &series.fill { Fill::Solid(c) => c.rgb.0, _ => 0x156082 };
                        let dark = |v: u32| ((v as f32) * 0.8).round() as u32;
                        hsla(ibis_doc_model::Color::opaque(ibis_doc_model::Rgb((dark((rgb >> 16) & 0xff) << 16) | (dark((rgb >> 8) & 0xff) << 8) | dark(rgb & 0xff))))
                    };
                    for (category, stats) in series.boxes.iter().enumerate() {
                        let Some(b) = stats else { continue };
                        let (start, len) = band(category);
                        let cx = start + (len - cluster_width) / 2.0 + width * (slot as f32 + 0.5);
                        let (q1, q3, med) = (y(b.q1.0), y(b.q3.0), y(b.median.0));
                        marks.push(Mark::Stroke(vec![(cx, q3), (cx, y(b.whisker_high.0))], thin, whisker));
                        marks.push(Mark::Stroke(vec![(cx, q1), (cx, y(b.whisker_low.0))], thin, whisker));
                        for v in [b.whisker_high.0, b.whisker_low.0] {
                            marks.push(Mark::Stroke(vec![(cx - cap_half, y(v)), (cx + cap_half, y(v))], thin, whisker));
                        }
                        marks.push(Mark::Fill(vec![(cx - half, q3), (cx + half, q3), (cx + half, q1), (cx - half, q1)], color.into()));
                        marks.push(Mark::Stroke(vec![(cx - half, q3), (cx + half, q3), (cx + half, q1), (cx - half, q1), (cx - half, q3)], thin, whisker));
                        marks.push(Mark::Stroke(vec![(cx - half, med), (cx + half, med)], thin, whisker));
                        let dark = whisker;
                        if series.mean_line {
                            let ym = y(b.mean.0);
                            marks.push(Mark::Stroke(vec![(cx - half, ym), (cx + half, ym)], thin, dark));
                        }
                        if series.mean_marker {
                            let (ym, r) = (y(b.mean.0), 3.0 * px_per_point);
                            marks.push(Mark::Stroke(vec![(cx - r, ym - r), (cx + r, ym + r)], thin, dark));
                            marks.push(Mark::Stroke(vec![(cx - r, ym + r), (cx + r, ym - r)], thin, dark));
                        }
                        if series.outliers {
                            for o in &b.outliers {
                                let yo = y(o.0);
                                if chart.word_layout {
                                    let disk = marker_shape(MarkerSymbol::Circle, cx, yo, 2.0 * px_per_point);
                                    marks.push(Mark::Fill(disk, whisker.into()));
                                } else {
                                    let mut ring = marker_shape(MarkerSymbol::Circle, cx, yo, 2.8 * px_per_point);
                                    ring.push(ring[0]);
                                    marks.push(Mark::Stroke(ring, thin, color));
                                }
                            }
                        }
                    }
                }
            }
        }
        Some(ChartEx::Treemap { nodes, overlapping, values, labels_at_end }) => draw_treemap(nodes, (*overlapping, *values, *labels_at_end), plot, px_per_point, res, &mut marks, &mut labels),
        Some(ChartEx::Sunburst(nodes)) => draw_sunburst(nodes, plot, px_per_point, res, &mut marks, &mut labels),
        Some(ChartEx::Synthesized { links }) => {
            // A waterfall's connector lines, from one column's right edge to another's left edge.
            if let Some(group) = chart.groups.first().filter(|_| !links.is_empty()) {
                let s = scale_for(group);
                let gap = match group.kind {
                    ChartType::Bar { gap_width, .. } => gap_width as f32 / 100.0,
                    _ => 1.0,
                };
                let half = band_len / (1.0 + gap) / 2.0;
                let line = Stroke::solid(Color::opaque(ibis_doc_model::Rgb(0xD9D9D9)), WORD_CHART_EMU_PER_PIXEL);
                for (from, from_level, to, to_level) in links {
                    let ((a, alen), (b, blen)) = (band(*from), band(*to));
                    let (x0, x1) = if a <= b { (a + alen / 2.0 + half, b + blen / 2.0 - half) } else { (a + alen / 2.0 - half, b + blen / 2.0 + half) };
                    let (y0, y1) = (value_px(&s, from_level.0), value_px(&s, to_level.0));
                    if y0 == y1 && grid_crop.is_some() {
                        // Horizontal connectors share the one-pixel raster grid with the axes.
                        push_raster_axis_line(&mut marks, (x0.min(x1), y0), (x0.max(x1), y1), &line, scale, grid_crop);
                    } else {
                        marks.push(Mark::Stroke(vec![(x0, y0), (x1, y1)], 0.75 * px_per_point, hsla(line.color)));
                    }
                }
            }
        }
        Some(ChartEx::Funnel) | None => {}
    }
    if cut {
        marks.push(Mark::Clip(None));
    }
    // Axis lines and category labels, above the marks.
    let draw_major_ticks = chart.word_layout && depth.is_none();
    let major_tick = |marks: &mut Vec<Mark>, axis: &Axis, point: (f32, f32), outward: (f32, f32), line: &Stroke| {
        let length = 3.75 * px_per_point;
        let at = |distance: f32| (point.0 + distance * outward.0, point.1 + distance * outward.1);
        let mut endpoints = [
            at(if axis.ticks_inside { -length } else { 0.0 }),
            at(if axis.ticks_outside { length } else { 0.0 }),
        ];
        if outward.0 < 0.0 || outward.1 < 0.0 {
            endpoints.swap(0, 1);
        }
        push_raster_axis_line(marks, endpoints[0], endpoints[1], line, scale, axis_crop);
    };
    if !chart.groups.iter().any(is_radar) && !chart.groups.iter().any(is_of_pie) && !chart.groups.iter().any(|g| matches!(g.kind, ChartType::Surface { is_3d: true, .. })) {
        if let Some(axis) = category_axis {
            let labels_at_crossing = chart.word_layout && !horizontal && chart.ex.is_none()
                && chart.data_table.is_none() && axis.side == Side::Bottom
                && !axis.labels_low && !axis.labels_high && axis.category_levels.is_empty()
                && (chart.groups.iter().all(|group| {
                    group.three_d.is_none() && matches!(group.kind, ChartType::Line | ChartType::Area)
                }) || word_mixed_column_line(chart, axis));
            let category_group = chart.groups.iter().find(|g| !is_round(g));
            let crossing = || category_group.map(|g| {
                let s = scale_for(g);
                value_px(&s, base_value_of(chart, g, &s))
            });
            let mixed_values = labels_at_crossing && category_group.is_some_and(|g| {
                let id = value_axis(chart, g).map_or(0, |axis| axis.id);
                let (low, high) = value_range(chart, id);
                low < 0.0 && high > 0.0
            });
            let category_bottom = if mixed_values {
                crossing().map_or(plot.bottom(), |y| y.clamp(plot.y, plot.bottom()))
            } else {
                plot.bottom()
            };
            if let Some(line) = &axis.line {
                let base = crossing().unwrap_or(if horizontal { plot.x } else { plot.bottom() });
                let (a, b) = if horizontal { ((base, plot.y), (base, plot.bottom())) } else { ((plot.x, base), (plot.right(), base)) };
                push_raster_axis_line(&mut marks, a, b, line, scale, column_crop.or(axis_crop));
                if draw_major_ticks && (axis.ticks_inside || axis.ticks_outside) {
                    let crossing_axis = axis.cross_axis_id.and_then(|id| {
                        chart.axes.iter().find(|a| a.source_id == Some(id) || a.id == id)
                    }).or_else(|| category_group.and_then(|group| value_axis(chart, group)));
                    let between_categories = time.is_none() && crossing_axis.and_then(|a| a.cross_between)
                        .unwrap_or_else(|| category_group.is_some_and(|group| matches!(group.kind, ChartType::Bar { .. })));
                    let outward = if horizontal {
                        (if axis.side == Side::Right { 1.0 } else { -1.0 }, 0.0)
                    } else {
                        (0.0, if axis.side == Side::Top { -1.0 } else { 1.0 })
                    };
                    let start = if horizontal { plot.y } else { plot.x };
                    let end = if horizontal { plot.bottom() } else { plot.right() };
                    let count = categories + usize::from(between_categories);
                    for i in 0..count {
                        let position = if between_categories {
                            start + i as f32 * band_len
                        } else {
                            let (start, length) = band(i);
                            start + length / 2.0
                        };
                        if position >= start - 0.01 && position <= end + 0.01 {
                            let point = if horizontal { (base, position) } else { (position, base) };
                            major_tick(&mut marks, axis, point, outward, line);
                        }
                    }
                }
            }
            if axis.show_labels {
                // The distance of the labels from the axis (`lblOffset`, ECMA-376 21.2.2.101: a percentage of the default distance). PowerPoint for Windows (the axis's place for
                // lblOffset 0, 50, 100, 200, 500, 1000 on a chart of its own, text of 6 to 10 pt and Meiryo UI 7 pt: a straight line, 3.0 pt for each 100): the distance grows by 3.0 pt
                // per 100 per cent. At 100 it is the 4 pt measured before (the value axes' labels' too), so there are 1 pt at 0 (`tasks/doc/requests/2026-11-18-098-chart-windows-result.md` 2). For
                // text over 10.7 pt the step per 100 grows with the size (0.279 of it, Arial): not applied, its cause is not known.
                let word_slant_gap = if word_slanted_columns { 2.25 } else { 0.0 };
                let gap = (1.0 + 3.0 * axis.label_offset as f32 / 100.0 + word_slant_gap) * px_per_point;
                // A presentation's horizontal bar chart: the category labels end a gap of their typeface before the axis (Windows PowerPoint, `category_gap_px`), not 4 pt.
                let gap = if horizontal && axis.kind != AxisKind::Value && !chart.excel_layout {
                    let sample = category_names.iter().find(|n| !n.is_empty()).map_or("A", |n| n.as_str());
                    category_gap_px(&axis.text, sample, px_per_point, res) + (3.0 * (axis.label_offset as f32 - 100.0) / 100.0) * px_per_point
                } else if compact_low_axis && low_category.is_some_and(|low| low.id == axis.id) {
                    low_axis_gap(axis)
                } else {
                    gap
                };
                // Like PowerPoint, labels of a horizontal axis that do not fit
                // side by side are turned to read upwards, and then thinned out
                // if even that leaves them overlapping.
                let fixed_skip = axis.label_skip.max(1) as f32;
                let widest = category_names.iter().take(categories).map(|n| n.lines().map(|l| text_width(l, &axis.text, px_per_point)).fold(0.0, f32::max)).fold(0.0, f32::max);
                let requested_rotation = if chart.word_layout && !horizontal {
                    // Some Word charts store an out-of-range rotation. WPS
                    // treats it as an upright label instead of wrapping the angle.
                    axis.label_rotation.clamp(-5_400_000, 5_400_000)
                } else {
                    axis.label_rotation
                };
                let rotation = match requested_rotation {
                    // Excel turns a date axis's labels upright (found on the
                    // charts of a user's private workbook).
                    // A date axis's labels are its ticks' (a major unit apart):
                    // turned 45° when a slanted line fits between them, else
                    // upright (Excel).
                    0 if !horizontal && time.is_some() => {
                        let spacing = time_labels_spacing(time.as_ref(), axis, band_len, text_height(&axis.text, px_per_point));
                        let widest = time_label_widest(time.as_ref(), axis, px_per_point);
                        let line = text_height(&axis.text, px_per_point);
                        match time.as_ref() {
                            // Automatic or overcrowded: the unit and turn chosen together.
                            Some((t, ..)) if t.major.is_none() || spacing < line * 1.5 => auto_time_step(t, band_len, widest, line).2,
                            // With one set, 45° when a slanted line fits (TikTok).
                            _ if widest <= spacing => 0,
                            // PowerPoint turns them straight up, never 45°.
                            _ if !chart.excel_layout => -5_400_000,
                            _ => crowded_rotation(&axis.text, spacing, px_per_point),
                        }
                    }
                    // Staggered labels (every other one lower) and labels with explicit rot="0" or multi-level categories do not turn.
                    0 if axis.stagger_labels || axis.fixed_label_rotation || !axis.category_levels.is_empty() => 0,
                    0 if !horizontal && widest > band_len * fixed_skip && axis.date => -5_400_000,
                    0 if !horizontal && widest > band_len * fixed_skip * CATEGORY_LABEL_FIT => crowded_rotation(&axis.text, band_len * fixed_skip, px_per_point),
                    r => r,
                };
                // A label a few percent wider than its band stays level and
                // keeps its place, overlapping its neighbours by that much,
                // as WPS draws it, instead of being thinned out to every
                // second category.
                let near_fit = rotation == 0 && !horizontal && !axis.stagger_labels
                    && widest > band_len * fixed_skip && widest <= band_len * fixed_skip * CATEGORY_LABEL_FIT;
                // Every label (a horizontal axis, or an automatic skip on one)
                // at least: `step_by` takes no 0.
                let skip = match axis.label_skip {
                    0 if axis.stagger_labels || axis.fixed_label_rotation || !axis.category_levels.is_empty() => 1,
                    0 if near_fit => 1,
                    0 if chart.word_layout && !horizontal && rotation.abs() == 5_400_000 => {
                        // Upright text occupies roughly one em along the axis,
                        // without the vertical line gap used for horizontal text.
                        let em = axis.text.size as f32 / 100.0 * px_per_point;
                        (em / band_len).ceil().max(1.0) as usize
                    }
                    0 if rotation != 0 => (text_height(&axis.text, px_per_point) / band_len).ceil().max(1.0) as usize,
                    0 if !horizontal => (widest / band_len).ceil().max(1.0) as usize,
                    n => n as usize,
                }
                .max(1);
                // A date axis labels its ticks: from its first date, every major
                // unit (or as often as the labels fit).
                let time_labels: Option<Vec<(f32, String)>> = time.as_ref().map(|(t, _, lo, hi)| {
                    let first = axis.min.map(|m| m.0).or_else(|| t.dates.iter().flatten().map(|d| d.0).reduce(f64::min)).unwrap_or(0.0);
                    // Counted in months or years, dates stand for their month's
                    // (year's) first day.
                    let first = unit_start(first, t.base);
                    let (step, unit) = match t.major {
                        Some((n, u)) => {
                            let per = match (t.base, u) {
                                (b, u) if b == u => 1.0,
                                (ibis_doc_model::TimeUnit::Days, ibis_doc_model::TimeUnit::Months) => 30.44,
                                (ibis_doc_model::TimeUnit::Days, ibis_doc_model::TimeUnit::Years) => 365.25,
                                (ibis_doc_model::TimeUnit::Months, ibis_doc_model::TimeUnit::Years) => 12.0,
                                _ => 1.0,
                            };
                            let spacing = band_len * n.0 as f32 * per;
                            let line = text_height(&axis.text, px_per_point);
                            if spacing < line * 1.5 {
                                let widest = time_label_widest(time.as_ref(), axis, px_per_point);
                                let (step, unit, _) = auto_time_step(t, band_len, widest, line);
                                (step, unit)
                            } else {
                                (n.0.max(1.0), u)
                            }
                        }
                        None => {
                            let widest = time_label_widest(time.as_ref(), axis, px_per_point);
                            let (step, unit, _) = auto_time_step(t, band_len, widest, text_height(&axis.text, px_per_point));
                            (step, unit)
                        }
                    };
                    let mut out = Vec::new();
                    let mut n = 0.0;
                    loop {
                        let date = add_time(first, step * n, unit);
                        let u = time_index(date, t.base);
                        if u > *hi + 1e-9 || n > 10_000.0 {
                            break;
                        }
                        if u >= *lo - 1e-9 {
                            out.push((time_x(u) + band_len / 2.0, ibis_doc_model::format_number(date, &axis.format)));
                        }
                        n += 1.0;
                    }
                    out
                });
                let time_skip = match &time_labels {
                    Some(list) if list.len() > 1 => {
                        let spacing = (list[1].0 - list[0].0).abs();
                        let line = text_height(&axis.text, px_per_point);
                        let needed = if rotation == 0 { widest } else { line * 1.25 };
                        (needed / spacing.max(1.0)).ceil().max(1.0) as usize
                    }
                    _ => 1,
                };
                let names: Vec<(usize, String)> = match &time_labels {
                    Some(list) => list.iter().enumerate().step_by(time_skip).map(|(i, (_, n))| (i, n.clone())).collect(),
                    None => category_names.iter().cloned().enumerate().take(categories).step_by(skip).collect(),
                };
                for (ci, name) in names.iter().map(|(i, n)| (*i, n)) {
                    let (start, len) = match &time_labels {
                        Some(list) => (list[ci].0 - band_len / 2.0, band_len),
                        None => band(ci),
                    };
                    if rotation != 0 {
                        let Some(color) = axis.text.color else { continue };
                        let em = axis.text.size as f32 / 100.0 * px_per_point;
                        let single = name.replace('\n', " ");
                        // WPS shortens a 45° name that would reach past the
                        // frame's left edge (its longest category ends in "…").
                        let text = if chart.word_layout && rotation.abs() == 2_700_000 {
                            let widest = (plot.x + band_len / 2.0 - 2.0) * std::f32::consts::SQRT_2;
                            ellipsize_category_label(&single, widest.max(em * 2.0), &axis.text, px_per_point, res)
                        } else {
                            single
                        };
                        let font = chart_font(&axis.text, &text, res);
                        let center = start + len / 2.0;
                        let (at, attach) = if horizontal {
                            ((plot.x - gap, start + len / 2.0), crate::rotated_text::Attach::RightMiddle)
                        } else if rotation.abs() != 5_400_000 {
                            let x = if word_slanted_columns {
                                // Align the end of a short label next to its tick.
                                // Keep the leading edge of an overhanging label
                                // within the left clearance of the plot.
                                let width = res.text_width(&text, &font, em) * std::f32::consts::FRAC_1_SQRT_2;
                                (center - em * 2.0 / 3.0).max(plot.x - 2.1 * em + width)
                            } else {
                                center
                            };
                            ((x, category_bottom + gap), crate::rotated_text::Attach::TopEnd)
                        } else {
                            ((center, category_bottom + gap), crate::rotated_text::Attach::TopCenter)
                        };
                        rotated.push(crate::rotated_text::RotatedLine {
                            text,
                            font,
                            size: px(em),
                            color: hsla(color),
                            at,
                            attach,
                            degrees: rotation as f32 / 60_000.0,
                            // Upright labels below the plot stay within the frame,
                            // which PowerPoint clips the chart to (the file's font
                            // may be wider than the one PowerPoint drew with).
                            max_len: (!horizontal && rotation.abs() == 5_400_000).then(|| h - (category_bottom + gap) - 1.0),
                        });
                        continue;
                    }
                    let label = if horizontal {
                        // The text starts 6.9 pt from the frame's left side whatever its width (PowerPoint for Windows, Meiryo UI 7 pt, frames of 110 to 283.5 pt), and may reach the axis:
                        // corpus 098's "ゴール10" (24.7 pt) is whole at an axis 31.4 pt from the left.
                        let room = (plot.x - CATEGORY_LABEL_LEFT_PT * px_per_point).max(0.0);
                        let lines_fit = (len / text_height(&axis.text, px_per_point)).floor() as usize;
                        let text = fit_category_label(name, room, lines_fit, &axis.text, px_per_point, res);
                        Label::plain(plot.x - gap, start + len / 2.0, text, axis.text.clone(), Anchor::End)
                    } else {
                        let text = if (axis.fixed_label_rotation || !axis.category_levels.is_empty()) && !axis.stagger_labels {
                            wrap_category_label(name, len * skip as f32, &axis.text, px_per_point)
                        } else {
                            name.clone()
                        };
                        let lines = text.lines().count().max(1) as f32;
                        let half = lines * text_height(&axis.text, px_per_point) / 2.0;
                        // Labels that would leave the frame move up into it, over
                        // the plot area if need be (as PowerPoint draws them).
                        let lower = if axis.stagger_labels && widest > band_len * 1.08 && ci % 2 == 1 { text_height(&axis.text, px_per_point) * 1.2 } else { 0.0 };
                        let y = if axis.side == Side::Top {
                            (plot.y - gap - half - lower).max(half)
                        } else if chart.data_table.is_some() {
                            plot.bottom() + data_table_header_height(chart, px_per_point) / 2.0
                        } else {
                            let picture_gap = picture_column_em.map_or(0.0, |em| em / 6.0);
                            (category_bottom + gap + half + lower + picture_gap).min(h - half)
                        };
                        let center = start + len / 2.0 - picture_column_em.map_or(0.0, |em| em / 12.0);
                        Label::plain(center, y, text, axis.text.clone(), Anchor::Center)
                    };
                    labels.push(label);
                }
                // The outer levels of categories of several levels (a year over its months): a row of labels for each,
                // under the labels, with the lines that part the categories running down through the rows.
                if !axis.category_levels.is_empty() && !horizontal && rotation == 0 && time_labels.is_none() && axis.side != Side::Top && categories > 0 {
                    let row = level_row_height(axis, px_per_point);
                    let inner_lines = names.iter().map(|(_, n)| wrap_category_label(n, band_len * skip as f32, &axis.text, px_per_point).lines().count().max(1)).max().unwrap_or(1) as f32;
                    let inner_row = (inner_lines - 1.0) * text_height(&axis.text, px_per_point) + row;
                    let (line_w, line_c) = axis.line.as_ref().map_or((0.75 * px_per_point, ibis_doc_model::Color::opaque(ibis_doc_model::Rgb(0x000000))), |l| (l.width as f32 * scale, l.color));
                    let edge = |i: usize| if i >= categories { let (a, l) = band(categories - 1); a + l } else { band(i).0 };
                    for i in 0..=categories {
                        marks.push(Mark::Stroke(vec![(edge(i), plot.bottom()), (edge(i), plot.bottom() + inner_row)], line_w, hsla(line_c)));
                    }
                    let mut top = plot.bottom() + inner_row;
                    for level in &axis.category_levels {
                        let bottom = top + row;
                        for (start, len, name) in level {
                            let (x0, x1) = (edge(*start), edge(start + len));
                            marks.push(Mark::Stroke(vec![(x0, plot.bottom()), (x0, bottom)], line_w, hsla(line_c)));
                            if start + len >= categories {
                                marks.push(Mark::Stroke(vec![(x1, plot.bottom()), (x1, bottom)], line_w, hsla(line_c)));
                            }
                            labels.push(Label::plain((x0 + x1) / 2.0, (top + row / 2.0).min(h - text_height(&axis.text, px_per_point) / 2.0), name.clone(), axis.text.clone(), Anchor::Center));
                        }
                        top = bottom;
                    }
                }
            }
        }
        for axis in chart.axes.iter().filter(|a| a.kind == AxisKind::Value && !a.deleted) {
            let Some(line) = &axis.line else { continue };
            // In a Word XY chart, an explicit crossing is measured on the
            // perpendicular value axis. Low/high labels stay at the plot edge.
            let crossing = axis.crosses_at.filter(|_| word_xy).and_then(|value| {
                let crossed_id = axis.cross_axis_id?;
                let perpendicular_scales = match axis.side {
                    Side::Top | Side::Bottom => &scales,
                    Side::Left | Side::Right => &x_scales,
                };
                let (_, crossed) = perpendicular_scales.iter().find(|(id, _)| *id == crossed_id)?;
                Some(crossed.at(value.0.clamp(crossed.min, crossed.max)))
            });
            let (a, b) = match (horizontal, axis.side) {
                (_, Side::Top) | (true, _) | (false, Side::Bottom) => {
                    let y = crossing.map_or_else(
                        || if axis.side == Side::Top { plot.y } else { plot.bottom() },
                        |t| plot.bottom() - t * plot.h,
                    );
                    ((plot.x, y), (plot.right(), y))
                }
                (false, _) => {
                    let x = crossing.map_or_else(
                        || if axis.side == Side::Right { plot.right() } else { plot.x },
                        |t| plot.x + t * plot.w,
                    );
                    ((x, plot.y), (x, plot.bottom()))
                }
            };
            push_raster_axis_line(&mut marks, a, b, line, scale, axis_crop);
            if draw_major_ticks && (axis.ticks_inside || axis.ticks_outside)
                && let Some((_, tick_scale)) = x_scales.iter().chain(&scales).find(|(id, _)| *id == axis.id)
            {
                let along_x = a.1 == b.1;
                let outward = if along_x {
                    (0.0, if axis.side == Side::Top { -1.0 } else { 1.0 })
                } else {
                    (if axis.side == Side::Right { 1.0 } else { -1.0 }, 0.0)
                };
                for tick in tick_scale.ticks() {
                    let t = tick_scale.at(tick);
                    let point = if along_x { (plot.x + t * plot.w, a.1) } else { (a.0, plot.bottom() - t * plot.h) };
                    major_tick(&mut marks, axis, point, outward, line);
                }
            }
        }
    }

    // The plot area's outline (`c:plotArea/c:spPr/a:ln`), over the marks and axes.
    if let Some(border) = chart.plot_border.as_ref().filter(|_| depth.is_none() && (word_plot_style || !chart.groups.iter().any(|g| is_round(g) || is_radar(g)))) {
        let (l, t, r, b) = (painted_plot.x, painted_plot.y, painted_plot.right(), painted_plot.bottom());
        let outline = vec![(l, t), (r, t), (r, b), (l, b), (l, t)];
        push_stroke(&mut marks, outline, border.width as f32 * scale, border);
    }

    if let Some(table) = data_table {
        draw_data_table(chart, table, plot, word_table_left, horizontal, px_per_point, axis_crop, &mut marks, &mut labels);
    }

    #[cfg(all(target_os = "macos", feature = "scenarios"))]
    LAID_OUT.with(|l| {
        if let Some(list) = l.borrow_mut().as_mut() {
            list.push(laid_out(chart, (w, h), plot, &marks, &labels, &rotated, px_per_point, res));
        }
    });
    let canvas_marks = std::rc::Rc::new(marks);
    // Where a pattern fill's 6 pt tile (16 pixels of 0.375 pt) starts, from the chart's top left (pixels): the top left of the plot area, rounded down to the 6 pt grid of the slide
    // (PowerPoint for Windows' PDF, 16 positions of a frame and of a manual plot area on a pptx of its own: `tasks/doc/requests/2026-11-18-098-chart-windows-result.md` 3).
    let pattern_origin = {
        let (frame_x, frame_y) = (frame.x as f32 / EMU_PER_POINT as f32, frame.y as f32 / EMU_PER_POINT as f32);
        let grid = |slide_pt: f32| (slide_pt / 6.0).floor() * 6.0;
        ((grid(frame_x + plot.x / px_per_point) - frame_x) * px_per_point, (grid(frame_y + plot.y / px_per_point) - frame_y) * px_per_point)
    };
    let frame_gradient = chart.word_layout && crate::gradient::is_gradient(&chart.background);
    let frame_pattern = chart.word_layout && matches!(chart.background, Fill::Pattern { .. });
    let word_pattern_origin = word_crop.map_or(point(px(0.0), px(0.0)), |crop| {
        point(px(crop.x as f32 * scale), px(crop.y as f32 * scale))
    });
    let snapped_frame = word_crop.and_then(|crop| word_chart_square_frame(chart, frame, crop, scale));
    let frame_fill_area = snapped_frame.map_or(Area { x: 0.0, y: 0.0, w, h }, |(_, fill)| fill);
    let Area { x: fill_x, y: fill_y, w: fill_w, h: fill_h } = frame_fill_area;
    let frame_layer = if frame_gradient {
        Some(chart_gradient_fill(&chart.background, fill_w, fill_h)
            .left(px(fill_x)).top(px(fill_y)).w(px(fill_w)).h(px(fill_h)))
    } else if frame_pattern {
        Some(word_chart_pattern_layer(&chart.background, frame_fill_area, word_pattern_origin, scale))
    } else {
        chart.background.media().map(|_| chart_picture_fill(&chart.background, frame_fill_area, scale, res))
    };
    let has_frame_layer = frame_layer.is_some();
    let (container_frame_layer, snapped_frame_layer) = if snapped_frame.is_some() { (None, frame_layer) } else { (frame_layer, None) };
    let frame_border = chart.border.as_ref().filter(|_| !chart.word_layout);
    let (frame_w, frame_h) = if word_3d && chart.word_3d_default_frame && !chart.rounded_corners {
        // Square default borders land on whole pixels. The stroke's far edge
        // moves a pixel at thirteen twips into the next native pixel.
        let snap = |extent: i64| {
            let pixels = extent.saturating_add(2 * WORD_CHART_EMU_PER_TWIP).div_euclid(WORD_CHART_EMU_PER_PIXEL) + 1;
            pixels as f32 * (WORD_CHART_EMU_PER_PIXEL as f32 * scale)
        };
        (snap(frame.width), snap(frame.height))
    } else {
        (w, h)
    };
    let border = |element: Div, stroke: &Stroke| {
        element.border(px((stroke.width as f32 * scale).max(0.5))).border_color(hsla(stroke.color))
    };
    let container = div()
        .absolute()
        .left_0()
        .top_0()
        .w(px(frame_w))
        .h(px(frame_h))
        // PowerPoint clips a chart to its frame.
        .overflow_hidden()
        .when(!has_frame_layer && snapped_frame.is_none(), |d| d.when_some(background(&chart.background), |d, bg| d.bg(bg)))
        .when_some(frame_border.filter(|_| !has_frame_layer), border)
        // The chart area's rounded corners (`c:roundedCorners`).
        .when(chart.rounded_corners, |d| d.rounded(px(ROUNDED_CORNER_EMU * scale)))
        .children(container_frame_layer)
        .children(plot_shadow.and_then(|shadow| {
            word_chart_rect_shadow(painted_plot, shadow, outline_outset(chart.plot_border.as_ref()), 0.0, scale)
        }))
        .when(plot_gradient, |d| {
            let Area { x, y, w, h } = painted_plot;
            d.child(chart_gradient_fill(&chart.plot_background, w, h)
                .left(px(x)).top(px(y)).w(px(w)).h(px(h)))
        })
        .when(plot_pattern, |d| d.child(word_chart_pattern_layer(&chart.plot_background, painted_plot, word_pattern_origin, scale)))
        .when(depth.is_none() && chart.plot_background.media().is_some(), |d| {
            d.child(chart_picture_fill(&chart.plot_background, painted_plot, scale, res))
        })
        .child(
            canvas(
                |_, _, _| {},
                move |bounds, _, window, cx| {
                    // Off the screen (or the printed page) nothing is drawn:
                    // a sheet of charts would otherwise make every chart's
                    // paths for its first frame.
                    if !bounds.intersects(&window.content_mask().bounds) {
                        return;
                    }
                    let o = bounds.origin;
                    // The marks' paths, made once (tessellating thousands of
                    // points takes long) and moved to where the chart is.
                    let paths = cached_paths(&canvas_marks, window.scale_factor());
                    let mut clip: Option<Bounds<Pixels>> = None;
                    for item in paths.iter() {
                        match item {
                            Painted::Clip(r) => {
                                clip = r.map(|(x, y, w, h)| Bounds::new(point(o.x + px(x), o.y + px(y)), size(px(w), px(h))));
                            }
                            Painted::Path(path, bg) => {
                                let mut path = path.clone();
                                for v in &mut path.vertices {
                                    v.xy_position = v.xy_position + o;
                                }
                                path.bounds.origin = path.bounds.origin + o;
                                if VECTOR_EXPORT.with(|v| v.get()) {
                                    path.outline = path.outline.map(|outline| std::sync::Arc::new(outline.translated(o)));
                                }
                                match clip {
                                    Some(bounds) => window.with_content_mask(Some(ContentMask { bounds }), |window| window.paint_path(path, *bg)),
                                    None => window.paint_path(path, *bg),
                                }
                            }
                            Painted::RasterRect(area, color) => {
                                let native = WORD_CHART_EMU_PER_PIXEL as f32 * scale;
                                let samples = native * window.scale_factor();
                                // The layout engine can round the chart's container origin on a different
                                // grid from the standalone PNG. Align after translating to the canvas.
                                let snap = |value: Pixels| {
                                    if (samples - samples.round()).abs() < 1e-5 && matches!(samples.round(), 1.0 | 2.0) {
                                        px((f32::from(value) / native).round() * native)
                                    } else {
                                        value
                                    }
                                };
                                let top_left = point(snap(o.x + px(area.x)), snap(o.y + px(area.y)));
                                let bottom_right = point(snap(o.x + px(area.right())), snap(o.y + px(area.bottom())));
                                window.paint_quad(fill(Bounds::new(top_left, size(bottom_right.x - top_left.x, bottom_right.y - top_left.y)), *color));
                            }
                            Painted::Pattern(pts, fill) => {
                                let at: Vec<Point<Pixels>> = pts.iter().map(|p| *p + o).collect();
                                let paint = |window: &mut Window| {
                                    if word_pie {
                                        paint_word_chart_pattern(window, fill, &at, o + word_pattern_origin, scale);
                                    } else {
                                        crate::shape_view::paint_pattern(window, fill, &[at], o + point(px(pattern_origin.0), px(pattern_origin.1)), scale);
                                    }
                                };
                                match clip {
                                    Some(bounds) => window.with_content_mask(Some(ContentMask { bounds }), paint),
                                    None => paint(window),
                                }
                            }
                            Painted::Picture(area, index) => {
                                let image = match &bar_pictures[*index] {
                                    ImageSource::Render(image) => Some(image.clone()),
                                    ImageSource::Image(image) => window.use_asset::<ChartPictureAsset>(image, cx).flatten(),
                                    _ => None,
                                };
                                if let Some(image) = image {
                                    let bounds = Bounds::new(o + point(px(area.x), px(area.y)), size(px(area.w), px(area.h)));
                                    let paint = |window: &mut Window| {
                                        let _ = window.paint_image(bounds, bounds, Corners::default(), image, 0, false);
                                    };
                                    match clip {
                                        Some(bounds) => window.with_content_mask(Some(ContentMask { bounds }), paint),
                                        None => paint(window),
                                    }
                                }
                            }
                            Painted::Gradient(triangles, area, fill, project) => {
                                let paint = |window: &mut Window| {
                                    crate::gradient::paint_gradient_mode(window, fill, triangles, (area.w, area.h), window.scale_factor(), false, &|points| {
                                        points.iter().map(|&(x, y)| {
                                            let p = (area.x + x, area.y + y);
                                            let (x, y) = project.map_or(p, |project| project.at(p, 0.0, 0.0));
                                            o + point(px(x), px(y))
                                        }).collect()
                                    });
                                };
                                match clip {
                                    Some(bounds) => window.with_content_mask(Some(ContentMask { bounds }), paint),
                                    None => paint(window),
                                }
                            }
                            Painted::Shadow(outlines, sigma, color) => {
                                let at = outlines.iter().map(|outline| outline.iter().map(|poly| {
                                    poly.iter().map(|&(x, y)| (x + f32::from(o.x), y + f32::from(o.y))).collect()
                                }).collect()).collect::<Vec<Polygons>>();
                                let paint = |window: &mut Window| crate::blur_shadow::paint(window, &at, *sigma, *color);
                                match clip {
                                    Some(bounds) => window.with_content_mask(Some(ContentMask { bounds }), paint),
                                    None => paint(window),
                                }
                            }
                        }
                    }
                },
            )
            .absolute()
            .size_full(),
        )
        // The bars' inner shadows over their fills (`a:innerShdw` of the series), blurred as a shape's inner shadow and the outer one are (`shape_view`: GPUI's `blur_radius` is the
        // Gaussian's deviation, a third of PowerPoint's radius). GPUI moves the hole by the offset, so the shadow falls on the other side. Corpus 098 p12 (PowerPoint for Windows PDF):
        // bars of 6.1 pt with `blurRad` 9 pt, accent 1, distance 0: the shadow at the middle of a bar is 0.30 (the light stripe 222,235,247 -> 182,209,238); a deviation of a third of
        // the radius gives 0.32, half of it 0.58, the whole 0.78.
        .children(inner_shadows.into_iter().map(|((x, y, bw, bh), shadow)| {
            let angle = (shadow.direction as f32 / 60_000.0).to_radians();
            let distance = shadow.distance as f32 * scale;
            let inner = BoxShadow { color: hsla(shadow.color), offset: point(px(-distance * angle.cos()), px(-distance * angle.sin())), blur_radius: px(shadow.blur as f32 * scale / 3.0), spread_radius: px(0.), inset: true };
            div().absolute().left(px(x)).top(px(y)).w(px(bw)).h(px(bh)).shadow(vec![inner])
        }))
        .when_some(frame_border.filter(|_| has_frame_layer), |d, b| {
            d.child(border(div().absolute().top_0().left_0().size_full(), b)
                .when(chart.rounded_corners, |d| d.rounded(px(ROUNDED_CORNER_EMU * scale))))
        });
    let rotated_titles = axis_title_rotated(chart, plot, (w, h), px_per_point, res);
    let axis_titles = axis_title_labels(chart, plot, w, h, px_per_point, res);
    if !movable_line_labels.is_empty() {
        let fixed: Vec<_> = title.iter().chain(&axis_titles)
            .map(|label| label_bounds(label, px_per_point, res)).collect();
        place_chart_labels(&mut labels, &movable_line_labels, &fixed, plot, px_per_point, res, None);
    }
    let legend = reserved_legend.map(|(_, legend)| legend).or(combo_bottom_legend).or_else(|| chart.legend.as_ref().map(|legend| {
        legend_element(chart, legend, w, h, px_per_point, res, word_pie,
            picture_column_em.map(|_| plot.y + plot.h / 2.0), Some(plot.bottom()))
    })).map(|(element, bounds)| {
        if !chart.word_layout {
            return element;
        }
        let obstacles: Vec<_> = labels.iter().chain(title.iter()).chain(&axis_titles)
            .filter(|label| !label.text.is_empty())
            .map(|label| label_bounds(label, px_per_point, res))
            .chain(rotated.iter().chain(&rotated_titles).map(|line| {
                let bounds = line.bounds(res);
                Area { x: bounds.0, y: bounds.1, w: bounds.2, h: bounds.3 }
            }))
            .collect();
        match clear_legend_offset(bounds, (w, h), plot, &obstacles) {
            Some((dx, dy)) => div().absolute().left(px(dx)).top(px(dy)).w(px(w)).h(px(h)).child(element),
            None => element,
        }
    });
    let container = container
        .children(labels.into_iter().filter_map(|l| label_element(l, px_per_point, res, false, false)))
        .children(title
            .and_then(|label| label_element(label, px_per_point, res, word_pie, chart.word_layout)))
        .children(axis_titles
            .into_iter().filter_map(|l| label_element(l, px_per_point, res, false, false)))
        .when(!rotated.is_empty() || !rotated_titles.is_empty(), |d| {
            let mut all_rotated = rotated;
            all_rotated.extend(rotated_titles);
            d.child(crate::rotated_text::rotated_lines(all_rotated))
        });
    let container = container.children(legend);
    if !chart.word_layout {
        return container;
    }
    div().absolute().left_0().top_0().w(px(w)).h(px(h))
        .children(word_chart_frame_shadow(chart, w, h, scale))
        .children(snapped_frame.filter(|_| !has_frame_layer).and_then(|(_, fill)| background(&chart.background).map(|color| {
            div().absolute().left(px(fill.x)).top(px(fill.y)).w(px(fill.w)).h(px(fill.h)).bg(color)
        })))
        .children(snapped_frame_layer)
        .child(container)
        .when_some(chart.border.as_ref(), |frame, stroke| {
            let mut color = hsla(stroke.color);
            let mut passes = 1;
            if snapped_frame.is_some() && stroke.color.alpha < 255 {
                color = word_chart_outline_color(stroke.color);
                passes = 2;
            } else {
                // WPS composites the outline twice. For fractional outlines
                // retain the combined opacity through edge antialiasing.
                color.a = 1.0 - (1.0 - color.a).powi(2);
            }
            let (outset, width) = if chart.word_3d_default_frame {
                let unit = WORD_CHART_EMU_PER_PIXEL as f32 * scale;
                if chart.rounded_corners { (unit, 2.0 * unit) } else { (0.0, unit) }
            } else {
                (outline_outset(Some(stroke)) as f32 * scale, word_chart_outline_width(stroke) as f32 * scale)
            };
            let outline = snapped_frame.map_or(Area { x: -outset, y: -outset, w: frame_w + 2.0 * outset, h: frame_h + 2.0 * outset }, |(outline, _)| outline);
            frame.children((0..passes).map(|_| {
                div().absolute().left(px(outline.x)).top(px(outline.y))
                    .w(px(outline.w)).h(px(outline.h))
                    .border(px(width)).border_color(color)
                    .when(chart.rounded_corners, |d| d.rounded(px(ROUNDED_CORNER_EMU * scale + outset)))
            }))
        })
}

fn word_chart_pattern_layer(fill: &Fill, area: Area, origin: Point<Pixels>, scale: f32) -> Div {
    let Area { x, y, w, h } = area;
    let origin = origin - point(px(x), px(y));
    let background = background(fill);
    let fill = fill.clone();
    div().absolute().left(px(x)).top(px(y)).w(px(w)).h(px(h))
        .when_some(background, |layer, color| layer.bg(color))
        .child(canvas(|_, _, _| {}, move |bounds, _, window, _| {
            let outline = vec![bounds.origin, bounds.top_right(), bounds.bottom_right(), bounds.bottom_left()];
            paint_word_chart_pattern(window, &fill, &outline, bounds.origin + origin, scale);
        }).size_full())
}

fn paint_word_chart_pattern(window: &mut Window, fill: &Fill, outline: &[Point<Pixels>], origin: Point<Pixels>, scale: f32) {
    let Fill::Pattern { preset, .. } = fill else { return };
    let density = window.scale_factor();
    let cell = WORD_CHART_EMU_PER_PIXEL as f32 * scale;
    let samples_per_cell = cell * density;
    let aligned_cell = samples_per_cell.round();
    let origin = if matches!(aligned_cell, 1.0 | 2.0) && (samples_per_cell - aligned_cell).abs() < 1e-5 {
        // Keep a 96 DPI tile on the output pixel grid even when the PNG is
        // drawn at 2× and then downsampled.
        let step = aligned_cell / density;
        origin.map(|p| px((f32::from(p) / step).round() * step))
    } else {
        origin
    };
    // WPS shares its tile origin between the frame and the plot. Some of
    // its bitmaps start on a different cell than their PowerPoint counterparts.
    let (x, y) = word_chart_pattern_phase(preset);
    let origin = origin + point(px(x * cell), px(y * cell));
    crate::shape_view::paint_pattern(window, fill, &[outline.to_vec()], origin, scale);
}

fn word_chart_pattern_phase(preset: &str) -> (f32, f32) {
    match preset {
        "solidDmnd" => (1.0, 1.0),
        "wdDnDiag" => (-3.0, 0.0),
        "lgGrid" | "dotGrid" => (-1.0, -1.0),
        "horz" => (0.0, -1.0),
        "vert" => (-1.0, 0.0),
        _ => (0.0, 0.0),
    }
}

/// WPS inserts three intermediate stops only in a two-color ramp spanning
/// the entire fill. These weights come from ascending and descending ramps.
fn word_chart_gradient_stops(stops: &[GradientStop]) -> Cow<'_, [GradientStop]> {
    let [first, last] = stops else { return Cow::Borrowed(stops) };
    if first.position != 0 || last.position != 100_000 {
        return Cow::Borrowed(stops);
    }
    let mut ramp = Vec::with_capacity(5);
    ramp.push(*first);
    let interpolate = |start: u8, end: u8, weight: f32| {
        (f32::from(start) + (f32::from(end) - f32::from(start)) * weight).round() as u8
    };
    let weights = [107.0 / 255.0, 185.0 / 255.0, 235.0 / 255.0];
    for (i, &weight) in weights.iter().enumerate() {
        let step = i as u32 + 1;
        let channel = |start, end| {
            let weight = if start <= end { weight } else { 1.0 - weights[2 - i] };
            interpolate(start, end, weight)
        };
        let (a, b) = (first.color.rgb, last.color.rgb);
        ramp.push(GradientStop {
            position: 25_000 * step,
            color: Color {
                rgb: Rgb::from_rgb(channel(a.r(), b.r()), channel(a.g(), b.g()), channel(a.b(), b.b())),
                alpha: interpolate(first.color.alpha, last.color.alpha, step as f32 / 4.0),
                theme: None,
            },
        });
    }
    ramp.push(*last);
    Cow::Owned(ramp)
}

fn chart_gradient_fill(fill: &Fill, w: f32, h: f32) -> Div {
    chart_gradient_layer(fill, vec![chart_gradient_rect(0.0, 0.0, w, h)], w, h)
}

fn chart_gradient_rect(left: f32, top: f32, right: f32, bottom: f32) -> Vec<(f32, f32)> {
    vec![(left, top), (right, top), (right, bottom), (left, bottom)]
}

fn chart_gradient_layer(fill: &Fill, outline: Vec<Vec<(f32, f32)>>, w: f32, h: f32) -> Div {
    let mut fill = fill.clone();
    if let Fill::Linear { stops, .. } | Fill::Path { stops, .. } = &mut fill
        && let Cow::Owned(ramp) = word_chart_gradient_stops(stops)
    {
        *stops = ramp;
    }
    div().absolute().top_0().left_0().size_full().child(
        canvas(
            |_, _, _| {},
            move |bounds, _, window, _| {
                if bounds.intersects(&window.content_mask().bounds) {
                    let scale = window.scale_factor();
                    crate::gradient::paint_gradient_mode(window, &fill, &outline, (w, h), scale, false, &|points| {
                        points.iter().map(|&(x, y)| bounds.origin + point(px(x), px(y))).collect()
                    });
                }
            },
        )
        .size_full(),
    )
}

fn chart_picture_fill(fill: &Fill, area: Area, scale: f32, res: &Resources) -> Div {
    let layer = div().absolute().left(px(area.x)).top(px(area.y)).w(px(area.w)).h(px(area.h)).overflow_hidden();
    let (width, height) = ((area.w / scale).round() as i64, (area.h / scale).round() as i64);
    let blip_layer = |layer: Div, blip: &ibis_doc_model::BlipFill| {
        match blip_fill_image(blip, None, (false, false), EmuRect::new(0, 0, width, height), res) {
            Some(image) => layer.child(img(res.svg_picture(image)).absolute().size_full().object_fit(ObjectFit::Fill)),
            None => with_fill(layer, fill, res),
        }
    };
    match fill {
        Fill::TileImage { media, tx, ty, sx, sy, flip, align } => {
            layer.child(tile_fill_element(*media, *tx, *ty, *sx, *sy, *flip, *align, (width, height), scale, res))
        }
        Fill::Blip(blip) => blip_layer(layer, blip),
        // Rasterize an enlarged fill before it reaches the texture atlas.
        // Sampling the small atlas tile directly would blend in transparent pixels from outside the tile.
        Fill::Image(media)
            if res.image_size(*media).is_some_and(|(w, h)| (w as f32) < area.w || (h as f32) < area.h)
                && res.source(*media).is_some_and(|(encoding, _)| matches!(encoding, Encoding::Png | Encoding::Jpeg)) =>
        {
            blip_layer(layer, &ibis_doc_model::BlipFill::new(*media))
        }
        _ => with_fill(layer, fill, res),
    }
}

fn bar_picture_source(fill: &Fill, area: Area, scale: f32, res: &Resources) -> Option<ImageSource> {
    let media = fill.media()?;
    let blip = match fill {
        Fill::Blip(blip) => Cow::Borrowed(blip.as_ref()),
        Fill::TileImage { tx, ty, sx, sy, flip, align, .. } => {
            let mut blip = BlipFill::new(media);
            blip.tile = Some(ibis_doc_model::PictureTile { tx: *tx, ty: *ty, sx: *sx, sy: *sy, flip: *flip, align: *align });
            Cow::Owned(blip)
        }
        _ if res.image_size(media).is_some_and(|(w, h)| (w as f32) < area.w || (h as f32) < area.h) => {
            Cow::Owned(BlipFill::new(media))
        }
        _ => return res.picture_at_size(media, area.w, area.h),
    };
    let frame = EmuRect::new(0, 0, (area.w / scale).round() as i64, (area.h / scale).round() as i64);
    blip_fill_image(&blip, None, (false, false), frame, res)
        .map(|image| res.svg_picture(image))
        .or_else(|| res.picture_at_size(media, area.w, area.h))
}

#[derive(Clone)]
enum ChartPictureAsset {}

impl Asset for ChartPictureAsset {
    type Source = Arc<Image>;
    type Output = Option<Arc<RenderImage>>;

    fn load(source: Self::Source, cx: &mut App) -> impl Future<Output = Self::Output> + Send + 'static {
        let renderer = cx.svg_renderer();
        async move { source.to_image_data(renderer).ok() }
    }
}

/// A box that paints `marks` (relative to its top left corner), as the chart's own canvas does.
fn marks_canvas(marks: Vec<Mark>) -> Div {
    div().child(
        canvas(
            |_, _, _| {},
            move |bounds, _, window, _| {
                if !bounds.intersects(&window.content_mask().bounds) {
                    return;
                }
                let o = bounds.origin;
                let paths = cached_paths(&marks, window.scale_factor());
                for item in paths.iter() {
                    if let Painted::Path(path, bg) = item {
                        let mut path = path.clone();
                        for v in &mut path.vertices {
                            v.xy_position = v.xy_position + o;
                        }
                        path.bounds.origin = path.bounds.origin + o;
                        if VECTOR_EXPORT.with(|v| v.get()) {
                            path.outline = path.outline.map(|outline| std::sync::Arc::new(outline.translated(o)));
                        }
                        window.paint_path(path, *bg);
                    }
                }
            },
        )
        .size_full(),
    )
}

/// What `chart_element` laid out, in pixels of the frame: for the
/// scenarios, which set `LAID_OUT` to `Some` to collect it.
#[cfg(all(target_os = "macos", feature = "scenarios"))]
#[derive(Clone, Debug, Default)]
pub struct LaidOut {
    pub size: (f32, f32),
    /// Left, top, width, height.
    pub plot: (f32, f32, f32, f32),
    /// Each text, where it is placed, and its turn (clockwise, degrees).
    pub texts: Vec<(String, (f32, f32), f32)>,
    /// Each filled area's bounds (left, top, right, bottom) and fill.
    pub fills: Vec<((f32, f32, f32, f32), Background)>,
}

#[cfg(all(target_os = "macos", feature = "scenarios"))]
thread_local! {
    pub static LAID_OUT: std::cell::RefCell<Option<Vec<LaidOut>>> = const { std::cell::RefCell::new(None) };
}

#[cfg(all(target_os = "macos", feature = "scenarios"))]
#[allow(clippy::too_many_arguments)]
fn laid_out(chart: &Chart, size: (f32, f32), plot: Area, marks: &[Mark], labels: &[Label], rotated: &[crate::rotated_text::RotatedLine], px_per_point: f32, res: &Resources) -> LaidOut {
    let fills = marks
        .iter()
        .filter_map(|m| match m {
            Mark::Fill(points, bg) if !points.is_empty() => {
                let (x0, x1) = points.iter().fold((f32::MAX, f32::MIN), |(a, b), p| (a.min(p.0), b.max(p.0)));
                let (y0, y1) = points.iter().fold((f32::MAX, f32::MIN), |(a, b), p| (a.min(p.1), b.max(p.1)));
                Some(((x0, y0, x1, y1), *bg))
            }
            _ => None,
        })
        .collect();
    let title = title_label(chart, size.0, size.1, px_per_point, res);
    let upright = labels.iter().chain(title.as_ref()).map(|l| (l.text.clone(), (l.x, l.y), 0.0));
    let titles = axis_title_labels(chart, plot, size.0, size.1, px_per_point, res).into_iter().map(|l| (l.text, (l.x, l.y), 0.0));
    let turned_titles = axis_title_rotated(chart, plot, size, px_per_point, res);
    let turned = rotated.iter().chain(&turned_titles).map(|r| (r.text.clone(), r.at, r.degrees));
    LaidOut { size, plot: (plot.x, plot.y, plot.w, plot.h), texts: upright.chain(titles).chain(turned).collect(), fills }
}

/// A mark made ready to paint: its path relative to the chart, or a change
/// of the clip.
enum Painted {
    Path(Path<Pixels>, Background),
    RasterRect(Area, Hsla),
    Clip(Option<(f32, f32, f32, f32)>),
    Pattern(Vec<Point<Pixels>>, Fill),
    Picture(Area, usize),
    Gradient(Polygons, Area, Fill, Option<PieFaceTransform>),
    Shadow(Vec<Polygons>, f32, Hsla),
}

thread_local! {
    /// Set while exporting a vector PDF: the cached paths' outlines are then
    /// moved with them, for the PDF (moving them costs time on screen).
    pub static VECTOR_EXPORT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Painted marks of the charts drawn lately, by a hash of their marks and
    /// the screen's density: GPUI draws the whole window on every scroll.
    static PAINTED: std::cell::RefCell<Vec<(u64, usize, std::rc::Rc<Vec<Painted>>)>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// How many charts' painted marks to keep (a sheet full of charts).
const CACHED_CHARTS: usize = 64;

/// How many points of marks to keep painted in all (a path costs about 400 bytes a point: a chart of a million points kept
/// for each of the 64 would be 25 GB). The charts drawn last are kept, the one just made at least.
const CACHED_POINTS: usize = 400_000;

fn gradient_path(path: Path<Pixels>, fill: Fill, project: Option<PieFaceTransform>) -> Painted {
    let area = Area {
        x: f32::from(path.bounds.origin.x), y: f32::from(path.bounds.origin.y),
        w: f32::from(path.bounds.size.width), h: f32::from(path.bounds.size.height),
    };
    let triangles = path.vertices.chunks_exact(3).map(|triangle| triangle.iter().map(|vertex| {
        (f32::from(vertex.xy_position.x) - area.x, f32::from(vertex.xy_position.y) - area.y)
    }).collect()).collect();
    Painted::Gradient(triangles, area, fill, project)
}

/// `marks` as paths relative to the chart, from the cache when drawn before.
fn cached_paths(marks: &[Mark], scale_factor: f32) -> std::rc::Rc<Vec<Painted>> {
    let key = marks_hash(marks, scale_factor);
    if let Some(found) = PAINTED.with(|c| c.borrow().iter().find(|(k, _, _)| *k == key).map(|(_, _, p)| p.clone())) {
        return found;
    }
    let to_px = |pts: &[(f32, f32)]| pts.iter().map(|(x, y)| point(px(*x), px(*y))).collect::<Vec<_>>();
    let painted: Vec<Painted> = marks
        .iter()
        .flat_map(|mark| -> Vec<Painted> {
            match mark {
                Mark::Fill(pts, bg) => return {
                    let pts = to_px(pts);
                    match band_path(&pts) {
                        Some(p) => vec![Painted::Path(p, *bg)],
                        None => crate::shape_view::polygon_pieces(&pts, None, true, ibis_doc_model::LineCap::Flat, ibis_doc_model::LineJoin::Miter).into_iter().map(|p| Painted::Path(p, *bg)).collect(),
                    }
                },
                // At least a pixel of the screen (a thin line is a pixel wide, as
                // PowerPoint draws it).
                Mark::Stroke(pts, width, color) => return {
                    let (width, color) = (px(width.max(1.0 / scale_factor)), *color);
                    crate::shape_view::stroke_pieces(&to_px(pts), &|piece| polygon(piece, Some(width), false)).into_iter().map(|p| Painted::Path(p, color.into())).collect()
                },
                Mark::Dashed(pts, width, color, pattern) => return {
                    let (width, color) = (px(width.max(1.0 / scale_factor)), *color);
                    crate::shape_view::stroke_pieces(&to_px(pts), &|piece| crate::shape_view::dashed_line_path(piece, width, pattern, 0.0)).into_iter().map(|p| Painted::Path(p, color.into())).collect()
                },
                _ => {}
            }
            let paint_one = || match mark {
                Mark::Fill(..) | Mark::Stroke(..) | Mark::Dashed(..) => unreachable!(),
                Mark::RasterRect(area, color) => Some(Painted::RasterRect(*area, *color)),
                Mark::StrokeBand(pts, width, color, closed, cap, join) => {
                    crate::shape_view::polygon_styled(&to_px(pts), Some(px(*width)), *closed, *cap, *join)
                        .map(|p| Painted::Path(p, (*color).into()))
                }
                Mark::GradientStroke(pts, width, stroke) => {
                    let points = to_px(pts);
                    let width = width.max(1.0 / scale_factor);
                    let closed = points.len() > 2 && points.first() == points.last();
                    let path = if stroke.dash.pattern().is_empty() {
                        let points = if closed { &points[..points.len() - 1] } else { &points };
                        crate::shape_view::polygon_styled(points, Some(px(width)), closed, stroke.cap, stroke.join)
                    } else {
                        let lengths = stroke.dash.pattern().iter().map(|length| length * width).collect::<Vec<_>>();
                        crate::shape_view::dashed_line_path(&points, px(width), &lengths, 0.0)
                    }?;
                    Some(gradient_path(path, stroke.fill.clone()?, None))
                }
                Mark::PathFill(pts, fill) => {
                    let area = Area::enclosing(pts)?;
                    let outline = pts.iter().map(|&(x, y)| (x - area.x, y - area.y)).collect();
                    (area.w > 0.0 && area.h > 0.0).then(|| Painted::Gradient(vec![outline], area, fill.clone(), None))
                }
                Mark::PieGradient(pts, fill, project) => {
                    if let Fill::Path { .. } = fill {
                        let area = Area::enclosing(pts)?;
                        let outline = pts.iter().map(|&(x, y)| (x - area.x, y - area.y)).collect();
                        return (area.w > 0.0 && area.h > 0.0).then(|| Painted::Gradient(vec![outline], area, fill.clone(), Some(*project)));
                    }
                    let path = polygon(&to_px(pts), None, true)?;
                    Some(gradient_path(path, fill.clone(), Some(*project)))
                }
                Mark::PiePattern(pts, pattern, project) => pattern.paint(pts, *project),
                Mark::Clip(r) => Some(Painted::Clip(*r)),
                Mark::Pattern(pts, fill) => Some(Painted::Pattern(to_px(pts), fill.clone())),
                Mark::Picture(area, index) => Some(Painted::Picture(*area, *index)),
                Mark::Shadow(outlines, sigma, color) => Some(Painted::Shadow(outlines.clone(), *sigma, *color)),
            };
            paint_one().into_iter().collect()
        })
        .collect();
    let painted = std::rc::Rc::new(painted);
    let weight: usize = marks.iter().map(|m| match m {
        Mark::Fill(p, _) | Mark::Stroke(p, _, _) | Mark::StrokeBand(p, ..) | Mark::Dashed(p, _, _, _) | Mark::Pattern(p, _) | Mark::GradientStroke(p, _, _) | Mark::PieGradient(p, _, _) | Mark::PathFill(p, _) => p.len(),
        Mark::PiePattern(p, pattern, _) => {
            let cells = pattern.cell_count();
            if cells <= CACHED_POINTS { p.len() + cells } else { p.len() }
        }
        Mark::Clip(_) | Mark::Picture(..) | Mark::RasterRect(..) => 1,
        Mark::Shadow(outlines, _, _) => outlines.iter().flatten().map(Vec::len).sum(),
    }).sum();
    PAINTED.with(|c| {
        let mut c = c.borrow_mut();
        while !c.is_empty() && (c.len() >= CACHED_CHARTS || c.iter().map(|(_, w, _)| *w).sum::<usize>() + weight > CACHED_POINTS) {
            c.remove(0);
        }
        c.push((key, weight, painted.clone()));
    });
    painted
}

/// A band between two lines over the same places along the axis (a
/// stacked area: the upper line one way, then the lower one back), as two
/// triangles a step instead of tessellated (which takes long for thousands
/// of points); `None` for another shape, or where the lines cross.
fn band_path(points: &[Point<Pixels>]) -> Option<Path<Pixels>> {
    let n = points.len() / 2;
    if n < 2 || points.len() != 2 * n {
        return None;
    }
    let (upper, lower) = points.split_at(n);
    let below = |i: usize| lower[n - 1 - i];
    // Along x (columns) or y (bars), in order; across, one side of the other.
    let along_x = (0..n).all(|i| upper[i].x == below(i).x);
    let along_y = !along_x && (0..n).all(|i| upper[i].y == below(i).y);
    let (along, across): (fn(Point<Pixels>) -> Pixels, fn(Point<Pixels>) -> Pixels) = match (along_x, along_y) {
        (true, _) => (|p| p.x, |p| p.y),
        (_, true) => (|p| p.y, |p| p.x),
        _ => return None,
    };
    let ascending = along(upper[n - 1]) >= along(upper[0]);
    let mut side = 0.0;
    for i in 0..n {
        if i > 0 && (along(upper[i]) >= along(upper[i - 1])) != ascending && along(upper[i]) != along(upper[i - 1]) {
            return None;
        }
        let d = f32::from(across(below(i)) - across(upper[i]));
        if d != 0.0 {
            if side == 0.0 {
                side = d.signum();
            } else if d.signum() != side {
                return None;
            }
        }
    }
    let mut path = Path::new(points[0]);
    let st = (point(0., 1.), point(0., 1.), point(0., 1.));
    // Triangles with no area (a series of zeros, where the lines meet) are
    // left out, as tessellating leaves them.
    let flat = |a: Point<Pixels>, b: Point<Pixels>, c: Point<Pixels>| f32::from(b.x - a.x) * f32::from(c.y - a.y) == f32::from(c.x - a.x) * f32::from(b.y - a.y);
    for i in 0..n - 1 {
        let (a, b, c, d) = (upper[i], upper[i + 1], below(i + 1), below(i));
        if !flat(a, b, c) {
            path.push_triangle((a, b, c), st);
        }
        if !flat(a, c, d) {
            path.push_triangle((a, c, d), st);
        }
    }
    if path.vertices.is_empty() {
        return None;
    }
    // The outline, for a vector PDF.
    let mut verbs = vec![OutlineVerb::MoveTo(points[0])];
    verbs.extend(points[1..].iter().map(|p| OutlineVerb::LineTo(*p)));
    verbs.push(OutlineVerb::Close);
    path.outline = Some(std::sync::Arc::new(PathOutline { verbs, stroke: None }));
    Some(path)
}

/// A hash of `marks` (their points, widths and colours) and the density.
fn marks_hash(marks: &[Mark], scale_factor: f32) -> u64 {
    // FNV-1a over the numbers' bits: quick for the many points of a chart.
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    let mut add = |v: u32| {
        h ^= v as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    };
    add(scale_factor.to_bits());
    let points = |pts: &[(f32, f32)], add: &mut dyn FnMut(u32)| {
        add(pts.len() as u32);
        for (x, y) in pts {
            add(x.to_bits());
            add(y.to_bits());
        }
    };
    let projection = |project: &PieFaceTransform, add: &mut dyn FnMut(u32)| {
        let PieFaceTransform { center: (x, y), tilt, lens, near_limit } = *project;
        [x, y, tilt, lens, near_limit].iter().for_each(|v| add(v.to_bits()));
    };
    for mark in marks {
        match mark {
            Mark::Fill(pts, bg) => {
                add(0);
                points(pts, &mut add);
                format!("{bg:?}").bytes().for_each(|b| add(b as u32));
            }
            Mark::RasterRect(area, color) => {
                add(11);
                [area.x, area.y, area.w, area.h, color.h, color.s, color.l, color.a]
                    .iter().for_each(|v| add(v.to_bits()));
            }
            Mark::Stroke(pts, width, color) => {
                add(1);
                points(pts, &mut add);
                add(width.to_bits());
                [color.h, color.s, color.l, color.a].iter().for_each(|v| add(v.to_bits()));
            }
            Mark::StrokeBand(pts, width, color, closed, cap, join) => {
                add(8);
                points(pts, &mut add);
                add(width.to_bits());
                [color.h, color.s, color.l, color.a].iter().for_each(|v| add(v.to_bits()));
                [*closed as u32, *cap as u32, *join as u32].into_iter().for_each(&mut add);
            }
            Mark::Dashed(pts, width, color, pattern) => {
                add(3);
                points(pts, &mut add);
                add(width.to_bits());
                [color.h, color.s, color.l, color.a].iter().for_each(|v| add(v.to_bits()));
                add(pattern.len() as u32);
                pattern.iter().for_each(|l| add(l.to_bits()));
            }
            Mark::Pattern(pts, fill) => {
                add(4);
                points(pts, &mut add);
                format!("{fill:?}").bytes().for_each(|b| add(b as u32));
            }
            Mark::Picture(area, index) => {
                add(10);
                [area.x, area.y, area.w, area.h].iter().for_each(|v| add(v.to_bits()));
                add(*index as u32);
            }
            Mark::GradientStroke(pts, width, stroke) => {
                add(6);
                points(pts, &mut add);
                add(width.to_bits());
                format!("{stroke:?}").bytes().for_each(|b| add(b as u32));
            }
            Mark::PathFill(pts, fill) => {
                add(12);
                points(pts, &mut add);
                format!("{fill:?}").bytes().for_each(|b| add(b as u32));
            }
            Mark::PieGradient(pts, fill, project) => {
                add(7);
                points(pts, &mut add);
                format!("{fill:?}").bytes().for_each(|b| add(b as u32));
                projection(project, &mut add);
            }
            Mark::PiePattern(pts, pattern, project) => {
                add(9);
                points(pts, &mut add);
                pattern.tile.iter().for_each(|&row| add(u32::from(row)));
                let (ox, oy) = pattern.origin;
                [ox, oy, pattern.cell].iter().for_each(|v| add(v.to_bits()));
                add(pattern.foreground.rgb.0);
                add(u32::from(pattern.foreground.alpha));
                projection(project, &mut add);
            }
            Mark::Shadow(outlines, sigma, color) => {
                add(5);
                add(outlines.len() as u32);
                for outline in outlines {
                    add(outline.len() as u32);
                    for polygon in outline {
                        points(polygon, &mut add);
                    }
                }
                add(sigma.to_bits());
                [color.h, color.s, color.l, color.a].iter().for_each(|v| add(v.to_bits()));
            }
            Mark::Clip(r) => {
                add(2);
                if let Some((x, y, w, h)) = r {
                    [x, y, w, h].iter().for_each(|v| add(v.to_bits()));
                }
            }
        }
    }
    h
}

/// The chart with its text made smaller where a substitute font stands in
/// for a typeface that is not installed (see `Resources::substitute_scale`),
/// or `None` when no text needs it.
fn fit_substitutes(chart: &Chart, res: &Resources) -> Option<Chart> {
    // Each text is judged by the font its typical text is drawn in: the
    // category names, the series names, the title; digits for values.
    let factor = |t: &ChartText, sample: &str| res.substitute_scale_for(t.font_for(sample).as_deref(), &chart_font(t, sample, res), sample);
    // The longest of them stands for the lot (a typeface of Japanese letters
    // is judged by its widest text).
    let category = chart.groups.iter().flat_map(|g| &g.series).flat_map(|s| s.categories.iter()).max_by_key(|c| c.chars().count()).cloned().unwrap_or_else(|| "0".into());
    let series_name = chart.groups.iter().flat_map(|g| &g.series).map(|s| s.name.clone()).max_by_key(|n| n.chars().count()).unwrap_or_default();
    let axis_sample = |a: &Axis| if a.kind == AxisKind::Value { "0".to_string() } else { category.clone() };
    let title = chart.title.as_ref().map(|t| t.text.clone()).unwrap_or_default();
    let needed = chart.axes.iter().any(|a| factor(&a.text, &axis_sample(a)) < 1.0)
        || chart.legend.as_ref().is_some_and(|l| factor(&l.text, &series_name) < 1.0)
        || chart.title.as_ref().is_some_and(|t| factor(&t.style, &title) < 1.0)
        || chart.groups.iter().flat_map(|g| &g.series).flat_map(|s| &s.labels).any(|l| factor(&l.style, "0") < 1.0);
    if !needed {
        return None;
    }
    let mut chart = chart.clone();
    let fit = |t: &mut ChartText, sample: &str| t.size = (t.size as f32 * factor(t, sample)).round() as u32;
    for a in &mut chart.axes {
        let sample = axis_sample(a);
        fit(&mut a.text, &sample);
    }
    if let Some(l) = &mut chart.legend {
        fit(&mut l.text, &series_name);
    }
    if let Some(t) = &mut chart.title {
        fit(&mut t.style, &title);
    }
    for series in chart.groups.iter_mut().flat_map(|g| &mut g.series) {
        if let Some(labels) = &mut series.labels {
            fit(&mut labels.style, "0");
            labels.points.iter_mut().filter_map(|p| p.style.as_mut()).for_each(|t| fit(t, "0"));
        }
    }
    Some(chart)
}

/// A spreadsheet date (days since 1899-12-30) counted in `unit`s: the day
/// itself, or the month or year it falls in.
fn time_index(serial: f64, unit: ibis_doc_model::TimeUnit) -> f64 {
    use ibis_doc_model::TimeUnit;
    match unit {
        TimeUnit::Days => serial.floor(),
        TimeUnit::Months => {
            let (y, m, _) = civil(serial);
            (y * 12 + m - 1) as f64
        }
        TimeUnit::Years => civil(serial).0 as f64,
    }
}

/// How far apart a date axis's labels are, in pixels: its major unit in
/// base units times a base unit's width (or a line and a quarter apart when
/// automatic).
fn time_labels_spacing(time: Option<&(&ibis_doc_model::TimeScale, Vec<Option<f64>>, f64, f64)>, _axis: &Axis, band_len: f32, line: f32) -> f32 {
    let Some((t, ..)) = time else { return band_len };
    use ibis_doc_model::TimeUnit;
    match t.major {
        Some((n, unit)) => {
            let per = match (t.base, unit) {
                (b, u) if b == u => 1.0,
                (TimeUnit::Days, TimeUnit::Months) => 30.44,
                (TimeUnit::Days, TimeUnit::Years) => 365.25,
                (TimeUnit::Months, TimeUnit::Years) => 12.0,
                _ => 1.0,
            };
            band_len * (n.0 as f32 * per).max(1.0)
        }
        None => (line * 1.25 / band_len).ceil().max(1.0) * band_len,
    }
}

/// The major unit Excel picks for a date axis whose unit is automatic, and
/// how its labels turn: the first of 1, 2, 3 or 7 days, 1, 2, 3 or 6
/// months, 1, 2, 5 or 10 years (no finer than the base unit) whose labels
/// fit level, else slanted (45°), else upright; a base unit is `band_len`
/// wide, a label `widest` wide and `line` high. (Days a line apart turned
/// upright over two and a half years became months slanted in Excel: the
/// a daily chart of a user's private workbook; months upright stayed so:
/// a monthly chart of another.)
fn auto_time_step(t: &ibis_doc_model::TimeScale, band_len: f32, widest: f32, line: f32) -> (f64, ibis_doc_model::TimeUnit, i32) {
    use ibis_doc_model::TimeUnit;
    let per = |unit: TimeUnit| match (t.base, unit) {
        (b, u) if b == u => 1.0,
        (TimeUnit::Days, TimeUnit::Months) => 30.44,
        (TimeUnit::Days, TimeUnit::Years) => 365.25,
        (TimeUnit::Months, TimeUnit::Years) => 12.0,
        _ => 1.0,
    };
    let steps: &[(f64, TimeUnit)] = &[
        (1.0, TimeUnit::Days),
        (2.0, TimeUnit::Days),
        (3.0, TimeUnit::Days),
        (7.0, TimeUnit::Days),
        (14.0, TimeUnit::Days),
        (1.0, TimeUnit::Months),
        (2.0, TimeUnit::Months),
        (3.0, TimeUnit::Months),
        (4.0, TimeUnit::Months),
        (6.0, TimeUnit::Months),
        (1.0, TimeUnit::Years),
        (2.0, TimeUnit::Years),
        (5.0, TimeUnit::Years),
        (10.0, TimeUnit::Years),
        (20.0, TimeUnit::Years),
    ];
    let finer = |u: TimeUnit| matches!((t.base, u), (TimeUnit::Months, TimeUnit::Days) | (TimeUnit::Years, TimeUnit::Days | TimeUnit::Months));
    for &(n, unit) in steps.iter().filter(|(_, u)| !finer(*u)) {
        let spacing = band_len * n as f32 * per(unit);
        if widest <= spacing * 0.95 {
            return (n, unit, 0);
        }
        // Excel turns date axis labels 45° when spaced enough for slanted reading.
        if spacing >= line * 1.5 && spacing >= 24.0 {
            return (n, unit, -2_700_000);
        }
        if line * 1.25 <= spacing {
            return (n, unit, -5_400_000);
        }
    }
    (10.0, TimeUnit::Years, -2_700_000)
}

/// The widest date label of a date axis, in pixels.
fn time_scale_label_widest(t: &ibis_doc_model::TimeScale, axis: &Axis, px_per_point: f32) -> f32 {
    t.dates.iter().flatten().take(64).map(|d| text_width(&ibis_doc_model::format_number(d.0, &axis.format), &axis.text, px_per_point)).fold(0.0, f32::max)
}

/// The widest date label of a date axis, in pixels.
fn time_label_widest(time: Option<&(&ibis_doc_model::TimeScale, Vec<Option<f64>>, f64, f64)>, axis: &Axis, px_per_point: f32) -> f32 {
    let Some((t, ..)) = time else { return 0.0 };
    time_scale_label_widest(t, axis, px_per_point)
}

/// The first day of the unit the date `serial` falls in.
fn unit_start(serial: f64, unit: ibis_doc_model::TimeUnit) -> f64 {
    use ibis_doc_model::TimeUnit;
    let (y, m, _) = civil(serial);
    match unit {
        TimeUnit::Days => serial.floor(),
        TimeUnit::Months => serial_of(y, m, 1),
        TimeUnit::Years => serial_of(y, 1, 1),
    }
}

/// `count` `unit`s after the date `serial` (months and years keep the day
/// of the month, as far as the month has it).
fn add_time(serial: f64, count: f64, unit: ibis_doc_model::TimeUnit) -> f64 {
    use ibis_doc_model::TimeUnit;
    let months = match unit {
        TimeUnit::Days => return serial + count,
        TimeUnit::Months => count as i64,
        TimeUnit::Years => count as i64 * 12,
    };
    let (y, m, d) = civil(serial);
    let total = y * 12 + (m - 1) + months;
    let (y, m) = (total.div_euclid(12), total.rem_euclid(12) + 1);
    let last = days_in_month(y, m);
    serial_of(y, m, d.min(last))
}

fn days_in_month(y: i64, m: i64) -> i64 {
    serial_of(if m == 12 { y + 1 } else { y }, if m == 12 { 1 } else { m + 1 }, 1) as i64 - serial_of(y, m, 1) as i64
}

/// Year, month and day of a spreadsheet date.
fn civil(serial: f64) -> (i64, i64, i64) {
    // Days since 1970-01-01, then the civil-from-days algorithm.
    let z = serial.floor() as i64 - 25_569 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + if m <= 2 { 1 } else { 0 };
    (y, m, d)
}

/// The spreadsheet date of a year, month and day.
fn serial_of(y: i64, m: i64, d: i64) -> f64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = if m > 2 { m - 3 } else { m + 9 };
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    (era * 146_097 + doe - 719_468 + 25_569) as f64
}

/// Padding of the chart area, in points.
const CHART_PADDING_PT: f32 = 7.0;
/// How far from the chart frame's left side the category labels of a horizontal bar chart start (Windows PowerPoint's PDFs, 4,395 charts:
/// 6.51 pt, whatever the frame, the typeface and the size; `tasks/doc/requests/2026-11-18-098-plot-left-result.md`).
const CATEGORY_LABEL_LEFT_PT: f32 = 6.51;

/// The distance from the end of a horizontal bar chart's category labels (the end of their advances, not their ink) to the category axis, at `lblOffset` 100, in pixels:
/// `size x (5/6 x usWinAscent + 1/2 x usWinDescent) / unitsPerEm` of the labels' typeface (Windows PowerPoint, 18 typefaces x 7, 10 and 14 pt, 156 points within 0.027 pt;
/// `tasks/doc/requests/2026-11-19-098-gapr-fonts-result.md`). Where the typeface's Windows values are not known the font drawn's own ascent and descent stand in.
fn category_gap_px(style: &ChartText, text: &str, px_per_point: f32, res: &Resources) -> f32 {
    let size = style.size as f32 / 100.0 * px_per_point;
    let (ascent, descent) = style
        .font_for(text)
        .and_then(|name| crate::font_metrics::office_metrics(&name))
        .unwrap_or_else(|| {
            let (a, d, _) = res.line_metrics(&chart_font(style, text, res));
            (a, d)
        });
    size * gap_em(ascent, descent)
}

/// The gap in ems of the labels' typeface from its Windows ascent and descent (in ems): 5/6 of the ascent and 1/2 of the descent.
fn gap_em(win_ascent: f32, win_descent: f32) -> f32 {
    5.0 / 6.0 * win_ascent + 0.5 * win_descent
}

/// The category axis of a horizontal bar chart in a presentation is `6.51 + (the widest label's advances) + gap` from the frame's left side (the automatic layout), in pixels.
fn horizontal_category_left_px(axis: &Axis, names: &[String], px_per_point: f32, res: &Resources) -> f32 {
    let size = axis.text.size as f32 / 100.0 * px_per_point;
    let (widest_line, widest) = names
        .iter()
        .flat_map(|n| n.lines())
        .map(|l| (l.to_string(), res.text_width(l, &chart_font(&axis.text, l, res), size)))
        .fold((String::new(), 0.0f32), |best, (l, w)| if w > best.1 { (l, w) } else { best });
    CATEGORY_LABEL_LEFT_PT * px_per_point + widest + category_gap_px(&axis.text, &widest_line, px_per_point, res) + (3.0 * (axis.label_offset as f32 - 100.0) / 100.0) * px_per_point
}

/// The gap between a value axis's labels and the chart's edge, in the text's
/// size, as Excel's engine lays it out (a worksheet's and Word's charts);
/// PowerPoint's is 0.8. Chosen by the mean difference of XCHT (221 charts of
/// Excel for Mac's PDF): gap 0.2 0.0963, 0.4 0.0928, 0.5 0.0918, 0.6 0.0930,
/// against 0.1019 with 0.8. Not for Word's (DCHT got worse) nor for stock and
/// surface charts and combinations of kinds (XCHTX got worse).
const EXCEL_VALUE_LABEL_GAP: f32 = 0.5;

/// The padding of a chart read from a chartEx part: Excel keeps less of it
/// (the labels of its value axis stand 2.6 pt from the chart's edge).
fn chart_padding_pt(chart: &Chart) -> f32 {
    // (Tried 2.6 pt for chartEx charts: the XCHTE ratios got worse, 0.150 to 0.161.)
    let _ = chart;
    CHART_PADDING_PT
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum WordPiePlot {
    Painted,
    LabelAnchors,
    Projected,
}

/// WPS lays out the plot rectangle that carries the fill and border separately
/// from the bounds used to fit the projected pie and its label anchors.
fn word_pie_plot(chart: &Chart, w: f32, h: f32, px_per_point: f32, res: &Resources, kind: WordPiePlot) -> Area {
    let painted = kind == WordPiePlot::Painted;
    let projected = kind == WordPiePlot::Projected;
    let uses_object_bands = painted || projected;
    let pad = if painted { 11.25 } else { 10.0 } * px_per_point;
    let leading_pad = if painted && outline_outset(chart.border.as_ref()) > 0.0 {
        10.5 * px_per_point
    } else {
        pad
    };
    let (mut left, mut top, mut right, mut bottom) = (leading_pad, leading_pad, w - pad, h - pad);
    if let Some(title) = chart.title.as_ref().filter(|_| !chart.title_overlay) {
        let text = wrapped_title_text(chart, title, w, px_per_point, res);
        let lines = text.lines().count().max(1) as f32;
        let size = title.style.size as f32 / 100.0 * px_per_point;
        // A manually placed title reserves the same layout band as an automatic one.
        top += if uses_object_bands {
            let line_height = if word_chart_uses_yahei(&text, &title.style) { 1.26 } else { 1.19 };
            // WPS gives the painted plot a slightly taller title line than the 3-D fitting area.
            let line_height = if painted { line_height + 0.03 } else { line_height };
            10.5 * px_per_point + lines * line_height * size
        } else {
            (0.7 + lines * 1.2) * size
        };
    } else if chart.title.is_some() && (painted || projected && chart.legend.as_ref()
        .is_some_and(|legend| legend.side == Side::Top && legend.layout.is_none()))
    {
        top += 6.0 * px_per_point;
    }
    if let Some(legend) = &chart.legend {
        if legend.overlay == Some(true) {
            if legend.layout.is_none() {
                match legend.side {
                    Side::Top if uses_object_bands => {
                        top += if chart.title.is_some() && chart.title_overlay { 4.0 } else { 6.0 } * px_per_point;
                    }
                    Side::Bottom if projected => bottom -= 5.75 * px_per_point,
                    Side::Left if projected => left += 6.0 * px_per_point,
                    Side::Right if projected => right -= 6.0 * px_per_point,
                    _ => {}
                }
            }
        } else if let Some(layout) = legend.layout {
            let area = Area::of(layout, w, h);
            match legend.side {
                Side::Left => left = left.max(area.right() + pad),
                Side::Right => right = right.min(area.x - pad),
                Side::Top => top = top.max(area.bottom() + pad),
                Side::Bottom => bottom = bottom.min(area.y - pad),
            }
        } else {
            match legend.side {
                Side::Top | Side::Bottom => {
                    let size = legend.text.size as f32 / 100.0 * px_per_point;
                    let names = legend_names(chart, legend);
                    let grid = measure_word_pie_legend_grid(names.iter().map(String::as_str), legend, (w, h), size, px_per_point, res);
                    let rows = grid.as_ref().map_or(1, |grid| grid.rows) as f32;
                    let continuation_height = grid.as_ref().map_or(0.0, |grid| grid.extra_row_height) * rows;
                    let band = if uses_object_bands {
                        let gap = match legend.side {
                            Side::Bottom if projected => 5.75,
                            Side::Bottom => 6.5,
                            Side::Top if chart.title.is_some() && !chart.title_overlay => 5.75,
                            _ => 4.0,
                        };
                        gap * px_per_point + size * 1.95 * rows
                    } else {
                        size * (1.0 + 1.5 * rows)
                    } + continuation_height;
                    if legend.side == Side::Top {
                        top += band;
                    } else {
                        bottom -= band;
                    }
                }
                Side::Left | Side::Right => {
                    let band = side_legend_area(chart, legend, w, h, px_per_point, res).w + 4.5 * px_per_point;
                    if legend.side == Side::Left {
                        left += band;
                    } else {
                        right -= band;
                    }
                }
            }
        }
    }
    Area { x: left, y: top, w: (right - left).max(1.0), h: (bottom - top).max(1.0) }
}

fn word_pie_has_outer_labels(series: &Series, signed_slices: bool) -> bool {
    let Some(labels) = &series.labels else { return false };
    series.values.iter().enumerate().any(|(i, value)| {
        if !value.is_some_and(|n| n.0.is_finite() && pie_magnitude(n.0, signed_slices) > 0.0) {
            return false;
        }
        let point = labels.points.iter().find(|p| p.index == i);
        if point.is_some_and(|p| p.deleted)
            || !matches!(point.and_then(|p| p.position).or(labels.position), None | Some(LabelPosition::OutsideEnd | LabelPosition::BestFit))
        {
            return false;
        }
        if let Some(text) = point.and_then(|p| p.text.as_ref()) {
            return text.iter().any(|piece| !matches!(piece, LabelPiece::Text(text) if text.is_empty()));
        }
        point.and_then(|p| p.show_value).unwrap_or(labels.show_value)
            || point.and_then(|p| p.show_percent).unwrap_or(labels.show_percent)
            || point.and_then(|p| p.show_category).unwrap_or(labels.show_category)
            || point.and_then(|p| p.show_series_name).unwrap_or(labels.show_series_name)
    })
}

fn word_pie_label_inset(plot: Area, has_outer_labels: bool) -> Area {
    if has_outer_labels {
        // Automatic outer data labels leave six percent on each edge.
        Area { x: plot.x + 0.06 * plot.w, y: plot.y + 0.06 * plot.h, w: 0.88 * plot.w, h: 0.88 * plot.h }
    } else {
        plot
    }
}

fn word_pie_tilted_plot(plot: Area, has_outer_labels: bool, unit: f32) -> Area {
    // WPS puts the 3-D fitting bounds another 1 2/3 native pixels inside the
    // layout rectangle and centers its camera on the native pixel lattice.
    let inset = 5.0 / 3.0 * unit;
    let dx = inset.min((plot.w - unit).max(0.0) / 2.0);
    let dy = inset.min((plot.h - unit).max(0.0) / 2.0);
    word_pie_label_inset(Area {
        x: plot.x + dx - unit / 2.0,
        y: plot.y + dy - unit / 2.0,
        w: plot.w - 2.0 * dx,
        h: plot.h - 2.0 * dy,
    }, has_outer_labels)
}

/// The flat face of a Word pie without a camera fits the automatic plot after
/// adjusting its margins by the fractional native pixels measured in WPS.
fn word_pie_flat_plot(chart: &Chart, mut plot: Area, has_outer_labels: bool, unit: f32) -> Area {
    let outlined = outline_outset(chart.border.as_ref()) > 0.0;
    let legend = chart.legend.as_ref().filter(|legend| legend.layout.is_none() && legend.overlay != Some(true));
    let title_band = chart.title.is_some() && !chart.title_overlay;
    // Compare the face with the slice strokes removed: the stroke's
    // antialiasing extends beyond the radius measured on a bare face.
    let inset = ((if outlined { 1.25 } else { 1.5 }) * unit).min(0.5 * plot.w.min(plot.h));
    let horizontal = (if outlined { 0.875 } else { 1.625 }) * unit - inset;
    let mut above = if outlined { 1.0 } else { 1.625 };
    above += if title_band { 0.375 } else if legend.is_some_and(|l| l.side == Side::Top) { 0.25 } else { 0.0 };
    let mut below = if outlined { 1.0 } else { 1.625 };
    if legend.is_some_and(|l| l.side == Side::Bottom) {
        below += 0.75;
    }
    plot.x -= horizontal;
    plot.y -= above * unit - inset;
    plot.w += 2.0 * horizontal;
    plot.h += (above + below) * unit - 2.0 * inset;
    word_pie_label_inset(plot, has_outer_labels)
}

fn word_pie_painted_plot(chart: &Chart, frame: EmuRect, scale: f32, res: &Resources) -> Area {
    let (w, h) = (frame.width as f32 * scale, frame.height as f32 * scale);
    let has_outer_labels = chart.groups.first().is_some_and(|group| {
        let signed_slices = group.three_d.is_some_and(|view| !view.implicit);
        group.series.first().is_some_and(|series| word_pie_has_outer_labels(series, signed_slices))
    });
    let plot = word_pie_label_inset(
        word_pie_plot(chart, w, h, EMU_PER_POINT as f32 * scale, res, WordPiePlot::Painted),
        has_outer_labels,
    );
    snap_word_plot(chart, frame, scale, plot)
}

fn snap_word_plot(chart: &Chart, frame: EmuRect, scale: f32, plot: Area) -> Area {
    // WPS rasterizes straight plot edges on the chart's native 96 DPI grid.
    let crop = word_chart_png_area(chart, frame);
    let unit = WORD_CHART_EMU_PER_PIXEL as f32 * scale;
    let snap = |coordinate: f32, origin: i64| {
        let origin = origin as f32 * scale;
        origin + ((coordinate - origin) / unit).round() * unit
    };
    let left = snap(plot.x, crop.x);
    let top = snap(plot.y, crop.y);
    Area { x: left, y: top, w: (snap(plot.right(), crop.x) - left).max(1.0), h: (snap(plot.bottom(), crop.y) - top).max(1.0) }
}

fn radar_radius(plot: Area, px_per_point: f32) -> f32 {
    (plot.w.min(plot.h) / 2.0 - 24.0 * px_per_point).max(10.0 * px_per_point)
}

fn round_chart_radius(chart: &Chart, plot: Area, reserve: f32, px_per_point: f32) -> f32 {
    let radius = (plot.w.min(plot.h) / 2.0 - reserve).max(0.0);
    // An automatic bottom legend leaves chart padding and half a legend
    // text size above the circle.
    if !chart.is_word_3d_pie() && chart.plot_area.is_none()
        && let Some(legend) = chart.legend.as_ref().filter(|l| l.layout.is_none() && l.side == Side::Bottom)
    {
        let center_y = plot.y + plot.h / 2.0;
        radius.min((center_y - CHART_PADDING_PT * px_per_point - legend.text.size as f32 / 100.0 * px_per_point * 0.5).max(0.0))
    } else {
        radius
    }
}

/// WPS keeps a separate clearance around the plot of a titled bar chart
/// with an automatic top legend, even when its value axis is hidden.
fn word_top_legend_category(chart: &Chart, horizontal: bool) -> Option<&Axis> {
    let [group] = chart.groups.as_slice() else { return None };
    if !chart.word_layout || chart.ex.is_some() || chart.data_table.is_some()
        || group.three_d.is_some() || !matches!(group.kind, ChartType::Bar { .. })
        || !chart.title.as_ref().is_some_and(|title| title.at.is_none() && !chart.title_overlay)
        || !chart.legend.as_ref().is_some_and(|legend| {
            legend.side == Side::Top && legend.layout.is_none() && legend.overlay != Some(true)
        })
        || !value_axis(chart, group).is_some_and(|axis| axis.deleted || !axis.show_labels)
    {
        return None;
    }
    plain_bar_category(chart, group, horizontal)
}

fn plain_bar_category<'a>(chart: &'a Chart, group: &ChartGroup, horizontal: bool) -> Option<&'a Axis> {
    group.axes.iter().filter_map(|id| chart.axis(*id)).find(|axis| {
        // Legacy horizontal bars can declare the category axis as bottom in
        // OOXML. The renderer draws that axis at the left after transposition.
        let near_side = axis.side == Side::Bottom || (horizontal && axis.side == Side::Left);
        axis.kind == AxisKind::Category && !axis.deleted && axis.show_labels && near_side
            && axis.title.is_none() && axis.label_rotation == 0 && !axis.labels_high
            && !axis.stagger_labels && !axis.date && axis.category_levels.is_empty()
    })
}

fn word_unframed_picture_column_category(chart: &Chart) -> Option<&Axis> {
    let [group] = chart.groups.as_slice() else { return None };
    if !chart.word_layout || chart.ex.is_some() || chart.plot_area.is_some() || chart.data_table.is_some()
        || chart.legend.is_some() || chart.plot_border.is_some() || !matches!(chart.plot_background, Fill::None)
        || group.three_d.is_some() || !matches!(group.kind, ChartType::Bar { horizontal: false, .. })
        || !chart.title.as_ref().is_some_and(|title| title.at.is_none() && !chart.title_overlay)
        || !value_axis(chart, group).is_some_and(|axis| !axis.deleted && axis.show_labels && axis.gridlines.is_some())
        || !group.series.iter().any(|series| series.fill.media().is_some())
    {
        return None;
    }
    plain_bar_category(chart, group, false)
}

/// The plot area when a manual layout leaves too little room for the value
/// axes' labels.
///
/// PowerPoint keeps a manual plot layout only while the labels beside it
/// fit; otherwise it lays the plot out horizontally between the labels and
/// keeps the vertical position (found on the test deck: every chart whose
/// right-hand labels did not fit the space the layout left was drawn this
/// way, the others exactly as laid out).
/// The plot area PowerPoint lays out itself (measured against its PDF
/// output). With nothing around it (no legend, no axis labels) it is inset
/// about 11.5 pt from the frame on every side. With axis labels it is the
/// frame less the chart's padding, the value labels at the sides with a gap
/// of their size, half a line above for the top label, and the category
/// labels below (their length when crowded labels turn upright).
// Word places next-to-axis category labels inside a dual-axis column/line plot
// when the primary column scale crosses zero.
fn word_mixed_column_line(chart: &Chart, axis: &Axis) -> bool {
    let [column, lines @ ..] = chart.groups.as_slice() else { return false };
    if !chart.word_layout || chart.ex.is_some() || chart.data_table.is_some()
        || axis.side != Side::Bottom || axis.labels_low || axis.labels_high
        || !axis.category_levels.is_empty() || !column.axes.contains(&axis.id)
        || axis.crosses_at.is_some()
        || matches!(axis.crosses, Some(ibis_doc_model::AxisCrosses::Minimum | ibis_doc_model::AxisCrosses::Maximum))
        || !matches!(column.kind, ChartType::Bar { horizontal: false, .. })
        || column.three_d.is_some() || lines.is_empty()
    {
        return false;
    }
    let Some(primary) = value_axis(chart, column) else { return false };
    if !lines.iter().all(|line| matches!(line.kind, ChartType::Line) && line.three_d.is_none()
        && value_axis(chart, line).is_some_and(|value| value.id != primary.id))
    {
        return false;
    }
    let (min, max) = value_range(chart, primary.id);
    min < 0.0 && max > 0.0
}

fn automatic_plot(chart: &Chart, w: f32, h: f32, px_per_point: f32, res: &Resources) -> Area {
    let labelled = chart.axes.iter().any(|a| !a.deleted && a.show_labels);
    let round = chart.groups.iter().any(is_round);
    let radar = chart.groups.iter().any(is_radar);
    let horizontal_bars = chart.groups.iter().any(|g| matches!(g.kind, ChartType::Bar { horizontal: true, .. }));
    let top_legend_category = word_top_legend_category(chart, horizontal_bars);
    let top_legend_em = top_legend_category.map_or(0.0, |axis| axis.text.size as f32 / 100.0 * px_per_point);
    let has_title = chart.title.as_ref().is_some_and(|t| !chart.title_overlay && t.at.is_none_or(|(_, fy)| fy < 25_000));
    let title_band = |pad: f32| {
        chart.title.as_ref().filter(|t| !chart.title_overlay && t.at.is_none_or(|(_, fy)| fy < 25_000)).map_or(0.0, |t| {
            let lines = wrapped_title_text(chart, t, w, px_per_point, res).lines().count().max(1) as f32;
            let text_h = lines * t.style.size as f32 / 100.0 * px_per_point * 1.2;
            match t.at {
                Some((_, fy)) => fy as f32 / 100_000.0 * h + text_h,
                None => text_h + pad * 0.5,
            }
        })
    };
    let pie_outside_labels = chart.groups.iter().filter(|g| matches!(g.kind, ChartType::Pie { .. })).flat_map(|g| &g.series).any(|s| {
        s.labels.as_ref().is_some_and(|l| {
            (l.show_value || l.show_category || l.show_series_name || l.show_percent)
                && matches!(l.position, None | Some(LabelPosition::OutsideEnd | LabelPosition::BestFit))
        })
    });
    if (round || radar) && chart.legend.is_none() && !labelled && !has_title && !pie_outside_labels {
        // A pie or radar alone is inset like a plot with nothing around it.
        let inset = 11.5 * px_per_point;
        return Area { x: inset, y: inset, w: (w - 2.0 * inset).max(1.0), h: (h - 2.0 * inset).max(1.0) };
    }
    // A legend above or below, laid out automatically, takes a line of its
    // text and the padding from that side.
    let legend_band = match &chart.legend {
        None => Some((0.0, 0.0)),
        Some(l) if l.layout.is_none() && matches!(l.side, Side::Top | Side::Bottom) => {
            // A line and a half of its text, and a line's gap to the axis
            // labels (measured on PCHT: the legend's middle 13 pt and the
            // plot's bottom 43 pt above the frame's bottom, at 8 pt).
            let size = l.text.size as f32 / 100.0 * px_per_point;
            let band = size * 1.5 * legend_lines(chart, l, w, px_per_point, res) + size * 1.0;
            Some(if l.side == Side::Top { (band, 0.0) } else { (0.0, band) })
        }
        Some(l) if l.layout.is_none() => Some((0.0, 0.0)),
        // A side legend moved by hand: the plot is laid out as with one at
        // the side, kept off the legend's own place (legend_right below).
        Some(l) if l.overlay != Some(true) && matches!(l.side, Side::Left | Side::Right) => Some((0.0, 0.0)),
        // A legend above or below moved by hand, not over the plot: the plot is laid out as with none
        // (it keeps off the legend's own place only by the chart's padding), so the axis labels' room
        // is still looked at.
        Some(l) if l.overlay != Some(true) && matches!(l.side, Side::Top | Side::Bottom) => {
            // ... but not under the legend's own place: the plot ends before it (a gap of the padding).
            let gap = CHART_PADDING_PT * px_per_point;
            Some(match l.layout {
                Some(r) if l.side == Side::Top => (((r.y + r.height) as f32 / 100_000.0 * h + gap).clamp(0.0, h * 0.5), 0.0),
                Some(r) => (0.0, ((1.0 - r.y as f32 / 100_000.0) * h + gap).clamp(0.0, h * 0.5)),
                None => (0.0, 0.0),
            })
        }
        Some(_) => None,
    };
    // A legend at a side takes its width and a gap from that side.
    let (legend_left, legend_right) = match &chart.legend {
        Some(l) if l.layout.is_none() && l.overlay != Some(true) && matches!(l.side, Side::Left | Side::Right) => {
            let area = side_legend_area(chart, l, w, h, px_per_point, res);
            let taken = area.w + CHART_PADDING_PT * px_per_point;
            if l.side == Side::Left { (taken, 0.0) } else { (0.0, taken) }
        }
        // A legend moved by hand (manualLayout) beside the plot, not over it,
        // keeps the plot off its own place: the plot ends before it (Excel's
        // automatic plot does not run under it; the user's chart with a right
        // legend at x = 0.849 had its bars under the legend).
        Some(l) if l.overlay != Some(true) && matches!(l.side, Side::Left | Side::Right) && l.layout.is_some() => {
            let r = l.layout.unwrap();
            let (x, rw) = (r.x as f32 / 100_000.0, r.width as f32 / 100_000.0);
            let gap = CHART_PADDING_PT * px_per_point;
            if l.side == Side::Left {
                (((x + rw) * w + gap).clamp(0.0, w * 0.5), 0.0)
            } else {
                (0.0, ((1.0 - x) * w + gap).clamp(0.0, w * 0.5))
            }
        }
        _ => (0.0, 0.0),
    };
    // No axis labels but a legend above or below: the plot is inset like one with nothing around it and
    // stops short of the legend's room (measured against Word with DCHT-00187, 00200).
    if let Some((legend_top, legend_bottom)) = legend_band
        && !round
        && !radar
        && !horizontal_bars
        && chart.legend.is_some()
        && !labelled
    {
        let inset = 11.5 * px_per_point;
        return Area { x: inset, y: inset + legend_top, w: (w - 2.0 * inset).max(1.0), h: (h - 2.0 * inset - legend_top - legend_bottom).max(1.0) };
    }
    if let Some((legend_top, legend_bottom)) = legend_band
        && !round
        && !radar
        && !horizontal_bars
        && (chart.legend.is_none() || labelled)
    {
        if !labelled {
            // A legend above or below keeps its room (measured against Word with DCHT-00187, 00200: the
            // plot stops above the legend).
            let inset = 11.5 * px_per_point;
            return Area { x: inset, y: inset + legend_top, w: (w - 2.0 * inset).max(1.0), h: (h - 2.0 * inset - legend_top - legend_bottom).max(1.0) };
        }
        let pad = chart_padding_pt(chart) * px_per_point;
        let excel_gap = chart.excel_layout
            && !chart.groups.iter().any(|g| matches!(g.kind, ChartType::Stock { .. } | ChartType::Surface { .. }))
            // Labels on the far side (`tickLblPos high`) kept 0.8: XCHT-00184 got worse.
            && !chart.axes.iter().any(|a| a.labels_high)
            // A combination of kinds (columns and a line) kept 0.8: XCHTX got worse.
            && chart.groups.iter().all(|g| std::mem::discriminant(&g.kind) == std::mem::discriminant(&chart.groups[0].kind));
        let word_chart_ex_axes = chart.word_layout && matches!(chart.ex, Some(ChartEx::Synthesized { .. } | ChartEx::Box { .. }));
        // Word ChartEx leaves a tighter gap next to the measured tick labels.
        let gap = if word_chart_ex_axes { 0.4 } else if excel_gap { EXCEL_VALUE_LABEL_GAP } else { 0.8 };
        let word_column_line = chart.word_layout && chart.ex.is_none()
            && chart.legend.as_ref().is_some_and(|l| l.side == Side::Bottom && l.layout.is_none() && l.overlay != Some(true))
            && chart.groups.iter().any(|g| matches!(g.kind, ChartType::Bar { horizontal: false, .. }))
            && chart.groups.iter().any(|g| g.kind == ChartType::Line)
            && chart.groups.iter().all(|g| g.three_d.is_none()
                && matches!(g.kind, ChartType::Bar { horizontal: false, .. } | ChartType::Line));
        let secondary_value_axis = chart.axes.iter().any(|axis| {
            axis.kind == AxisKind::Value && axis.side == Side::Right && !axis.deleted && axis.show_labels
        });
        let untitled_dual_combo = word_column_line && chart.title.is_none() && secondary_value_axis;
        let word_dual_line = chart.word_layout && chart.ex.is_none() && secondary_value_axis
            && chart.groups.iter().all(|group| group.kind == ChartType::Line && group.three_d.is_none())
            && chart.groups.iter().any(|group| value_axis(chart, group).is_some_and(|axis| axis.side == Side::Left));
        let titled_single_axis_combo = word_column_line && chart.title.is_some() && !chart.title_overlay
            && chart.axes.iter().filter(|a| a.kind == AxisKind::Value && !a.deleted).count() == 1;
        let measured_axis_labels = word_chart_ex_axes || untitled_dual_combo || word_dual_line
            || titled_single_axis_combo;
        let (mut left, right) = value_label_widths(chart, px_per_point, gap, measured_axis_labels.then_some(res));
        // Limited font-advance probe: keep the preliminary tick set and gap.
        let axes: Vec<&Axis> = chart.axes.iter().filter(|a| a.kind == AxisKind::Value && !a.deleted).collect();
        if chart.legend.as_ref().is_some_and(|l| l.layout.is_none()
            && l.source_position == Some(ibis_doc_model::LegendPosition::TopRight)
            && l.overlay == Some(true))
            && axes.len() == 1
            && axes[0].side == Side::Left && !axes[0].labels_high && axes[0].show_labels
        {
            let axis = axes[0];
            let (low, high) = value_range(chart, axis.id);
            let unit = axis.display_unit.map(|u| u.0).unwrap_or(1.0);
            let size = axis.text.size as f32 / 100.0 * px_per_point;
            let is_percent = percent_axis(chart, axis.id);
            let format = if axis.format == "General" && is_percent { "0%" } else { axis.format.as_str() };
            let intervals = if axis.major_unit.is_some() { 10.0 } else { 5.0 };
            let mut scale = Scale::fit(low, high, Some(axis), intervals);
            if is_percent && axis.max.is_none() && high <= 1.0 {
                scale.max = 1.0;
            }
            left = scale.ticks().into_iter().map(|tick| {
                let text = format_number(tick / unit, format);
                res.text_width(&text, &chart_font(&axis.text, &text, res), size)
            }).fold(0.0, f32::max) + size * 0.8;
        }
        let value_size = chart
            .axes
            .iter()
            .filter(|a| a.kind == AxisKind::Value && !a.deleted && a.show_labels)
            .map(|a| a.text.size as f32 / 100.0 * px_per_point)
            .fold(0.0, f32::max);
        let is_column_bar = chart.groups.iter().any(|g| matches!(g.kind, ChartType::Bar { horizontal: false, .. } | ChartType::Stock { .. }));
        let is_scatter_or_bubble = chart.groups.iter().any(is_scatter);
        let word_xy = is_word_xy(chart);
        let left_axis_title_pad = chart.axes.iter().find(|a| !a.deleted && a.title.is_some() && a.side == Side::Left).map_or(0.0, |a| {
            a.title.as_ref().map_or(0.0, |t| t.style.size as f32 / 100.0 * px_per_point * 1.5 + 4.0 * px_per_point)
        });
        let right_axis_title_pad = chart.axes.iter().find(|a| !a.deleted && a.title.is_some() && a.side == Side::Right).map_or(0.0, |a| {
            a.title.as_ref().map_or(0.0, |t| t.style.size as f32 / 100.0 * px_per_point * 1.5 + 4.0 * px_per_point)
        });
        // WPS leaves one extra raster pixel beside the waterfall's value labels.
        let waterfall_padding = if left > 0.0 && is_word_waterfall(chart) {
            WORD_CHART_EMU_PER_PIXEL as f32 * px_per_point / EMU_PER_POINT as f32
        } else {
            0.0
        };
        let x = pad + left + waterfall_padding + legend_left + left_axis_title_pad + 0.48 * top_legend_em;
        let is_line_or_area = chart.groups.iter().any(|g| matches!(g.kind, ChartType::Line | ChartType::Area));
        let right_pad = pad + if (is_column_bar || is_scatter_or_bubble || is_line_or_area) && right == 0.0 && legend_right == 0.0 {
            (if word_xy { 5.0 } else { 4.0 }) * px_per_point
        } else { 0.0 };
        let plot_w = (w - x - right_pad - right - legend_right - right_axis_title_pad).max(w * 0.2);
        // A title at the top pushes the plot down by its lines.
        let title = title_band(pad);
        // Scatter and bubble plots with data labels use a different clearance.
        let word_xy_unlabelled = word_xy && !chart.groups.iter().flat_map(|group| &group.series).any(|series| {
            series.labels.as_ref().is_some_and(|labels| {
                labels.show_value || labels.show_percent || labels.show_category || labels.show_series_name
                    || labels.points.iter().any(|point| {
                        !point.deleted && (point.text.is_some() || point.show_value == Some(true)
                            || point.show_percent == Some(true) || point.show_category == Some(true)
                            || point.show_series_name == Some(true))
                    })
            })
        });
        let word_bottom_legend = chart.word_layout && title > 0.0 && legend_bottom > 0.0
            && chart.legend.as_ref().is_some_and(|legend| legend.layout.is_none())
            && (matches!(chart.groups.as_slice(), [group] if group.three_d.is_none()
                && (word_xy_unlabelled || is_line_or_area || matches!(group.kind, ChartType::Bar { horizontal: false, .. })))
                || chart.groups.len() > 1 && chart.groups.iter().all(|group| {
                    group.kind == ChartType::Line && group.three_d.is_none()
                }));
        // WPS reserves the same clearance above labelled column, line, area
        // and XY plots when the title and an automatic bottom legend are both visible.
        let top_factor = if word_bottom_legend { 1.2 } else if word_xy { 1.35 }
            else if is_column_bar && !untitled_dual_combo && !word_column_table_manual_title(chart) { 0.85 }
            else { 0.35 };
        let mut top = pad + value_size * top_factor + legend_top + title + 1.4 * top_legend_em;
        // The category labels of an axis at the top take their room there.
        let mut labels_on_top = 0.0f32;
        let legend_gap = if word_bottom_legend { if word_xy { 2.0 } else { 3.75 } } else if legend_bottom > 0.0 { 3.0 } else { 0.0 };
        let below = legend_bottom + legend_gap * px_per_point + match chart.axes.iter().find(|a| a.kind != AxisKind::Value && !a.deleted && a.show_labels) {
            Some(axis) => {
                let size = axis.text.size as f32 / 100.0 * px_per_point;
                let names: Vec<String> = chart.groups.iter().flat_map(|g| &g.series).map(|s| s.categories.clone()).find(|c| !c.is_empty()).unwrap_or_default();
                let count = category_count(chart).max(1);
                let widest = match &axis.time {
                    Some(t) => time_scale_label_widest(t, axis, px_per_point),
                    None => names.iter().map(|n| text_width(n, &axis.text, px_per_point)).fold(0.0, f32::max),
                };
                let upright = axis.label_rotation.abs() >= 2_700_000
                    || (axis.label_rotation == 0 && !axis.stagger_labels && !axis.fixed_label_rotation && axis.category_levels.is_empty() && widest > plot_w / count as f32 * CATEGORY_LABEL_FIT);
                // An automatic axis turns its labels by the room available;
                // its band is the slanted labels' projected depth, kept to
                // the share WPS leaves (about 30% of the chart).
                let automatic_slanted = axis.label_rotation == 0 && !axis.stagger_labels
                    && !axis.fixed_label_rotation && axis.category_levels.is_empty()
                    && widest > plot_w / count as f32 * CATEGORY_LABEL_FIT
                    && widest > h * 0.30
                    && crowded_rotation(&axis.text, plot_w / count as f32 * axis.label_skip.max(1) as f32, px_per_point) == -2_700_000;
                // A date axis's labels start below its tick marks and a gap
                // (Excel; a private workbook's chart's reach its legend
                // otherwise).
                let gap = if top_legend_category.is_some() {
                    0.6 * top_legend_em
                } else if axis.ticks_outside {
                    3.75 * px_per_point
                } else {
                    0.0
                };
                // Staggered labels stand in two rows when they do not fit in one.
                let wrapped_rows = if (axis.fixed_label_rotation || !axis.category_levels.is_empty()) && !axis.stagger_labels && widest > plot_w / count as f32 {
                    2.2
                } else if axis.stagger_labels && widest > plot_w / count as f32 * 1.08 {
                    2.2
                } else {
                    1.2
                };
                let rows = wrapped_rows;
                let label_depth = if upright {
                    if automatic_slanted || axis.label_rotation.abs() == 2_700_000
                        || (axis.time.is_some() && axis.label_rotation == 0)
                    {
                        let depth = (widest * 0.75 + size * 0.5).max(size * rows);
                        if automatic_slanted { depth.min(h * 0.32) } else { depth }
                    } else {
                        widest
                    }
                } else {
                    size * rows
                };
                let band = gap + label_depth + size * 0.3 + axis.category_levels.len() as f32 * level_row_height(axis, px_per_point);
                if axis.side == Side::Top {
                    // The labels stand in the margin above the plot, which is made up for by the room
                    // left below (measured against PowerPoint with PCHT: 15 and 11 px of the 31 px band).
                    labels_on_top = band * 0.5;
                    band * 0.35
                } else if word_mixed_column_line(chart, axis) {
                    (band - size).max(0.0)
                } else if chart.word_layout && chart.ex.is_none()
                    && (legend_top > 0.0 || (legend_bottom > 0.0 && title == 0.0
                        && chart.legend.as_ref().is_some_and(|legend| legend.layout.is_none())))
                    && chart.data_table.is_none() && axis.side == Side::Bottom
                    && !axis.labels_low && !axis.labels_high && axis.category_levels.is_empty()
                    && chart.groups.iter().all(|group| {
                        group.three_d.is_none() && matches!(group.kind, ChartType::Line | ChartType::Area)
                    })
                    && chart.groups.first().is_some_and(|group| {
                        let id = value_axis(chart, group).map_or(0, |axis| axis.id);
                        let (low, high) = value_range(chart, id);
                        low < 0.0 && high > 0.0
                    })
                {
                    // Category labels sit at the crossing inside the plot.
                    // Keep only the clearance needed at the frame edge.
                    (band - size).max(0.0)
                } else {
                    band
                }
            }
            // A scatter's level value axis: a line of its labels below.
            None => chart.axes.iter().find(|a| a.kind == AxisKind::Value && !a.deleted && a.show_labels && a.side == Side::Bottom).map_or(0.0, |axis| {
                let size = axis.text.size as f32 / 100.0 * px_per_point;
                let ticks = if axis.ticks_outside { 3.75 * px_per_point } else { 0.0 };
                let gap = if word_xy && !word_bottom_legend { 2.5 * px_per_point } else { 0.0 };
                ticks + size * 1.7 + gap
            }),
        };
        let bottom_axis_title_pad = chart.axes.iter().find(|a| !a.deleted && a.title.is_some() && a.side == Side::Bottom).map_or(0.0, |a| {
            a.title.as_ref().map_or(0.0, |t| t.style.size as f32 / 100.0 * px_per_point * 1.5 + 4.0 * px_per_point)
        });
        let below = below + bottom_axis_title_pad;
        top += labels_on_top;
        // Word ChartEx reserves a little more room before the first gridline and below the category axis.
        let word_chart_ex = chart.word_layout && chart.ex.is_some();
        let (top_inset, bottom_inset) = if word_chart_ex { (3.0 * px_per_point, 3.5 * px_per_point) } else { (0.0, 0.0) };
        top += top_inset;
        let remaining = h - top - pad - below - bottom_inset;
        let crowded_combo = remaining < h * 0.2 && title > 0.0 && legend_bottom > 0.0
            && chart.plot_area.is_none() && chart.data_table.is_none()
            && chart.groups.iter().all(|group| {
                group.three_d.is_none() && matches!(group.kind, ChartType::Bar { horizontal: false, .. } | ChartType::Line)
            })
            && chart.groups.iter().any(|group| group.kind == ChartType::Line)
            && is_column_bar;
        if crowded_combo {
            // On short combination charts, keep the measured title, tick and
            // legend space even when the plot takes less than 20% of the frame.
            let tick_clearance = value_size * 0.5;
            return Area { x, y: top + tick_clearance, w: plot_w, h: (remaining - tick_clearance).max(tick_clearance).max(1.0) };
        }
        if titled_single_axis_combo && chart.data_table.is_none() {
            // Give the title and categories equal extra breathing room when
            // the combination chart is tall enough to keep its plot band.
            let inset = value_size * 0.25;
            if remaining - 2.0 * inset >= h * 0.2 {
                return Area { x, y: top + inset, w: plot_w, h: remaining - 2.0 * inset };
            }
        }
        return Area { x, y: top, w: plot_w, h: remaining.max(h * 0.2) };
    }
    // Horizontal bars: the category labels at the left, the value labels
    // below, the legend band below them (measured on PCHT's bar charts).
    if let Some((legend_top, legend_bottom)) = legend_band
        && horizontal_bars
        && !round
        && labelled
    {
        let pad = chart_padding_pt(chart) * px_per_point;
        let category = chart.axes.iter().find(|a| a.kind != AxisKind::Value && !a.deleted && a.show_labels);
        let names: Vec<String> = chart.groups.iter().flat_map(|g| &g.series).map(|s| s.categories.clone()).find(|c| !c.is_empty()).unwrap_or_default();
        let left = category.map_or(0.0, |axis| {
            let widest = names.iter().map(|n| text_width(n, &axis.text, px_per_point)).fold(0.0, f32::max);
            let ticks = if axis.ticks_outside { 3.75 * px_per_point } else { 0.0 };
            widest + ticks + axis.text.size as f32 / 100.0 * px_per_point * 0.5
        });
        let value = chart.axes.iter().find(|a| a.kind == AxisKind::Value && !a.deleted && a.show_labels);
        let value_band = value.map_or(0.0, |axis| {
            let size = axis.text.size as f32 / 100.0 * px_per_point;
            let ticks = if axis.ticks_outside { 3.75 * px_per_point } else { 0.0 };
            ticks + size * 1.7
        });
        // (Value labels at the top, over reversed categories, take their room there.)
        let on_top = value.is_some_and(|a| axis_label_side(chart, a, true) == Side::Top);
        let (below, value_top) = if on_top { (0.0, value_band) } else { (value_band, 0.0) };
        // A presentation's horizontal bar chart (PowerPoint's own layout): the axis is 6.51 pt + the widest label + a gap of the typeface from the frame's left side.
        let x = match category.filter(|_| !chart.excel_layout) {
            Some(axis) => legend_left + horizontal_category_left_px(axis, &names, px_per_point, res),
            None => pad + left + legend_left,
        };
        let title = title_band(pad);
        let word_bar = chart.word_layout && title > 0.0 && category.is_some() && !on_top
            && chart.groups.len() == 1 && chart.groups[0].three_d.is_none()
            && chart.legend.as_ref().is_none_or(|legend| legend.layout.is_none()
                && matches!(legend.side, Side::Bottom | Side::Top) && legend.overlay != Some(true));
        let value_size = value.map_or(0.0, |axis| axis.text.size as f32 / 100.0 * px_per_point);
        // WPS reserves room above the first category of a titled bar chart.
        let word_value_size = if word_bar { value_size } else { 0.0 };
        let word_funnel = chart.word_layout && matches!(chart.ex, Some(ChartEx::Funnel));
        let funnel_label_inset = if word_funnel { 3.0 * px_per_point } else { 0.0 };
        let x = x - word_value_size * 0.22 - funnel_label_inset - 0.33 * top_legend_em;
        let title_room = |side| {
            chart.axes.iter()
                .filter(|axis| chart.word_layout && axis.side == side && !axis.deleted)
                .filter_map(|axis| axis.title.as_ref())
                .filter(|title| title.at.is_none())
                .map(|title| label_line(&title.text, &title.style, px_per_point, res) * title.text.lines().count().max(1) as f32 + 4.0 * px_per_point)
                .fold(0.0, f32::max)
        };
        let x = x + title_room(Side::Left);
        let top_clearance = if legend_top > 0.0 { 1.4 } else { 1.25 };
        // A Word funnel leaves more room between its title and the first row,
        // and has wider margins on the two sides that have no axis labels.
        let funnel_title_gap = if word_funnel && has_title { 10.0 * px_per_point } else { 0.0 };
        let funnel_outer_inset = if word_funnel { 4.25 * px_per_point } else { 0.0 };
        let top = pad + legend_top + title + value_top + word_value_size * top_clearance + funnel_title_gap + 1.4 * top_legend_em + title_room(Side::Top);
        let below = below + word_value_size * if legend_bottom > 0.0 { 0.125 } else { 0.25 } + funnel_outer_inset + 0.42 * top_legend_em + title_room(Side::Bottom);
        // Percentage labels need more room at the right edge than short numbers.
        let right_label_space = if word_bar && value.is_some_and(|axis| axis.format == "General"
            && !percent_axis(chart, axis.id))
        {
            value_size * 0.44
        } else {
            value_size
        };
        let right = pad + right_label_space + funnel_outer_inset + 0.5 * top_legend_em + title_room(Side::Right);
        let plot_w = (w - x - right - legend_right).max(w * 0.2);
        return Area { x, y: top, w: plot_w, h: (h - top - pad - below - legend_bottom).max(h * 0.2) };
    }
    if radar {
        let title = title_band(8.0 * px_per_point);
        let (lt, lb) = legend_band.unwrap_or((0.0, 0.0));
        let pad = chart_padding_pt(chart) * px_per_point;
        let left = legend_left + pad;
        let right = legend_right + pad;
        let top = title + lt + pad;
        let bottom = lb + pad;
        let plot_w = (w - left - right).max(w * 0.2);
        let plot_h = (h - top - bottom).max(h * 0.2);
        return Area { x: left, y: top, w: plot_w, h: plot_h };
    }
    // An automatic bottom legend leaves symmetric horizontal room for
    // a pie. Its centre is the chart frame's centre, not 52% across.
    let centered_round = (chart.groups.iter().all(|g| matches!(g.kind, ChartType::Pie { .. }))
        || chart.groups.iter().all(|g| matches!(g.kind, ChartType::Doughnut { .. }))
        || chart.groups.iter().all(|g| matches!(g.kind, ChartType::OfPie { .. })))
        && round && chart.legend.as_ref().is_none_or(|l| l.layout.is_none() && l.side == Side::Bottom);
    if has_title {
        let pad = CHART_PADDING_PT * px_per_point;
        let top = chart.title.as_ref().map_or(0.0, |t| {
            let lines = wrapped_title_text(chart, t, w, px_per_point, res).lines().count().max(1) as f32;
            let line_h = t.style.size as f32 / 100.0 * px_per_point * 1.2;
            2.0 * pad + (lines + 1.0) * line_h
        });
        let bottom = legend_band.map_or(pad, |(_, lb)| if lb > 0.0 { lb + 2.5 * pad } else { pad });
        return Area {
            x: w * if centered_round { 0.08 } else { 0.1 },
            y: top,
            w: w * 0.84,
            h: (h - top - bottom).max(h * 0.2),
        };
    }
    // Keep the existing fractional inset, but reserve at least 2.7 text
    // sizes for the bottom legend. Native 8pt legends leave about 21.67pt
    // on both 140.16pt presentation and 108pt spreadsheet frames.
    let size = chart.legend.as_ref().map_or(0.0, |l| l.text.size as f32 / 100.0 * px_per_point);
    let legend_lift = if centered_round && chart.legend.is_some() {
        (size * 0.3).max(size * 1.35 - h * 0.06)
    } else { 0.0 };
    let top = h * 0.08 - legend_lift;
    Area { x: w * if centered_round { 0.08 } else { 0.1 }, y: top, w: w * 0.84, h: (h * 0.72).max(h * 0.2) }
}

/// The room the value axis labels take at the left and the right of the
/// plot: the widest label and a gap of `gap` times the label size.
fn value_label_widths(chart: &Chart, px_per_point: f32, gap: f32, fonts: Option<&Resources>) -> (f32, f32) {
    let value_axes: Vec<&Axis> = chart.axes.iter().filter(|a| a.kind == AxisKind::Value && !a.deleted).collect();
    let is_left = |a: &Axis| (a.side == Side::Left && !a.labels_high) || (a.side == Side::Right && a.labels_high);
    let is_right = |a: &Axis| (a.side == Side::Right && !a.labels_high) || (a.side == Side::Left && a.labels_high);
    let widest = |a: &Axis| -> f32 {
        if !a.show_labels {
            return 0.0;
        }
        let (low, high) = value_range(chart, a.id);
        let unit = a.display_unit.map(|u| u.0).unwrap_or(1.0);
        let size = a.text.size as f32 / 100.0 * px_per_point;
        let is_percent = percent_axis(chart, a.id);
        let format = if a.format == "General" && is_percent { "0%" } else { a.format.as_str() };
        // Value axes with automatic units typically divide into about 8 intervals when a bottom legend shortens the plot, and up to 10 on taller plots.
        let intervals = if a.major_unit.is_some() {
            10.0
        } else if chart.legend.as_ref().is_some_and(|l| l.side == Side::Bottom) {
            8.0
        } else {
            10.0
        };
        let mut scale = Scale::fit(low, high, Some(a), intervals);
        if is_percent && a.max.is_none() && high <= 1.0 {
            scale.max = 1.0;
        }
        let labels = scale.ticks().into_iter().map(|tick| {
            let text = format_number(tick / unit, format);
            if let Some(res) = fonts {
                res.text_width(&text, &chart_font(&a.text, &text, res), size)
            } else {
                number_width(&text) * size
            }
        });
        labels.fold(0.0, f32::max) + size * gap
    };
    let left = value_axes.iter().filter(|a| is_left(a)).map(|a| widest(a)).fold(0.0, f32::max);
    let right = value_axes.iter().filter(|a| is_right(a)).map(|a| widest(a)).fold(0.0, f32::max);
    (left, right)
}

fn side_axes_layout(chart: &Chart, plot: Area, w: f32, px_per_point: f32, res: &Resources) -> Area {
    let horizontal_bars = chart.groups.iter().any(|g| matches!(g.kind, ChartType::Bar { horizontal: true, .. }));
    let has_value_axis = chart.axes.iter().any(|a| a.kind == AxisKind::Value && !a.deleted);
    if horizontal_bars || chart.plot_area.is_none() || !has_value_axis {
        return plot;
    }
    // The labels, and a gap of half their size to the plot. They count as
    // fitting only with a gap of their whole size (measured against
    // PowerPoint's PDF output).
    let (left, right) = value_label_widths(chart, px_per_point, 0.5, None);
    let (fit_left, fit_right) = value_label_widths(chart, px_per_point, 1.0, None);
    let pad = CHART_PADDING_PT * px_per_point;
    // With no value labels at the right, the plot's right end is kept where the last category label's right end stays a padding inside the frame:
    // a plot that asks for more is moved left (keeping its width) to there, or, when it is wider than the room from the labels to there, takes all of it.
    // PowerPoint for Windows, a stacked column chart of 27 categories (labels every second one) at 8 pt, `inner` layouts of different `x` and `w` in frames of 840,
    // 1467 and 1890 px at 2560 across, value labels of 4, 8 and 16 pt: the axis' ends were where this puts them within 2 px in all 14 (K0050).
    if right == 0.0 && chart.legend.as_ref().is_none_or(|l| !(l.side == Side::Right && l.overlay != Some(true))) {
        // (Only a label that stands out past the plot's right end moves it: with labels inside, as of quarters under their columns, PowerPoint keeps the layout
        // up to the frame's edge: pages 7 and 24 of the 2026/12 deck and 11 and 17 of the 2023/12 one.)
        if let Some(overhang) = last_category_label_overhang(chart, px_per_point, res).filter(|overhang| overhang(plot.w) > 0.0) {
            let x_min = pad + left;
            let right_max = |plot_w: f32| w - pad - overhang(plot_w).max(0.0);
            let mut fill = w - pad;
            for _ in 0..4 {
                fill = right_max((fill - x_min).max(1.0));
            }
            let fill_w = (fill - x_min).max(w * 0.2);
            if fit_left > plot.x || plot.right() > right_max(plot.w) {
                return if plot.w >= fill_w {
                    Area { x: x_min, w: fill_w, ..plot }
                } else {
                    Area { x: plot.x.clamp(x_min, (right_max(plot.w) - plot.w).max(x_min)), ..plot }
                };
            }
            return plot;
        }
    }
    if fit_left <= plot.x && fit_right <= w - plot.right() {
        return plot;
    }
    let x = (pad + left).max(plot.x);
    // When a legend stands at the right (not overlaid), do not expand the plot area's right edge
    // beyond its explicit plotArea layout, which was placed to leave room for the legend.
    let right_limit = if chart.legend.as_ref().is_some_and(|l| l.side == Side::Right && l.overlay != Some(true)) {
        plot.right()
    } else {
        let right_pad = if right == 0.0 && plot.right() > w { 0.75 * pad } else { pad };
        w - right_pad - right
    };
    let width = (right_limit - x).max(w * 0.2);
    Area { x, w: width, ..plot }
}

/// How far the right end of the last shown category label of an upright axis is beyond the plot's right end, for a plot `plot_w` wide: half the label's width
/// less the distance from the middle of its slot to that end (the label of slot `i` is centred on it; the axis shows every `skip`-th label). `None` for
/// charts whose category labels are not drawn upright below the plot.
fn last_category_label_overhang(chart: &Chart, px_per_point: f32, res: &Resources) -> Option<impl Fn(f32) -> f32> {
    let horizontal_bars = chart.groups.iter().any(|g| matches!(g.kind, ChartType::Bar { horizontal: true, .. }));
    let axis = chart.axes.iter().find(|a| a.kind == AxisKind::Category && !a.deleted && a.show_labels)?;
    if horizontal_bars || axis.label_rotation != 0 || axis.fixed_label_rotation || axis.date || !axis.category_levels.is_empty() {
        return None;
    }
    let names: Vec<String> = chart.groups.iter().flat_map(|g| &g.series).map(|s| s.categories.clone()).find(|c| !c.is_empty())?;
    let count = category_count(chart).max(1);
    let skip = axis.label_skip.max(1) as usize;
    let last = ((count - 1) / skip) * skip;
    let name = names.get(last)?;
    let size = axis.text.size as f32 / 100.0 * px_per_point;
    let half = res.text_width(name, &chart_font(&axis.text, name, res), size) / 2.0;
    let slots_after = (count - 1 - last) as f32 + 0.5;
    // Labels wider than their band turn (or shrink) to fit: they do not stand out past the plot as upright ones do.
    let widest = names.iter().map(|n| res.text_width(n, &chart_font(&axis.text, n, res), size)).fold(0.0, f32::max);
    Some(move |plot_w: f32| if widest > plot_w / count as f32 * skip as f32 { 0.0 } else { half - slots_after * plot_w / count as f32 })
}

/// The category em used by WPS for automatic picture-filled columns with
/// external values, a grid but no value labels, and a legend beside the plot.
fn word_picture_column_em(chart: &Chart, px_per_point: f32) -> Option<f32> {
    let [group] = chart.groups.as_slice() else { return None };
    if !chart.word_layout || chart.ex.is_some() || chart.plot_area.is_some() || chart.data_table.is_some()
        || group.three_d.is_some()
        || !matches!(group.kind, ChartType::Bar { horizontal: false, .. })
        || !chart.title.as_ref().is_some_and(|title| title.at.is_none() && !chart.title_overlay)
        || !chart.legend.as_ref().is_some_and(|legend| legend.side == Side::Right && legend.layout.is_none() && legend.overlay != Some(true))
        || !value_axis(chart, group).is_some_and(|axis| (axis.deleted || !axis.show_labels) && axis.gridlines.is_some())
        || !group.series.iter().any(|series| {
            series.fill.media().is_some()
                && series.labels.as_ref().is_some_and(|labels| labels.show_value && labels.position == Some(LabelPosition::OutsideEnd))
        })
    {
        return None;
    }
    let axis = chart.axes.iter().find(|axis| {
        axis.kind == AxisKind::Category && !axis.deleted && axis.show_labels && axis.side == Side::Bottom
            && axis.label_rotation == 0 && !axis.labels_high && !axis.stagger_labels && !axis.date && axis.category_levels.is_empty()
    })?;
    Some(axis.text.size as f32 / 100.0 * px_per_point)
}

/// Reserve room around an automatic plot for category labels turned by 45°.
fn slanted_labels_layout(chart: &Chart, plot: Area, h: f32, px_per_point: f32, res: &Resources) -> (Area, bool) {
    let horizontal_bars = chart.groups.iter().any(|g| matches!(g.kind, ChartType::Bar { horizontal: true, .. }));
    let Some(axis) = chart.axes.iter().find(|a| a.kind == AxisKind::Category && !a.deleted && a.show_labels) else { return (plot, false) };
    if horizontal_bars || axis.label_rotation != 0 || axis.fixed_label_rotation || !axis.category_levels.is_empty() {
        return (plot, false);
    }
    let names = chart.groups.iter().flat_map(|g| &g.series).find(|s| !s.categories.is_empty()).map_or(&[][..], |s| &s.categories[..]);
    let count = category_count(chart).max(1);
    let band = plot.w / count as f32 * axis.label_skip.max(1) as f32;
    let widest = names.iter().map(|n| text_width(n, &axis.text, px_per_point)).fold(0.0, f32::max);
    if widest <= band * CATEGORY_LABEL_FIT {
        return (plot, false);
    }
    let line = text_height(&axis.text, px_per_point);
    // Only slanted labels: upright ones are drawn smaller to fit instead.
    if axis.date || crowded_rotation(&axis.text, band, px_per_point) != -2_700_000 {
        return (plot, false);
    }
    if chart.word_layout && chart.ex.is_none() && chart.plot_area.is_none()
        && plot.h > h * 0.2 && chart.data_table.is_none() && chart.groups.len() == 1
        && chart.groups[0].three_d.is_none()
        && matches!(chart.groups[0].kind, ChartType::Bar { horizontal: false, .. })
        && axis.side == Side::Bottom && !axis.labels_high && !axis.stagger_labels
        && chart.legend.as_ref().is_none_or(|l| l.layout.is_none())
    {
        let em = axis.text.size as f32 / 100.0 * px_per_point;
        let mut left = 0.0f32;
        let category_band = plot.w / count as f32;
        let skip = axis.label_skip.max(1) as usize;
        for (index, name) in names.iter().take(count).enumerate().step_by(skip) {
            let name = name.replace('\n', " ");
            let advance = res.text_width(&name, &chart_font(&axis.text, &name, res), em);
            let projected = advance * std::f32::consts::FRAC_1_SQRT_2;
            let slot = if axis.reversed { count - 1 - index } else { index };
            left = left.max(projected + 0.05 * em - (slot as f32 + 0.5) * category_band);
        }
        let w = (plot.w - left).max(plot.w * 0.2);
        if crowded_rotation(&axis.text, w / count as f32 * skip as f32, px_per_point) == -2_700_000 {
            // Keep the first slanted name inside the chart's left padding
            // (WPS starts it about 20 px from the frame) and take the room
            // it needs from the plot's left side.
            let pad = CHART_PADDING_PT * px_per_point;
            let shift = (pad + em - plot.x + left).clamp(0.0, plot.w * 0.8);
            return (Area { x: plot.x + shift, w: plot.w - shift, ..plot }, true);
        }
    }
    let depth = (widest + line) * std::f32::consts::FRAC_1_SQRT_2;
    // PowerPoint's labels reach about a tenth further than this estimate
    // of them, and it keeps 3 pt clear below them (a private presentation's slide: the
    // zero line 9 px higher than with the estimate alone).
    let needed = 7.0 * px_per_point + depth * 1.1;
    let room = h - plot.bottom();
    if needed <= room {
        return (plot, false);
    }
    (Area { h: (plot.h - (needed - room)).max(plot.h * 0.5), ..plot }, false)
}

/// How much a category label may pass its band before WPS turns it: the
/// substitute fonts are wider than the ones the files name, and a label a
/// few percent over still stands level (19527's "2014年" under its bars).
const CATEGORY_LABEL_FIT: f32 = 1.08;

/// How PowerPoint turns category labels too wide for their band `room`
/// pixels wide: 45° when a slanted line fits the band, else upright.
fn crowded_rotation(text: &ChartText, room: f32, px_per_point: f32) -> i32 {
    if text_height(text, px_per_point) * std::f32::consts::SQRT_2 <= room { -2_700_000 } else { -5_400_000 }
}

fn value_axis<'c>(chart: &'c Chart, group: &ChartGroup) -> Option<&'c Axis> {
    // A scatter's two value axes: the upright one is its y axis.
    let scatter = is_scatter(group);
    let is_val = |a: &&Axis| a.kind == AxisKind::Value && (!scatter || matches!(a.side, Side::Left | Side::Right));
    let own = group.axes.iter().filter_map(|id| chart.axis(*id)).find(is_val);
    if own.is_some_and(|a| a.deleted && a.min.is_none() && a.max.is_none())
        && let Some(primary) = chart.axes.iter().find(|a| is_val(&a) && !a.deleted)
    {
        return Some(primary);
    }
    own
}

/// A scatter's (or bubble chart's) x axis: its level value axis.
fn x_axis<'c>(chart: &'c Chart, group: &ChartGroup) -> Option<&'c Axis> {
    group.axes.iter().filter_map(|id| chart.axis(*id)).find(|a| a.kind == AxisKind::Value && matches!(a.side, Side::Top | Side::Bottom))
}

/// How many categories the chart's category axis has: the most values (or names) of a series
/// of the groups that stand on it. A scatter or bubble group in a chart with other groups stands on
/// its own axes, and its points are not categories.
fn category_count(chart: &Chart) -> usize {
    let others = chart.groups.iter().any(|g| !is_scatter(g));
    chart
        .groups
        .iter()
        .filter(|g| !others || !is_scatter(g))
        .flat_map(|g| &g.series)
        // PowerPoint gives every cell of the value range a category, even
        // when fewer category names are cached.
        .map(|s| s.values.len().max(s.categories.len()))
        .max()
        .unwrap_or(0)
}

fn is_scatter(group: &ChartGroup) -> bool {
    matches!(group.kind, ChartType::Scatter { .. } | ChartType::Bubble { .. })
}

/// A scatter series' x value at point `i` (1, 2, 3, … without numbers).
fn x_value(series: &Series, i: usize) -> f64 {
    series.x_values.get(i).copied().flatten().map_or(i as f64 + 1.0, |n| n.0)
}

/// Whether the category axis runs backwards (`maxMin`).
fn reversed_category_axis(chart: &Chart) -> bool {
    chart.axes.iter().find(|a| a.kind == AxisKind::Category).is_some_and(|a| a.reversed)
}

/// Whether value axis `id` is a 100% stacked group's.
fn percent_axis(chart: &Chart, id: u32) -> bool {
    chart.groups.iter().any(|g| g.grouping == Grouping::PercentStacked && value_axis(chart, g).map(|a| a.id).unwrap_or(0) == id)
}

/// Sum of each category's values in a group (for percent stacking and pie shares).
fn category_totals(group: &ChartGroup, categories: usize) -> Vec<f64> {
    (0..categories)
        .map(|ci| group.series.iter().filter_map(|s| s.values.get(ci).copied().flatten()).map(|n| n.0).sum())
        .collect()
}

/// The lowest and highest value drawn against axis `id`.
fn value_range(chart: &Chart, id: u32) -> (f64, f64) {
    let mut low = f64::MAX;
    let mut high = f64::MIN;
    for group in chart.groups.iter().filter(|g| value_axis(chart, g).map(|a| a.id).unwrap_or(0) == id) {
        let categories = group.series.iter().map(|s| s.values.len()).max().unwrap_or(0);
        match group.grouping {
            Grouping::PercentStacked => {
                low = low.min(0.0);
                high = high.max(1.0);
            }
            Grouping::Stacked => {
                for ci in 0..categories {
                    let values = group.series.iter().filter_map(|s| s.values.get(ci).copied().flatten()).map(|n| n.0);
                    let (pos, neg): (Vec<f64>, Vec<f64>) = values.partition(|v| *v >= 0.0);
                    high = high.max(pos.iter().sum());
                    low = low.min(neg.iter().sum());
                }
            }
            Grouping::Standard => {
                for s in &group.series {
                    let valid: Vec<f64> = s.values.iter().flatten().map(|n| n.0).collect();
                    let n = valid.len();
                    let mean = if n > 0 { valid.iter().sum::<f64>() / n as f64 } else { 0.0 };
                    let std_dev = if n > 1 {
                        (valid.iter().map(|v| (v - mean).powi(2)).sum::<f64>() / (n - 1) as f64).sqrt()
                    } else {
                        0.0
                    };
                    let std_err = if n > 0 { std_dev / (n as f64).sqrt() } else { 0.0 };
                    for (ci, v) in s.values.iter().enumerate() {
                        let Some(v) = v else { continue };
                        low = low.min(v.0);
                        high = high.max(v.0);
                        if let Some(eb) = &s.error_bars {
                            use ibis_doc_model::{ErrorBarType, ErrorBarValueType};
                            let (p, m) = match eb.val_type {
                                ErrorBarValueType::FixedValue => {
                                    let d = eb.value.map(|n| n.0).unwrap_or(1.0);
                                    (d, d)
                                }
                                ErrorBarValueType::Percentage => {
                                    let d = v.0.abs() * (eb.value.map(|n| n.0).unwrap_or(5.0) / 100.0);
                                    (d, d)
                                }
                                ErrorBarValueType::StandardDeviation => {
                                    let d = eb.value.map(|n| n.0).unwrap_or(1.0) * std_dev;
                                    (d, d)
                                }
                                ErrorBarValueType::StandardError => (std_err, std_err),
                                ErrorBarValueType::Custom => {
                                    let fb = eb.value.map(|n| n.0).unwrap_or(1.0);
                                    let p = if eb.plus.is_empty() { fb } else { eb.plus.get(ci).copied().flatten().map_or(0.0, |n| n.0) };
                                    let m = if eb.minus.is_empty() { fb } else { eb.minus.get(ci).copied().flatten().map_or(0.0, |n| n.0) };
                                    (p, m)
                                }
                            };
                            if matches!(eb.bar_type, ErrorBarType::Both | ErrorBarType::Plus) {
                                high = high.max(v.0 + p);
                            }
                            if matches!(eb.bar_type, ErrorBarType::Both | ErrorBarType::Minus) {
                                low = low.min(v.0 - m);
                            }
                        }
                    }
                }
            }
        }
    }
    if low > high { (0.0, 1.0) } else { (low, high) }
}

/// A smooth curve through `points` (Catmull-Rom, as Office's smoothed
/// lines pass through each point), as short straight pieces.
// limit-ok: sized by data already in memory (the shape's, chart's or text's own lengths), not by a number read from a file
fn smooth_curve(points: &[(f32, f32)]) -> Vec<(f32, f32)> {
    if points.len() < 3 {
        return points.to_vec();
    }
    let mut out = Vec::with_capacity(points.len() * 12);
    for i in 0..points.len() - 1 {
        let p0 = points[i.saturating_sub(1)];
        let (p1, p2) = (points[i], points[i + 1]);
        let p3 = points[(i + 2).min(points.len() - 1)];
        for k in 0..12 {
            let t = k as f32 / 12.0;
            let (t2, t3) = (t * t, t * t * t);
            let f = |a: f32, b: f32, c: f32, d: f32| 0.5 * (2.0 * b + (-a + c) * t + (2.0 * a - 5.0 * b + 4.0 * c - d) * t2 + (-a + 3.0 * b - 3.0 * c + d) * t3);
            out.push((f(p0.0, p1.0, p2.0, p3.0), f(p0.1, p1.1, p2.1, p3.1)));
        }
    }
    out.push(*points.last().unwrap());
    out
}

/// The marks of one data marker. The symbol the file names (`c:symbol`) decides: a star, an x, a plus, a
/// dash and a dot are drawn as Office does (thin strokes of the marker's colour, and two small bars); the
/// automatic one takes the series' turn in Office's order (a diamond, a square, a triangle, an x, a star, a
/// circle, a plus, a dash); the others are the filled shapes of [`marker_shape`].
fn marker_marks(m: &ibis_doc_model::Marker, series_index: usize, x: f32, y: f32, r: f32, color: Hsla, other: Option<Background>, px_per_point: f32) -> Vec<Mark> {
    let mut marks = marker_fills(m, series_index, x, y, r, color, other, px_per_point);
    // The marker's own line round each shape it fills.
    if let Some(edge) = &m.edge {
        let width = edge.width as f32 / ibis_doc_model::EMU_PER_POINT as f32 * px_per_point;
        let outlines: Vec<Mark> = marks
            .iter()
            .filter_map(|mark| match mark {
                Mark::Fill(points, _) => Some(Mark::Stroke(points.iter().chain(points.first()).copied().collect(), width, hsla(edge.color))),
                _ => None,
            })
            .collect();
        marks.extend(outlines);
    }
    marks
}

fn marker_fills(m: &ibis_doc_model::Marker, series_index: usize, x: f32, y: f32, r: f32, color: Hsla, other: Option<Background>, px_per_point: f32) -> Vec<Mark> {
    use ibis_doc_model::MarkerSourceSymbol as S;
    const AUTO: [S; 8] = [S::Diamond, S::Square, S::Triangle, S::Cross, S::Star, S::Circle, S::Plus, S::Dash];
    let named = m.source.as_ref().and_then(|s| s.symbol);
    let named = match named {
        Some(S::Auto) => Some(AUTO[series_index % AUTO.len()]),
        other => other,
    };
    let line = (0.75 * px_per_point).max(1.0);
    let stroke = |pts: Vec<(f32, f32)>| Mark::Stroke(pts, line, color);
    let bar = |w: f32, h: f32| Mark::Fill(vec![(x - w, y - h), (x + w, y - h), (x + w, y + h), (x - w, y + h)], color.into());
    match named {
        Some(S::Cross) => vec![stroke(vec![(x - r, y - r), (x + r, y + r)]), stroke(vec![(x - r, y + r), (x + r, y - r)])],
        Some(S::Plus) => vec![stroke(vec![(x - r, y), (x + r, y)]), stroke(vec![(x, y - r), (x, y + r)])],
        Some(S::Star) => vec![stroke(vec![(x - r, y - r), (x + r, y + r)]), stroke(vec![(x - r, y + r), (x + r, y - r)]), stroke(vec![(x, y - r), (x, y + r)])],
        Some(S::Dash) => vec![bar(r, r * 0.25)],
        Some(S::Dot) => vec![bar(r * 0.6, r * 0.27)],
        Some(S::Diamond) => vec![Mark::Fill(marker_shape(MarkerSymbol::Diamond, x, y, r), color.into())],
        Some(S::Square) => vec![Mark::Fill(marker_shape(MarkerSymbol::Square, x, y, r), color.into())],
        Some(S::Triangle) => vec![Mark::Fill(marker_shape(MarkerSymbol::Triangle, x, y, r), color.into())],
        Some(S::Circle) => vec![Mark::Fill(marker_shape(MarkerSymbol::Circle, x, y, r), color.into())],
        _ => match other {
            Some(bg) => vec![Mark::Fill(marker_shape(m.symbol, x, y, r), bg)],
            None => Vec::new(),
        },
    }
}

fn marker_shape(symbol: MarkerSymbol, x: f32, y: f32, r: f32) -> Vec<(f32, f32)> {
    match symbol {
        MarkerSymbol::Square => vec![(x - r, y - r), (x + r, y - r), (x + r, y + r), (x - r, y + r)],
        MarkerSymbol::Diamond => vec![(x, y - r), (x + r, y), (x, y + r), (x - r, y)],
        MarkerSymbol::Triangle => vec![(x, y - r), (x + r, y + r), (x - r, y + r)],
        _ => (0..16).map(|i| {
            let t = i as f32 / 16.0 * std::f32::consts::TAU;
            (x + r * t.cos(), y + r * t.sin())
        })
        .collect(),
    }
}

/// A rough width of a number label, in ems: the typical widths of digits,
/// separators and signs. The labels' own font is often a theme font that
/// is not installed (游ゴシック), so it is not measured.
fn number_width(text: &str) -> f32 {
    text.chars()
        .map(|c| match c {
            '0'..='9' => 0.55,
            '.' | ',' => 0.3,
            '%' => 0.8,
            c if (c as u32) >= 0x2e80 => 1.0,
            _ => 0.6,
        })
        .sum()
}

/// A rough width of `text`: digits and Latin letters are about half as wide
/// as the font size, East Asian characters a full size.
fn text_width(text: &str, style: &ChartText, px_per_point: f32) -> f32 {
    let size = style.size as f32 / 100.0 * px_per_point;
    let longest = text.lines().map(|l| l.chars().map(|c| if (c as u32) < 0x2e80 { 0.6 } else { 1.0 }).sum::<f32>() * size + l.chars().count() as f32 * style.spacing as f32 / 100.0 * px_per_point).fold(0.0, f32::max);
    longest
}

fn text_height(style: &ChartText, px_per_point: f32) -> f32 {
    style.size as f32 / 100.0 * px_per_point * 1.2
}

const BAR_LABEL_PADDING: f32 = 2.0;
const LABEL_BOX_VERTICAL_PADDING_PT: f32 = 1.5;

fn label_box_border_width(stroke: &Stroke, scale: f32) -> f32 {
    (stroke.width as f32 * scale).max(0.5)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DataLabelKind {
    Standard,
    WordColumn { grows_up: bool },
    WordStackedBar,
    WordPie,
    WordPie3D,
}

/// Add the data label of point `index` of `series`, if it has one.
/// `place` maps a label position, its text metrics and any change from the default width to the anchor point.
#[allow(clippy::too_many_arguments)]
fn push_label(
    labels: &mut Vec<Label>,
    series: &Series,
    index: usize,
    value: f64,
    total: f64,
    default: LabelPosition,
    // The size the label's offset is a fraction of, and the plot area.
    (move_w, move_h, plot): (f32, f32, Area),
    px_per_point: f32,
    res: &Resources,
    kind: DataLabelKind,
    place: impl Fn(LabelPosition, f32, (&str, &ChartText), f32) -> (f32, f32, Anchor),
) {
    let Some(settings) = &series.labels else { return };
    let word_pie = matches!(kind, DataLabelKind::WordPie | DataLabelKind::WordPie3D);
    let signed_slices = kind == DataLabelKind::WordPie3D;
    let point = settings.points.iter().find(|p| p.index == index);
    if point.is_some_and(|p| p.deleted) {
        return;
    }
    let show_series_name = point.and_then(|p| p.show_series_name).unwrap_or(settings.show_series_name);
    let show_category = point.and_then(|p| p.show_category).unwrap_or(settings.show_category);
    let show_value = point.and_then(|p| p.show_value).unwrap_or(settings.show_value);
    let show_percent = point.and_then(|p| p.show_percent).unwrap_or(settings.show_percent);
    let piece_text = |piece: &LabelPiece| match piece {
        LabelPiece::Text(t) => t.clone(),
        // The labels' format is for the percentage when it is a percent
        // format and the label shows a percentage too: the value then keeps
        // the series' format.
        LabelPiece::Value => format_number(
            value,
            settings.format.as_deref().filter(|f| !(show_percent && f.contains('%'))).unwrap_or(&series.format),
        ),
        // A percentage takes the labels' own format when it is one (`0.0%`).
        LabelPiece::Percent => {
            let format = settings.format.as_deref().filter(|f| f.contains('%')).unwrap_or("0%");
            let share = if total != 0.0 { value / total } else { 0.0 };
            // Whole percentages are adjusted to add up to 100% (PowerPoint's PDF of five datasets; with decimals each is rounded alone).
            match whole_percentages(&series.values, signed_slices).filter(|_| percent_format_without_decimals(format)) {
                Some(whole) => whole.get(index).copied().flatten().map_or_else(|| format_number(share, format), |p| format_number(p as f64 / 100.0, format)),
                None => format_number(share, format),
            }
        }
        LabelPiece::Category => series.categories.get(index).cloned().unwrap_or_default(),
        LabelPiece::SeriesName => series.name.clone(),
    };
    let text = match point.and_then(|p| p.text.as_ref()) {
        Some(pieces) => pieces.iter().map(piece_text).collect::<String>(),
        None => {
            let mut parts = Vec::new();
            if show_series_name {
                parts.push(piece_text(&LabelPiece::SeriesName));
            }
            if show_category {
                parts.push(piece_text(&LabelPiece::Category));
            }
            if show_value {
                parts.push(piece_text(&LabelPiece::Value));
            }
            if show_percent {
                parts.push(piece_text(&LabelPiece::Percent));
            }
            if parts.is_empty() {
                return;
            }
            parts.join(settings.separator.as_deref().unwrap_or(", "))
        }
    };
    let style = point.and_then(|p| p.style.clone()).unwrap_or_else(|| settings.style.clone());
    let fill = point.and_then(|p| p.fill.clone()).unwrap_or_else(|| settings.fill.clone());
    let border = point.and_then(|p| p.border.clone()).unwrap_or_else(|| settings.border.clone());
    let insets = point.and_then(|p| p.insets).or(settings.insets).unwrap_or(DataLabels::WORD_DEFAULT_INSETS);
    let scale = px_per_point / EMU_PER_POINT as f32;
    let horizontal_insets = (insets.left.max(0) as f32 + insets.right.max(0) as f32) * scale;
    let (text, wrap_width) = if word_pie && point.and_then(|p| p.wrap).or(settings.wrap).unwrap_or(true) {
        let pixel = WORD_CHART_EMU_PER_PIXEL as f32 * scale;
        let wrap_width = (move_w / 5.0 - pixel).max(0.0);
        let wrapped = wrap_word_pie_label(&text, (wrap_width - horizontal_insets).max(0.0), &style, px_per_point, res);
        let wrap_width = (wrapped != text).then_some(wrap_width);
        (wrapped, wrap_width)
    } else {
        (text, None)
    };
    let mut clipped_width = 0.0;
    let decoration = word_pie.then(|| {
        let shadow = visible_box_shadow(point.and_then(|p| p.outer_shadow).unwrap_or(settings.outer_shadow));
        let soft_edge = point.and_then(|p| p.soft_edge).unwrap_or(settings.soft_edge);
        let has_box = background(&fill).is_some_and(|bg| !bg.is_transparent())
            || border.as_ref().is_some_and(|stroke| stroke.color.alpha > 0)
            || shadow.is_some();
        // WPS wraps within the insets. A hanging mark can use the spare
        // width, and the painted box clips any further overflow.
        let max_box_width = wrap_width.filter(|_| has_box).and_then(|limit| {
            let widest = text.lines().map(|line| word_pie_label_width(line, &style, px_per_point, res)).fold(0.0, f32::max);
            clipped_width = (widest - limit).max(0.0);
            (clipped_width > 0.0).then_some(limit + horizontal_insets)
        });
        WordPieLabel { insets: has_box.then_some(insets), max_box_width, rounded: settings.rounded, shadow, soft_edge }
    });
    let (width_delta, height_delta) = decoration.as_ref().and_then(|box_| box_.insets).map_or((0.0, 0.0), |insets| {
        let default = DataLabels::WORD_DEFAULT_INSETS;
        ((insets.left.max(0) as f32 + insets.right.max(0) as f32 - (default.left + default.right) as f32) * scale,
         (insets.top.max(0) as f32 + insets.bottom.max(0) as f32 - (default.top + default.bottom) as f32) * scale)
    });
    let position = match point.and_then(|p| p.position).or(settings.position).unwrap_or(default) {
        // Word's stacked bars have no outside-end placement in WPS.
        LabelPosition::OutsideEnd if kind == DataLabelKind::WordStackedBar => LabelPosition::Center,
        position => position,
    };
    let lines = text.lines().count().max(1) as f32;
    let line = if word_pie { word_pie_label_line(&text, &style, px_per_point) } else { label_line(&text, &style, px_per_point, res) };
    let text_h = (line * lines + height_delta).max(0.0);
    let (x, mut y, anchor) = place(position, text_h, (&text, &style), width_delta - clipped_width);
    if let DataLabelKind::WordColumn { grows_up } = kind
        && position == LabelPosition::OutsideEnd
        && (background(&fill).is_some() || border.is_some())
    {
        // WPS leaves space beyond the painted box. GPUI lays out both borders
        // below the box's top, which is already anchored by the label padding.
        let border_overhang = if grows_up {
            border.as_ref().map_or(0.0, |stroke| 2.0 * label_box_border_width(stroke, scale))
        } else {
            0.0
        };
        let gap = 3.75 * px_per_point;
        let extra = gap + LABEL_BOX_VERTICAL_PADDING_PT * px_per_point + border_overhang - BAR_LABEL_PADDING;
        y += if grows_up { -extra } else { extra };
    }
    // PowerPoint keeps data labels inside the plot area: a label outside a
    // bar's end before it is moved, any other label where it stays. A label
    // centred on its point (the top of a stack) may stick out.
    let inside = |y: f32| {
        if position == LabelPosition::Center {
            return y;
        }
        y.clamp(plot.y + text_h / 2.0, (plot.bottom() - text_h / 2.0).max(plot.y + text_h / 2.0))
    };
    let (dx, dy) = point.map(|p| p.offset).unwrap_or((0, 0));
    let y = if position == LabelPosition::OutsideEnd { inside(y) } else { y };
    let (x, y) = (x + dx as f32 / 100_000.0 * move_w, y + dy as f32 / 100_000.0 * move_h);
    // A label moved by hand may leave the plot area.
    let y = if (dx, dy) == (0, 0) { inside(y) } else { y };
    labels.push(Label { x, y, text, style, anchor, fill, border, word_pie: decoration, line_height: Some(line) });
}

/// The side on which a value axis places its tick labels (`c:tickLblPos`). "Low" is the low end of the crossing axis, which is at the top (or the right) when that
/// axis is reversed (`orientation maxMin`: the first category at the top of a bar chart): PowerPoint draws the labels of corpus 098's bar charts (the value axis
/// `crosses max`, `tickLblPos low`, the categories reversed) above the plot.
fn axis_label_side(chart: &Chart, axis: &Axis, horizontal: bool) -> Side {
    if axis.labels_low {
        let crossing_reversed = axis.cross_axis_id.and_then(|id| chart.axes.iter().find(|b| b.source_id == Some(id) || b.id == id)).is_some_and(|b| b.reversed);
        match (horizontal, crossing_reversed) {
            (true, false) => Side::Bottom,
            (true, true) => Side::Top,
            (false, false) => Side::Left,
            (false, true) => Side::Right,
        }
    } else {
        axis.side
    }
}

/// The font to draw `text` in `style` with.
fn chart_font(style: &ChartText, text: &str, res: &Resources) -> Font {
    chart_typeface(style, style.font_for(text), res)
}

fn chart_typeface(style: &ChartText, font: Option<String>, res: &Resources) -> Font {
    res.font(&TextStyle { font_size: style.size, bold: style.bold, font, ..TextStyle::default() })
}

/// A Word data label can use different fonts for a category and its value, even on one line.
fn word_pie_label_fonts<'a>(line: &'a str, style: &ChartText, res: &Resources) -> Vec<(&'a str, Font)> {
    let (Some(latin), Some(east_asian)) = (&style.font, &style.east_asian_font) else {
        return vec![(line, chart_font(style, line, res))];
    };
    if latin == east_asian {
        return vec![(line, chart_font(style, line, res))];
    }
    let font = |ea| chart_typeface(style, Some(if ea { east_asian.clone() } else { latin.clone() }), res);
    let mut spans = Vec::new();
    let mut start = 0;
    let mut east_asian_run = false;
    let mut previous = None;
    for (index, ch) in line.char_indices() {
        if !crate::rich_text::joins_previous(previous, ch) {
            let east_asian_char = is_east_asian(ch);
            if index > start && east_asian_char != east_asian_run {
                spans.push((&line[start..index], font(east_asian_run)));
                start = index;
            }
            east_asian_run = east_asian_char;
        }
        previous = Some(ch);
    }
    spans.push((&line[start..], font(east_asian_run)));
    spans
}

fn word_pie_label_width(line: &str, style: &ChartText, px_per_point: f32, res: &Resources) -> f32 {
    let size = style.size as f32 / 100.0 * px_per_point;
    let advance = word_pie_label_fonts(line, style, res).into_iter().map(|(part, font)| res.text_width(part, &font, size)).sum::<f32>();
    advance + style.spacing as f32 / 100.0 * px_per_point * line.chars().count() as f32
}

fn wrap_word_pie_label(text: &str, max_width: f32, style: &ChartText, px_per_point: f32, res: &Resources) -> String {
    let size = style.size as f32 / 100.0 * px_per_point;
    let spacing = style.spacing as f32 / 100.0 * px_per_point;
    let mut lines = Vec::new();
    for line in text.split('\n') {
        if word_pie_label_width(line, style, px_per_point, res) <= max_width {
            lines.push(line);
            continue;
        }
        let mut glyphs: Vec<(usize, char, f32)> = Vec::new();
        let mut offset = 0;
        let mut previous = None;
        for (span, font) in word_pie_label_fonts(line, style, res) {
            for (byte, ch) in span.char_indices() {
                if crate::rich_text::joins_previous(previous, ch) && let Some((_, _, width)) = glyphs.last_mut() {
                    *width += spacing;
                } else {
                    let width = res.text_width(&span[byte..byte + ch.len_utf8()], &font, size);
                    glyphs.push((offset + byte, ch, width + spacing));
                }
                previous = Some(ch);
            }
            offset += span.len();
        }
        wrap_word_pie_line(line, &glyphs, max_width, &mut lines);
    }
    lines.join("\n")
}

fn wrap_word_pie_line<'a>(line: &'a str, glyphs: &[(usize, char, f32)], max_width: f32, lines: &mut Vec<&'a str>) {
    use crate::line_break::{Kinsoku, LatinBreaks, WORD_NO_LINE_END, WORD_NO_LINE_START, is_ideographic, may_break};

    let kinsoku = Some(Kinsoku { no_start: WORD_NO_LINE_START, no_end: WORD_NO_LINE_END });
    let latin = LatinBreaks::default();
    let mut start = 0;
    let mut next = 0;
    let mut used = 0.0;
    let mut last_break = None;
    while let Some(&(_, ch, width)) = glyphs.get(next) {
        if next > start {
            let previous = glyphs[next - 1].1;
            if may_break(previous, ch, kinsoku, latin) {
                last_break = Some(next);
            }
            if !matches!(ch, ' ' | '\t') && used + width > max_width {
                if used < max_width && is_ideographic(previous) && WORD_NO_LINE_START.contains(ch) {
                    // Punctuation can hang at the end of a line of East Asian text.
                    last_break = Some(next + 1);
                } else {
                    // A word that cannot fit on its own line breaks at a glyph boundary.
                    let end = last_break.unwrap_or(next);
                    lines.push(line[glyphs[start].0..glyphs[end].0].trim_end_matches([' ', '\t']));
                    start = end;
                    next = end;
                    used = 0.0;
                    last_break = None;
                    continue;
                }
            }
        }
        used += width;
        next += 1;
    }
    lines.push(&line[glyphs.get(start).map_or(0, |g| g.0)..]);
}

/// The height of a line of a data label: PowerPoint makes it as high as
/// the font's ascent, descent and line gap (the text centred in it, as
/// GPUI draws it).
fn label_line(text: &str, style: &ChartText, px_per_point: f32, res: &Resources) -> f32 {
    let size = style.size as f32 / 100.0 * px_per_point;
    let (a, d, gap) = res.line_metrics(&chart_font(style, text, res));
    (a + d + gap) * size
}

fn label_bounds(label: &Label, px_per_point: f32, res: &Resources) -> Area {
    let font = chart_font(&label.style, &label.text, res);
    let size = label.style.size as f32 / 100.0 * px_per_point;
    let w = label.text.lines().map(|line| res.text_width(line, &font, size)).fold(0.0, f32::max);
    let line = label.line_height.unwrap_or_else(|| label_line(&label.text, &label.style, px_per_point, res));
    let h = line * label.text.lines().count().max(1) as f32;
    let x = match label.anchor {
        Anchor::Start => label.x,
        Anchor::Center => label.x - w / 2.0,
        Anchor::End => label.x - w,
    };
    Area { x, y: label.y - h / 2.0, w, h }
}

fn intersection(a: Area, b: Area) -> f32 {
    (a.right().min(b.right()) - a.x.max(b.x)).max(0.0)
        * (a.bottom().min(b.bottom()) - a.y.max(b.y)).max(0.0)
}

fn place_chart_labels(labels: &mut [Label], movable_labels: &[(usize, bool)], fixed: &[Area], plot: Area, px_per_point: f32, res: &Resources, round_center: Option<f32>) {
    let mut boxes: Vec<_> = labels.iter().map(|label| label_bounds(label, px_per_point, res)).collect();
    let gap = px_per_point;
    for &(index, across) in movable_labels {
        let original = boxes[index];
        let obstacles = || boxes.iter().enumerate().filter_map(|(i, area)| (i != index).then_some(area)).chain(fixed);
        let collision = |area| obstacles().any(|&other| intersection(area, other) > 2.0);
        let limit = original.h * if round_center.is_some() { 1.2 } else { 0.65 };
        if !obstacles().any(|&other| intersection(original, other) > original.w * original.h * 0.16) {
            continue;
        }
        let best = obstacles().filter(|&&other| intersection(original, other) > 2.0).flat_map(|b| {
            if across {
                [b.x - original.right() - gap, b.right() - original.x + gap]
            } else {
                [b.y - original.bottom() - gap, b.bottom() - original.y + gap]
            }
        }).filter(|shift| shift.abs() <= limit).filter_map(|shift| {
            let (dx, dy) = if across { (shift, 0.0) } else { (0.0, shift) };
            let area = Area { x: original.x + dx, y: original.y + dy, ..original };
            let preserves_order = round_center.is_none_or(|center| movable_labels.iter().all(|&(other, _)| {
                let current = labels[index].y;
                let neighboring = labels[other].y;
                (labels[index].x < center) != (labels[other].x < center)
                    || (neighboring - current) * (neighboring - (current + dy)) >= 0.0
            }));
            (area.x >= plot.x && area.right() <= plot.right() && area.y >= plot.y
                && area.bottom() <= plot.bottom() && preserves_order && !collision(area)).then_some((dx, dy, area))
        }).min_by(|(ax, ay, _), (bx, by, _)| (ax.abs() + ay.abs()).total_cmp(&(bx.abs() + by.abs())));
        if let Some((dx, dy, area)) = best {
            labels[index].x += dx;
            labels[index].y += dy;
            boxes[index] = area;
        }
    }
}

/// Keep the preferred legend position unless an edge of a nearby text box
/// offers a clear position, without covering more of the plotted data.
fn clear_legend_offset(legend: Area, (w, h): (f32, f32), plot: Area, obstacles: &[Area]) -> Option<(f32, f32)> {
    let overlaps = |a| obstacles.iter().any(|&b| intersection(a, b) > 2.0);
    if !overlaps(legend) || legend.w > w || legend.h > h {
        return None;
    }
    let plot_area = intersection(legend, plot);
    let gap = 2.0;
    obstacles.iter().chain(std::iter::once(&plot)).flat_map(|b| [
        (b.x - legend.right() - gap, 0.0),
        (b.right() - legend.x + gap, 0.0),
        (0.0, b.y - legend.bottom() - gap),
        (0.0, b.bottom() - legend.y + gap),
    ]).filter(|&(dx, dy)| {
        let moved = Area { x: legend.x + dx, y: legend.y + dy, ..legend };
        moved.x >= 0.0 && moved.y >= 0.0 && moved.right() <= w && moved.bottom() <= h
            && intersection(moved, plot) <= plot_area + 2.0 && !overlaps(moved)
    }).min_by(|(ax, ay), (bx, by)| (ax.abs() + ay.abs()).total_cmp(&(bx.abs() + by.abs())))
}

fn word_chart_uses_yahei(text: &str, style: &ChartText) -> bool {
    const YAHEI: [&str; 4] = ["Microsoft YaHei", "Microsoft YaHei Light", "微软雅黑", "微软雅黑 Light"];
    style.font_for(text).is_some_and(|font| YAHEI.iter().any(|name| font.trim().eq_ignore_ascii_case(name)))
}

/// Normal line spacing measured from WPS's data-label boxes. A substituted
/// platform font can change the glyphs without changing the intended box height.
fn word_pie_label_line(text: &str, style: &ChartText, px_per_point: f32) -> f32 {
    style.size as f32 / 100.0 * px_per_point * if word_chart_uses_yahei(text, style) { 1.25 } else { 1.2 }
}

const CHART_TEXT_LINE_HEIGHT: f32 = 1.2;

fn text_div(text: &str, style: &ChartText, px_per_point: f32, res: &Resources, fonts_by_script: bool, word_title: bool) -> Option<Div> {
    let color = hsla(style.color?);
    let font = chart_font(style, text, res);
    let size_pt = style.size as f32 / 100.0;
    // SimSun ships without a bold face. Word titles still apply their bold
    // styling to its glyphs, without changing the measured advances.
    let synthetic_bold = word_title && style.bold
        && style.font_for(text).is_some_and(|name| name == "宋体" || name.eq_ignore_ascii_case("SimSun"));
    let glow = style.glow.filter(|(color, radius)| color.alpha > 0 && *radius > 0).map(|(color, radius)| {
        let radius_px = radius as f32 / EMU_PER_POINT as f32 * px_per_point;
        let halo = crate::shape_view::glow_spread_blur(radius_px * crate::rich_text::text_glow_scale(size_pt));
        (hsla(color), halo)
    });
    let run = |len, font| TextRun { len, font, color, background_color: None, underline: None, strikethrough: None };
    let glyphs = |text: SharedString, runs: Vec<TextRun>| {
        let element = div().when(glow.is_some() || synthetic_bold, |d| {
            let text = text.clone();
            let runs = runs.clone();
            d.relative().child(canvas(|_, _, _| {}, move |bounds, _, window, _| {
                let style = window.text_style();
                let size = style.font_size.to_pixels(window.rem_size());
                let inherited;
                let runs = if runs.is_empty() {
                    inherited = [style.to_run(text.len())];
                    &inherited[..]
                } else {
                    &runs
                };
                let shaped = window.text_system().shape_line(text, size, runs, None);
                let spare_width = bounds.size.width - shaped.width;
                let x = bounds.origin.x + match style.text_align {
                    TextAlign::Left => px(0.0),
                    TextAlign::Center => spare_width / 2.0,
                    TextAlign::Right => spare_width,
                };
                let line_height = window.pixel_snap(window.line_height());
                let y = bounds.origin.y + (line_height + shaped.ascent - shaped.descent) / 2.0;
                if let Some((glow_color, halo)) = glow {
                    crate::rich_text::paint_line_glow(window, &shaped, (x.into(), y.into()), 0.0, halo, glow_color);
                }
                if synthetic_bold {
                    let baseline = point(x + size * 0.035, y);
                    for run in &shaped.runs {
                        for glyph in &run.glyphs {
                            let _ = window.paint_glyph(baseline + glyph.position, run.font_id, glyph.id, size, color);
                        }
                    }
                }
            }).absolute().left_0().top_0().size_full())
        });
        if runs.is_empty() {
            element.child(text)
        } else {
            element.child(StyledText::new(text).with_runs(runs))
        }
    };
    Some(
        div()
            .font_family(font.family)
            .font_weight(font.weight)
            .font_features(font.features)
            .text_size(px(size_pt * px_per_point))
            .line_height(relative(CHART_TEXT_LINE_HEIGHT))
            .text_color(color)
            .whitespace_nowrap()
            .children(text.lines().map(|line| {
                let spans: Vec<_> = if fonts_by_script {
                    word_pie_label_fonts(line, style, res).into_iter().map(|(part, font)| (part, Some(font))).collect()
                } else {
                    vec![(line, None)]
                };
                if style.spacing == 0 {
                    let runs = spans.into_iter().filter_map(|(part, font)| font.map(|font| run(part.len(), font))).collect();
                    return glyphs(line.to_string().into(), runs);
                }
                // Character spacing: each character is its own box, followed by the spacing.
                let gap = style.spacing as f32 / 100.0 * px_per_point;
                let characters = spans.into_iter().flat_map(|(part, font)| part.chars().map(move |ch| (ch, font.clone())));
                div().flex().flex_row().children(characters.map(|(ch, font)| {
                    let runs = font.into_iter().map(|font| run(ch.len_utf8(), font)).collect();
                    glyphs(ch.to_string().into(), runs).mr(px(gap))
                }))
            })),
    )
}

/// A label hung on a zero-width box at its anchor point, the text overflowing
/// it to the side the anchor asks for. (Overlapping wide boxes made GPUI drop
/// the text of labels underneath.)
fn label_element(label: Label, px_per_point: f32, res: &Resources, fonts_by_script: bool, word_title: bool) -> Option<Div> {
    let lines = label.text.lines().count().max(1) as f32;
    let line = label.line_height.unwrap_or_else(|| label_line(&label.text, &label.style, px_per_point, res));
    let height = line * lines;
    let scale = px_per_point / EMU_PER_POINT as f32;
    let text = text_div(&label.text, &label.style, px_per_point, res, fonts_by_script || label.word_pie.is_some(), word_title)?
        .line_height(px(line)).flex_shrink_0();
    let (text, pad_y) = if let Some(word_pie) = label.word_pie {
        if let Some(insets) = word_pie.insets {
            let pad = |value: i64| px(value.max(0) as f32 * scale);
            let max_box_width = word_pie.max_box_width;
            let decoration = word_pie_label_box(&label.fill, label.border, word_pie, scale);
            let padded = div().pl(pad(insets.left)).pr(pad(insets.right)).pt(pad(insets.top)).pb(pad(insets.bottom));
            let container = if let Some(width) = max_box_width {
                let clipped = padded.w(px(width)).overflow_hidden().child(text);
                div().child(decoration).child(clipped)
            } else {
                padded.child(decoration).child(text)
            };
            (container.relative().flex_shrink_0(), f32::from(pad(insets.top) + pad(insets.bottom)) / 2.0)
        } else {
            (text, 0.0)
        }
    } else {
        let bg = background(&label.fill);
        let has_box = bg.is_some() || label.border.is_some();
        let pad_y = if has_box { LABEL_BOX_VERTICAL_PADDING_PT * px_per_point } else { 0.0 };
        (text.when(has_box, |d| d.px(px(3.0 * px_per_point)).py(px(pad_y)))
            .when_some(bg, |d, bg| d.bg(bg))
            .when_some(label.border, |d, b| d.border(px(label_box_border_width(&b, scale))).border_color(hsla(b.color))), pad_y)
    };
    Some(
        div()
            .absolute()
            .left(px(label.x))
            .top(px(label.y - height / 2.0 - pad_y))
            .w(px(0.))
            .flex()
            .map(|d| match label.anchor {
                Anchor::Center => d.justify_center().text_center(),
                Anchor::Start => d.justify_start().text_left(),
                Anchor::End => d.justify_end().text_right(),
            })
            .child(text),
    )
}

fn word_pie_label_box(fill: &Fill, border: Option<Stroke>, decoration: WordPieLabel, scale: f32) -> impl Element {
    let WordPieLabel { rounded, shadow, soft_edge, .. } = decoration;
    let bg = background(fill).filter(|bg| !bg.is_transparent());
    let border = border.filter(|b| b.color.alpha > 0);
    let outset = outline_outset(border.as_ref());
    // Radii of up to one pixel leave the label decoration at its original opacity in WPS's 96 DPI export.
    let soft_radius = soft_edge.filter(|&rad| rad > WORD_CHART_EMU_PER_PIXEL).map(|rad| rad as f32 * scale);
    let soft_fill = (soft_radius.is_some() && bg.is_some()).then(|| fill.clone());
    let shadow = shadow.map(|mut shadow| {
        if let Fill::Solid(fill) = fill && bg.is_some() {
            shadow.color.alpha = ((u16::from(shadow.color.alpha) * u16::from(fill.alpha) + 127) / 255) as u8;
        }
        shadow
    });
    canvas(|_, _, _| {}, move |bounds, _, window, _| {
        // The default roundRect radius is one sixth of the shorter side.
        let radius = if rounded { bounds.size.width.min(bounds.size.height) / 6.0 } else { px(0.0) };
        let expanded = bounds.dilate(px(outset as f32 * scale));
        let outline_radius = if rounded { radius + px(outset as f32 * scale) } else { radius };
        if let Some(shadow) = shadow {
            // An unfilled label casts a shadow of the box with the face cut out.
            paint_word_chart_rect_shadow(window, bounds, shadow, outset, f64::from(f32::from(outline_radius) / scale), scale, bg.is_none(), soft_radius);
        }
        if let Some(rad) = soft_radius {
            paint_word_pie_soft_label(window, bounds, radius, soft_fill.as_ref(), border.as_ref(), scale, rad);
            return;
        }
        if let Some(bg) = bg {
            window.paint_quad(quad(bounds, Corners::all(radius), bg, Edges::all(px(0.0)), transparent_black(), BorderStyle::Solid));
        }
        if let Some(border) = border {
            let width = px(word_chart_outline_width(&border) as f32 * scale);
            window.paint_quad(quad(expanded, Corners::all(outline_radius), transparent_black(), Edges::all(width), hsla(border.color), BorderStyle::Solid));
        }
    }).absolute().left_0().top_0().size_full()
}

fn paint_word_pie_soft_label(
    window: &mut Window, bounds: Bounds<Pixels>, radius: Pixels, fill: Option<&Fill>,
    border: Option<&Stroke>, scale: f32, soft_radius: f32,
) {
    if fill.is_none() && border.is_none() {
        return;
    }
    let (w, h) = (f64::from(bounds.size.width), f64::from(bounds.size.height));
    let radius = f64::from(radius);
    let outline = |outset, radius| -> Vec<(f32, f32)> {
        chart_rect_outline(w, h, outset, radius).into_iter().map(|(x, y)| (x as f32, y as f32)).collect()
    };
    let outset = outline_outset(border) * f64::from(scale);
    let outer_radius = if radius > 0.0 { radius + outset } else { 0.0 };
    let mut layers = Vec::new();
    let mut add_layer = |polygons: Polygons, color: Hsla| {
        let origin = bounds.origin;
        let polygons = polygons.into_iter().map(|p| p.into_iter()
            .map(|(x, y)| (x + f32::from(origin.x), y + f32::from(origin.y))).collect()).collect();
        let c = color.to_rgb();
        layers.push(soft_edge::Layer { outlines: vec![polygons], rgba: [c.r, c.g, c.b, c.a], pattern: None, image: None });
    };
    let outer = outline(outset, outer_radius);
    // A transparent box supplies the mask even when only its outline is painted.
    add_layer(vec![outer.clone()], transparent_black());
    if let Some(fill) = fill {
        let face = vec![outline(0.0, radius)];
        match fill {
            Fill::Solid(color) | Fill::Pattern { background: color, .. } => add_layer(face, hsla(*color)),
            Fill::Linear { .. } | Fill::Path { .. } => {
                crate::gradient::gradient_pieces(fill, &face, (w as f32, h as f32), 1.0, false, &mut add_layer);
            }
            _ => {}
        }
    }
    if let Some(border) = border {
        let width = word_chart_outline_width(border) * f64::from(scale);
        let inner_outset = outset - width;
        let mut ring = vec![outer];
        if w.min(h) + 2.0 * inner_outset > 0.0 {
            ring.push(outline(inner_outset, (outer_radius - width).max(0.0)));
        }
        add_layer(ring, hsla(border.color));
    }
    soft_edge::paint_shape(window, &layers, soft_radius, window.scale_factor(), None);
}

/// The chart's title as a label: at its manual position (top-left corner),
/// or centred at the top.
fn title_label(chart: &Chart, w: f32, h: f32, px_per_point: f32, res: &Resources) -> Option<Label> {
    let title = chart.title.as_ref()?;
    let text = wrapped_title_text(chart, title, w, px_per_point, res);
    let lines = text.lines().count().max(1) as f32;
    let height = label_line(&text, &title.style, px_per_point, res) * lines;
    let (x, y, anchor) = match title.at {
        // A manual Word title starts one 96 DPI pixel further left and two
        // pixels higher than a title with the usual data-label insets.
        Some((fx, fy)) if chart.is_word_3d_pie() => (
            fx as f32 / 100_000.0 * w + 2.25 * px_per_point,
            fy as f32 / 100_000.0 * h,
            Anchor::Start,
        ),
        // The corner is the title box's, whose text sits inside its insets
        // (3 pt at the sides, 1.5 pt above and below, as for data labels).
        Some((fx, fy)) => (fx as f32 / 100_000.0 * w + 3.0 * px_per_point, fy as f32 / 100_000.0 * h + 1.5 * px_per_point, Anchor::Start),
        // Word's automatic title is centred between the first and last
        // columns of the chart's 96 DPI grid. YaHei's baseline is one
        // grid row higher than the native text box places it.
        None if chart.is_word_3d_pie() => {
            let grid = WORD_CHART_EMU_PER_PIXEL as f32 / EMU_PER_POINT as f32;
            let top = if word_chart_uses_yahei(&text, &title.style) { CHART_PADDING_PT - grid } else { CHART_PADDING_PT };
            ((w - grid * px_per_point).max(0.0) / 2.0, top * px_per_point, Anchor::Center)
        }
        // Automatic Word titles in YaHei also sit one grid row higher in flat charts.
        None if chart.word_layout && chart.groups.iter().all(|group| group.three_d.is_none())
            && word_chart_uses_yahei(&text, &title.style) => {
            let grid = WORD_CHART_EMU_PER_PIXEL as f32 / EMU_PER_POINT as f32;
            (w / 2.0, (CHART_PADDING_PT - grid) * px_per_point, Anchor::Center)
        }
        None => (w / 2.0, CHART_PADDING_PT * px_per_point, Anchor::Center),
    };
    let y = if chart.word_layout && title.at.is_some() && lines as usize > title.text.lines().count() {
        y.clamp(0.0, (h - height).max(0.0))
    } else {
        y
    };
    Some(Label::plain(x, y + height / 2.0, text, title.style.clone(), anchor))
}

/// The axes' titles as horizontal labels (top and bottom axes).
fn axis_title_labels(chart: &Chart, plot: Area, w: f32, h: f32, px_per_point: f32, res: &Resources) -> Vec<Label> {
    let mut labels = Vec::new();
    // (A deleted axis keeps its title, which Office draws over the plot area's edge.)
    for axis in chart.axes.iter() {
        let Some(title) = &axis.title else { continue };
        let lines = title.text.lines().count().max(1) as f32;
        let line_h = label_line(&title.text, &title.style, px_per_point, res);
        let height = line_h * lines;
        let (x, y, anchor) = match axis.side {
            // A side axis' title set horizontal (`rot="0"`) at a place of its own: its box's top-left corner, the text
            // inside the box's insets (as the chart's title).
            Side::Left | Side::Right if axis.title_rotation == Some(0) && title.at.is_some() => {
                let (fx, fy) = title.at.unwrap_or((0, 0));
                (fx as f32 / 100_000.0 * w + 3.0 * px_per_point, fy as f32 / 100_000.0 * h + 1.5 * px_per_point + height / 2.0, Anchor::Start)
            }
            Side::Bottom if axis.deleted => (plot.x + plot.w / 2.0, plot.bottom() - 2.0 * px_per_point - height / 2.0, Anchor::Center),
            Side::Top if axis.deleted => (plot.x + plot.w / 2.0, plot.y + 2.0 * px_per_point + height / 2.0, Anchor::Center),
            Side::Bottom => {
                let x = plot.x + plot.w / 2.0;
                let size = axis.text.size as f32 / 100.0 * px_per_point;
                let offset = if axis.show_labels { size * 1.5 + 4.0 * px_per_point } else { 4.0 * px_per_point };
                let y = plot.bottom() + offset + height / 2.0;
                (x, y, Anchor::Center)
            }
            Side::Top => {
                let x = plot.x + plot.w / 2.0;
                let y = (plot.y - 10.0 * px_per_point - height / 2.0).max(CHART_PADDING_PT * px_per_point);
                (x, y, Anchor::Center)
            }
            Side::Left | Side::Right => continue,
        };
        labels.push(Label::plain(x, y, title.text.clone(), title.style.clone(), anchor));
    }
    labels
}

/// The axes' titles as vertical rotated lines (left and right axes).
fn axis_title_rotated(chart: &Chart, plot: Area, (w, h): (f32, f32), px_per_point: f32, res: &Resources) -> Vec<crate::rotated_text::RotatedLine> {
    let mut rotated = Vec::new();
    let (left_w, right_w) = value_label_widths(chart, px_per_point, 0.5, None);
    let horizontal_categories = (chart.word_layout && chart.plot_area.is_none()).then(|| chart.groups.iter()
        .filter(|group| matches!(group.kind, ChartType::Bar { horizontal: true, .. }))
        .flat_map(|group| &group.series)
        .map(|series| series.categories.as_slice())
        .find(|names| !names.is_empty())).flatten();
    for axis in chart.axes.iter() {
        let Some(title) = &axis.title else { continue };
        // (One set horizontal at a place of its own is drawn as a label: `axis_title_labels`.)
        if axis.title_rotation == Some(0) && title.at.is_some() {
            continue;
        }
        let line_h = label_line(&title.text, &title.style, px_per_point, res);
        let color = title.style.color.unwrap_or(ibis_doc_model::Color::opaque(ibis_doc_model::Rgb::BLACK));
        let font = chart_font(&title.style, &title.text, res);
        let size = px(title.style.size as f32 / 100.0 * px_per_point);
        let mut max_len = plot.h;
        let at = match axis.side {
            Side::Left | Side::Right if chart.word_layout && title.at.is_some() => {
                // Manual coordinates locate the rotated title box in the
                // frame. The drawing primitive takes the text's centre.
                let (fx, fy) = title.at.unwrap_or_default();
                let x = fx as f32 / 100_000.0 * w + 3.0 * px_per_point;
                let y = fy as f32 / 100_000.0 * h + 1.5 * px_per_point;
                max_len = (h - y).max(0.0);
                let advance = res.text_width(&title.text, &font, f32::from(size)).min(max_len);
                (x + line_h / 2.0, y + advance / 2.0)
            }
            Side::Left if axis.deleted => (plot.x + 2.0 * px_per_point + line_h / 2.0, plot.y + plot.h / 2.0),
            Side::Right if axis.deleted => (plot.right() - 2.0 * px_per_point - line_h / 2.0, plot.y + plot.h / 2.0),
            Side::Left => {
                let labels = match horizontal_categories {
                    Some(names) if axis.kind != AxisKind::Value && title.at.is_none() => {
                        horizontal_category_left_px(axis, names, px_per_point, res) - CATEGORY_LABEL_LEFT_PT * px_per_point
                    }
                    _ => left_w,
                };
                let offset = if axis.show_labels { labels + 4.0 * px_per_point } else { 4.0 * px_per_point };
                let x = (plot.x - offset - line_h / 2.0).max(CHART_PADDING_PT * px_per_point + line_h / 2.0);
                let y = plot.y + plot.h / 2.0;
                (x, y)
            }
            Side::Right => {
                let offset = if axis.show_labels { right_w + 4.0 * px_per_point } else { 4.0 * px_per_point };
                let x = plot.right() + offset + line_h / 2.0;
                let y = plot.y + plot.h / 2.0;
                (x, y)
            }
            Side::Bottom | Side::Top => continue,
        };
        rotated.push(crate::rotated_text::RotatedLine {
            text: title.text.clone(),
            font,
            size,
            color: hsla(color),
            at,
            attach: crate::rotated_text::Attach::Center,
            degrees: -90.0,
            max_len: Some(max_len),
        });
    }
    rotated
}

/// The legend's entry for a series' trendline, as Office names it: the kind and the series (`線形 (S1)`).
fn trendline_legend_name(series: &Series, trendline: &ibis_doc_model::Trendline) -> String {
    use ibis_doc_model::TrendlineType as T;
    let id = match trendline.kind {
        T::Linear => "pptx.chart.legend.trendline.linear",
        T::Exponential => "pptx.chart.legend.trendline.exp",
        T::Logarithmic => "pptx.chart.legend.trendline.log",
        T::Polynomial => "pptx.chart.legend.trendline.poly",
        T::Power => "pptx.chart.legend.trendline.power",
        T::MovingAverage => "pptx.chart.legend.trendline.moving-avg",
    };
    ibis_office_base::i18n::format(id, &[("series", &series.name), ("period", &trendline.period)])
}

/// Whether a series has a legend entry: some data, or a range of cells
/// (empty ones) in a workbook.
fn listed(series: &Series) -> bool {
    series.values.iter().any(Option::is_some) || (series.values.len() > 1 && series.categories.len() > 1)
}

fn legend_point_group<'a>(chart: &'a Chart, legend: &ibis_doc_model::Legend) -> Option<&'a ChartGroup> {
    if legend.use_series_names {
        return None;
    }
    chart.groups.iter().find(|group| is_round(group))
        .or_else(|| chart.groups.iter().find(|g| {
            g.kind == ChartType::Line && g.series.len() == 1 && g.series[0].point_strokes.len() > 1
        }))
        .or_else(|| {
            let [group] = chart.groups.as_slice() else { return None };
            let [series] = group.series.as_slice() else { return None };
            // A Word bar series with individually colored points lists its
            // categories even when varyColors is off and the fills are explicit.
            (chart.word_layout && chart.ex.is_none()
                && matches!(group.kind, ChartType::Bar { .. }) && series.trendline.is_none()
                && series.categories.len() == series.values.len()
                && series.point_fills.len() > 1
                && series.point_fills.iter().any(|(_, fill)| fill != point_fill(series, 0)))
                .then_some(group)
        })
}

/// The names a legend lists (not counting hidden entries).
fn legend_names(chart: &Chart, legend: &ibis_doc_model::Legend) -> Vec<String> {
    if let Some(surf) = chart.groups.iter().find(|g| is_surface(g)) {
        let (min_val, max_val) = surface_min_max(surf);
        let count = 4;
        let step = (max_val - min_val) / count as f64;
        let names: Vec<String> = (0..count).map(|k| {
            let low = min_val + k as f64 * step;
            let high = min_val + (k + 1) as f64 * step;
            format!("{low:.0}-{high:.0}")
        }).collect();
        return names.into_iter().enumerate().filter(|(i, _)| !legend.hidden.contains(i)).map(|(_, n)| n).collect();
    }
    if let Some(ChartEx::Treemap { nodes, .. } | ChartEx::Sunburst(nodes)) = &chart.ex {
        return nodes.iter().map(|n| n.name.clone()).collect();
    }
    let point_series = legend_point_group(chart, legend).and_then(|g| g.series.first());
    let names: Vec<String> = match point_series {
        Some(series) => series.categories.clone(),
        None => {
            let mut names: Vec<String> = chart.groups.iter().flat_map(|g| g.series.iter().filter(|s| listed(s))).map(|s| s.name.clone()).collect();
            // The trendlines are listed after the series.
            names.extend(chart.groups.iter().flat_map(|g| g.series.iter().filter(|s| listed(s))).filter_map(|s| s.trendline.as_ref().map(|t| trendline_legend_name(s, t))));
            names
        }
    };
    names.into_iter().enumerate().filter(|(i, _)| !legend.hidden.contains(i)).map(|(_, n)| n).collect()
}

fn word_point_line_legend_metrics(chart: &Chart, legend: &ibis_doc_model::Legend, size: f32) -> Option<(f32, f32, f32)> {
    (chart.word_layout && legend.layout.is_none() && legend.side == Side::Bottom
        && legend_point_group(chart, legend).is_some_and(|group| group.kind == ChartType::Line))
        .then_some((size * 2.1, size * 0.25, size * 0.32))
}

/// The rows an automatic legend above or below the plot wraps into (one
/// when its entries fit a row; else a grid of as many columns as fit).
/// Whether this legend wraps by the chart's padding: one of a PowerPoint chart, above or below the plot, laid out automatically.
fn power_point_legend_wraps(chart: &Chart, legend: &ibis_doc_model::Legend) -> bool {
    !chart.excel_layout && legend.layout.is_none() && matches!(legend.side, Side::Bottom | Side::Top)
}

fn legend_rows(chart: &Chart, legend: &ibis_doc_model::Legend, w: f32, px_per_point: f32, res: &Resources) -> usize {
    legend_layout(chart, legend, w, px_per_point, res).0
}

/// The height of a legend's rows in lines of one and a half of its text: a column stands wider apart (`LEGEND_ENTRY_PITCH`).
fn legend_lines(chart: &Chart, legend: &ibis_doc_model::Legend, w: f32, px_per_point: f32, res: &Resources) -> f32 {
    let (rows, column) = legend_layout(chart, legend, w, px_per_point, res);
    rows as f32 * if column { LEGEND_ENTRY_PITCH / 1.5 } else { 1.0 }
}

/// Fit a dense Word line legend in its manually placed bottom rectangle.
fn word_dense_line_legend_grid(
    chart: &Chart, legend: &ibis_doc_model::Legend, frame: (f32, f32), px_per_point: f32, res: &Resources,
) -> Option<(Vec<f32>, usize)> {
    let area = Area::of(legend.layout?, frame.0, frame.1);
    if !chart.word_layout || legend.side != Side::Bottom || legend.overlay == Some(true)
        || !matches!(chart.background, Fill::None | Fill::Solid(Color { alpha: 0, .. }))
        || !matches!(chart.plot_background, Fill::None | Fill::Solid(Color { alpha: 0, .. }))
        || chart.groups.is_empty() || chart.groups.iter().any(|group| group.kind != ChartType::Line || group.three_d.is_some())
        || legend_point_group(chart, legend).is_some()
    {
        return None;
    }
    let names = legend_names(chart, legend);
    if names.len() < 8 || names.iter().any(|name| name.is_empty() || name.contains('\n')) {
        return None;
    }
    let size = legend.text.size as f32 / 100.0 * px_per_point;
    let key_and_label_gap = size * (2.44 + 0.37);
    let gap = size * LEGEND_MIN_GAP;
    let widths: Vec<_> = names.iter().map(|name| {
        key_and_label_gap + res.text_width(name, &chart_font(&legend.text, name, res), size)
    }).collect();
    let widest = widths.iter().copied().fold(0.0, f32::max);
    let pitch = widest + gap;
    let limit = ((area.w + gap) / (key_and_label_gap + gap).max(1.0)).floor().max(0.0) as usize;
    (2..=limit.min(widths.len() - 1)).rev().find_map(|count| {
        let rows = widths.len().div_ceil(count);
        if rows as f32 * size * 0.95 > area.h {
            return None;
        }
        if count as f32 * pitch <= area.w {
            return Some((vec![pitch; count], rows));
        }
        // WPS divides a manually placed bottom legend's box evenly between
        // its columns and narrows the gap instead of wrapping the last
        // entry: measured on paper_12983, four columns of 146 px fill a
        // 584 px box and three of 173 px fill a 520 px box, while the
        // entries keep their order row by row.
        let slot = area.w / count as f32;
        (widest <= slot).then_some((vec![slot; count], rows))
    })
}

/// Key size, key-to-text gap and entry gap measured from WPS pie legends.
fn word_pie_legend_metrics(size: f32, px_per_point: f32, horizontal: bool) -> (f32, f32, f32) {
    let key = 0.65 * size + 2.25 * px_per_point;
    let gap = size * if horizontal { 0.228 } else { 0.37 };
    let entry_gap = (0.41 * size - 3.0 * px_per_point).max(0.0);
    (key, gap, entry_gap)
}

const WORD_PIE_LEGEND_PITCH: f32 = 1.53;

struct WordPieLegendGrid {
    columns: usize,
    rows: usize,
    column_pitch: f32,
    width: f32,
    extra_row_height: f32,
    wrapped_names: Option<Vec<String>>,
}

impl WordPieLegendGrid {
    fn row_height(&self, size: f32) -> f32 {
        size * WORD_PIE_LEGEND_PITCH + self.extra_row_height
    }
}

fn word_pie_legend_grid(
    widths: &[f32], (w, h): (f32, f32), size: f32, entry_gap: f32, wrapped_names: Option<Vec<String>>,
) -> Option<WordPieLegendGrid> {
    let count = widths.len();
    let total = widths.iter().sum::<f32>() + count.saturating_sub(1) as f32 * entry_gap;
    if count == 0 || (wrapped_names.is_none() && (count == 1 || total <= w - 2.0 * size)) {
        return None;
    }
    let widest = widths.iter().copied().fold(0.0, f32::max);
    let column_pitch = (widest + entry_gap + 0.27 * size).max(1.0);
    let (columns, rows, extra_row_height) = if let Some(names) = &wrapped_names {
        // WPS reserves the tallest wrapped entry's height for every row and
        // displays only complete rows when the legend exhausts the chart height.
        let lines = names.iter().map(|name| name.lines().count()).max().unwrap_or(1);
        let extra = size * CHART_TEXT_LINE_HEIGHT * lines.saturating_sub(1) as f32;
        let row_height = size * WORD_PIE_LEGEND_PITCH + extra;
        let fit = (0.92 * h / row_height.max(1.0)).floor().max(1.0) as usize;
        (1, count.min(fit), extra)
    } else {
        // Wrapped WPS legend rows share the same column positions. Balance their
        // lengths so that, for example, four entries fit as two rows of two.
        let fit = ((w - size) / column_pitch).floor().max(1.0) as usize;
        let rows = count.div_ceil(fit.min(count - 1));
        (count.div_ceil(rows), rows, 0.0)
    };
    let block_width = if count == 1 { widest } else { columns as f32 * column_pitch - size };
    let width = block_width.clamp(1.0, w.max(1.0));
    Some(WordPieLegendGrid { columns, rows, column_pitch, width, extra_row_height, wrapped_names })
}

fn measure_word_pie_legend_grid<'a>(
    names: impl Iterator<Item = &'a str>, legend: &ibis_doc_model::Legend, (w, h): (f32, f32), size: f32, px_per_point: f32, res: &Resources,
) -> Option<WordPieLegendGrid> {
    let (key, gap, entry_gap) = word_pie_legend_metrics(size, px_per_point, true);
    let text_width = |name: &str| word_pie_label_width(name, &legend.text, px_per_point, res);
    let names: Vec<_> = names.collect();
    let mut widths: Vec<_> = names.iter().map(|name| key + gap + text_width(name)).collect();
    let name_limit = (w - 12.0 * px_per_point - key - gap).max(1.0);
    let wrapped = if widths.iter().any(|width| width - key - gap > name_limit) {
        let wrapped: Vec<_> = names.iter().map(|name| wrap_word_pie_label(name, name_limit, &legend.text, px_per_point, res)).collect();
        for (width, name) in widths.iter_mut().zip(&wrapped) {
            *width = key + gap + name.lines().map(text_width).fold(0.0, f32::max);
        }
        Some(wrapped)
    } else {
        None
    };
    word_pie_legend_grid(&widths, (w, h), size, entry_gap, wrapped)
}

fn pie_legend_color(series: &Series, index: usize, fill: &Fill, implicit_view: bool) -> Option<Hsla> {
    // WPS lights a solid legend swatch with a 3D contour even if the pie
    // has no camera and the solid slice itself stays unlit.
    if implicit_view && let Fill::Solid(color) = fill {
        let point_shape = series.point_shapes_3d.iter().find(|(point, _)| *point == index).map(|(_, shape)| shape);
        let flat = point_shape.and_then(|shape| shape.flat_material).or(series.shape_3d.flat_material).unwrap_or(false);
        if !flat && pie_slice_has_contour(series, index, point_shape) {
            return Some(hsla(word_pie_top_light(*color)));
        }
    }
    background_color(fill)
}

fn word_legend_swatch(fill: &Fill, color: Option<Hsla>, stroke: Option<&Stroke>, slot: (f32, f32), width: f32, px_per_point: f32, res: &Resources) -> Div {
    let top = (slot.1 - width) / 2.0;
    let scale = px_per_point / EMU_PER_POINT as f32;
    let face = div().absolute().left_0().top(px(top)).size(px(width));
    let face = match fill {
        Fill::Linear { .. } | Fill::Path { .. } | Fill::TileLinear { .. } => face.child(chart_gradient_fill(fill, width, width)),
        Fill::Image(_) | Fill::TileImage { .. } | Fill::Blip(_) => {
            face.child(chart_picture_fill(fill, Area { x: 0.0, y: 0.0, w: width, h: width }, scale, res))
        }
        Fill::Pattern { .. } => {
            let patterned = fill.clone();
            let base = face.when_some(background(fill), |d, bg| d.bg(bg));
            base.child(canvas(
                |_, _, _| {},
                move |bounds, _, window, _| {
                    let outline = [bounds.origin, bounds.top_right(), bounds.bottom_right(), bounds.bottom_left()];
                    paint_word_chart_pattern(window, &patterned, &outline, bounds.origin, scale);
                },
            ).size_full())
        }
        _ => face.when_some(color, |d, color| d.bg(color)),
    };
    div().relative().flex_shrink_0().w(px(slot.0)).h(px(slot.1)).child(face).when_some(stroke, |key, stroke| {
        // The legend uses a continuous rectangle even for dashed or compound slice outlines.
        let thickness = word_chart_outline_width(stroke) as f32 * scale;
        let outset = if stroke.alignment == LineAlignment::Center { thickness / 2.0 } else { 0.0 };
        let outer = width + 2.0 * outset;
        let inset = thickness.min(outer / 2.0);
        let outline = div().absolute().left(px(-outset)).top(px(top - outset)).size(px(outer));
        key.child(match &stroke.fill {
            Some(fill) => {
                let inner = outer - inset;
                let ring = vec![
                    chart_gradient_rect(0.0, 0.0, outer, inset),
                    chart_gradient_rect(0.0, inner, outer, outer),
                    chart_gradient_rect(0.0, inset, inset, inner),
                    chart_gradient_rect(inner, inset, outer, inner),
                ];
                outline.child(chart_gradient_layer(fill, ring, outer, outer))
            }
            None => {
                let line_color = hsla(stroke.color);
                // A matching solid outline is lit along with the swatch face.
                let line_color = match fill {
                    Fill::Solid(base) if hsla(*base) == line_color => color.unwrap_or(line_color),
                    _ => line_color,
                };
                outline.border(px(inset)).border_color(line_color)
            }
        })
    })
}

fn word_line_table_legend(chart: &Chart, legend: &ibis_doc_model::Legend) -> bool {
    chart.word_layout && chart.data_table.is_some()
        && legend.layout.is_none() && legend.side == Side::Bottom
        && chart.groups.iter().all(|group| group.kind == ChartType::Line && group.three_d.is_none())
}

/// How many rows an automatic legend above or below stands in, and whether they are one column.
fn legend_layout(chart: &Chart, legend: &ibis_doc_model::Legend, w: f32, px_per_point: f32, res: &Resources) -> (usize, bool) {
    let names = legend_names(chart, legend);
    if names.len() <= 1 {
        return (1, false);
    }
    let size = legend.text.size as f32 / 100.0 * px_per_point;
    let has_line = chart.groups.iter().any(|g| g.kind == ChartType::Line);
    let excel_key = chart.excel_layout && has_line;
    let word_pie = chart.is_word_3d_pie();
    let (key, entry_gap) = if let Some((key, gap, entry_gap)) = word_point_line_legend_metrics(chart, legend, size) {
        (key + gap, entry_gap)
    } else if word_pie {
        let (key, gap, entry_gap) = word_pie_legend_metrics(size, px_per_point, true);
        (key + gap, entry_gap)
    } else {
        let key_gap = if word_line_table_legend(chart, legend) { 0.228 } else { 0.37 };
        let key = if excel_key { (19.4 + 2.6) * px_per_point } else { size * if has_line { 2.44 } else { 0.56 } + size * key_gap };
        (key, size * 0.5)
    };
    let widths: Vec<f32> = names.iter().map(|n| key + res.text_width(n, &chart_font(&legend.text, n, res), size)).collect();
    let total: f32 = widths.iter().sum::<f32>() + (names.len() - 1) as f32 * entry_gap;
    // PowerPoint's legend above or below the plot wraps when its row would pass the chart's padding (PCHT-00204: a row of 160 pt
    // in a chart 167 pt wide stands in a column; one of 130 pt stays a row).
    if power_point_legend_wraps(chart, legend) {
        let room = w - 2.0 * CHART_PADDING_PT * px_per_point;
        if total <= room {
            return (1, false);
        }
        let widest = widths.iter().cloned().fold(0.0, f32::max).max(1.0);
        let columns = ((room + size * 0.5) / (widest + size * 0.5)).floor().max(1.0) as usize;
        return (names.len().div_ceil(columns), columns == 1);
    }
    // As the grid is made in `legend_element`: only a row well past the box wraps.
    if total <= w * if word_pie { 1.0 } else { 1.15 } {
        return (1, false);
    }
    let widest = widths.iter().cloned().fold(0.0, f32::max).max(1.0);
    let columns = if excel_key { ((w * 0.9) / (widest + 4.9 * px_per_point)).floor().max(1.0) as usize } else { ((w * 1.0) / (widest + size * LEGEND_MIN_GAP)).floor().max(1.0) as usize };
    (names.len().div_ceil(columns), false)
}

/// The least room between two entries of a legend's grid, in ems of its text: the grid's columns are as many as fit with it
/// (the entries of a full row of equal columns touched, a name running into the next key).
const LEGEND_MIN_GAP: f32 = 0.3;

/// Line pitch of a legend's entries in a column, in ems of its text.
const LEGEND_ENTRY_PITCH: f32 = 1.85;

/// The box of a legend at a side that is laid out automatically: as wide as
/// its widest entry, its entries a line apart, centred down the chart
/// inside its padding (as Excel lays it out).
fn side_legend_area(chart: &Chart, legend: &ibis_doc_model::Legend, w: f32, h: f32, px_per_point: f32, res: &Resources) -> Area {
    let size = legend.text.size as f32 / 100.0 * px_per_point;
    let names = legend_names(chart, legend);
    let has_line = chart.groups.iter().any(|g| {
        g.kind == ChartType::Line
            || matches!(g.kind, ChartType::Radar { style: None | Some(ibis_doc_model::RadarStyle::Standard | ibis_doc_model::RadarStyle::Marker) })
    });
    let (key_w, key_gap) = if chart.is_word_3d_pie() {
        let (key, gap, _) = word_pie_legend_metrics(size, px_per_point, false);
        (key, gap)
    } else {
        (size * if has_line { 2.44 } else { 0.56 }, size * 0.37)
    };
    let widest = names.iter().map(|n| {
        let width = if chart.is_word_3d_pie() {
            word_pie_label_width(n, &legend.text, px_per_point, res)
        } else {
            res.text_width(n, &chart_font(&legend.text, n, res), size)
        };
        key_w + key_gap + width
    }).fold(0.0, f32::max);
    let lw = (widest + size * 0.5).min(w * 0.5);
    let lh = (names.len().max(1) as f32 * size * LEGEND_ENTRY_PITCH).min(h);
    let pad = CHART_PADDING_PT * px_per_point;
    let x = if legend.side == Side::Left { pad } else { w - pad - lw };
    Area { x, y: (h - lh) / 2.0, w: lw, h: lh }
}

fn legend_element(
    chart: &Chart, legend: &ibis_doc_model::Legend, w: f32, h: f32, px_per_point: f32,
    res: &Resources, word_pie: bool, picture_column_center: Option<f32>, plot_bottom: Option<f32>,
) -> (Div, Area) {
    // Pies list their slices; other charts their series.
    let round = chart.groups.iter().find(|g| is_round(g));
    let point_group = legend_point_group(chart, legend);
    let word_point_line = chart.word_layout && point_group.is_some_and(|group| group.kind == ChartType::Line);
    let word_doughnut = chart.word_layout
        && round.is_some_and(|group| matches!(group.kind, ChartType::Doughnut { .. }));
    let implicit_word_pie = word_pie && round.and_then(|group| group.three_d).is_some_and(|view| view.implicit);
    let surface = chart.groups.iter().find(|g| is_surface(g));
    // Each entry's name, colour and, for a line, its series (whose line and
    // markers the key shows).
    let entries: Vec<(String, Option<Hsla>, Option<(&Series, bool, usize)>, Option<(&Fill, Option<&Stroke>)>)> = if let Some(ChartEx::Treemap { nodes, .. } | ChartEx::Sunburst(nodes)) = &chart.ex {
        nodes.iter().map(|n| (n.name.clone(), Some(hsla(n.color)), None, None)).collect()
    } else if let Some(surf) = surface {
        let (min_val, max_val) = surface_min_max(surf);
        let count = 4;
        let step = (max_val - min_val) / count as f64;
        (0..count)
            .map(|k| {
                let low = min_val + k as f64 * step;
                let high = min_val + (k + 1) as f64 * step;
                let name = format!("{low:.0}-{high:.0}");
                let color = surface_band_color(k as f32 / (count - 1) as f32);
                (name, Some(color), None, None)
            })
            .collect()
    } else {
        let point_series = point_group.and_then(|g| g.series.first());
        match point_series {
            Some(series) if point_group.is_some_and(|g| g.kind == ChartType::Line) => series
                .categories
                .iter()
                .enumerate()
                .map(|(i, name)| {
                    let color = point_stroke(series, i).map(|stroke| hsla(stroke.color)).or_else(|| series_color(series));
                    (name.clone(), color, Some((series, false, if word_point_line { i } else { 0 })), None)
                })
                .collect(),
            Some(series) => series
                .categories
                .iter()
                .enumerate()
                .map(|(i, name)| {
                    let fill = point_fill(series, i);
                    let gradient = matches!(fill, Fill::Linear { .. } | Fill::Path { .. } | Fill::TileLinear { .. });
                    let stroke = (word_pie || word_doughnut && gradient).then(|| point_stroke(series, i)).flatten();
                    (name.clone(), pie_legend_color(series, i, fill, implicit_word_pie), None, Some((fill, stroke)))
                })
                .collect(),
            None => chart
                .groups
                .iter()
                // A series without any data has no entry (PowerPoint), unless
                // it has cells, all empty (Excel lists those).
                .flat_map(|g| {
                    let is_radar_line = matches!(g.kind, ChartType::Radar { style: None | Some(ibis_doc_model::RadarStyle::Standard | ibis_doc_model::RadarStyle::Marker) });
                    let is_radar_marker = matches!(g.kind, ChartType::Radar { style: Some(ibis_doc_model::RadarStyle::Marker) });
                    g.series.iter().filter(|s| listed(s)).map(move |s| {
                        let has_marker = s.marker.as_ref().is_some_and(|m| m.symbol != MarkerSymbol::None);
                        let line = g.kind == ChartType::Line
                            || (matches!(g.kind, ChartType::Scatter { .. }) && (s.stroke.is_some() || has_marker)) || is_radar_line;
                        (s, line, is_radar_marker)
                    })
                })
                .enumerate()
                .map(|(index, (s, line, is_radar_marker))| {
                    let color = if line {
                        s.stroke.as_ref().map(|st| hsla(st.color)).or_else(|| series_color(s)).or_else(|| s.marker.as_ref().and_then(|m| background_color(&m.fill)))
                    } else {
                        series_color(s)
                    };
                    let outline = match &s.fill {
                        Fill::Pattern { .. } if chart.word_layout => s.stroke.as_ref(),
                        _ => None,
                    };
                    (s.name.clone(), color, line.then_some((s, is_radar_marker, index)), (!line).then_some((&s.fill, outline)))
                })
                .chain(
                    // The trendlines follow the series: a dashed key (`usize::MAX` marks it).
                    chart.groups.iter().flat_map(|g| g.series.iter().filter(|s| listed(s))).filter_map(|s| {
                        let t = s.trendline.as_ref()?;
                        let color = t.stroke.as_ref().map(|st| hsla(st.color)).or_else(|| series_color(s));
                        Some((trendline_legend_name(s, t), color, Some((s, false, usize::MAX)), None))
                    }),
                )
                .collect(),
        }
    };
    let mut entries: Vec<_> = entries.into_iter().enumerate().filter(|(i, _)| !legend.hidden.contains(i)).map(|(_, e)| e).collect();
    let size = legend.text.size as f32 / 100.0 * px_per_point;
    let dense_line_grid = word_dense_line_legend_grid(chart, legend, (w, h), px_per_point, res);
    let word_auto = word_pie && legend.layout.is_none();
    let word_waterfall_top = is_word_waterfall(chart) && legend.layout.is_none() && legend.side == Side::Top;
    // Desktop WPS uses tighter spacing for a single automatic bottom row.
    let word_flat_bottom = chart.word_layout && !word_pie && legend.layout.is_none()
        && legend.side == Side::Bottom && legend.overlay != Some(true)
        && entries.iter().all(|(name, ..)| !name.contains('\n'))
        && legend_lines(chart, legend, w, px_per_point, res) == 1.0
        && chart.groups.iter().all(|group| {
            group.three_d.is_none() && matches!(group.kind,
                ChartType::Bar { .. } | ChartType::Line | ChartType::Area | ChartType::Scatter { .. })
        });
    let horizontal = matches!(legend.side, Side::Top | Side::Bottom);
    let horizontal_bars = chart.groups.iter().any(|group| matches!(group.kind, ChartType::Bar { horizontal: true, .. }));
    let word_bar_top = word_top_legend_category(chart, horizontal_bars).is_some()
        && legend_lines(chart, legend, w, px_per_point, res) == 1.0;
    let word_horizontal = word_auto && horizontal;
    let word_grid = if word_horizontal {
        measure_word_pie_legend_grid(entries.iter().map(|(name, ..)| name.as_str()), legend, (w, h), size, px_per_point, res)
    } else {
        None
    };
    // WPS fits automatic legends with a tighter row pitch.
    let word_manual_category_column = chart.word_layout && legend.layout.is_some() && !horizontal
        && legend_point_group(chart, legend).is_some_and(|g| matches!(g.kind, ChartType::Bar { .. }));
    let pitch = if word_auto {
        WORD_PIE_LEGEND_PITCH
    } else if picture_column_center.is_some() {
        1.6
    } else if word_manual_category_column {
        // WPS permits up to two text ems per category in a manual side legend.
        2.0
    } else {
        LEGEND_ENTRY_PITCH
    };
    let area = match legend.layout {
        Some(rect) => Area::of(rect, w, h),
        None => match legend.side {
            Side::Top | Side::Bottom if word_auto => {
                let row_height = size * pitch;
                let height = word_grid.as_ref().map_or(row_height, |grid| grid.row_height(size) * grid.rows as f32);
                // An automatic legend follows the chart edge and scales with its keys.
                let y = if legend.side == Side::Top {
                    let title_band = chart.title.as_ref().filter(|_| !chart.title_overlay).map_or(0.0, |title| {
                        let lines = wrapped_title_text(chart, title, w, px_per_point, res).lines().count().max(1) as f32;
                        let title_size = title.style.size as f32 / 100.0 * px_per_point;
                        // YaHei reserves a taller title line for the same point size.
                        let line_pitch = if word_chart_uses_yahei(&title.text, &title.style) { 1.31 } else { 1.21 };
                        8.5 * px_per_point + line_pitch * title_size * lines
                    });
                    title_band + 5.625 * px_per_point + 0.925 * size - row_height / 2.0
                } else {
                    let yahei = entries.iter().any(|(name, ..)| !name.is_empty() && word_chart_uses_yahei(name, &legend.text));
                    let inset = if yahei { 1.0 } else { 0.925 };
                    h - (6.5 * px_per_point + inset * size) + row_height / 2.0 - height
                };
                Area { x: 0.0, y, w, h: height }
            }
            // Under the title, when the chart has one at the top.
            Side::Top => match chart.title.as_ref().filter(|title| {
                title.at.is_none() || (chart.word_layout && !chart.title_overlay
                    && title.at.is_some_and(|(_, y)| y < 25_000))
            }) {
                Some(title) => {
                    let wrapped;
                    let text = if chart.word_layout {
                        wrapped = wrapped_title_text(chart, title, w, px_per_point, res);
                        wrapped.as_str()
                    } else {
                        &title.text
                    };
                    let lines = text.lines().count().max(1) as f32;
                    // A Word bar legend gets a separate gap below the title.
                    let clearance = if word_waterfall_top { size * 0.5 } else if word_bar_top { size * 0.43 } else { 0.0 };
                    let natural_bottom = CHART_PADDING_PT * px_per_point + label_line(text, &title.style, px_per_point, res) * lines;
                    let title_bottom = if title.at.is_some() {
                        title_label(chart, w, h, px_per_point, res)
                            .map_or(natural_bottom, |label| label_bounds(&label, px_per_point, res).bottom())
                    } else {
                        natural_bottom
                    };
                    let top = title_bottom + clearance;
                    Area { x: 0.0, y: top, w, h: size * (1.5 * legend_lines(chart, legend, w, px_per_point, res) + 1.0) }
                }
                None => Area { x: 0.0, y: 0.0, w, h: h * 0.1 },
            },
            Side::Left | Side::Right => {
                let mut area = side_legend_area(chart, legend, w, h, px_per_point, res);
                if word_auto {
                    let title_band = chart.title.as_ref().filter(|_| !chart.title_overlay).map_or(0.0, |title| {
                        1.3 * title.style.size as f32 / 100.0 * px_per_point * title.text.lines().count().max(1) as f32
                    });
                    area.y += title_band / 2.0;
                }
                if let Some(center) = picture_column_center {
                    area.y = center + size * 0.25 - area.h / 2.0;
                }
                area
            }
            // A line and a half high, the chart's padding above its bottom.
            Side::Bottom => {
                let line = size * 1.5 * legend_lines(chart, legend, w, px_per_point, res);
                // Native automatic pie/doughnut legend keys sit about 0.83pt higher
                // at 8pt text, in both presentation and spreadsheet frames.
                let lift = if word_flat_bottom || chart.groups.iter().all(|g| matches!(g.kind, ChartType::Pie { .. }))
                    || chart.groups.iter().all(|g| matches!(g.kind, ChartType::Doughnut { .. }))
                    || chart.groups.iter().all(|g| matches!(g.kind, ChartType::OfPie { .. })) { size * 0.1 } else { 0.0 };
                Area { x: 0.0, y: h - CHART_PADDING_PT * px_per_point - line - lift, w, h: line }
            }
        },
    };
    // A legend at a side lists stacked series from the top of the stack
    // down, as they appear in the chart.
    let stacks_up = chart.groups.iter().any(|g| {
        matches!(g.grouping, Grouping::Stacked | Grouping::PercentStacked) && !matches!(g.kind, ChartType::Bar { horizontal: true, .. })
    });
    if round.is_none() && stacks_up && matches!(legend.side, Side::Left | Side::Right) {
        entries.reverse();
    }
    // Clustered horizontal bars list their series from the top bar down,
    // as they appear (the first series is the bottom one), wherever the
    // legend is (measured on the coverage suite PCHT).
    let clustered_bars = chart.groups.iter().any(|g| g.grouping == Grouping::Standard && matches!(g.kind, ChartType::Bar { horizontal: true, .. }));
    if round.is_none() && clustered_bars && !reversed_category_axis(chart) {
        entries.reverse();
    }
    let visible = entries.len().max(1) as f32;
    // Measured against PowerPoint: a bar's key is a square 0.56 of the text
    // size; when the chart has a line, every key is as wide as a line's,
    // 2.44 of the text size.
    let has_line = entries.iter().any(|e| e.2.is_some());
    // Excel's line key is a fixed 19.4 pt long whatever the text size
    // (measured on a private workbook's legend at 10 pt: 19.2 pt, and the
    // coverage suite XCHT at 8 pt: 19.5 pt), PowerPoint's 2.44 of the size.
    let excel_key = chart.excel_layout && has_line;
    // Existing native Pie/Doughnut legend vectors put the key-to-text gap
    // at about 0.228em in automatic bottom rows (PCHT/XCHT, 8pt Calibri).
    let word_line_table_legend = word_line_table_legend(chart, legend);
    let tight_key = word_line_table_legend
        || legend.layout.is_none() && horizontal && legend.side == Side::Bottom && chart.groups.iter().all(is_round);
    // Between entries: a legend laid out automatically keeps them close,
    // about half its text size apart (PowerPoint and Excel, measured on the
    // coverage suites PCHT and XCHT); one given its own box spreads them
    // wider (1.75 sizes: decks with legends placed by hand).
    let key_height = if word_waterfall_top {
        let unit = WORD_CHART_EMU_PER_PIXEL as f32 * px_per_point / EMU_PER_POINT as f32;
        (size * 0.75 / unit).round().max(1.0) * unit
    } else if word_bar_top {
        size * 0.65
    } else if !word_flat_bottom && picture_column_center.is_none() {
        size * 0.56
    } else if chart.groups.iter().any(|group| group.kind == ChartType::Area) {
        size * 0.82
    } else {
        size * 0.65
    };
    let point_line_metrics = word_point_line_legend_metrics(chart, legend, size);
    let wrapped_top_line = chart.word_layout && has_line && legend.side == Side::Top && legend.layout.is_none()
        && entries.iter().any(|(name, ..)| {
            res.text_width(name, &chart_font(&legend.text, name, res), size) + 2.81 * size
                > w - 2.0 * CHART_PADDING_PT * px_per_point + 2.0
        });
    let (key_w, key_gap, entry_gap) = if let Some(metrics) = point_line_metrics {
        metrics
    } else if word_pie {
        let (key, gap, auto_gap) = word_pie_legend_metrics(size, px_per_point, word_auto && horizontal);
        (key, gap, if word_auto { auto_gap } else { size * 1.75 })
    } else if word_waterfall_top || picture_column_center.is_some() {
        (key_height, size / 3.0, size * 0.32)
    } else if word_bar_top {
        (key_height, size * 0.34, size * 0.27)
    } else if wrapped_top_line {
        (size * 2.0, size * 0.12, size * 0.56)
    } else if word_flat_bottom {
        let key = if has_line { size * 2.44 } else { key_height };
        (key, size * 0.228, size * if has_line { 0.19 } else { 0.48 })
    } else {
        let key_w = if excel_key { 19.4 * px_per_point } else { size * if has_line { 2.44 } else { 0.56 } };
        let key_gap = if excel_key { 2.6 * px_per_point } else { size * if tight_key { 0.228 } else { 0.37 } };
        let entry_gap = size * if legend.layout.is_some() { 1.75 } else { 0.56 };
        (key_w, key_gap, entry_gap)
    };
    let min_gap = if point_line_metrics.is_some() || word_auto || word_flat_bottom || word_waterfall_top || word_bar_top { entry_gap } else { size * 0.5 };
    let widest = entries.iter().map(|(name, _, _, _)| key_w + key_gap + text_width(name, &legend.text, px_per_point)).fold(0.0, f32::max);
    // Entries stack when the legend is at a side (unless its box is wide
    // enough for them in a row), or when a row of the widest entry does
    // not fit the box.
    // Measured in the legend's font: whether the entries fit in a row.
    let measured = |name: &str| {
        if word_pie {
            word_pie_label_width(name, &legend.text, px_per_point, res)
        } else {
            res.text_width(name, &chart_font(&legend.text, name, res), size)
        }
    };
    let total: f32 = entries.iter().map(|(name, _, _, _)| key_w + key_gap + measured(name)).sum();
    let pp_wrap = power_point_legend_wraps(chart, legend);
    let fits_row = total.min(visible * widest) + (visible - 1.0) * entry_gap <= if pp_wrap { area.w - 2.0 * CHART_PADDING_PT * px_per_point } else { area.w };
    // A row narrows its gaps to stay within the box, down to half a size.
    let entry_gap = if visible > 1.0 { entry_gap.min((area.w - total) / (visible - 1.0)).max(min_gap) } else { entry_gap };
    // Two entries' widths side by side (with 5 % to spare: the substitute
    // fonts here run a little wider than Office's): a grid rather than one
    // column.
    let two_fit = 2.0 * entries.iter().map(|(name, _, _, _)| key_w + key_gap + measured(name)).fold(0.0, f32::max) <= area.w * 1.05;
    let column = match legend.layout {
        Some(_) if matches!(legend.side, Side::Left | Side::Right) => !two_fit || area.w < w * 0.45,
        Some(_) => !fits_row && !two_fit && area.h >= visible * size * 1.2,
        // A row past the chart's padding stands in a column when only one entry's width fits across (PCHT-00204).
        None => !horizontal || (!word_horizontal && pp_wrap && !fits_row && visible > 1.0 && 2.0 * widest + entry_gap > area.w - 2.0 * CHART_PADDING_PT * px_per_point),
    };
    // Entries in a row that do not fit it wrap into a grid of equal
    // columns, as many as fit (Excel's bottom legend of eight series).
    let measured_widest = entries.iter().map(|(name, _, _, _)| key_w + key_gap + measured(name)).fold(0.0, f32::max);
    // Only a row well past the box wraps: one a little over it (as the
    // substitute fonts here make it) stays a row with its gaps narrowed.
    let row_least = total + (visible - 1.0) * min_gap;
    let row_width = total + (visible - 1.0) * entry_gap;
    let center_x = area.x + area.w / 2.0;
    let word_manual_grid = chart.word_layout && horizontal && legend.layout.is_some()
        && !column && visible > 1.0 && row_width > 2.0 * center_x.min(w - center_x) + 2.0;
    let word_auto_grid = chart.word_layout && horizontal && legend.layout.is_none() && !word_horizontal
        && !column && visible > 1.0 && row_least > area.w + 2.0;
    let grid = dense_line_grid.is_some() || word_grid.is_some() || word_auto_grid || word_manual_grid
        || (!word_horizontal && !column && !fits_row && visible > 1.0 && row_least > area.w * if word_auto { 1.0 } else { 1.15 });
    // As many columns as the widest entry allows, and at least as many as
    // the box's height needs (its rows a line and a half apart); the box's
    // width shared between them.
    // Excel's grid is as wide as its entries (4.9 pt between them) and
    // centred, in at most 90 % of the chart (a private workbook's legend of
    // 55 entries: 7 columns of 58.5 pt on a chart about 505 pt wide).
    let by_width = if excel_key { ((area.w * 0.9) / (measured_widest + 4.9 * px_per_point).max(1.0)).floor().max(1.0) } else { ((area.w * 1.0) / (measured_widest + size * LEGEND_MIN_GAP).max(1.0)).floor().max(1.0) };
    let rows_fit = (area.h / (size * 1.2)).floor().max(1.0);
    // A wrapped automatic legend has aligned columns but occupies only
    // the space its contents need. Keep a margin on both sides of the block.
    let doughnut_columns = round.is_some_and(|group| matches!(group.kind, ChartType::Doughnut { .. }));
    let line_bottom_grid = legend.side == Side::Bottom
        && chart.groups.iter().all(|group| group.kind == ChartType::Line && group.three_d.is_none());
    let compact_columns = dense_line_grid.as_ref().map(|(columns, _)| columns.clone()).or_else(|| {
        (word_auto_grid && (round.is_none() || doughnut_columns)
        && (chart.plot_area.is_none() || line_bottom_grid)
        && entries.iter().all(|(name, ..)| !name.is_empty())).then(|| {
        let widths: Vec<_> = entries.iter().map(|(name, ..)| key_w + key_gap + measured(name)).collect();
        let preferred_width = area.w * 0.72;
        // The separate data table already repeats the legend keys, so its
        // bottom legend uses closer columns without changing the row pitch.
        let column_gap = size * if word_line_table_legend { 0.35 } else { 0.85 };
        let max_columns = by_width.min(visible) as usize;
        // Keep the existing row count around a ring so the slices and
        // outside labels retain their vertical clearance.
        let min_columns = if doughnut_columns { max_columns } else { max_columns.min(2) };
        (min_columns..=max_columns).rev().find_map(|count| {
            let height = widths.len().div_ceil(count) as f32 * size * 1.5;
            if height > h * 0.45 {
                return None;
            }
            let mut columns = vec![0.0_f32; count];
            for (index, &width) in widths.iter().enumerate() {
                let column = &mut columns[index % count];
                *column = column.max(width);
            }
            for col in &mut columns[..count - 1] {
                *col += column_gap;
            }
            // A pair of columns can use the available width when it keeps
            // the legend from becoming a tall single column.
            let limit = if count == min_columns {
                area.w - 2.0 * px_per_point
            } else if widths.len() >= 5 && count == widths.len().div_ceil(2) {
                // Only widen for two balanced rows, never for a sparse tail.
                area.w * 0.90
            } else {
                preferred_width
            };
            if doughnut_columns {
                // On a ring, match the regular pitch between swatches even
                // when their text widths vary markedly across columns.
                let pitch = measured_widest + column_gap;
                // In a wide grid, retain the final text slot to center the
                // regular column pitch. A short pair centers its contents.
                let last = if count >= 3 { measured_widest } else { columns[count - 1] };
                if pitch * (count - 1) as f32 + last <= limit {
                    columns[..count - 1].fill(pitch);
                    columns[count - 1] = last;
                }
            } else if line_bottom_grid && chart.plot_area.is_some() && count >= 2 {
                // Keep the automatic legend's keys on a regular pitch even
                // when the neighbouring plot has a manual rectangle.
                let pitch = measured_widest + size * 0.25;
                if pitch * count as f32 <= limit {
                    columns.fill(pitch);
                }
            }
            let width = columns.iter().sum::<f32>();
            (width <= limit).then_some(columns)
        })
    }).flatten() });
    let grid_columns = word_grid.as_ref().map_or_else(|| {
        let columns = if word_auto_grid || word_manual_grid { by_width } else { by_width.max((visible / rows_fit).ceil()) };
        compact_columns.as_ref().map_or(columns.min(visible) as usize, Vec::len)
    }, |grid| grid.columns);
    // (A hair under the share, so rounding does not wrap the last column.)
    let grid_width = word_grid.as_ref().map_or_else(
        || if excel_key { measured_widest + 4.9 * px_per_point } else { area.w / grid_columns as f32 - 0.5 },
        |grid| grid.column_pitch,
    );
    let column_height = match legend.layout {
        Some(_) => (area.h / visible).clamp(size * 0.95, size * pitch),
        None => size * pitch,
    };
    let column_height = if chart.word_layout && !horizontal && column {
        column_height.min((h / visible).max(size * CHART_TEXT_LINE_HEIGHT))
    } else {
        column_height
    };
    // A horizontal Word legend can have an item that cannot fit even in
    // a full-width row. Giving such an item a normal grid cell lets its
    // text run out of the chart. Fit these entries in a column instead.
    let inset = CHART_PADDING_PT * px_per_point;
    let frame_width = w - 2.0 * inset;
    let ring_column_gap = key_gap + size / 6.0;
    let bounded_column = if chart.word_layout && horizontal && word_grid.is_none()
        && frame_width > key_w + key_gap + size
        && (measured_widest > frame_width + 2.0 || (word_manual_grid && measured_widest > w - 2.0))
    {
        let ring_column = if doughnut_columns && legend.side == Side::Bottom && legend.layout.is_none()
            && legend.overlay != Some(true)
            && let Some(plot_bottom) = plot_bottom
        {
            let left = (0.054 * w).max(inset);
            let width = w - left - inset;
            let room = width - key_w - ring_column_gap;
            let names: Vec<_> = entries.iter().map(|(name, ..)| wrap_measured_text(name, room, measured)).collect();
            // Reserve a uniform slot for every entry, including wrapped lines.
            let lines = names.iter().map(|name| name.lines().count()).max().unwrap_or(1) as f32;
            let row_height = size * 2.75_f32.max(CHART_TEXT_LINE_HEIGHT * lines);
            let height = row_height * names.len() as f32;
            // The roomier column is anchored slightly lower than a compact row.
            let y = (area.bottom() + size / 6.0).min(h - inset / 2.0) - height;
            (room >= size && y >= plot_bottom + 0.25 * size)
                .then_some((Area { x: left, y, w: width, h: height }, names, Some(row_height)))
        } else {
            None
        };
        let room = frame_width - key_w - key_gap;
        ring_column.or_else(|| {
            let wrap = |room| entries.iter().map(|(name, ..)| wrap_measured_text(name, room, measured)).collect::<Vec<_>>();
            let mut names = wrap(room);
            let mut side_inset = inset;
            if legend.side == Side::Top && legend.layout.is_none() && has_line {
                // An automatic top legend can use the side margins when doing so
                // removes a wrapped line and gives that space back to the plot.
                let compact_inset = px_per_point.min(inset);
                let compact = wrap(w - 2.0 * compact_inset - key_w - key_gap);
                let lines = |names: &[String]| names.iter().map(|name| name.lines().count()).sum::<usize>();
                if lines(&compact) < lines(&names) {
                    names = compact;
                    side_inset = compact_inset;
                }
            }
            let height: f32 = names.iter()
                .map(|name| column_height.max(size * CHART_TEXT_LINE_HEIGHT * name.lines().count().max(1) as f32))
                .sum();
            (height <= h - 2.0 * inset).then(|| {
                let y = if legend.side == Side::Bottom { area.bottom() - height } else { area.y };
                (Area { x: side_inset, y: y.clamp(inset, h - inset - height), w: w - 2.0 * side_inset, h: height }, names, None)
            })
        })
    } else {
        None
    };
    let bounded = bounded_column.is_some();
    let area = if (word_auto_grid || word_manual_grid) && !bounded {
        // Keep the edge anchor while giving the width-constrained rows space.
        let rows = (visible / grid_columns as f32).ceil();
        let compact_height = compact_columns.is_some() && !doughnut_columns;
        let height = if dense_line_grid.is_some() {
            area.h
        } else if compact_height { rows * size * 1.5 } else { area.h.max(rows * size * 1.5).min(h - inset) };
        let y = if legend.side == Side::Bottom {
            area.bottom() - height
        } else if compact_columns.is_some() {
            area.y.max(inset)
        } else {
            area.y
        };
        Area { y: y.clamp(0.0, (h - height).max(0.0)), h: height, ..area }
    } else {
        area
    };
    let area = bounded_column.as_ref().map_or(area, |(area, _, _)| *area);
    let fixed_row_height = bounded_column.as_ref().and_then(|(_, _, height)| *height);
    let key_gap = if fixed_row_height.is_some() { ring_column_gap } else { key_gap };
    let wrapped_row_height = |name: &str| fixed_row_height.unwrap_or_else(|| {
        column_height.max(size * CHART_TEXT_LINE_HEIGHT * name.lines().count().max(1) as f32)
    });
    let column = column || bounded;
    let grid = grid && !bounded;
    let item_count = word_grid.as_ref().map_or(entries.len(), |grid| grid.columns * grid.rows);
    let max_legend_text = area.w - key_w - key_gap - size * 0.5;
    let wrapped_names = if let Some((_, names, _)) = bounded_column {
        Some(names)
    } else if chart.word_layout && !horizontal && column && max_legend_text >= size
        && entries.iter().any(|(name, ..)| measured(name) > max_legend_text + 1.0)
    {
        let names: Vec<_> = entries.iter().map(|(name, ..)| wrap_measured_text(name, max_legend_text, measured)).collect();
        let block_height: f32 = names.iter().map(|name| wrapped_row_height(name)).sum();
        let center = area.y + area.h / 2.0;
        let available_height = 2.0 * center.min(h - center);
        (block_height <= available_height).then_some(names)
    } else {
        None
    };
    let wrapped_side = wrapped_names.is_some();
    // The flex block is centered in the requested box, even if its
    // measured content extends beyond that box.
    let (block_width, block_height) = if let Some(names) = &wrapped_names {
        let width = names.iter().flat_map(|name| name.lines()).map(measured).fold(0.0, f32::max);
        let height = names.iter().map(|name| wrapped_row_height(name)).sum();
        (key_w + key_gap + width, height)
    } else if let Some(grid) = &word_grid {
        (grid.width, grid.row_height(size) * grid.rows as f32)
    } else if grid {
        let rows = (visible / grid_columns as f32).ceil();
        let width = compact_columns.as_ref().map_or_else(
            || grid_width * (grid_columns - 1) as f32 + grid_width.max(measured_widest),
            |columns| columns.iter().sum(),
        );
        let height = if dense_line_grid.is_some() { area.h } else { area.h.max(rows * size * CHART_TEXT_LINE_HEIGHT) };
        (width, height)
    } else if column {
        (measured_widest, visible * column_height.max(size * CHART_TEXT_LINE_HEIGHT))
    } else {
        (row_width, size * CHART_TEXT_LINE_HEIGHT)
    };
    let area = if chart.word_layout && !wrapped_side {
        let fit_center = |center: f32, block: f32, frame: f32| {
            let half = block.min(frame) / 2.0;
            if center < half - 1.0 || center > frame - half + 1.0 {
                center.clamp(half, (frame - half).max(half))
            } else {
                center
            }
        };
        Area {
            x: fit_center(area.x + area.w / 2.0, block_width, w) - area.w / 2.0,
            y: fit_center(area.y + area.h / 2.0, block_height, h) - area.h / 2.0,
            ..area
        }
    } else {
        area
    };
    let items = entries.into_iter().take(item_count).enumerate().filter_map(|(index, (name, color, line, key_style))| {
        let swatch = match line {
            // A line's key is its line, as thick as the series', with its
            // marker in the middle at the marker's size.
            // A trendline's key: its dashes.
            Some((series, _, usize::MAX)) => {
                let thickness = series.trendline.as_ref().and_then(|t| t.stroke.as_ref()).map_or(1.5, |st| st.width as f32 * px_per_point / EMU_PER_POINT as f32).max(0.5);
                let dashes = (0..3).map(|k| {
                    let step = key_w / 3.0;
                    div().absolute().left(px(step * k as f32)).w(px(step * 0.62)).top(px(size * 0.5 - thickness / 2.0)).h(px(thickness)).when_some(color, |d, c| d.bg(c))
                });
                div().relative().flex_shrink_0().w(px(key_w)).h(px(size)).children(dashes)
            }
            Some((series, is_radar_marker, index)) => {
                let stroke = if word_point_line { point_stroke(series, index) } else { series.stroke.as_ref() };
                let thickness = stroke.map_or(1.0, |st| st.width as f32 * px_per_point / EMU_PER_POINT as f32).max(0.5);
                let has_marker = series.marker.as_ref().is_some_and(|m| m.symbol != MarkerSymbol::None) || is_radar_marker;
                let marker = if has_marker {
                    let symbol = series.marker.as_ref().map_or(MarkerSymbol::Circle, |m| m.symbol);
                    let d = series.marker.as_ref().map_or(size * 0.5, |m| (m.size as f32 * px_per_point).min(size * 0.6));
                    let fill = series.marker.as_ref().and_then(|m| {
                        background_color(if word_point_line { marker_fill(series, index, m) } else { &m.fill })
                    }).or(color);
                    // The shapes a box cannot show (a diamond, a triangle, strokes) are painted.
                    let plain = series.marker.as_ref().is_none_or(|m| {
                        matches!(m.source.as_ref().and_then(|s| s.symbol), None | Some(ibis_doc_model::MarkerSourceSymbol::Circle | ibis_doc_model::MarkerSourceSymbol::Square))
                            && matches!(m.symbol, MarkerSymbol::Circle | MarkerSymbol::Square | MarkerSymbol::None)
                    });
                    if plain {
                        Some(
                            div()
                                .absolute()
                                .left(px(key_w / 2.0 - d / 2.0))
                                .top(px(size * 0.5 - d / 2.0))
                                .size(px(d))
                                .when(symbol == MarkerSymbol::Circle || symbol == MarkerSymbol::None, |d| d.rounded_full())
                                .when_some(fill, |d, c| d.bg(c)),
                        )
                    } else {
                        let marker = series.marker.clone().unwrap_or(ibis_doc_model::Marker { source: None, symbol: MarkerSymbol::Circle, size: 5, fill: Fill::None, edge: None });
                        let marks = match fill {
                            Some(c) => marker_marks(&marker, index, d / 2.0, d / 2.0, d / 2.0, c, Some(c.into()), px_per_point),
                            None => Vec::new(),
                        };
                        Some(marks_canvas(marks).absolute().left(px(key_w / 2.0 - d / 2.0)).top(px(size * 0.5 - d / 2.0)).size(px(d)))
                    }
                } else {
                    None
                };
                div()
                    .relative()
                    .flex_shrink_0()
                    .w(px(key_w))
                    .h(px(size))
                    .children((stroke.is_some() || !has_marker).then(|| key_line(stroke, key_w, size, thickness, color)).into_iter().flatten())
                    .children(marker)
            }
            None => match key_style {
                Some((fill, stroke)) if word_pie => word_legend_swatch(fill, color, stroke, (key_w, key_w), size * 0.65, px_per_point, res),
                Some((fill @ (Fill::Linear { .. } | Fill::Path { .. } | Fill::TileLinear { .. }), stroke)) if word_doughnut => {
                    word_legend_swatch(fill, color, stroke, (key_w, key_height), key_height, px_per_point, res)
                }
                Some((fill @ Fill::Pattern { .. }, stroke)) if chart.word_layout => {
                    word_legend_swatch(fill, color, stroke, (key_w, key_height), key_height, px_per_point, res)
                }
                Some((fill @ Fill::Path { .. }, _)) if chart.word_layout => {
                    div().relative().flex_shrink_0().w(px(key_w)).h(px(key_height))
                        .child(chart_gradient_fill(fill, key_w, key_height))
                }
                Some((fill, _)) if fill.media().is_some() => {
                    let h = key_height;
                    let area = Area { x: 0.0, y: 0.0, w: key_w, h };
                    let scale = px_per_point / EMU_PER_POINT as f32;
                    div().relative().flex_shrink_0().w(px(key_w)).h(px(h))
                        .child(chart_picture_fill(fill, area, scale, res))
                }
                _ => div().flex_shrink_0().w(px(key_w)).h(px(key_height))
                    .when_some(color, |d, c| d.bg(c))
                    .when_some(key_style.and_then(|(fill, _)| dots_background(fill)), |d, bg| d.bg(bg)),
            },
        };
        let name = word_grid.as_ref().and_then(|grid| grid.wrapped_names.as_ref())
            .and_then(|names| names.get(index)).map_or(name.as_str(), String::as_str);
        let name = wrapped_names.as_ref().and_then(|names| names.get(index)).map_or(name, String::as_str);
        let text = text_div(name, &legend.text, px_per_point, res, word_pie, false)?;
        // WPS places YaHei text closer to the key in an automatic top row.
        // Keep the measured columns and swatch positions while moving the ink.
        let text = text.when(word_horizontal && legend.side == Side::Top && word_chart_uses_yahei(name, &legend.text), |text| {
            let grid = WORD_CHART_EMU_PER_PIXEL as f32 / EMU_PER_POINT as f32;
            text.relative().left(px(-grid * px_per_point))
        });
        let entry = div().flex().gap(px(key_gap));
        let entry = if let Some(grid) = word_grid.as_ref().filter(|grid| grid.extra_row_height > 0.0) {
            // Align each key with the first line even when this row has spare height.
            entry.items_start().h(px(grid.row_height(size)))
                .child(swatch.mt(px((size * pitch - key_w) / 2.0)))
                .child(text.mt(px(size * (pitch - CHART_TEXT_LINE_HEIGHT) / 2.0)))
        } else if wrapped_side {
            entry.items_start().child(swatch.mt(px((size * CHART_TEXT_LINE_HEIGHT - key_height).max(0.0) / 2.0))).child(text)
        } else {
            entry.items_center().child(swatch).child(text)
        };
        // A grid gives every entry the widest one's width.
        let entry = if grid {
            let width = compact_columns.as_ref().map_or(grid_width, |columns| columns[index % columns.len()]);
            entry.flex_shrink_0().min_w_0().w(px(width))
        } else {
            entry
        };
        // A column divides the box's height evenly between its entries.
        let height = if wrapped_side {
            wrapped_row_height(name)
        } else {
            column_height
        };
        Some(if column { entry.when(wrapped_side, |d| d.flex_shrink_0()).h(px(height)) } else { entry })
    });
    // The entries form a block centred in the legend's box; in a column
    // they are left-aligned with each other.
    let block = if grid {
        // Rows of the grid, each as many entries as it has columns.
        let items: Vec<_> = items.collect();
        let per_row = grid_columns.max(1);
        let mut rows = Vec::new();
        let mut items = items.into_iter().peekable();
        let row_count = word_grid.as_ref().map_or_else(|| (visible / per_row as f32).ceil().max(1.0), |grid| grid.rows as f32);
        // The rows share the box's height evenly, as a column's entries do.
        let row_h = if let Some((_, rows)) = dense_line_grid {
            area.h / rows as f32
        } else {
            (area.h / row_count).max(size * CHART_TEXT_LINE_HEIGHT)
        };
        while items.peek().is_some() {
            rows.push(div().flex().flex_row().items_center().h(px(row_h)).children(items.by_ref().take(per_row).collect::<Vec<_>>()));
        }
        div().flex().flex_col().items_start()
            .when_some(word_grid, |d, grid| d.w(px(grid.width)).flex_shrink_0())
            .when(compact_columns.is_some(), |d| d.w(px(block_width)).flex_shrink_0())
            .children(rows)
    } else {
        div()
            .flex()
            .when(column, |d| d.flex_col().items_start())
            .when(!column, |d| d.gap(px(entry_gap)))
            // A row stays one row, spreading past the box evenly if it must.
            .when(!column, |d| d.flex_row().flex_shrink_0().justify_center().items_center())
            .children(items)
    };
    let center_block = fixed_row_height.is_none() && !(bounded && wrapped_top_line);
    let bounds = Area {
        x: if center_block { area.x + (area.w - block_width) / 2.0 } else { area.x },
        y: area.y + (area.h - block_height) / 2.0,
        w: block_width,
        h: block_height,
    };
    let element = div()
        .absolute()
        .left(px(area.x))
        .top(px(area.y))
        .w(px(area.w))
        .h(px(area.h))
        .flex()
        .when(center_block, |d| d.justify_center())
        .items_center()
        .child(block);
    (element, bounds)
}

/// The room a treemap or sunburst has: the chart less its title and legend.
fn tree_plot(chart: &Chart, w: f32, h: f32, px_per_point: f32, res: &Resources) -> Area {
    let pad = CHART_PADDING_PT * px_per_point;
    let mut top = pad;
    let mut bottom = pad;
    if let Some(title) = chart.title.as_ref().filter(|t| t.at.is_none() && !chart.title_overlay) {
        // (Excel leaves about 5 pt more under a treemap's or sunburst's title than a plain chart does.)
        top += label_line(&title.text, &title.style, px_per_point, res) * title.text.lines().count().max(1) as f32 + pad * 0.5 + 5.0 * px_per_point;
    }
    if let Some(legend) = &chart.legend {
        let size = legend.text.size as f32 / 100.0 * px_per_point;
        // (And about 7 pt more round the legend; measured on test/editing/xlsx-chartex-treemap.pdf.)
        let band = size * 1.5 * legend_rows(chart, legend, w - 2.0 * pad, px_per_point, res) as f32 + size + 7.0 * px_per_point;
        if legend.side == Side::Bottom { bottom += band } else if legend.side == Side::Top { top += band }
    }
    Area { x: pad, y: top, w: (w - 2.0 * pad).max(1.0), h: (h - top - bottom).max(1.0) }
}

fn tree_text(color: u32, bold: bool, size_pt: f32) -> ChartText {
    ChartText { size: (size_pt * 100.0) as u32, bold, color: Some(ibis_doc_model::Color::opaque(ibis_doc_model::Rgb(color))), ..ChartText::default() }
}

/// The rectangles for `values` (largest first) filling (x, y, w, h), as Excel lays a treemap out: the list is cut
/// in two at its middle (the first half getting the larger share when the count is odd), the rectangle across its
/// longer side in proportion to the two halves' sums, and each half again the same way. (Read off the treemap Excel
/// drew in test/editing/xlsx-chartex-treemap.pdf: three groups of 3, 3 and 2 members; other shapes are not checked.)
// limit-ok: each level halves the list of values, so the depth is log2 of their count
fn split_tree(values: &[f64], x: f32, y: f32, w: f32, h: f32) -> Vec<(f32, f32, f32, f32)> {
    if values.len() <= 1 {
        return vec![(x, y, w.max(0.0), h.max(0.0)); values.len()];
    }
    let first = values.len().div_ceil(2);
    let (a, b) = values.split_at(first);
    let (sa, sb): (f64, f64) = (a.iter().sum(), b.iter().sum());
    let total = sa + sb;
    if total <= 0.0 {
        return vec![(x, y, 0.0, 0.0); values.len()];
    }
    let share = (sa / total) as f32;
    // (A rectangle that is about square is cut across: Excel cut a 115 x 115.3 one so.)
    let mut out = if w >= h * 0.98 {
        let wa = w * share;
        let mut left = split_tree(a, x, y, wa, h);
        left.extend(split_tree(b, x + wa, y, w - wa, h));
        left
    } else {
        let ha = h * share;
        let mut top = split_tree(a, x, y, w, ha);
        top.extend(split_tree(b, x, y + ha, w, h - ha));
        top
    };
    out.truncate(values.len());
    out
}

fn draw_treemap(nodes: &[ibis_doc_model::TreeNode], (overlapping, values, at_end): (bool, bool, bool), area: Area, px_per_point: f32, res: &Resources, marks: &mut Vec<Mark>, labels: &mut Vec<Label>) {
    #[allow(clippy::too_many_arguments)]
    fn place(nodes: &[ibis_doc_model::TreeNode], area: (f32, f32, f32, f32), opts: (bool, bool, bool), px_per_point: f32, res: &Resources, marks: &mut Vec<Mark>, labels: &mut Vec<Label>, level: usize) {
        // Levels of a hierarchy past MAX_TREE_LEVELS are not drawn (GitHub issues #350, #351).
        if level >= MAX_TREE_LEVELS {
            return;
        }
        let (overlapping, values, at_end) = opts;
        let mut order: Vec<&ibis_doc_model::TreeNode> = nodes.iter().collect();
        order.sort_by(|a, b| b.value.0.partial_cmp(&a.value.0).unwrap_or(std::cmp::Ordering::Equal));
        let sizes: Vec<f64> = order.iter().map(|n| n.value.0).collect();
        let rects = split_tree(&sizes, area.0, area.1, area.2, area.3);
        let white = hsla(ibis_doc_model::Color::opaque(ibis_doc_model::Rgb(0xFFFFFF)));
        let style = tree_text(0xFFFFFF, false, 9.0);
        for (node, (x, y, w, h)) in order.iter().zip(rects) {
            let color = hsla(node.color);
            marks.push(Mark::Fill(vec![(x, y), (x + w, y), (x + w, y + h), (x, y + h)], color.into()));
            marks.push(Mark::Stroke(vec![(x, y), (x + w, y), (x + w, y + h), (x, y + h), (x, y)], 1.0 * px_per_point * 0.75, white));
            let line = text_height(&style, px_per_point);
            let leaf = node.children.is_empty();
            let text = if leaf && values { format!("{} {}", node.name, general_number(node.value.0)) } else { node.name.clone() };
            // A banner (a band for the group's name above its members) or, overlapping, the name on the group's corner.
            let header = if leaf || overlapping { 0.0 } else { line + 3.0 * px_per_point };
            if w > text_width(&node.name, &style, px_per_point) + 6.0 * px_per_point && h > line + 2.0 * px_per_point {
                let label = if text_width(&text, &style, px_per_point) + 6.0 * px_per_point <= w { text } else { node.name.clone() };
                // The members' names stand at the bottom when asked to (`inEnd`); the groups' always at the top.
                let ly = if leaf && at_end && overlapping { y + h - 1.5 * px_per_point - line / 2.0 } else { y + 1.5 * px_per_point + line / 2.0 };
                labels.push(Label::plain(x + 3.0 * px_per_point, ly, label, style.clone(), Anchor::Start));
            }
            if !leaf {
                let inner = if overlapping { (x, y, w, h) } else { (x + 1.0 * px_per_point, y + header, (w - 2.0 * px_per_point).max(0.0), (h - header - 1.0 * px_per_point).max(0.0)) };
                place(&node.children, inner, opts, px_per_point, res, marks, labels, level + 1);
            }
        }
    }
    place(nodes, (area.x, area.y, area.w, area.h), (overlapping, values, at_end), px_per_point, res, marks, labels, 0);
}

fn general_number(v: f64) -> String {
    format_number(v, "General")
}

fn draw_sunburst(nodes: &[ibis_doc_model::TreeNode], area: Area, px_per_point: f32, _res: &Resources, marks: &mut Vec<Mark>, labels: &mut Vec<Label>) {
    fn depth(nodes: &[ibis_doc_model::TreeNode]) -> usize {
        nodes.iter().map(|n| 1 + depth(&n.children)).max().unwrap_or(0)
    }
    let levels = depth(nodes).max(1);
    let (cx, cy) = (area.x + area.w / 2.0, area.y + area.h / 2.0);
    let radius = (area.w.min(area.h) / 2.0 - 2.0 * px_per_point).max(1.0);
    // Excel leaves a hole in the middle (about a sixth of the radius).
    let hole = radius / 6.0;
    let ring = (radius - hole) / levels as f32;
    let white = hsla(ibis_doc_model::Color::opaque(ibis_doc_model::Rgb(0xFFFFFF)));
    let style = tree_text(0xFFFFFF, false, 8.0);
    #[allow(clippy::too_many_arguments)]
    fn arcs(nodes: &[ibis_doc_model::TreeNode], from: f32, span: f32, level: usize, c: (f32, f32), (ring, hole): (f32, f32), px_per_point: f32, white: Hsla, style: &ChartText, marks: &mut Vec<Mark>, labels: &mut Vec<Label>) {
        // Levels of a hierarchy past MAX_TREE_LEVELS are not drawn (GitHub issues #350, #351).
        if level >= MAX_TREE_LEVELS {
            return;
        }
        let total: f64 = nodes.iter().map(|n| n.value.0).sum();
        if total <= 0.0 {
            return;
        }
        // The largest first, clockwise from the top.
        let mut order: Vec<&ibis_doc_model::TreeNode> = nodes.iter().collect();
        order.sort_by(|a, b| b.value.0.partial_cmp(&a.value.0).unwrap_or(std::cmp::Ordering::Equal));
        let mut start = from;
        for node in order {
            let sweep = span * (node.value.0 / total) as f32;
            let (r0, r1) = (hole + ring * level as f32, hole + ring * (level + 1) as f32);
            let steps = ((sweep / std::f32::consts::TAU) * 120.0).ceil().max(2.0) as usize;
            let at = |r: f32, k: usize| {
                let a = start + sweep * k as f32 / steps as f32;
                (c.0 + r * a.cos(), c.1 + r * a.sin())
            };
            let mut poly: Vec<(f32, f32)> = (0..=steps).map(|k| at(r1, k)).collect();
            poly.extend((0..=steps).rev().map(|k| at(r0, k)));
            marks.push(Mark::Fill(poly.clone(), hsla(node.color).into()));
            poly.push(poly[0]);
            marks.push(Mark::Stroke(poly, 1.0 * px_per_point * 0.75, white));
            let mid = start + sweep / 2.0;
            let chord = (r0 + r1) / 2.0 * sweep;
            if chord > 2.2 * text_height(style, px_per_point) && !node.name.is_empty() {
                let r = (r0 + r1) / 2.0;
                labels.push(Label::plain(c.0 + r * mid.cos(), c.1 + r * mid.sin(), node.name.clone(), style.clone(), Anchor::Center));
            }
            arcs(&node.children, start, sweep, level + 1, c, (ring, hole), px_per_point, white, style, marks, labels);
            start += sweep;
        }
    }
    arcs(nodes, -std::f32::consts::FRAC_PI_2, std::f32::consts::TAU, 0, (cx, cy), (ring, hole), px_per_point, white, &style, marks, labels);
}

/// The background of a fill that is the dots of the pure black and white print (`shape_view::print_dots_background`), for a legend's key.
fn dots_background(fill: &Fill) -> Option<Background> {
    match fill {
        Fill::Pattern { preset, .. } if crate::shape_view::print_dots_of(preset).is_some() => background(fill),
        _ => None,
    }
}

fn background_color(fill: &Fill) -> Option<Hsla> {
    match fill {
        Fill::Solid(c) => Some(hsla(*c)),
        Fill::Linear { stops, .. } | Fill::TileLinear { stops, .. } => stops.first().map(|s| hsla(s.color)),
        _ => None,
    }
}

fn data_table_text(chart: &Chart) -> ChartText {
    let cat_text = chart.axes.iter().find(|a| a.kind == AxisKind::Category).map(|a| &a.text);
    ChartText {
        size: cat_text.map_or(900, |t| t.size),
        bold: false,
        color: cat_text.and_then(|t| t.color).or(Some(ibis_doc_model::Color::opaque(ibis_doc_model::Rgb(0x333333)))),
        font: cat_text.and_then(|t| t.font.clone()),
        east_asian_font: cat_text.and_then(|t| t.east_asian_font.clone()),
        spacing: cat_text.map_or(0, |t| t.spacing),
        glow: None,
    }
}

fn word_column_table_manual_title(chart: &Chart) -> bool {
    chart.word_layout && chart.plot_area.is_none() && chart.data_table.is_some()
        && chart.groups.iter().all(|group| {
            group.three_d.is_none() && matches!(group.kind, ChartType::Bar { horizontal: false, .. })
        })
        && chart.axes.iter().any(|axis| {
            axis.kind == AxisKind::Value && matches!(axis.side, Side::Left | Side::Right) && !axis.deleted
                && axis.title.as_ref().is_some_and(|title| title.at.is_some())
        })
}

fn data_table_key_width(chart: &Chart) -> f32 {
    if chart.word_layout && chart.groups.iter().any(|group| group.kind == ChartType::Line && !group.series.is_empty()) {
        20.0
    } else if word_column_table_manual_title(chart) {
        5.5
    } else {
        7.0
    }
}

fn data_table_name_padding(chart: &Chart, table: &ChartDataTable) -> (f32, f32) {
    if table.show_keys && word_column_table_manual_title(chart) {
        (3.0, 1.5)
    } else if chart.word_layout && chart.plot_area.is_none() && table.show_keys
        && chart.groups.iter().all(|group| group.kind == ChartType::Line && group.three_d.is_none())
    {
        (3.0, 2.5)
    } else {
        (4.0, 4.0)
    }
}

fn draw_data_table(
    chart: &Chart,
    table: &ChartDataTable,
    plot: Area,
    word_table_left: Option<f32>,
    horizontal: bool,
    px_per_point: f32,
    crop: Option<EmuRect>,
    marks: &mut Vec<Mark>,
    labels: &mut Vec<Label>,
) {
    if horizontal {
        return;
    }
    let series_list: Vec<_> = chart.groups.iter().flat_map(|group| {
        group.series.iter().enumerate().map(move |(index, series)| (series, index, group.kind == ChartType::Line))
    }).collect();
    if series_list.is_empty() {
        return;
    }

    let categories = series_list
        .iter()
        .map(|(s, _, _)| s.values.len().max(s.categories.len()))
        .max()
        .unwrap_or(0)
        .max(1);

    let row_h = data_table_row_height(chart, px_per_point);
    let cat_top = plot.bottom();
    let table_top = cat_top + data_table_header_height(chart, px_per_point);
    let table_bottom = table_top + row_h * series_list.len() as f32;

    let name_col_w = word_table_left.map_or_else(
        || (plot.w * 0.22).clamp(40.0 * px_per_point, 120.0 * px_per_point),
        |left| plot.x - left,
    );
    let table_left = word_table_left.unwrap_or_else(|| (plot.x - name_col_w).max(2.0 * px_per_point));
    let table_right = plot.right();

    let data_w = table_right - (table_left + name_col_w);
    let col_w = data_w / categories as f32;
    let sep_x = table_left + name_col_w;

    let mut border = |points: Vec<(f32, f32)>| match &table.border {
        Some(Some(stroke)) if points.len() == 2 => {
            push_raster_axis_line(marks, points[0], points[1], stroke, px_per_point / EMU_PER_POINT as f32, crop);
        }
        Some(Some(stroke)) => {
            push_stroke(marks, points, stroke.width as f32 * px_per_point / EMU_PER_POINT as f32, stroke);
        }
        Some(None) => {}
        None => marks.push(Mark::Stroke(points, 1.0,
            hsla(ibis_doc_model::Color::opaque(ibis_doc_model::Rgb(0xbfbfbf))))),
    };

    // 1. 水平罫線 (show_horz_border)
    if table.show_horz_border {
        border(vec![(sep_x, cat_top), (table_right, cat_top)]);
        for i in 0..series_list.len() {
            let y = table_top + i as f32 * row_h;
            border(vec![(table_left, y), (table_right, y)]);
        }
    }

    // 2. 垂直罫線 (show_vert_border)
    if table.show_vert_border {
        border(vec![(sep_x, cat_top), (sep_x, table_bottom)]);
        for j in 1..categories {
            let x = sep_x + j as f32 * col_w;
            border(vec![(x, cat_top), (x, table_bottom)]);
        }
    }

    // 3. 外枠 (show_outline)
    if table.show_outline {
        border(vec![
                (sep_x, cat_top),
                (table_right, cat_top),
                (table_right, table_top),
                (sep_x, table_top),
                (sep_x, cat_top),
            ]);
        border(vec![
                (table_left, table_top),
                (table_right, table_top),
                (table_right, table_bottom),
                (table_left, table_bottom),
                (table_left, table_top),
            ]);
    }

    let text_style = data_table_text(chart);
    let (name_padding, _) = data_table_name_padding(chart, table);

    // 4. 各行（系列）のデータ
    for (row_idx, &(series, series_index, line)) in series_list.iter().enumerate() {
        let row_y = table_top + row_idx as f32 * row_h;
        let text_y = row_y + row_h * 0.5;

        // 系列名と凡例キー
        let mut name_x = table_left + name_padding * px_per_point;
        if table.show_keys {
            let slot_w = data_table_key_width(chart) * px_per_point;
            let key_w = (7.0 * px_per_point).min(slot_w);
            let key_h = key_w;
            let key_x = name_x;
            let key_y = row_y + (row_h - key_h) * 0.5;
            let fill_bg = background(&series.fill).or_else(|| {
                chart.word_layout.then_some(series.stroke.as_ref()).flatten()
                    .map(|stroke| hsla(stroke.color).into())
            }).unwrap_or_else(|| hsla(ibis_doc_model::Color::opaque(ibis_doc_model::Rgb(0x4472c4))).into());
            if chart.word_layout && line {
                let center = (key_x + slot_w / 2.0, text_y);
                let marker = series.marker.as_ref().filter(|marker| marker.symbol != MarkerSymbol::None);
                let points = vec![(key_x, text_y), (key_x + slot_w, text_y)];
                if let Some(stroke) = &series.stroke {
                    let width = (stroke.width as f32 * px_per_point / EMU_PER_POINT as f32).max(0.5);
                    push_stroke(marks, points, width, stroke);
                } else if marker.is_none() {
                    let color = series_color(series).unwrap_or_else(|| hsla(ibis_doc_model::Color::opaque(ibis_doc_model::Rgb(0x4472c4))));
                    marks.push(Mark::Stroke(points, px_per_point, color));
                }
                if let Some(marker) = marker {
                    let radius = (marker.size as f32 * px_per_point / 2.0).min(key_h / 2.0);
                    let color = background_color(&marker.fill)
                        .or_else(|| series.stroke.as_ref().map(|stroke| hsla(stroke.color)));
                    if let Some(color) = color {
                        marks.extend(marker_marks(marker, series_index, center.0, center.1, radius, color, background(&marker.fill), px_per_point));
                    }
                }
            } else {
                let key_x = key_x + (slot_w - key_w) / 2.0;
                marks.push(Mark::Fill(
                vec![
                    (key_x, key_y),
                    (key_x + key_w, key_y),
                    (key_x + key_w, key_y + key_h),
                    (key_x, key_y + key_h),
                ],
                fill_bg,
                ));
            }
            name_x += slot_w + 3.0 * px_per_point;
        }

        labels.push(Label::plain(
            name_x,
            text_y,
            series.name.clone(),
            text_style.clone(),
            Anchor::Start,
        ));

        // データ列
        let sep_x = table_left + name_col_w;
        for (col_idx, val) in series.values.iter().enumerate() {
            if col_idx >= categories {
                break;
            }
            let cell_center_x = sep_x + col_idx as f32 * col_w + col_w * 0.5;
            let text = val.map(|v| {
                if series.format.is_empty() {
                    v.0.to_string()
                } else {
                    format_number(v.0, &series.format)
                }
            }).unwrap_or_default();

            labels.push(Label::plain(
                cell_center_x,
                text_y,
                text,
                text_style.clone(),
                Anchor::Center,
            ));
        }
    }
}

fn dashed_line(points: &[(f32, f32)], dash_len: f32, gap_len: f32) -> Vec<Vec<(f32, f32)>> {
    let mut segments = Vec::new();
    let mut drawing = true;
    let mut remaining = dash_len;
    let mut current_segment = Vec::new();
    for window in points.windows(2) {
        let (p0, p1) = (window[0], window[1]);
        let dx = p1.0 - p0.0;
        let dy = p1.1 - p0.1;
        let dist = (dx * dx + dy * dy).sqrt();
        if dist < 1e-4 {
            continue;
        }
        let (ux, uy) = (dx / dist, dy / dist);
        let mut travelled = 0.0;
        let mut cur_pt = p0;
        while travelled < dist {
            let step = (dist - travelled).min(remaining);
            let next_pt = (cur_pt.0 + ux * step, cur_pt.1 + uy * step);
            travelled += step;
            remaining -= step;
            if drawing {
                if current_segment.is_empty() {
                    current_segment.push(cur_pt);
                }
                current_segment.push(next_pt);
            }
            if remaining <= 1e-4 {
                if drawing {
                    if current_segment.len() >= 2 {
                        segments.push(std::mem::take(&mut current_segment));
                    }
                    drawing = false;
                    remaining = gap_len;
                } else {
                    drawing = true;
                    remaining = dash_len;
                }
            }
            cur_pt = next_pt;
        }
    }
    if drawing && current_segment.len() >= 2 {
        segments.push(current_segment);
    }
    segments
}

/// Draw error bars for a series if configured.
fn draw_error_bars(
    marks: &mut Vec<Mark>,
    eb: &ibis_doc_model::ErrorBars,
    _series: &ibis_doc_model::Series,
    // (point_index, data_value, screen_x, screen_y)
    points: &[(usize, f64, f32, f32)],
    plot: Area,
    scale: f32,
    scale_ref: &Scale,
    horizontal: bool,
) {
    if points.is_empty() {
        return;
    }

    use ibis_doc_model::{ErrorBarType, ErrorBarValueType};

    let valid_vals: Vec<f64> = points.iter().map(|p| p.1).collect();
    let n = valid_vals.len();
    let mean = if n > 0 { valid_vals.iter().sum::<f64>() / (n as f64) } else { 0.0 };
    let std_dev = if n > 1 {
        let variance = valid_vals.iter().map(|v| (v - mean).powi(2)).sum::<f64>() / ((n - 1) as f64);
        variance.sqrt()
    } else {
        0.0
    };
    let std_err = if n > 0 { std_dev / (n as f64).sqrt() } else { 0.0 };

    let stroke_color = eb.stroke.as_ref().map(|s| hsla(s.color)).unwrap_or_else(|| {
        hsla(ibis_doc_model::Color::opaque(ibis_doc_model::Rgb(0x434343)))
    });
    let stroke_width = eb.stroke.as_ref().map(|s| s.width as f32 * scale).unwrap_or(1.0 * scale).max(1.0);
    // A four-point cap extends two points each way from the endpoint.
    let cap_w = 2.0 * EMU_PER_POINT as f32 * scale;

    for &(ci, val, sx, sy) in points {
        let (err_plus, err_minus) = match eb.val_type {
            ErrorBarValueType::FixedValue => {
                let v = eb.value.map(|n| n.0).unwrap_or(1.0);
                (v, v)
            }
            ErrorBarValueType::Percentage => {
                let pct = eb.value.map(|n| n.0).unwrap_or(5.0);
                let v = val.abs() * (pct / 100.0);
                (v, v)
            }
            ErrorBarValueType::StandardDeviation => {
                let mult = eb.value.map(|n| n.0).unwrap_or(1.0);
                let v = mult * std_dev;
                (v, v)
            }
            ErrorBarValueType::StandardError => (std_err, std_err),
            ErrorBarValueType::Custom => {
                let fallback = eb.value.map(|n| n.0).unwrap_or(1.0);
                let p = if eb.plus.is_empty() { fallback } else { eb.plus.get(ci).copied().flatten().map_or(0.0, |n| n.0) };
                let m = if eb.minus.is_empty() { fallback } else { eb.minus.get(ci).copied().flatten().map_or(0.0, |n| n.0) };
                (p, m)
            }
        };

        if !horizontal {
            let v_plus = val + err_plus;
            let v_minus = val - err_minus;
            let py_plus = plot.bottom() - scale_ref.at(v_plus).clamp(-0.5, 1.5) * plot.h;
            let py_minus = plot.bottom() - scale_ref.at(v_minus).clamp(-0.5, 1.5) * plot.h;

            match eb.bar_type {
                ErrorBarType::Both => {
                    marks.push(Mark::Stroke(vec![(sx, py_minus), (sx, py_plus)], stroke_width, stroke_color));
                    if !eb.no_end_cap {
                        marks.push(Mark::Stroke(vec![(sx - cap_w, py_plus), (sx + cap_w, py_plus)], stroke_width, stroke_color));
                        marks.push(Mark::Stroke(vec![(sx - cap_w, py_minus), (sx + cap_w, py_minus)], stroke_width, stroke_color));
                    }
                }
                ErrorBarType::Plus => {
                    marks.push(Mark::Stroke(vec![(sx, sy), (sx, py_plus)], stroke_width, stroke_color));
                    if !eb.no_end_cap {
                        marks.push(Mark::Stroke(vec![(sx - cap_w, py_plus), (sx + cap_w, py_plus)], stroke_width, stroke_color));
                    }
                }
                ErrorBarType::Minus => {
                    marks.push(Mark::Stroke(vec![(sx, sy), (sx, py_minus)], stroke_width, stroke_color));
                    if !eb.no_end_cap {
                        marks.push(Mark::Stroke(vec![(sx - cap_w, py_minus), (sx + cap_w, py_minus)], stroke_width, stroke_color));
                    }
                }
            }
        } else {
            let v_plus = val + err_plus;
            let v_minus = val - err_minus;
            let px_plus = plot.x + scale_ref.at(v_plus).clamp(-0.5, 1.5) * plot.w;
            let px_minus = plot.x + scale_ref.at(v_minus).clamp(-0.5, 1.5) * plot.w;

            match eb.bar_type {
                ErrorBarType::Both => {
                    marks.push(Mark::Stroke(vec![(px_minus, sy), (px_plus, sy)], stroke_width, stroke_color));
                    if !eb.no_end_cap {
                        marks.push(Mark::Stroke(vec![(px_plus, sy - cap_w), (px_plus, sy + cap_w)], stroke_width, stroke_color));
                        marks.push(Mark::Stroke(vec![(px_minus, sy - cap_w), (px_minus, sy + cap_w)], stroke_width, stroke_color));
                    }
                }
                ErrorBarType::Plus => {
                    marks.push(Mark::Stroke(vec![(sx, sy), (px_plus, sy)], stroke_width, stroke_color));
                    if !eb.no_end_cap {
                        marks.push(Mark::Stroke(vec![(px_plus, sy - cap_w), (px_plus, sy + cap_w)], stroke_width, stroke_color));
                    }
                }
                ErrorBarType::Minus => {
                    marks.push(Mark::Stroke(vec![(sx, sy), (px_minus, sy)], stroke_width, stroke_color));
                    if !eb.no_end_cap {
                        marks.push(Mark::Stroke(vec![(px_minus, sy - cap_w), (px_minus, sy + cap_w)], stroke_width, stroke_color));
                    }
                }
            }
        }
    }
}

/// Draw a trendline for a series if configured.
#[allow(clippy::too_many_arguments)]
fn draw_trendline(
    marks: &mut Vec<Mark>,
    labels: &mut Vec<Label>,
    trendline: &ibis_doc_model::Trendline,
    series: &ibis_doc_model::Series,
    // (x_value, y_value, screen_x, screen_y)
    raw_points: &[(f64, f64, f32, f32)],
    plot: Area,
    scale: f32,
    word_layout: bool,
) {
    if raw_points.is_empty() {
        return;
    }

    use ibis_doc_model::TrendlineType;

    let valid_points: Vec<(f64, f64, f32, f32)> = raw_points
        .iter()
        .copied()
        .filter(|&(x, y, _, _)| {
            if !x.is_finite() || !y.is_finite() {
                return false;
            }
            match trendline.kind {
                TrendlineType::Logarithmic => x > 0.0,
                TrendlineType::Exponential => y > 0.0,
                TrendlineType::Power => x > 0.0 && y > 0.0,
                _ => true,
            }
        })
        .collect();

    if valid_points.len() < 2 && trendline.kind != TrendlineType::MovingAverage {
        return;
    }

    let default_color = match &series.stroke {
        Some(s) => s.color,
        None => match &series.fill {
            ibis_doc_model::Fill::Solid(c) => *c,
            _ => ibis_doc_model::Color::opaque(ibis_doc_model::Rgb(0x4472c4)),
        },
    };
    let stroke_color = trendline.stroke.as_ref().map(|s| s.color).unwrap_or(default_color);
    let stroke_width = trendline.stroke.as_ref().map(|s| s.width as f32 * scale).unwrap_or(1.5 * EMU_PER_POINT as f32 * scale);

    let min_pt = valid_points.iter().min_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
    let max_pt = valid_points.iter().max_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
    let min_x = min_pt.map(|p| p.0).unwrap_or(0.0);
    let max_x = max_pt.map(|p| p.0).unwrap_or(1.0);
    let min_sx = min_pt.map(|p| p.2).unwrap_or(plot.x);
    let max_sx = max_pt.map(|p| p.2).unwrap_or(plot.right());
    let dx_val = max_x - min_x;
    let dx_scr = max_sx - min_sx;

    let x_to_screen = |x: f64| -> f32 {
        if dx_val.abs() < 1e-12 {
            min_sx
        } else {
            min_sx + ((x - min_x) / dx_val) as f32 * dx_scr
        }
    };

    let min_y = valid_points.iter().map(|p| p.1).fold(f64::INFINITY, f64::min);
    let max_y = valid_points.iter().map(|p| p.1).fold(f64::NEG_INFINITY, f64::max);
    let dy_val = max_y - min_y;

    let y_to_screen = |y: f64| -> f32 {
        if dy_val.abs() < 1e-12 {
            (plot.y + plot.bottom()) / 2.0
        } else {
            let mut lower = &valid_points[0];
            let mut upper = &valid_points[valid_points.len() - 1];
            for p in &valid_points {
                if p.1 <= y && (lower.1 > y || p.1 >= lower.1) {
                    lower = p;
                }
                if p.1 >= y && (upper.1 < y || p.1 <= upper.1) {
                    upper = p;
                }
            }
            if (upper.1 - lower.1).abs() > 1e-12 {
                let t = ((y - lower.1) / (upper.1 - lower.1)) as f32;
                lower.3 + t * (upper.3 - lower.3)
            } else {
                lower.3
            }
        }
    };

    let mut line_points: Vec<(f32, f32)> = Vec::new();
    let equation_text;
    let mut r_squared_val = 1.0f64;

    match trendline.kind {
        TrendlineType::Linear => {
            let n = valid_points.len() as f64;
            let sum_x: f64 = valid_points.iter().map(|p| p.0).sum();
            let sum_y: f64 = valid_points.iter().map(|p| p.1).sum();
            let mean_x = sum_x / n;
            let mean_y = sum_y / n;
            let mut num = 0.0;
            let mut den = 0.0;
            for p in &valid_points {
                num += (p.0 - mean_x) * (p.1 - mean_y);
                den += (p.0 - mean_x).powi(2);
            }
            let a = if den.abs() > 1e-12 { num / den } else { 0.0 };
            let b = mean_y - a * mean_x;

            equation_text = if b >= 0.0 {
                format!("y = {:.3}x + {:.3}", a, b)
            } else {
                format!("y = {:.3}x - {:.3}", a, b.abs())
            };

            let mut ss_tot = 0.0;
            let mut ss_res = 0.0;
            for p in &valid_points {
                let y_hat = a * p.0 + b;
                ss_tot += (p.1 - mean_y).powi(2);
                ss_res += (p.1 - y_hat).powi(2);
            }
            r_squared_val = if ss_tot > 1e-12 { (1.0 - ss_res / ss_tot).clamp(0.0, 1.0) } else { 1.0 };

            for i in 0..=30 {
                let t = i as f64 / 30.0;
                let x = min_x + t * (max_x - min_x);
                let y = a * x + b;
                line_points.push((x_to_screen(x), y_to_screen(y)));
            }
        }
        TrendlineType::Logarithmic => {
            let n = valid_points.len() as f64;
            let sum_x: f64 = valid_points.iter().map(|p| p.0.ln()).sum();
            let sum_y: f64 = valid_points.iter().map(|p| p.1).sum();
            let mean_x = sum_x / n;
            let mean_y = sum_y / n;
            let mut num = 0.0;
            let mut den = 0.0;
            for p in &valid_points {
                let lx = p.0.ln();
                num += (lx - mean_x) * (p.1 - mean_y);
                den += (lx - mean_x).powi(2);
            }
            let a = if den.abs() > 1e-12 { num / den } else { 0.0 };
            let b = mean_y - a * mean_x;

            equation_text = if b >= 0.0 {
                format!("y = {:.3}ln(x) + {:.3}", a, b)
            } else {
                format!("y = {:.3}ln(x) - {:.3}", a, b.abs())
            };

            let mut ss_tot = 0.0;
            let mut ss_res = 0.0;
            for p in &valid_points {
                let y_hat = a * p.0.ln() + b;
                ss_tot += (p.1 - mean_y).powi(2);
                ss_res += (p.1 - y_hat).powi(2);
            }
            r_squared_val = if ss_tot > 1e-12 { (1.0 - ss_res / ss_tot).clamp(0.0, 1.0) } else { 1.0 };

            for i in 0..=30 {
                let t = i as f64 / 30.0;
                let x = min_x + t * (max_x - min_x);
                let y = a * x.ln() + b;
                line_points.push((x_to_screen(x), y_to_screen(y)));
            }
        }
        TrendlineType::Exponential => {
            let n = valid_points.len() as f64;
            let sum_x: f64 = valid_points.iter().map(|p| p.0).sum();
            let sum_y: f64 = valid_points.iter().map(|p| p.1.ln()).sum();
            let mean_x = sum_x / n;
            let mean_y = sum_y / n;
            let mut num = 0.0;
            let mut den = 0.0;
            for p in &valid_points {
                let ly = p.1.ln();
                num += (p.0 - mean_x) * (ly - mean_y);
                den += (p.0 - mean_x).powi(2);
            }
            let a = if den.abs() > 1e-12 { num / den } else { 0.0 };
            let b_ln = mean_y - a * mean_x;
            let b = b_ln.exp();

            equation_text = format!("y = {:.3}e^({:.3}x)", b, a);

            let mean_orig_y = valid_points.iter().map(|p| p.1).sum::<f64>() / n;
            let mut ss_tot = 0.0;
            let mut ss_res = 0.0;
            for p in &valid_points {
                let y_hat = b * (a * p.0).exp();
                ss_tot += (p.1 - mean_orig_y).powi(2);
                ss_res += (p.1 - y_hat).powi(2);
            }
            r_squared_val = if ss_tot > 1e-12 { (1.0 - ss_res / ss_tot).clamp(0.0, 1.0) } else { 1.0 };

            for i in 0..=30 {
                let t = i as f64 / 30.0;
                let x = min_x + t * (max_x - min_x);
                let y = b * (a * x).exp();
                line_points.push((x_to_screen(x), y_to_screen(y)));
            }
        }
        TrendlineType::Power => {
            let n = valid_points.len() as f64;
            let sum_x: f64 = valid_points.iter().map(|p| p.0.ln()).sum();
            let sum_y: f64 = valid_points.iter().map(|p| p.1.ln()).sum();
            let mean_x = sum_x / n;
            let mean_y = sum_y / n;
            let mut num = 0.0;
            let mut den = 0.0;
            for p in &valid_points {
                let lx = p.0.ln();
                let ly = p.1.ln();
                num += (lx - mean_x) * (ly - mean_y);
                den += (lx - mean_x).powi(2);
            }
            let a = if den.abs() > 1e-12 { num / den } else { 0.0 };
            let b_ln = mean_y - a * mean_x;
            let b = b_ln.exp();

            equation_text = format!("y = {:.3}x^{:.3}", b, a);

            let mean_orig_y = valid_points.iter().map(|p| p.1).sum::<f64>() / n;
            let mut ss_tot = 0.0;
            let mut ss_res = 0.0;
            for p in &valid_points {
                let y_hat = b * p.0.powf(a);
                ss_tot += (p.1 - mean_orig_y).powi(2);
                ss_res += (p.1 - y_hat).powi(2);
            }
            r_squared_val = if ss_tot > 1e-12 { (1.0 - ss_res / ss_tot).clamp(0.0, 1.0) } else { 1.0 };

            for i in 0..=30 {
                let t = i as f64 / 30.0;
                let x = min_x + t * (max_x - min_x);
                let y = b * x.powf(a);
                line_points.push((x_to_screen(x), y_to_screen(y)));
            }
        }
        TrendlineType::Polynomial => {
            let s0 = valid_points.len() as f64;
            let mut s1 = 0.0;
            let mut s2 = 0.0;
            let mut s3 = 0.0;
            let mut s4 = 0.0;
            let mut t0 = 0.0;
            let mut t1 = 0.0;
            let mut t2 = 0.0;
            for p in &valid_points {
                let (x, y) = (p.0, p.1);
                let x2 = x * x;
                s1 += x;
                s2 += x2;
                s3 += x2 * x;
                s4 += x2 * x2;
                t0 += y;
                t1 += x * y;
                t2 += x2 * y;
            }
            let det = s4 * (s2 * s0 - s1 * s1) - s3 * (s3 * s0 - s1 * s2) + s2 * (s3 * s1 - s2 * s2);
            let (a, b, c) = if det.abs() > 1e-12 {
                let da = t2 * (s2 * s0 - s1 * s1) - s3 * (t1 * s0 - s1 * t0) + s2 * (t1 * s1 - s2 * t0);
                let db = s4 * (t1 * s0 - s1 * t0) - t2 * (s3 * s0 - s1 * s2) + s2 * (s3 * t0 - t1 * s2);
                let dc = s4 * (s2 * t0 - t1 * s1) - s3 * (s3 * t0 - t1 * s2) + t2 * (s3 * s1 - s2 * s2);
                (da / det, db / det, dc / det)
            } else {
                (0.0, 0.0, t0 / s0)
            };

            equation_text = format!("y = {:.3}x² {:+.3}x {:+.3}", a, b, c);

            let mean_y = t0 / s0;
            let mut ss_tot = 0.0;
            let mut ss_res = 0.0;
            for p in &valid_points {
                let y_hat = a * p.0 * p.0 + b * p.0 + c;
                ss_tot += (p.1 - mean_y).powi(2);
                ss_res += (p.1 - y_hat).powi(2);
            }
            r_squared_val = if ss_tot > 1e-12 { (1.0 - ss_res / ss_tot).clamp(0.0, 1.0) } else { 1.0 };

            for i in 0..=30 {
                let t = i as f64 / 30.0;
                let x = min_x + t * (max_x - min_x);
                let y = a * x * x + b * x + c;
                line_points.push((x_to_screen(x), y_to_screen(y)));
            }
        }
        TrendlineType::MovingAverage => {
            let period = (trendline.period as usize).clamp(2, valid_points.len());
            equation_text = ibis_office_base::i18n::format("_render.period-point-moving-average", &[("period", &period)]);
            if valid_points.len() >= period {
                for i in (period - 1)..valid_points.len() {
                    let avg_y: f64 = valid_points[(i + 1 - period)..=i].iter().map(|p| p.1).sum::<f64>() / period as f64;
                    let x = valid_points[i].0;
                    line_points.push((x_to_screen(x), y_to_screen(avg_y)));
                }
            }
        }
    }

    if line_points.len() >= 2 && let Some(stroke) = trendline.stroke.as_ref().filter(|_| word_layout) {
        push_stroke(marks, line_points.clone(), stroke_width, stroke);
    } else if line_points.len() >= 2 {
        let segments = dashed_line(&line_points, 6.0 * EMU_PER_POINT as f32 * scale, 4.0 * EMU_PER_POINT as f32 * scale);
        for seg in segments {
            marks.push(Mark::Stroke(seg, stroke_width, hsla(stroke_color)));
        }
    }

    let mut label_parts = Vec::new();
    if trendline.disp_eq && !equation_text.is_empty() {
        label_parts.push(equation_text);
    }
    if trendline.disp_r_sqr && trendline.kind != TrendlineType::MovingAverage {
        label_parts.push(format!("R² = {:.4}", r_squared_val));
    }

    if !label_parts.is_empty() {
        let text = label_parts.join("\n");
        let last_pt = line_points.last().copied().unwrap_or((plot.x + plot.w * 0.8, plot.y + plot.h * 0.2));
        let min_x = plot.x;
        let max_x = plot.right().max(min_x);
        let mut label_x = (last_pt.0 - 10.0).clamp(min_x, max_x);
        let min_y = plot.y;
        let max_y = plot.bottom().max(min_y);
        let mut label_y = (last_pt.1 - 15.0).clamp(min_y, max_y);
        let style = ibis_doc_model::ChartText {
            size: 900,
            bold: !word_layout,
            color: Some(ibis_doc_model::Color::opaque(ibis_doc_model::Rgb(0x333333))),
            font: None,
            east_asian_font: None,
            spacing: 0,
            glow: None,
        };
        if word_layout {
            let px_per_point = EMU_PER_POINT as f32 * scale;
            let half_width = text.lines().map(|line| text_width(line, &style, px_per_point))
                .fold(0.0, f32::max).min(plot.w) / 2.0;
            let half_height = (text.lines().count() as f32 * text_height(&style, px_per_point)).min(plot.h) / 2.0;
            label_x = label_x.clamp(min_x + half_width, (max_x - half_width).max(min_x + half_width));
            // Keep the full label outside the portion of the fit beneath it.
            let (line_top, line_bottom) = line_points.iter()
                .filter(|(x, _)| (x - label_x).abs() <= half_width)
                .map(|&(_, y)| y)
                .fold((last_pt.1, last_pt.1), |(top, bottom), y| (top.min(y), bottom.max(y)));
            let gap = 3.0 * px_per_point;
            let above = label_y.min(line_top - half_height - gap);
            let below = line_bottom + half_height + gap;
            label_y = if above >= min_y + half_height { above } else { below }
                .clamp(min_y + half_height, (max_y - half_height).max(min_y + half_height));
        }
        labels.push(Label::plain(
            label_x,
            label_y,
            text,
            style,
            Anchor::Center,
        ));
    }
}

#[cfg(test)]
mod plot_left_tests {
    use super::gap_em;
    use crate::font_metrics::office_metrics;

    /// Windows PowerPoint's gap between the category labels and the axis of a horizontal bar chart, in ems of its size (the measured value over the size; 18 typefaces x 3 sizes in
    /// `tasks/doc/requests/2026-11-19-098-gapr-fonts-result.md`, the first column of each pair): the formula from the typeface's Windows ascent and descent gives it to 0.002 em.
    #[test]
    fn the_gap_follows_the_typefaces_windows_ascent_and_descent() {
        for (name, measured) in [
            ("Arial", 0.8592),
            ("Calibri", 0.9265),
            ("Times New Roman", 0.8499),
            ("Century", 0.9283),
            ("Consolas", 0.8915),
            ("Verdana", 0.9419),
            ("Meiryo UI", 0.9874),
            ("Meiryo", 1.1021),
            ("游ゴシック", 0.9706), // i18n-ok（書体名）
            ("BIZ UDPゴシック", 0.7924), // i18n-ok（書体名）
            ("ＭＳ ゴシック", 0.7857), // i18n-ok（書体名）
            ("游明朝", 0.9740), // i18n-ok（書体名）
        ] {
            let (a, d) = office_metrics(name).unwrap_or_else(|| panic!("{name} has Windows values"));
            let got = gap_em(a, d);
            assert!((got - measured).abs() < 0.002, "{name}: {got} against {measured}");
        }
    }
}

#[cfg(test)]
mod time_tests {
    use super::{add_time, civil, serial_of};

    #[test]
    fn dates_round_trip() {
        // 2016-05-20 is 42510; 2022-01-31 is 44592.
        assert_eq!(civil(42510.0), (2016, 5, 20));
        assert_eq!(serial_of(2022, 1, 31), 44592.0);
        assert_eq!(add_time(42510.0, 2.0, ibis_doc_model::TimeUnit::Months), serial_of(2016, 7, 20));
        assert_eq!(add_time(serial_of(2021, 1, 31), 1.0, ibis_doc_model::TimeUnit::Months), serial_of(2021, 2, 28));
        assert_eq!(ibis_doc_model::format_number(serial_of(2022, 1, 1), "yyyy/mm/dd"), "2022/01/01");
    }
}

#[cfg(test)]
mod word_chart_png_tests {
    use super::{Area, WORD_CHART_EMU_PER_PIXEL, WORD_CHART_EMU_PER_TWIP, word_chart_gradient_stops, word_pie_flat_plot, word_chart_outline_color, word_chart_png_area, word_chart_png_bounds, word_pie_projection, word_chart_square_frame, word_pie_top_light};
    use super::word_pie_legend_grid;
    use gpui_kit::Rgba;
    use ibis_doc_model::{Chart, ChartGroup, ChartTitle, ChartType, Color, EmuRect, Fill, GradientStop, Grouping, LineCap, Rgb, Shadow, Stroke, TileAlign, View3D};

    #[test]
    fn native_word_gridline_fills_one_pixel_relative_to_png_origin() {
        use super::{Mark, push_raster_axis_line};

        let grid = Stroke::solid(Color::opaque(Rgb(0xE6E6E6)), WORD_CHART_EMU_PER_PIXEL);
        let scale = 1.0 / WORD_CHART_EMU_PER_PIXEL as f32;
        let crop = EmuRect::new(-WORD_CHART_EMU_PER_PIXEL / 2, WORD_CHART_EMU_PER_PIXEL / 4, 0, 0);
        let origin_x = crop.x as f32 * scale;
        let origin_y = crop.y as f32 * scale;
        let mut marks = Vec::new();
        push_raster_axis_line(&mut marks, (1.9, 8.6), (15.2, 8.6), &grid, scale, Some(crop));
        push_raster_axis_line(&mut marks, (3.2, 1.9), (3.2, 18.9), &grid, scale, Some(crop));
        let check = |mark: &Mark, (x, y, w, h): (f32, f32, f32, f32)| {
            let Mark::RasterRect(area, _) = mark else { panic!("expected a filled gridline") };
            for (actual, expected) in [(area.x - origin_x, x), (area.y - origin_y, y), (area.w, w), (area.h, h)] {
                assert!((actual - expected).abs() < 1e-5);
            }
        };
        check(&marks[0], (2.0, 8.0, 14.0, 1.0));
        check(&marks[1], (3.0, 2.0, 1.0, 17.0));
        let thin = Stroke { width: WORD_CHART_EMU_PER_PIXEL * 2 / 3, ..grid };
        push_raster_axis_line(&mut marks, (1.9, 8.6), (15.2, 8.6), &thin, scale, Some(crop));
        check(&marks[2], (2.0, 8.0, 14.0, 1.0));
        push_raster_axis_line(&mut marks, (1.9, 8.6), (15.2, 8.6), &thin, scale, None);
        assert!(matches!(&marks[3], Mark::Stroke(..)));
    }

    #[test]
    fn automatic_word_pie_horizontal_legend_balances_equal_width_columns() {
        // Key and name widths measured at 9 pt in a 96 dpi chart.
        let short = [52.2, 50.9, 54.9, 56.3];
        let unequal = [86.3, 99.7, 86.3, 83.6];
        let seven = [70.3, 52.2, 141.8, 39.5, 55.6, 38.8, 40.8];
        for width in [134.0, 192.0, 224.0] {
            let grid = word_pie_legend_grid(&short, (width, 260.0), 12.0, 0.92, None).unwrap();
            assert_eq!((grid.columns, grid.rows), (2, 2));
            assert!((grid.column_pitch - 60.5).abs() < 0.5);
        }
        assert!(word_pie_legend_grid(&short, (250.0, 260.0), 12.0, 0.92, None).is_none());
        let narrow = word_pie_legend_grid(&unequal, (207.0, 260.0), 12.0, 0.92, None).unwrap();
        assert_eq!((narrow.columns, narrow.rows), (1, 4));
        let wider = word_pie_legend_grid(&unequal, (224.0, 260.0), 12.0, 0.92, None).unwrap();
        assert_eq!((wider.columns, wider.rows), (2, 2));
        let incomplete_row = word_pie_legend_grid(&seven, (448.0, 260.0), 12.0, 0.92, None).unwrap();
        assert_eq!((incomplete_row.columns, incomplete_row.rows), (2, 4));
    }

    #[test]
    fn oversized_word_pie_legend_names_reserve_each_continuation_line() {
        let names = ["East", "Field\nMeasurements\nInternational", "North Eastern Area", "Available Materials", "Support", "Station Network", "South"];
        let widths = [42.1, 102.9, 128.9, 126.7, 60.6, 111.4, 53.6];
        for (height, rows) in [(160.0, 2), (220.0, 3), (340.0, 5)] {
            let grid = word_pie_legend_grid(&widths, (145.0, height), 40.0 / 3.0, 1.47, Some(names.map(str::to_string).to_vec())).unwrap();
            assert_eq!((grid.columns, grid.rows), (1, rows));
            assert!((grid.row_height(40.0 / 3.0) - 52.4).abs() < 0.05);
        }
        let single = word_pie_legend_grid(
            &[102.9], (145.0, 160.0), 52.0 / 3.0, 3.1, Some(vec!["Northern\nTerritory\nOperations".into()]),
        ).unwrap();
        assert_eq!((single.columns, single.rows), (1, 1));
        assert_eq!(single.width, 102.9);
    }

    #[test]
    fn undecorated_pie_rounds_out_to_whole_pixels_without_even_padding() {
        let unit = WORD_CHART_EMU_PER_PIXEL;
        let frame = EmuRect::new(0, 0, 381 * unit, 240 * unit + unit / 4);
        let mut chart = Chart::empty();
        chart.background = Fill::None;
        let crop = word_chart_png_area(&chart, frame);
        assert_eq!((crop.width, crop.height), (381 * unit, 241 * unit));
        chart.background = Fill::Solid(Color { alpha: 0, ..Color::WHITE });
        assert_eq!(word_chart_png_area(&chart, frame), crop);

        chart.background = Fill::Solid(Color::WHITE);
        let filled = word_chart_png_area(&chart, frame);
        assert_eq!((filled.width, filled.height), (382 * unit, 242 * unit));
        chart.background = Fill::None;
        chart.border = Some(Stroke::solid(Color::BLACK, unit));
        let outlined = word_chart_png_area(&chart, frame);
        assert_eq!((outlined.width, outlined.height), (382 * unit, 242 * unit));
    }

    #[test]
    fn unformatted_word_pie_has_one_pixel_of_leading_margin() {
        let unit = WORD_CHART_EMU_PER_PIXEL;
        let frame = EmuRect::new(0, 0, 381 * unit, 241 * unit - 4 * WORD_CHART_EMU_PER_TWIP);
        let mut chart = Chart::empty();
        chart.background = Fill::Solid(Color::WHITE);
        chart.border = Some(Stroke::solid(Color::opaque(Rgb(0x898989)), unit));
        chart.word_3d_default_frame = true;
        assert_eq!(word_chart_png_area(&chart, frame), EmuRect::new(-unit, -unit, 384 * unit, 244 * unit));
        let narrower = EmuRect::new(0, 0, frame.width, frame.height - 1);
        assert_eq!(word_chart_png_area(&chart, narrower).height, 242 * unit);
        chart.rounded_corners = true;
        assert_eq!(word_chart_png_area(&chart, frame), EmuRect::new(-unit * 11 / 20, -unit * 11 / 20, 384 * unit, 244 * unit));

        chart.word_3d_default_frame = false;
        assert_eq!(word_chart_png_area(&chart, frame), word_chart_png_bounds(frame, chart.border.as_ref(), None));
    }

    #[test]
    fn explicit_square_word_pie_frame_snaps_the_outline_and_fill_to_native_pixels() {
        let unit = WORD_CHART_EMU_PER_PIXEL as f64;
        let frame = EmuRect::new(0, 0, (422.73 * unit).round() as i64, (290.87 * unit).round() as i64);
        let scale = (1.0 / unit) as f32;
        let mut chart = Chart::empty();
        chart.background = Fill::Solid(Color::WHITE);
        for (width, outer, inner) in [(6_350, [0, 0, 424, 292], [0, 0, 423, 291]), (19_050, [0, 0, 425, 293], [1, 1, 424, 292])] {
            chart.border = Some(Stroke::solid(Color::BLACK, width));
            let crop = word_chart_png_area(&chart, frame);
            let (outline, fill) = word_chart_square_frame(&chart, frame, crop, scale).unwrap();
            let edges = |area: Area| {
                let (x, y) = (crop.x as f32 * scale, crop.y as f32 * scale);
                [area.x - x, area.y - y, area.right() - x, area.bottom() - y].map(|edge| {
                    assert!((edge - edge.round()).abs() < 0.0001);
                    edge.round() as i32
                })
            };
            assert_eq!(edges(outline), outer);
            assert_eq!(edges(fill), inner);
        }
        chart.rounded_corners = true;
        assert!(word_chart_square_frame(&chart, frame, word_chart_png_area(&chart, frame), scale).is_none());
    }

    #[test]
    fn decorated_word_chart_uses_the_same_square_frame_for_non_solid_fills() {
        let unit = WORD_CHART_EMU_PER_PIXEL as f32;
        let frame = EmuRect::new(0, 0, 5_256_530, 2_988_310);
        let mut chart = Chart::empty();
        chart.word_layout = true;
        chart.background = Fill::Solid(Color::WHITE);
        chart.border = Some(Stroke::solid(Color { alpha: 64, ..Color::BLACK }, 6350));
        let areas = |chart: &Chart| {
            let crop = word_chart_png_area(chart, frame);
            let (outline, fill) = word_chart_square_frame(chart, frame, crop, unit.recip()).unwrap();
            let edges = |area: Area| {
                let (x, y) = (crop.x as f32 / unit, crop.y as f32 / unit);
                [area.x - x, area.y - y, area.right() - x, area.bottom() - y].map(|v| v.round() as i32)
            };
            (edges(outline), edges(fill))
        };
        let expected = areas(&chart);
        chart.background = Fill::Linear {
            angle: 315 * 60_000, scaled: true,
            stops: vec![GradientStop { position: 0, color: Color::BLACK }, GradientStop { position: 100_000, color: Color::WHITE }],
        };
        assert_eq!(areas(&chart), expected);
        chart.background = Fill::Pattern { preset: "dotGrid".into(), foreground: Color::BLACK, background: Color::WHITE };
        assert_eq!(areas(&chart), expected);
    }

    #[test]
    fn flat_word_chart_snaps_a_thin_left_border_without_moving_other_edges() {
        use ibis_doc_model::{ChartGroup, ChartType, Grouping, View3D};

        let unit = WORD_CHART_EMU_PER_PIXEL;
        let frame = EmuRect::new(0, 0, 5_256_530, 2_988_310);
        let scale = (unit as f32).recip();
        let mut chart = Chart::empty();
        chart.word_layout = true;
        chart.background = Fill::Solid(Color::WHITE);
        chart.border = Some(Stroke::solid(Color::BLACK, unit));
        chart.groups.push(ChartGroup {
            kind: ChartType::Pie { first_angle: 0 }, grouping: Grouping::Standard,
            of_pie: None, series: Vec::new(), axes: Vec::new(),
            three_d: Some(View3D { implicit: true, ..Default::default() }),
        });
        let edges = |chart: &Chart| {
            let crop = word_chart_png_area(chart, frame);
            let (outline, _) = word_chart_square_frame(chart, frame, crop, scale).unwrap();
            let (x, y) = (crop.x as f32 * scale, crop.y as f32 * scale);
            [outline.x - x, outline.y - y, outline.right() - x, outline.bottom() - y]
                .map(|edge| edge.round() as i32)
        };
        assert_eq!(edges(&chart), [1, 0, 553, 315]);
        chart.groups[0].three_d = Some(View3D::default());
        assert_eq!(edges(&chart), [0, 0, 553, 315]);
    }

    #[test]
    fn flat_word_pie_keeps_even_pixel_padding_at_the_far_edges() {
        let unit = WORD_CHART_EMU_PER_PIXEL;
        let frame = EmuRect::new(0, 0, 341 * unit, 244 * unit + 3 * unit / 10);
        let mut chart = Chart::empty();
        chart.word_layout = true;
        chart.background = Fill::Solid(Color::WHITE);
        chart.groups.push(ChartGroup {
            kind: ChartType::Pie { first_angle: 0 }, grouping: Grouping::Standard,
            of_pie: None, series: Vec::new(), axes: Vec::new(),
            three_d: Some(View3D { implicit: true, ..Default::default() }),
        });
        assert_eq!(word_chart_png_area(&chart, frame), EmuRect::new(0, 0, 342 * unit, 246 * unit));
        chart.border = Some(Stroke::solid(Color::BLACK, unit));
        assert_eq!(word_chart_png_area(&chart, frame), EmuRect::new(-unit, -unit, 342 * unit, 246 * unit));
        chart.border = Some(Stroke::solid(Color::BLACK, 2 * unit));
        let leading = -(3 * unit + 1) / 2;
        assert_eq!(word_chart_png_area(&chart, frame), EmuRect::new(leading, leading, 344 * unit, 248 * unit));
    }

    #[test]
    fn translucent_word_pie_outline_premultiplies_before_blending_each_pass() {
        let stroke = Color { alpha: 135, ..Color::opaque(Rgb(0x805090)) };
        let color = Rgba::from(word_chart_outline_color(stroke));
        let premultiplied = [color.r, color.g, color.b].map(|value| value * color.a * 255.0);
        for (actual, expected) in premultiplied.into_iter().zip([68.0, 42.0, 76.0]) {
            assert!((actual - expected).abs() < 0.0001);
        }
    }

    #[test]
    fn perspective_pie_fits_the_wps_vertical_and_horizontal_bounds() {
        // Available space inside the chart's 15 px margins at 96 DPI.
        let plot = Area { x: 15.5, y: 15.5, w: 522.0, h: 284.0 };
        let view = View3D { rot_x: 30, perspective: Some(30), ..Default::default() };
        let normal = word_pie_projection(plot, view, []);
        assert!((normal.radius - 188.37).abs() < 2.0);
        assert!((normal.center.1 - 130.5).abs() < 1.0);

        let close = word_pie_projection(plot, View3D { perspective: Some(240), ..view }, []);
        assert!((close.radius - 149.56).abs() < 2.0);
        assert!((close.center.1 - 135.5).abs() < 1.0);

        let narrow = word_pie_projection(Area { w: 90.0, h: 310.0, ..plot }, view, []);
        let projected_half_width = narrow.radius / (1.0 - narrow.lens.powi(2)).sqrt();
        assert!((45.0..45.5).contains(&projected_half_width));
    }

    #[test]
    fn implicit_word_pie_label_camera_fits_the_plot_aspect_ratio() {
        // Center labels on four slices give the radius and perspective of the
        // hidden top face in WPS's 96 DPI exports.
        for (width, height, radius) in [(551.0, 314.0, 189.5), (417.0, 314.0, 174.7), (294.0, 350.0, 133.4)] {
            let pad = 40.0 / 3.0;
            let plot = Area { x: pad, y: pad, w: width - 2.0 * pad, h: height - 2.0 * pad };
            let (fitted, camera) = super::word_pie_implicit_label_projection(plot, 0.0, 1.0);
            assert!((fitted - radius).abs() < 1.0, "{width}×{height}: {fitted}");
            assert!((camera.center.0 - (width - 1.0) / 2.0).abs() < 0.01);
            assert!((camera.lens - 0.0009).abs() < 0.00005);
        }
    }

    #[test]
    fn implicit_word_pie_inside_end_label_insets_each_axis_by_its_text_size() {
        // The same rear slice in a 500 × 297 px chart, with a one-letter
        // category and a longer category at the same font size.
        let px_per_point = 4.0 / 3.0;
        let pad = 10.0 * px_per_point;
        let plot = Area { x: pad, y: pad, w: 500.0 - 2.0 * pad, h: 297.0 - 2.0 * pad };
        let (radius, face) = super::word_pie_implicit_label_projection(plot, 0.0, 1.0);
        let (dy, dx) = (-67.5_f32).to_radians().sin_cos();
        for (width, expected_x) in [(6.0, 306.5), (85.0, 281.0)] {
            let (x, y) = face.implicit_inside_label((0.0, 0.0), (dx, dy), radius, (width, 17.0), px_per_point);
            assert!((x - expected_x).abs() < 2.0 && (y - 59.0).abs() < 2.0, "label width {width}: ({x}, {y})");
        }
    }

    #[test]
    fn word_pie_projected_width_depends_on_the_plot_aspect_ratio() {
        // Horizontal silhouettes measured from bare pie charts at 96 DPI.
        let cases = [
            (505.0, 371.0, 30, 0, 471.0),
            (505.0, 371.0, 30, 30, 455.0),
            (505.0, 491.0, 15, 30, 493.0),
            (505.0, 111.0, 15, 30, 173.0),
            (477.0, 293.0, 15, 120, 359.0),
            (561.0, 589.0, 15, 65, 569.0),
        ];
        for (w, h, rot_x, perspective, expected) in cases {
            let plot = Area { x: 15.5, y: 15.5, w, h };
            let view = View3D { rot_x, perspective: Some(perspective), ..Default::default() };
            let projection = word_pie_projection(plot, view, []);
            let width = 2.0 * projection.radius / (1.0 - projection.lens.powi(2)).sqrt();
            assert!((width - expected).abs() <= 3.0, "{w}×{h}, {rot_x}°, perspective {perspective}: {width}");
        }
    }

    #[test]
    fn word_pie_in_a_wide_plot_fits_at_low_and_middle_tilts() {
        let plot = Area { x: 15.5, y: 15.5, w: 618.0, h: 200.0 };
        // Bare chart silhouettes at 96 DPI without data labels or a title.
        for (rot_x, perspective, expected) in [(10, 0, 335.0), (21, 0, 299.0), (43, 0, 241.0), (32, 120, 247.0)] {
            let view = View3D { rot_x, perspective: Some(perspective), ..Default::default() };
            let projection = word_pie_projection(plot, view, []);
            let width = 2.0 * projection.radius / (1.0 - projection.lens.powi(2)).sqrt();
            assert!((width - expected).abs() <= 3.0, "{rot_x}°, perspective {perspective}: {width}");
        }
    }

    #[test]
    fn word_pie_perspective_uses_the_shorter_side_of_the_plot() {
        // Lens strengths measured from the cylinder outlines in WPS at 96 DPI.
        let view = View3D { rot_x: 15, perspective: Some(230), ..Default::default() };
        for (w, h, expected) in [(533.0, 384.0, 0.635), (443.0, 503.0, 0.559), (421.0, 621.0, 0.433)] {
            let projection = word_pie_projection(Area { x: 15.5, y: 15.5, w, h }, view, []);
            assert!((projection.lens - expected).abs() < 0.006, "{w}×{h}: {}", projection.lens);
        }
    }

    #[test]
    fn word_pie_close_camera_fits_the_short_side_in_the_face_plane() {
        let view = View3D { rot_x: 15, perspective: Some(230), ..Default::default() };
        // The radii follow from the upper and lower cylinder silhouettes at 96 DPI.
        for (w, h, radius) in [(533.0, 384.0, 197.50), (512.0, 512.0, 263.26)] {
            let projection = word_pie_projection(Area { x: 15.5, y: 15.5, w, h }, view, []);
            assert!((projection.radius - radius).abs() < 0.8, "{w}×{h}: {}", projection.radius);
        }
    }

    #[test]
    fn word_pie_explosion_refits_the_radius_by_slice_direction_and_reduces_the_lens() {
        let plot = Area { x: 15.5, y: 15.5, w: 482.0, h: 241.0 };
        let view = View3D { rot_x: 40, rot_y: 207, perspective: Some(90), ..Default::default() };
        // Directions for the four slices with values 8.2, 3.2, 1.4 and 1.2.
        let mut bearing = view.rot_y as f32 - 90.0;
        let angles = [8.2, 3.2, 1.4, 1.2].map(|value| {
            let sweep = value / 14.0 * 360.0;
            let middle = (bearing + sweep / 2.0).to_radians();
            bearing += sweep;
            middle
        });
        // The WPS radii differ when the same separation applies to different slices.
        for (index, expected_radius) in [(0, 124.98), (2, 107.74)] {
            let projection = word_pie_projection(plot, view, [(angles[index], 0.32)]);
            assert!((projection.radius - expected_radius).abs() < 2.0, "slice {index}: {}", projection.radius);
            assert!((projection.lens - 0.111).abs() < 0.006, "slice {index}: {}", projection.lens);
        }
    }

    #[test]
    fn best_fit_word_pie_labels_use_the_projected_slice_and_label_size() {
        use super::PieFaceTransform;
        use std::f32::consts::FRAC_PI_2;

        let face = PieFaceTransform { center: (276.5, 133.0), tilt: 0.5, lens: 0.0, near_limit: 0.25 };
        let quadrant = (-FRAC_PI_2, 0.0);
        let short = face.best_fit_label((0.0, 0.0), 169.0, quadrant, (16.0, 21.0)).unwrap();
        let long = face.best_fit_label((0.0, 0.0), 169.0, quadrant, (76.0, 21.0)).unwrap();
        // WPS positions measured from the label fills at 96 DPI.
        assert!((short.0 - 380.0).abs() < 3.0 && (short.1 - 81.5).abs() < 3.0);
        assert!((long.0 - 364.0).abs() < 3.0 && (long.1 - 89.0).abs() < 3.0);
        let shallow = PieFaceTransform { tilt: 0.07, ..face };
        assert!(shallow.best_fit_label((0.0, 0.0), 169.0, quadrant, (16.0, 21.0)).is_none());
        assert!(face.best_fit_label((0.0, 0.0), 169.0, (-1.0, -0.95), (16.0, 21.0)).is_none());
    }

    #[test]
    fn extruded_word_pie_outline_uses_the_first_stop_at_half_width() {
        use super::{Mark, WordPieOutline, hsla};
        use ibis_doc_model::{LineCompound, LineDash, LineJoin};

        let first = Color { alpha: 128, ..Color::opaque(Rgb(0xFE0020)) };
        let unit = WORD_CHART_EMU_PER_PIXEL;
        let scale = 1.0 / unit as f32;
        let mut stroke = Stroke::solid(Color::BLACK, 3 * unit).with_dash(LineDash::Dash).with_fill(Fill::Linear {
            angle: 5_400_000,
            scaled: true,
            stops: vec![GradientStop { position: 0, color: first }, GradientStop { position: 100_000, color: Color::WHITE }],
        });
        stroke.compound = LineCompound::Double;
        let line = WordPieOutline::extruded(&stroke, scale).unwrap();
        let mark = line.mark(vec![(1.0, 2.0), (3.0, 4.0)], false);
        assert!(matches!(mark, Mark::StrokeBand(_, width, color, false, LineCap::Flat, LineJoin::Miter)
            if (width - 1.5).abs() < 0.001 && color == hsla(first)));
        stroke.width = 0;
        assert!(WordPieOutline::extruded(&stroke, scale).is_none());
    }

    #[test]
    fn word_pie_lower_rim_clips_at_the_viewing_tangents() {
        use super::{PieFaceTransform, visible_pie_wall_arcs};
        use std::f32::consts::{PI, TAU};

        let lens: f32 = 0.1;
        let tangent = lens.asin();
        let visible: Vec<_> = visible_pie_wall_arcs(-0.3, TAU - 0.3, 0.0, lens).collect();
        assert_eq!(visible, [(tangent, PI - tangent)]);
        let visible: Vec<_> = visible_pie_wall_arcs(TAU - 0.3, TAU + 1.0, 0.0, lens).collect();
        assert_eq!(visible, [(TAU + tangent, TAU + 1.0)]);
        assert!(visible_pie_wall_arcs(PI, TAU, 0.0, lens).next().is_none());

        let project = PieFaceTransform { center: (200.0, 150.0), tilt: 0.55, lens: 0.004, near_limit: 0.25 };
        let (x, y) = (16.0, 23.0);
        let (radius, depth, depth_lens) = (80.0, 25.0, 0.003);
        let (phase, cutoff) = project.wall_tangents((x, y), radius, depth_lens);
        let visible: Vec<_> = visible_pie_wall_arcs(0.0, TAU, phase, cutoff).collect();
        assert_eq!(visible.len(), 1);
        let (start, end) = visible[0];
        let at = |angle: f32, down| project.at((x + radius * angle.cos(), y + radius * angle.sin()), down, depth_lens);
        let facing = |angle| {
            let (x0, y0) = at(angle - 0.001, 0.0);
            let (x1, y1) = at(angle + 0.001, 0.0);
            let (top_x, top_y) = at(angle, 0.0);
            let (bot_x, bot_y) = at(angle, depth);
            (bot_x - top_x) * (y1 - y0) - (bot_y - top_y) * (x1 - x0)
        };
        assert!(facing(start - 0.01) < 0.0 && facing(start + 0.01) > 0.0);
        assert!(facing(end - 0.01) > 0.0 && facing(end + 0.01) < 0.0);
    }

    #[test]
    fn solid_pie_face_uses_the_measured_wps_light_ramp() {
        let green = Color { alpha: 128, ..Color::opaque(Rgb(0x16DA52)) };
        assert_eq!(word_pie_top_light(green), Color { rgb: Rgb(0x1DE95B), ..green });
        let yellow = Color::opaque(Rgb(0xF3C400));
        assert_eq!(word_pie_top_light(yellow).rgb, Rgb(0xFFD206));
    }

    #[test]
    fn implicit_word_pie_legend_lights_solid_fills_with_a_contour() {
        use super::{hsla, pie_legend_color};
        use ibis_doc_model::{ChartShape3D, Series};

        let blue = Color::opaque(Rgb(0x19347F));
        let fill = Fill::Solid(blue);
        let mut series = Series {
            name: "Series".into(), categories: vec![], values: vec![], format: "General".into(),
            fill: fill.clone(), stroke: None, point_fills: vec![], point_strokes: vec![],
            explosion: 0, point_explosions: vec![], shape_3d: Default::default(), point_shapes_3d: vec![],
            marker: None, smooth: false, labels: None, trendline: None, error_bars: None, x_values: vec![],
            bubble_sizes: vec![], bubble_3d: false, has_format: true, has_outline: false,
            outer_shadow: None, point_outer_shadows: vec![], inner_shadow: None, glow: None,
        };
        let color = |series: &Series, index, implicit_view| pie_legend_color(series, index, &fill, implicit_view);
        assert_eq!(color(&series, 0, true), Some(hsla(blue)));
        series.shape_3d.contour_width = 25_400;
        let lit = Color::opaque(Rgb(0x203C8A));
        assert_eq!(color(&series, 0, true), Some(hsla(lit)));
        assert_eq!(color(&series, 0, false), Some(hsla(blue)));

        // A point with its own outline no longer inherits the series contour.
        series.point_strokes.push((0, Some(Stroke::solid(blue, 9_525))));
        assert_eq!(color(&series, 0, true), Some(hsla(blue)));
        assert_eq!(color(&series, 1, true), Some(hsla(lit)));
        series.point_shapes_3d.push((0, ChartShape3D { contour_width: 25_400, flat_material: None }));
        assert_eq!(color(&series, 0, true), Some(hsla(lit)));
        series.shape_3d.flat_material = Some(true);
        assert_eq!(color(&series, 0, true), Some(hsla(blue)));
    }

    #[test]
    fn automatic_flat_pie_fits_the_wps_title_band_and_outer_label_inset() {
        let mut chart = Chart::empty();
        chart.title = Some(ChartTitle {
            text: "Sales".into(), style: ibis_doc_model::ChartText { size: 1_400, ..Default::default() }, at: None,
        });
        chart.border = Some(Stroke::solid(Color::BLACK, 6_350));
        // At 96 DPI this 14 pt title leaves a plot from y=52.08 to y=298.73.
        let plot = Area { x: 14.0, y: 52.08, w: 522.87, h: 246.65 };
        let face = word_pie_flat_plot(&chart, plot, false, 1.0);
        // The fitted WPS center is y=176.17, including the one-pixel export margin.
        assert!(((face.y + face.h / 2.0) - 175.17).abs() < 0.15);
        assert!((face.h / 2.0 - 123.26).abs() < 0.15);
        let with_labels = word_pie_flat_plot(&chart, plot, true, 1.0);
        assert!(((with_labels.y + with_labels.h / 2.0) - 175.17).abs() < 0.15);
        assert!((with_labels.h / 2.0 - 108.47).abs() < 0.2);
    }

    #[test]
    fn only_two_stops_at_the_endpoints_get_the_wps_color_ramp() {
        let red = Color::opaque(Rgb(0xFF0000));
        let blue = Color::opaque(Rgb(0x0000FF));
        let stops = [
            GradientStop { position: 0, color: red },
            GradientStop { position: 100_000, color: blue },
        ];
        let ramp = word_chart_gradient_stops(&stops);
        assert_eq!(ramp.iter().map(|s| s.position).collect::<Vec<_>>(), [0, 25_000, 50_000, 75_000, 100_000]);
        assert_eq!(ramp.iter().map(|s| s.color.rgb.0).collect::<Vec<_>>(), [0xFF0000, 0xEB006B, 0xB900B9, 0x6B00EB, 0x0000FF]);
        let shortened = [stops[0], GradientStop { position: 90_000, ..stops[1] }];
        assert_eq!(word_chart_gradient_stops(&shortened).as_ref(), &shortened);
        let third = [stops[0], GradientStop { position: 99_999, ..stops[1] }, stops[1]];
        assert_eq!(word_chart_gradient_stops(&third).as_ref(), &third);
    }

    #[test]
    fn collapsed_shadow_reserves_the_padding_from_wps_export() {
        let frame = EmuRect::new(0, 0, 5_256_530, 2_988_310);
        let mut border = Stroke::solid(Color::BLACK, 9_525);
        let shadow = Shadow {
            sx: 0,
            sy: 0,
            align: TileAlign::Bottom,
            ..Shadow::simple(Color::BLACK, 63_500, 37_357, 2_700_000)
        };
        let pixels = |bounds: EmuRect| (bounds.width / WORD_CHART_EMU_PER_PIXEL, bounds.height / WORD_CHART_EMU_PER_PIXEL);
        let base = word_chart_png_bounds(frame, Some(&border), None);
        assert_eq!(pixels(base), (554, 316));
        let bottom = word_chart_png_bounds(frame, Some(&border), Some(shadow));
        assert_eq!(pixels(bottom), (554, 320));
        assert_eq!((bottom.x, bottom.y), (base.x, base.y));
        let left = word_chart_png_bounds(frame, Some(&border), Some(Shadow {
            blur: 50_800, distance: 38_100, align: TileAlign::TopLeft, ..shadow
        }));
        assert_eq!(pixels(left), (556, 316));
        assert_eq!(left.x, base.x - WORD_CHART_EMU_PER_PIXEL);
        border.cap = LineCap::Round;
        let rounded = word_chart_png_bounds(frame, Some(&border), Some(shadow));
        assert_eq!(pixels(rounded), (554, 322));
        assert_eq!((rounded.x, rounded.y), (base.x, base.y));
    }
}

#[cfg(test)]
mod scale_tests {
    use super::{Scale, bar_tick_intervals};

    #[test]
    fn word_xy_drops_the_extra_interval_only_when_the_data_starts_between_ticks() {
        let between_ticks = Scale::fit_word_xy(42.68, 46.12, None, 10.0);
        assert_eq!(between_ticks.min, 42.5);
        assert_eq!(between_ticks.step, 0.5);

        let on_tick = Scale::fit_word_xy(0.039, 0.045, None, 10.0);
        assert!((on_tick.min - 0.038).abs() < 1e-12);
        assert!((on_tick.step - 0.001).abs() < 1e-12);
    }

    #[test]
    fn word_box_plot_axis_ends_at_the_tick_below_the_minimum() {
        let scale = Scale::fit_with_padding(-78.0, 128.0, None, 10.0, 0.05, false);
        assert_eq!(scale.ticks(), vec![-100.0, -50.0, 0.0, 50.0, 100.0, 150.0]);
    }

    #[test]
    fn horizontal_decimal_data_uses_integer_tick_labels() {
        // Office's automatically scaled bar: the values reach 7.3, but
        // the axis labels are 0, 2, 4, 6 and 8, not decimal data values.
        let intervals = bar_tick_intervals(None, 0.0, 7.3, 180.0, 1.0);
        let scale = Scale::fit(0.0, 7.3, None, intervals);
        assert_eq!(scale.ticks(), vec![0.0, 2.0, 4.0, 6.0, 8.0]);
        assert!(scale.max >= 7.3);
    }

    #[test]
    fn horizontal_small_ranges_keep_fractional_ticks() {
        let intervals = bar_tick_intervals(None, 0.0, 0.73, 240.0, 1.0);
        let scale = Scale::fit(0.0, 0.73, None, intervals);
        assert!((scale.step - 0.2).abs() < 1e-12);
        assert!((scale.max - 0.8).abs() < 1e-12);
        assert!((scale.at(0.4) - 0.5).abs() < 1e-6);
    }
}

#[cfg(test)]
mod marker_tests {
    use super::marker_fill;
    use ibis_doc_model::{Color, Fill, Marker, MarkerSymbol, Rgb, Series};

    #[test]
    fn marker_keeps_its_fill_and_point_overrides() {
        let blue = Fill::Solid(Color::opaque(Rgb(0x4472c4)));
        let red = Fill::Solid(Color::opaque(Rgb(0xff0000)));
        let green = Fill::Solid(Color::opaque(Rgb(0x00ff00)));
        let marker = Marker { source: None, symbol: MarkerSymbol::Circle, size: 5, fill: red.clone(), edge: None };
        let series = Series {
            name: "S1".into(), categories: vec![], values: vec![], format: "General".into(),
            fill: blue, stroke: None, point_fills: vec![(1, green.clone()), (2, Fill::None)],
            point_strokes: vec![], explosion: 0, point_explosions: vec![], shape_3d: Default::default(), point_shapes_3d: vec![], marker: Some(marker.clone()), smooth: false, labels: None, trendline: None, error_bars: None, x_values: vec![], bubble_sizes: vec![], bubble_3d: false, has_format: true, has_outline: true,
            outer_shadow: None,
            point_outer_shadows: Vec::new(),
            inner_shadow: None,
            glow: None,
        };
        assert_eq!(marker_fill(&series, 0, &marker), &red);
        assert_eq!(marker_fill(&series, 1, &marker), &green);
        assert_eq!(marker_fill(&series, 2, &marker), &Fill::None);
        let unfilled = Marker { fill: Fill::None, ..marker };
        assert_eq!(marker_fill(&series, 0, &unfilled), &Fill::None);
    }

    /// #225: a marker's edge (set by the pure black and white print) is a closed line round its shape; the legend key of a series takes the series' own fill, so
    /// the black, white and striped series of that print have a black, a white and a striped (drawn black) key.
    #[test]
    fn a_marker_has_its_edge_and_the_legend_key_follows_the_series_fill() {
        use super::{Mark, marker_marks, series_color};
        let marker = Marker { source: None, symbol: MarkerSymbol::Square, size: 5, fill: Fill::Solid(Color::BLACK), edge: Some(ibis_doc_model::Stroke::solid(Color::BLACK, 7_620)) };
        let marks = marker_marks(&marker, 0, 10.0, 10.0, 5.0, gpui_kit::hsla(0.0, 0.0, 0.0, 1.0), Some(gpui_kit::hsla(0.0, 0.0, 0.0, 1.0).into()), 1.0);
        assert!(marks.iter().any(|m| matches!(m, Mark::Fill(..))) && marks.iter().any(|m| matches!(m, Mark::Stroke(p, w, _) if p.first() == p.last() && (*w - 0.6).abs() < 1e-3)));
        let mut series = Series {
            name: "S".into(), categories: vec![], values: vec![], format: "General".into(),
            fill: Fill::Solid(Color::BLACK), stroke: Some(ibis_doc_model::Stroke::solid(Color::BLACK, 7_620)), point_fills: vec![],
            point_strokes: vec![], explosion: 0, point_explosions: vec![], shape_3d: Default::default(), point_shapes_3d: vec![], marker: None, smooth: false, labels: None, trendline: None, error_bars: None, x_values: vec![], bubble_sizes: vec![], bubble_3d: false, has_format: false, has_outline: false,
            outer_shadow: None,
            point_outer_shadows: Vec::new(),
            inner_shadow: None,
            glow: None,
        };
        assert_eq!(series_color(&series).map(|c| c.l), Some(0.0), "a black series: a black key");
        series.fill = Fill::Solid(Color::WHITE);
        assert_eq!(series_color(&series).map(|c| c.l), Some(1.0), "a white series: a white key");
        series.fill = Fill::Pattern { preset: "dkUpDiag".into(), foreground: Color::BLACK, background: Color::WHITE };
        assert_eq!(series_color(&series).map(|c| c.l), Some(0.0), "a striped series: its edge's black");
    }
}

#[cfg(test)]
mod shadow_tests {
    use super::{Mark, chart_mark_shadow, soft_shadow};
    use ibis_doc_model::{Shadow, TileAlign};
    use std::borrow::Cow;

    #[test]
    fn column_shadow_keeps_its_base_and_projects_its_top() {
        let bar = [(10.0, 110.0), (30.0, 110.0), (30.0, 10.0), (10.0, 10.0)];
        let shadow = Shadow {
            sy: 23_000, kx: -1_200_000, align: TileAlign::BottomLeft, blur: 76_200,
            ..Shadow::default()
        };
        let Some(Mark::Shadow(polygons, sigma, _)) =
            chart_mark_shadow(vec![Cow::Borrowed(&bar)], shadow, 1.0 / 9_525.0)
        else {
            panic!("expected a projected shadow");
        };
        let outline = &polygons[0][0];
        assert_eq!(&outline[..2], &bar[..2]);
        assert!((outline[2].0 - 66.397).abs() < 0.001);
        assert!((outline[2].1 - 87.0).abs() < 0.001);
        assert!((sigma - 8.0 / 3.0).abs() < 0.001);
    }

    /// Chart style 10: a bar's soft shadow reaches about 3 pt out, lies 1.8 pt lower than the bar, and is
    /// drawn as layers from the widest to the narrowest (GitHub #22: the chart of style 10 has a shadow).
    #[test]
    fn a_bars_shadow_is_layers_from_the_widest_down_a_little() {
        let scale = 1.0 / 12_700.0; // one pixel per point
        let bar = vec![(10.0, 20.0), (30.0, 20.0), (30.0, 60.0), (10.0, 60.0)];
        let mut marks = Vec::new();
        soft_shadow(&mut marks, &bar, scale);
        let rects: Vec<&Vec<(f32, f32)>> = marks.iter().map(|m| match m { Mark::Fill(points, _) => points, _ => panic!("a fill") }).collect();
        assert_eq!(rects.len(), 6);
        let widths: Vec<f32> = rects.iter().map(|r| r[1].0 - r[0].0).collect();
        assert!(widths.windows(2).all(|w| w[0] > w[1]), "the widest first: {widths:?}");
        // The widest reaches 2 sigma = 3.15 pt out of the bar at the sides, and is moved 1.8 pt down.
        assert!((widths[0] - (20.0 + 2.0 * 3.15)).abs() < 0.05, "{widths:?}");
        assert!((rects[0][0].1 - (20.0 - 3.15 + 1.8)).abs() < 0.05, "{:?}", rects[0]);
        assert!((rects[0][2].1 - (60.0 + 3.15 + 1.8)).abs() < 0.05, "{:?}", rects[0]);
    }
}

#[cfg(test)]
mod dash_line_tests {
    use super::{Mark, push_stroke};
    use ibis_doc_model::{Color, LineDash, Rgb, Stroke};

    const ALL: [LineDash; 10] = [
        LineDash::Dot, LineDash::Dash, LineDash::LgDash, LineDash::DashDot, LineDash::LgDashDot, LineDash::LgDashDotDot,
        LineDash::SysDash, LineDash::SysDot, LineDash::SysDashDot, LineDash::SysDashDotDot,
    ];

    /// The marks `push_stroke` makes of a line of `dash` along `points`, `width` wide.
    fn marks_of(dash: LineDash, points: Vec<(f32, f32)>, width: f32) -> Vec<Mark> {
        let mut stroke = Stroke::solid(Color::opaque(Rgb(0xff0000)), 12_700);
        stroke.dash = dash;
        let mut marks = Vec::new();
        push_stroke(&mut marks, points, width, &stroke);
        marks
    }

    /// Every line type (`a:prstDash`, ECMA-376 §20.1.10.48), at several widths, is one mark: the whole line with its
    /// pattern, the lengths of the pattern in line widths (a line thinner than a pixel dashes as one of a pixel).
    #[test]
    fn every_dash_type_is_one_dashed_line_in_its_pattern_at_every_width() {
        let line = vec![(0.0, 5.0), (400.0, 5.0)];
        for dash in ALL {
            for width in [0.25f32, 1.0, 2.0, 3.5] {
                let marks = marks_of(dash, line.clone(), width);
                match marks.as_slice() {
                    [Mark::Dashed(points, w, _, pattern)] => {
                        assert_eq!(points, &line, "{dash:?} at {width}: the line whole");
                        assert_eq!(*w, width, "{dash:?}: as wide as the line");
                        let want: Vec<f32> = dash.pattern().iter().map(|l| l * width.max(1.0)).collect();
                        assert_eq!(pattern, &want, "{dash:?} at {width}: the pattern in line widths");
                        assert_eq!(pattern.len() % 2, 0, "{dash:?}: dashes and gaps in turn");
                    }
                    other => panic!("{dash:?} at {width}: one dashed line, got {} marks", other.len()),
                }
            }
        }
    }

    /// A solid line is a line; a line of one point is left to be a (nothing) line, not dashed; a bend keeps its corner.
    #[test]
    fn a_solid_line_is_one_line_and_a_bend_keeps_its_corner() {
        let solid = Stroke::solid(Color::opaque(Rgb(0)), 3_175);
        let mut marks = Vec::new();
        push_stroke(&mut marks, vec![(0.0, 0.0), (20.0, 0.0)], 0.25, &solid);
        assert!(matches!(marks.as_slice(), [Mark::Stroke(points, w, _)] if points.len() == 2 && *w == 0.25));
        let one = marks_of(LineDash::Dash, vec![(1.0, 1.0)], 1.0);
        assert!(matches!(one.as_slice(), [Mark::Stroke(points, ..)] if points.len() == 1), "a point is not dashed");
        let bent = vec![(0.0, 0.0), (10.0, 0.0), (10.0, 20.0)];
        let marks = marks_of(LineDash::Dash, bent.clone(), 1.0);
        assert!(matches!(marks.as_slice(), [Mark::Dashed(points, ..)] if *points == bent), "the corner stays");
    }

    #[test]
    fn word_pie_solid_compound_outline_leaves_gaps_between_bands() {
        use super::{WORD_CHART_EMU_PER_PIXEL, push_pie_slice_outline};
        use ibis_doc_model::LineCompound;

        let outline = [(12.0, 12.0), (90.0, 12.0), (90.0, 70.0), (12.0, 70.0), (12.0, 12.000_1)];
        let unit = WORD_CHART_EMU_PER_PIXEL;
        let mut stroke = Stroke::solid(Color::BLACK, 4 * unit);
        let scale = 1.0 / unit as f32;
        for (compound, expected) in [(LineCompound::Double, 2), (LineCompound::Triple, 3)] {
            stroke.compound = compound;
            let mut marks = Vec::new();
            push_pie_slice_outline(&mut marks, &outline, &stroke, scale, true);
            assert_eq!(marks.len(), expected, "{compound:?}");
            for (mark, &(start, end)) in marks.iter().zip(compound.bands()) {
                let Mark::StrokeBand(points, width, _, true, _, _) = mark else { panic!("expected a closed stroke band") };
                assert_eq!(points.len(), 4);
                assert!((points[0].1 - (12.0 + 4.0 * ((start + end) / 2.0 - 0.5))).abs() < 0.001);
                assert!((width - (end - start) * 4.0).abs() < 0.001);
            }
        }
        let mut marks = Vec::new();
        push_pie_slice_outline(&mut marks, &outline, &stroke, scale, false);
        assert!(matches!(marks.as_slice(), [Mark::Stroke(_, width, _)] if (*width - 4.0).abs() < 0.001));
    }
}

#[cfg(test)]
mod powerpoint_chart_tests {
    use super::{Area, nice_step, percent_format_without_decimals, pie_label_on_two_lines, powerpoint_3d_box, tick_intervals, whole_percentages};
    use ibis_doc_model::View3D;

    #[test]
    fn word_pie_data_label_height_uses_its_requested_typeface() {
        use super::{ChartText, word_pie_label_line};

        let style = ChartText {
            size: 1600,
            font: Some("Arial".into()),
            east_asian_font: Some("微软雅黑".into()),
            ..ChartText::default()
        };
        assert!((word_pie_label_line("8.2", &style, 4.0 / 3.0) - 25.6).abs() < 0.001);
        assert!((word_pie_label_line("食品", &style, 4.0 / 3.0) - 80.0 / 3.0).abs() < 0.001);
    }

    #[test]
    fn word_pie_label_wrap_keeps_delimiters_with_their_preceding_text() {
        use super::wrap_word_pie_line;

        let wrap = |text: &str, max_width| {
            let glyphs = text.char_indices().map(|(byte, ch)| (byte, ch, if ch.is_ascii() { 0.5 } else { 1.0 })).collect::<Vec<_>>();
            let mut lines = Vec::new();
            wrap_word_pie_line(text, &glyphs, max_width, &mut lines);
            lines.join("\n")
        };
        assert_eq!(wrap("第一季度, 8.2", 4.5), "第一季度,\n8.2");
        assert_eq!(wrap("第一季度, 8.2", 4.1), "第一季度,\n8.2");
        assert_eq!(wrap("第一季度, 8.2", 4.0), "第一季\n度, 8.2");
        assert_eq!(wrap("第一季度, 8.2", 3.6), "第一季\n度, 8.2");
        for delimiter in ["，", "、", "。", "）", "："] {
            assert_eq!(wrap(&format!("第一季度{delimiter}8.2"), 4.1), format!("第一季度{delimiter}\n8.2"));
        }
        assert_eq!(wrap("Wholesale Trade", 4.5), "Wholesale\nTrade");
        assert_eq!(wrap("WholesaleTrade", 4.5), "Wholesale\nTrade");
    }

    /// PowerPoint's automatic value axis (0..20, 10pt text): the most intervals that fit a plot of each height are `floor(height / (1.2 x size) - 0.5)`, at most
    /// ten, and the step is the smallest 1, 2 or 5 times a power of ten with so few intervals: in PowerPoint's PDFs the plots 20.4, 44.0, 67.6, 91.3, 122.8 and
    /// 162.1pt high have 1, 2, 4, 4, 4 and 10 intervals (steps 20, 10, 5, 5, 5 and 2), that is at most 1, 3, 5, 7, 9 and 10.
    #[test]
    fn a_value_axis_has_the_intervals_that_one_more_label_fit_in_the_height_and_half_a_label() {
        let at = |h: f32| tick_intervals(None, 0.0, 20.0, h, false, 1.0, false, false);
        assert_eq!(at(20.4), 1.0);
        assert_eq!(at(44.03), 3.0);
        assert_eq!(at(67.65), 5.0);
        assert_eq!(at(91.27), 7.0);
        assert_eq!(at(122.77), 9.0);
        assert_eq!(at(162.14), 10.0);
        assert_eq!(at(253.92), 10.0);
        // the step that follows from them (range 0..20)
        let step = |n: f64| nice_step(20.0 / n);
        assert_eq!([at(20.4), at(44.03), at(67.65), at(122.77), at(162.14)].map(step), [20.0, 10.0, 5.0, 5.0, 2.0]);
    }

    /// PowerPoint's PDF `chart-label-separator-sweep` (pie, no separator): the label of the category name and the percentage is on two lines (`Alpha` over `55%`), the other five
    /// combinations on one line with commas (`Echo, 0.9`; `8.2, 55%`; `Alpha, 8.2, 55%`; `Series, 8.2`; `Series, Alpha, 8.2`).
    #[test]
    fn a_pie_label_is_on_two_lines_only_for_the_category_and_the_percentage() {
        let labels = |cat: bool, val: bool, pct: bool, ser: bool| ibis_doc_model::DataLabels { show_category: cat, show_value: val, show_percent: pct, show_series_name: ser, ..Default::default() };
        assert!(pie_label_on_two_lines(&labels(true, false, true, false)));
        for (cat, val, pct, ser) in [(true, true, false, false), (false, true, true, false), (true, true, true, false), (false, true, false, true), (true, true, false, true)] {
            assert!(!pie_label_on_two_lines(&labels(cat, val, pct, ser)), "{cat} {val} {pct} {ser}");
        }
        let named = ibis_doc_model::DataLabels { separator: Some("; ".into()), ..labels(true, false, true, false) };
        assert!(!pie_label_on_two_lines(&named), "a separator the file names is used as it is");
    }

    /// PowerPoint's PDF `chart-pie-percent-rounding` (labels `0%`): the whole percentages add up to 100 (the largest fractions get the missing ones, the first of equals first).
    #[test]
    fn whole_percentages_add_up_to_one_hundred() {
        let n = |v: &[f64]| v.iter().map(|x| Some(ibis_doc_model::Number(*x))).collect::<Vec<_>>();
        let whole = |v: &[f64]| whole_percentages(&n(v), false).unwrap().into_iter().flatten().collect::<Vec<_>>();
        assert_eq!(whole(&[8.2, 3.2, 1.4, 1.2, 0.9]), [55, 22, 9, 8, 6]);
        assert_eq!(whole(&[1.0, 1.0, 1.0]), [34, 33, 33]);
        assert_eq!(whole(&[1.0, 2.0, 3.0]), [17, 33, 50]);
        assert_eq!(whole(&[1.0, 1.0, 1.0, 1.0]), [25, 25, 25, 25]);
        assert_eq!(whole(&[1.0, 1.0, 1.0, 1.0, 1.0]), [20, 20, 20, 20, 20]);
        assert_eq!(whole(&[5.5, 4.5, 3.5, 2.5, 1.5]), [31, 26, 20, 14, 9]);
        assert!(whole_percentages(&n(&[0.0, 0.0]), false).is_none());
        for f in ["0%", "#0%", "#,##0%", "0 %", "0%;-0%"] {
            assert!(percent_format_without_decimals(f), "{f}");
        }
        for f in ["0.0%", "0.00%", "#,##0.0%", "General", "0"] {
            assert!(!percent_format_without_decimals(f), "{f}");
        }
    }

    #[test]
    fn projected_word_pie_percentages_round_the_magnitudes_and_keep_the_signs() {
        let values = [10.0, -3.0, 2.0, -1.0, 0.0].map(|value| Some(ibis_doc_model::Number(value)));
        // WPS Word rendered 63%, -19%, 12% and -6%, with no slice for zero.
        let rounded = whole_percentages(&values, true).unwrap();
        assert_eq!(rounded, [Some(63), Some(-19), Some(12), Some(-6), None]);
        assert_eq!(whole_percentages(&values, false).unwrap(), [Some(83), None, Some(17), None, None]);
    }

    /// PowerPoint's 3-D box (rotX 15, rotY 20, depth 100%, 12 categories, one series) in a 351.9 x 249.66pt plot area: the front plane is 0.3548 of its width high
    /// (0.5 x 249.66 / 351.9), the depth goes right by sin(20) and up by sin(15) of a band; an explicit height percentage is half of it times the width.
    #[test]
    fn a_3d_box_has_the_depth_of_a_band_and_the_height_of_the_plot_ratio() {
        let inner = Area { x: 97.0, y: 68.66, w: 351.9, h: 249.66 };
        let view = View3D::default();
        let (front, dx, dy) = powerpoint_3d_box(inner, &view, 12, 1, 150, 0, 1.0);
        let band = front.w / 12.0;
        assert!((dx / band - 20f32.to_radians().sin()).abs() < 1e-4, "{dx} {band}");
        assert!((dy / band - 15f32.to_radians().sin()).abs() < 1e-4, "{dy} {band}");
        assert!((front.h / front.w - 0.5 * 249.66 / 351.9).abs() < 1e-4, "{} {}", front.h, front.w);
        assert!((front.w + dx - inner.w).abs() < 1e-3, "the box fills the plot area");
        let half = View3D { height_percent: Some(50), ..view };
        let (front, ..) = powerpoint_3d_box(inner, &half, 12, 1, 150, 0, 1.0);
        assert!((front.h / front.w - 0.25).abs() < 1e-4);
        // hPercent 200 is as high as wide: it is the height that limits the box.
        let tall = View3D { height_percent: Some(200), ..view };
        let (front, _, dy) = powerpoint_3d_box(inner, &tall, 12, 1, 150, 0, 1.0);
        assert!((front.h / front.w - 1.0).abs() < 1e-4);
        assert!((front.h + dy - inner.h).abs() < 1e-3);
        // Clustered (side by side): the depth of a bar's slot, a band for one series with the gaps at 150, 0.714 of a band for 2, and the plane is as high as the plot ratio.
        let clustered = View3D { series_in_depth: false, ..view };
        let (front, dx1, _) = powerpoint_3d_box(inner, &clustered, 12, 1, 150, 0, 1.0);
        assert!((dx1 / (front.w / 12.0) - 20f32.to_radians().sin()).abs() < 1e-4);
        assert!((front.h / front.w - 249.66 / 351.9).abs() < 1e-4);
        let (front, dx2c, _) = powerpoint_3d_box(inner, &clustered, 12, 2, 150, 0, 1.0);
        assert!((dx2c / (front.w / 12.0) / 20f32.to_radians().sin() - 2.5 / 3.5).abs() < 1e-4);
        // Two series: the depth is twice as deep.
        let (front, dx2, _) = powerpoint_3d_box(inner, &view, 12, 2, 150, 0, 1.0);
        assert!((dx2 / (front.w / 12.0) - 2.0 * 20f32.to_radians().sin()).abs() < 1e-4);
    }
}

#[cfg(test)]
mod excel_3d_chart_tests {
    use super::{Scale, rgb_scaled, tick_intervals_3d, EXCEL_SIDE_FACE, EXCEL_TOP_FACE};

    /// Excel 16's automatic value axis of a 3-D clustered column chart with right-angle axes, by COM, the back wall 71.2, 93.8 and 117.8 pt high (hPercent 30, 40 and 50 % of
    /// the first chart of `x5a-bar3d-walls`, 10 pt labels) and the data sets of `target/x249g/axis_hp.tsv`: the axis has no room above the highest value, and the major unit
    /// is the smallest 1, 2 or 5 times a power of ten with at most `floor(height / 12 - 2)` intervals.
    #[test]
    fn the_value_axis_of_a_3d_chart_has_no_headroom_and_the_steps_that_the_walls_height_fits() {
        // (data minimum, maximum, [(wall height, the axis Excel chose: minimum, maximum, major unit)])
        let cases: [(f64, f64, [(f32, f64, f64, f64); 3]); 4] = [
            (2.0, 5.0, [(71.2, 0.0, 6.0, 2.0), (93.8, 0.0, 5.0, 1.0), (117.8, 0.0, 5.0, 1.0)]),
            (3.0, 12.0, [(71.2, 0.0, 15.0, 5.0), (93.8, 0.0, 15.0, 5.0), (117.8, 0.0, 12.0, 2.0)]),
            (10.0, 29.0, [(71.2, 0.0, 30.0, 10.0), (93.8, 0.0, 30.0, 10.0), (117.8, 0.0, 30.0, 5.0)]),
            (3.0, 7.0, [(71.2, 0.0, 10.0, 5.0), (93.8, 0.0, 8.0, 2.0), (117.8, 0.0, 7.0, 1.0)]),
        ];
        for (low, high, heights) in cases {
            for (height, min, max, step) in heights {
                let intervals = tick_intervals_3d(None, height, 1.0);
                let scale = Scale::fit_with(low, high, None, intervals, false);
                assert_eq!((scale.min, scale.max, scale.step), (min, max, step), "data {low}..{high} in a wall {height} pt high");
            }
        }
        // Below zero: the step at or below the lowest value, no further step (Excel: -3, 5, 2 give -3 to 5; -1, 10 give -2 to 10 in steps of 2).
        let scale = Scale::fit_with(-3.0, 5.0, None, 10.0, false);
        assert_eq!((scale.min, scale.max, scale.step), (-3.0, 5.0, 1.0));
        let scale = Scale::fit_with(-1.0, 10.0, None, 10.0, false);
        assert_eq!((scale.min, scale.max, scale.step), (-2.0, 10.0, 2.0));
        // A 2-D chart keeps its room: 3, 5, 2, 4 go to 6.
        assert_eq!(Scale::fit(0.0, 5.0, None, 10.0).max, 6.0);
    }

    /// Excel's faces of a 3-D chart: the side of a column 8080FF is 5252A3, its top 6262C1 (0.64 and 0.76 of each of red, green and blue).
    #[test]
    fn the_faces_of_a_3d_column_show_a_fixed_share_of_its_colour() {
        use gpui_kit::Hsla;
        let blue: Hsla = gpui_kit::rgb(0x8080FF).into();
        let to_bytes = |c: Hsla| {
            let c = c.to_rgb();
            [(c.r * 255.0).round() as i32, (c.g * 255.0).round() as i32, (c.b * 255.0).round() as i32]
        };
        let side = to_bytes(rgb_scaled(blue, EXCEL_SIDE_FACE));
        let top = to_bytes(rgb_scaled(blue, EXCEL_TOP_FACE));
        assert!(side.iter().zip([0x52, 0x52, 0xA3]).all(|(a, b)| (a - b).abs() <= 1), "{side:?}");
        assert!(top.iter().zip([0x62, 0x62, 0xC1]).all(|(a, b)| (a - b).abs() <= 1), "{top:?}");
    }
}

/// The deepest level of a treemap or sunburst that is drawn (GitHub issues #350, #351). Excel's hierarchy charts take a few levels (one column of the data each); 64 is the nesting limit every reader of this program shares for nested tables (`ibis_doc_model::MAX_TABLE_NESTING`), and a chart whose hierarchy is deeper than that is cut there instead of overflowing the stack.
const MAX_TREE_LEVELS: usize = 64;

#[cfg(test)]
mod issue367_long_line_tests {
    use crate::shape_view::MAX_STROKE_POINTS;
    use crate::shape_view::polygon;
    use gpui_kit::{point, px};

    /// GitHub issue #367: a noisy line of 31 744 points came out of the tessellator with more than 65 535 vertices and was not
    /// drawn. Any number of points is drawn, in pieces that share their end points, and a short line stays one path.
    #[test]
    fn a_line_of_many_noisy_points_is_drawn_in_pieces() {
        let line = |n: usize| (0..n).map(|i| point(px(i as f32 * 0.03), px(100.0 + ((i * 7919) % 13) as f32 * 0.5 - 3.0))).collect::<Vec<_>>();
        let build = |piece: &[gpui_kit::Point<gpui_kit::Pixels>]| polygon(piece, Some(px(1.0)), false);
        assert_eq!(crate::shape_view::stroke_pieces(&line(1000), &build).len(), 1);
        for n in [15_000, 31_744, 100_000] {
            let pieces = crate::shape_view::stroke_pieces(&line(n), &build);
            assert!(pieces.len() >= n / MAX_STROKE_POINTS, "{n} points: {} pieces", pieces.len());
            assert!(pieces.iter().all(|p| !p.vertices.is_empty()));
        }
    }

    /// The area of a noisy series (the line along the top and back along the baseline) and a polygon that crosses itself
    /// (which the tessellator splits into many more vertices) draw something at every size, and a closed outline of many
    /// points is drawn too.
    #[test]
    fn a_fill_or_a_closed_outline_of_many_points_still_draws() {
        use crate::shape_view::polygon_pieces;
        use ibis_doc_model::{LineCap, LineJoin};
        let top = |n: usize| (0..n).map(|i| point(px(i as f32 * 0.03), px(100.0 + ((i * 7919) % 13) as f32 * 0.5))).collect::<Vec<_>>();
        for n in [1_000, 31_744, 100_000] {
            let mut area = top(n);
            area.push(point(px(n as f32 * 0.03), px(200.0)));
            area.push(point(px(0.0), px(200.0)));
            assert!(!polygon_pieces(&area, None, true, LineCap::Flat, LineJoin::Miter).is_empty(), "area of {n} points");
            let star: Vec<_> = (0..n).map(|i| { let a = (i * 2_654_435_761usize % 1000) as f32 / 1000.0 * 6.283; point(px(100.0 + 80.0 * a.cos() * (1.0 + (i % 2) as f32)), px(100.0 + 80.0 * a.sin() * (1.0 + (i % 2) as f32))) }).collect();
            assert!(!polygon_pieces(&star, None, true, LineCap::Flat, LineJoin::Miter).is_empty(), "crossing polygon of {n} points");
            assert!(!polygon_pieces(&star, Some(px(1.0)), true, LineCap::Round, LineJoin::Round).is_empty(), "closed outline of {n} points");
        }
    }
}
