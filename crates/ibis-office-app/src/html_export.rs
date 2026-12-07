// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (c) ibis inc.
// Additional terms under AGPL-3.0 section 7(b): see NOTICE.
//! `--export html` (File > Export > Web page of the three screens, GitHub issue #208): the document as one HTML page, with the charts and SmartArt (and the other
//! objects the page cannot draw) rasterised as PNG pictures, in the page as data URIs: the one place that does it. A presentation is its slides
//! (`ibis_formats::slides_html`), a workbook the sheet (`--range`: its number, the first by default), a document its body (`ibis_formats::docx_convert::export_html_with`).

use std::{cell::RefCell, path::Path};

use gpui_kit::HeadlessAppContext;
use ibis_doc_model::{EmuRect, EmuSize, Fill, Presentation, Shape, ShapeKind, Slide, SlideId};

use crate::export::{self, Format, Options, PngCapture};
use crate::render::chart_view::{WORD_CHART_EMU_PER_PIXEL, word_chart_png_area};

/// The shape alone, drawn as `--export png` draws a slide. SmartArt members
/// move with their frame so they stay at the same relative positions.
fn rasterize(presentation: &Presentation, shape: &Shape, members: &[Shape], width: Option<u32>, scratch: &Path, cx: &mut HeadlessAppContext) -> Option<Vec<u8>> {
    let (w, h) = (shape.frame.width.max(12_700), shape.frame.height.max(12_700));
    let frame = EmuRect::new(0, 0, w, h);
    // Word's chart images use a 96 DPI canvas that includes the visible frame effects.
    let word_chart = match &shape.kind {
        ShapeKind::Chart(chart) if chart.word_layout => Some(chart),
        _ => None,
    };
    let area = word_chart.map_or(frame, |chart| word_chart_png_area(chart, frame));
    let width = width.unwrap_or_else(|| {
        if word_chart.is_some() {
            (area.width / WORD_CHART_EMU_PER_PIXEL).clamp(1, 2400) as u32
        } else {
            width_for(shape)
        }
    });
    let mut alone = shape.clone();
    alone.frame = EmuRect::new(-area.x, -area.y, w, h);
    alone.rotation = 0;
    alone.floating = None;
    let mut slide = Slide::new(SlideId(1));
    slide.shapes.push(alone);
    for member in members {
        let mut member = member.clone();
        member.floating = None;
        member.frame.x -= shape.frame.x + area.x;
        member.frame.y -= shape.frame.y + area.y;
        slide.shapes.push(member);
    }
    let mut mini = presentation.clone();
    mini.slide_size = EmuSize::new(area.width, area.height);
    mini.slides = vec![slide];
    mini.flow = None;
    mini.workbook = None;
    let _ = std::fs::remove_dir_all(scratch);
    std::fs::create_dir_all(scratch).ok()?;
    let options = Options {
        format: Format::Png,
        out_dir: scratch.to_path_buf(),
        name: "shape".into(),
        width,
        slides: Vec::new(),
        layout: false,
        file_name: None,
        print_backgrounds: false,
        print_hidden_text: false,
        print_markup: false,
        color: crate::export_print::PrintColor::Color,
        handout: None,
        frame: false,
        handout_landscape: false, dpi: 0, paper: None, fit_paper: true,
        notes_pages: false,
        outline_pages: false,
        notes_source: None,
        handout_marks: Default::default(),
    };
    let capture = match word_chart {
        Some(chart) if area != frame || chart.rounded_corners || fill_can_show_backdrop(&chart.background) => PngCapture::SampledWithAlpha,
        Some(_) => PngCapture::Sampled,
        None => PngCapture::Native,
    };
    export::export_object_png(mini, &options, capture, cx).ok()?;
    std::fs::read(scratch.join("shape-01.png")).ok()
}

fn fill_can_show_backdrop(fill: &Fill) -> bool {
    match fill {
        Fill::Solid(color) => color.alpha < 255,
        Fill::Linear { stops, .. } | Fill::TileLinear { stops, .. } | Fill::Path { stops, .. } => {
            stops.is_empty() || stops.iter().any(|stop| stop.color.alpha < 255)
        }
        Fill::Pattern { foreground, background, .. } => foreground.alpha < 255 || background.alpha < 255,
        Fill::None | Fill::Image(_) | Fill::TileImage { .. } | Fill::Blip(_) => true,
    }
}

/// A page of the width of `shape` in points at twice the points (a picture of 144 dpi), at most 2400 pixels.
fn width_for(shape: &Shape) -> u32 {
    ((shape.frame.width as f64 / 12_700.0 * 2.0).round() as u32).clamp(64, 2400)
}

/// Write `<out_dir>/<name>.html` for the document in `presentation`; `sheet` is the 1-based sheet of a workbook (the first when `None`).
/// An explicit `width` sets the pixel width of each rasterized object. The default follows its physical size.
pub(crate) fn export_html(presentation: &Presentation, out_dir: &Path, name: &str, english: bool, sheet: Option<usize>, width: Option<u32>) -> Result<std::path::PathBuf, String> {
    // One folder for each export: two exports at once in a process (the checks run in threads) would else clear each other's pictures.
    static EXPORTS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let scratch = ibis_doc_model::app_temp::app_temp_dir().join(format!("ibisoffice-html-{}-{}", std::process::id(), EXPORTS.fetch_add(1, std::sync::atomic::Ordering::Relaxed)));
    let renderer = RefCell::new(None);
    let raster = |shape: &Shape, members: &[Shape]| {
        // Reuse the loaded fonts for all objects and both transparency captures.
        let mut renderer = renderer.borrow_mut();
        let (_, cx) = renderer.get_or_insert_with(export::headless_app);
        rasterize(presentation, shape, members, width, &scratch, cx)
    };
    let html = if presentation.flow.is_some() {
        ibis_formats::docx_convert::export_html_with(presentation.flow.as_ref().expect("a document"), &raster)
    } else if presentation.workbook.is_some() {
        let index = sheet.unwrap_or(1).saturating_sub(1);
        crate::xlsx::sheet_html::sheet_to_html_with(presentation, index, &raster).map_err(|e| format!("{e:?}"))?
    } else {
        let labels = ibis_formats::slides_html::Labels::default();
        ibis_formats::slides_html::slides_to_html_with(presentation, name, if english { "en" } else { "ja" }, &labels, &raster).map_err(|e| format!("{e:?}"))?
    };
    let _ = std::fs::remove_dir_all(&scratch);
    let path = out_dir.join(format!("{name}.html"));
    std::fs::write(&path, html).map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(path)
}
