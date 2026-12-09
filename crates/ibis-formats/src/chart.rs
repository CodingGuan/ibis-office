// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (c) ibis inc.
// Additional terms under AGPL-3.0 section 7(b): see NOTICE.
//! DrawingML chart parts (`ppt/charts/chartN.xml`) to [`Chart`].
//!
//! Values come from the caches the part stores next to its formulas; the
//! embedded workbook is not read.

use ibis_doc_model::{
    Axis, AxisCrosses, AxisKind, AxisSourceKind, Chart, ChartDataTable, TimeScale, TimeUnit, ChartGroup, ChartShape3D, ChartText, ChartTitle, ChartType, Color, DataLabels, Fill,
    FractionRect, GradientStop, Grouping, Insets, LabelPiece, LabelPosition, Legend, LegendPosition, LineEnd, Marker,
    MarkerSource, MarkerSourceSymbol, MarkerSymbol, MediaFormat, MediaId, Number, OfPieKind, OfPieSettings, OfPieSplit, PointLabel, RadarStyle, Series, Side, Stroke,
    Trendline, TrendlineType,
    ErrorBarDirection, ErrorBarType, ErrorBarValueType, ErrorBars,
};
use roxmltree::Node;

use crate::reader::drawing_child;
use crate::style::RunProps;
use crate::theme::Colors;
use crate::xml::{attr, attr_bool, attr_i64, child, children, elements, path};

/// `c:foo val="…"`.
fn val<'a>(node: Node<'a, '_>, name: &str) -> Option<&'a str> {
    child(node, name).and_then(|n| attr(n, "val"))
}

// Crossing metadata is chart-namespace specific. Foreign same-name nodes
// remain opaque in original XML and must never supply typed values.
const CHART_NS: &str = "http://schemas.openxmlformats.org/drawingml/2006/chart";
fn unqualified_val<'a>(node: Node<'a, '_>) -> Option<&'a str> {
    node.attributes().find(|a| a.name() == "val" && a.namespace().is_none()).map(|a| a.value())
}
fn axis_val<'a>(node: Node<'a, '_>, name: &str) -> Option<&'a str> {
    elements(node).find(|n| n.has_tag_name((CHART_NS, name)))
        .and_then(unqualified_val)
}

/// Some producers serialize the 32-bit identifier as a signed decimal.
pub(crate) fn parse_axis_id(value: &str) -> Option<u32> {
    let value = value.trim();
    value.parse::<u32>().ok().or_else(|| value.parse::<i32>().ok().map(|id| id as u32))
}

fn val_bool(node: Node, name: &str) -> Option<bool> {
    child(node, name).map(|n| attr_bool(n, "val").unwrap_or(true))
}

fn val_f64(node: Node, name: &str) -> Option<f64> {
    val(node, name)?.trim().parse().ok()
}

/// Read a chart part's root (`c:chartSpace`).
pub(crate) fn read(space: Node, colors: &Colors) -> Option<Chart> {
    read_in(space, colors, true)
}

#[cfg(test)]
pub(crate) fn read_word(space: Node, colors: &Colors) -> Option<Chart> {
    read_word_with_media(space, colors, &mut |_| None)
}

pub(crate) fn read_word_with_media(
    space: Node,
    colors: &Colors,
    media: &mut dyn FnMut(&str) -> Option<(MediaId, MediaFormat)>,
) -> Option<Chart> {
    read_with_layout(space, colors, true, true, media)
}

#[cfg(test)]
mod view3d_tests {
    use super::*;

    #[test]
    fn word_chart_placeholder_title_follows_chart_language() {
        let theme = crate::theme::Theme::default();
        let colors = Colors::new(&theme, None, &[]);
        for (language, title, series, expected) in [
            ("zh-CN", "", "", "图表标题"),
            ("zh-Hans", "", "", "图表标题"),
            ("en-US", "", "", "Chart Title"),
            ("zh-CN", "", "<c:tx><c:strLit><c:pt idx=\"0\"><c:v>系列 1</c:v></c:pt></c:strLit></c:tx>", "系列 1"),
            ("zh-CN", "<c:tx><c:strLit><c:pt idx=\"0\"><c:v>标题</c:v></c:pt></c:strLit></c:tx>", "", "标题"),
        ] {
            let other_series = if series.is_empty() { "<c:ser/>" } else { "" };
            let xml = format!(r#"<c:chartSpace xmlns:c="{CHART_NS}"><c:lang val="{language}"/>
                <c:chart><c:title>{title}</c:title><c:plotArea><c:barChart>
                <c:ser>{series}</c:ser>{other_series}</c:barChart></c:plotArea></c:chart></c:chartSpace>"#);
            let xml = roxmltree::Document::parse(&xml).unwrap();
            let root = xml.root_element();
            assert_eq!(read_word(root, &colors).unwrap().title.unwrap().text, expected);
            if title.is_empty() && series.is_empty() {
                assert_eq!(read(root, &colors).unwrap().title.unwrap().text, "Chart Title");
            }
        }
    }

    #[test]
    fn word_stacked_2d_bars_keep_series_overlap() {
        let theme = crate::theme::Theme::default();
        let colors = Colors::new(&theme, None, &[]);
        for (tag, grouping, overlap, expected_word, expected_other) in [
            ("barChart", "stacked", "", 0, 100),
            ("barChart", "percentStacked", r#"<c:overlap val="-21"/>"#, -21, -21),
            ("barChart", "stacked", r#"<c:overlap val="100"/>"#, 100, 100),
            ("bar3DChart", "stacked", "", 100, 100),
        ] {
            let xml = format!(r#"<c:chartSpace xmlns:c="{CHART_NS}"><c:chart><c:plotArea>
                <c:{tag}><c:grouping val="{grouping}"/>{overlap}<c:ser/></c:{tag}>
                </c:plotArea></c:chart></c:chartSpace>"#);
            let xml = roxmltree::Document::parse(&xml).unwrap();
            let root = xml.root_element();
            let word = read_word(root, &colors).unwrap();
            let other = read(root, &colors).unwrap();
            assert!(matches!(word.groups[0].kind, ChartType::Bar { overlap, .. } if overlap == expected_word));
            assert!(matches!(other.groups[0].kind, ChartType::Bar { overlap, .. } if overlap == expected_other));
        }
    }

    #[test]
    fn word_doughnut_legend_uses_series_for_explicitly_uniform_colors() {
        let theme = crate::theme::Theme::default();
        let colors = Colors::new(&theme, None, &[]);
        for (kind, vary_colors, by_series) in [
            ("doughnutChart", r#"<c:varyColors val="0"/>"#, true),
            ("doughnutChart", r#"<c:varyColors val="false"/>"#, true),
            ("doughnutChart", r#"<c:varyColors val="1"/>"#, false),
            ("doughnutChart", "<c:varyColors/>", false),
            ("doughnutChart", "", false),
            ("doughnutChart", r#"<ext:varyColors val="0"/>"#, false),
            ("pie3DChart", r#"<c:varyColors val="0"/>"#, false),
        ] {
            let xml = format!(r#"<c:chartSpace xmlns:c="{CHART_NS}" xmlns:ext="urn:extension">
                <c:chart><c:plotArea><c:{kind}>{vary_colors}<c:ser/></c:{kind}></c:plotArea>
                <c:legend/></c:chart></c:chartSpace>"#);
            let xml = roxmltree::Document::parse(&xml).unwrap();
            let root = xml.root_element();
            assert_eq!(read_word(root, &colors).unwrap().legend.unwrap().use_series_names, by_series, "{kind}: {vary_colors}");
            assert!(!read(root, &colors).unwrap().legend.unwrap().use_series_names);
        }
    }

    #[test]
    fn word_scatter_uses_curves_when_chart_level_smooth_is_present() {
        let theme = crate::theme::Theme::default();
        let colors = Colors::new(&theme, None, &[]);
        for (style, setting, expected_word, expected_other) in [
            ("marker", r#"<c:smooth val="1"/>"#, true, false),
            ("lineMarker", "<c:smooth/>", true, false),
            ("lineMarker", r#"<c:smooth val="0"/>"#, true, false),
            ("smoothMarker", r#"<c:smooth val="0"/>"#, true, true),
            ("marker", "", false, false),
            ("smoothMarker", "", true, true),
            ("lineMarker", r#"<ext:smooth val="1"/>"#, false, false),
        ] {
            let xml = format!(r#"<c:chartSpace xmlns:c="{CHART_NS}" xmlns:ext="urn:extension">
                <c:chart><c:plotArea><c:scatterChart><c:scatterStyle val="{style}"/>
                <c:ser/>{setting}</c:scatterChart></c:plotArea></c:chart></c:chartSpace>"#);
            let xml = roxmltree::Document::parse(&xml).unwrap();
            let root = xml.root_element();
            let word = read_word(root, &colors).unwrap();
            let other = read(root, &colors).unwrap();
            assert_eq!(word.groups[0].kind, ChartType::Scatter { smooth: expected_word });
            assert_eq!(other.groups[0].kind, ChartType::Scatter { smooth: expected_other });
        }
    }

    #[test]
    fn line_smoothing_inherits_only_chart_namespace_settings() {
        let theme = crate::theme::Theme::default();
        let colors = Colors::new(&theme, None, &[]);
        let xml = format!(r#"<c:chartSpace xmlns:c="{CHART_NS}" xmlns:ext="urn:extension">
            <c:chart><c:plotArea>
            <c:lineChart><c:ser/><c:ser><c:smooth val="0"/></c:ser><c:smooth/></c:lineChart>
            <c:lineChart><c:ser><c:smooth val="1"/></c:ser><c:ser><ext:smooth/></c:ser></c:lineChart>
            </c:plotArea></c:chart></c:chartSpace>"#);
        let xml = roxmltree::Document::parse(&xml).unwrap();
        let chart = read_word(xml.root_element(), &colors).unwrap();
        let smooth: Vec<_> = chart.groups.iter().flat_map(|group| &group.series).map(|series| series.smooth).collect();
        assert_eq!(smooth, [true, false, true, false]);
    }

    #[test]
    fn word_line_markers_keep_their_own_outline() {
        let theme = crate::theme::Theme::default();
        let colors = Colors::new(&theme, None, &[]);
        let xml = format!(r#"<c:chartSpace xmlns:c="{CHART_NS}"
            xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main">
            <c:chart><c:plotArea><c:lineChart><c:ser>
                <c:marker><c:symbol val="circle"/><c:size val="9"/><c:spPr>
                    <a:solidFill><a:srgbClr val="325AD2"/></a:solidFill>
                    <a:ln w="28575"><a:solidFill><a:srgbClr val="FFFFFF"/></a:solidFill></a:ln>
                </c:spPr></c:marker>
            </c:ser></c:lineChart></c:plotArea></c:chart></c:chartSpace>"#);
        let xml = roxmltree::Document::parse(&xml).unwrap();
        let word = read_word(xml.root_element(), &colors).unwrap();
        let marker = word.groups[0].series[0].marker.as_ref().unwrap();
        assert_eq!(marker.fill, Fill::Solid(Color::opaque(ibis_doc_model::Rgb(0x325AD2))));
        let outline = marker.edge.as_ref().unwrap();
        assert_eq!(outline.width, 28_575);
        assert_eq!(outline.color, Color::WHITE);
        let other = read(xml.root_element(), &colors).unwrap();
        assert!(other.groups[0].series[0].marker.as_ref().unwrap().edge.is_none());
    }

    #[test]
    fn word_of_pie_aggregate_takes_the_next_point_color() {
        let theme = crate::theme::Theme::default();
        let colors = Colors::new(&theme, None, &[]);
        for point_style in ["", r#"<c:dPt><c:idx val="2"/><c:spPr>
            <a:solidFill><a:srgbClr val="123456"/></a:solidFill></c:spPr></c:dPt>"#] {
            let xml = format!(r#"<c:chartSpace xmlns:c="{CHART_NS}"
                xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main">
                <c:chart><c:plotArea><c:ofPieChart><c:ofPieType val="pie"/>
                <c:varyColors val="1"/><c:ser>{point_style}<c:val><c:numLit>
                <c:ptCount val="2"/><c:pt idx="0"><c:v>3</c:v></c:pt>
                <c:pt idx="1"><c:v>4</c:v></c:pt></c:numLit></c:val></c:ser>
                </c:ofPieChart></c:plotArea></c:chart></c:chartSpace>"#);
            let xml = roxmltree::Document::parse(&xml).unwrap();
            let chart = read_word(xml.root_element(), &colors).unwrap();
            let series = &chart.groups[0].series[0];
            let expected = if point_style.is_empty() {
                varied_color(2, &colors)
            } else {
                Color::opaque(ibis_doc_model::Rgb(0x123456))
            };
            assert_eq!(series.values.len(), 2);
            assert_eq!(series.point_fills.iter().find(|(index, _)| *index == 2), Some(&(2, Fill::Solid(expected))));
        }
    }

    #[test]
    fn word_bar_picture_fill_keeps_series_and_point_media() {
        let theme = crate::theme::Theme::default();
        let colors = Colors::new(&theme, None, &[]);
        let xml = format!(r#"<c:chartSpace xmlns:c="{CHART_NS}"
            xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main"
            xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships">
            <c:chart><c:plotArea><c:barChart><c:varyColors val="1"/><c:ser>
                <c:spPr><a:blipFill><a:blip r:embed="series"/><a:stretch/></a:blipFill></c:spPr>
                <c:dPt><c:idx val="1"/><c:spPr><a:blipFill><a:blip r:embed="point"/>
                    <a:srcRect l="12500"/><a:stretch/>
                </a:blipFill></c:spPr></c:dPt>
                <c:val><c:numLit><c:ptCount val="3"/>
                    <c:pt idx="0"><c:v>2</c:v></c:pt><c:pt idx="1"><c:v>3</c:v></c:pt>
                    <c:pt idx="2"><c:v>4</c:v></c:pt>
                </c:numLit></c:val>
            </c:ser></c:barChart></c:plotArea></c:chart></c:chartSpace>"#);
        let xml = roxmltree::Document::parse(&xml).unwrap();
        let root = xml.root_element();
        let chart = read_word_with_media(root, &colors, &mut |id| match id {
            "series" => Some((MediaId(41), MediaFormat::Png)),
            "point" => Some((MediaId(42), MediaFormat::Png)),
            _ => None,
        }).unwrap();
        let series = &chart.groups[0].series[0];
        assert_eq!(series.fill, Fill::Image(MediaId(41)));
        let [(1, Fill::Blip(point))] = series.point_fills.as_slice() else {
            panic!("expected only the explicit point picture");
        };
        assert_eq!(point.media, MediaId(42));
        assert_eq!(point.crop.left, 12500);
        let other = read(root, &colors).unwrap();
        assert!(matches!(other.groups[0].series[0].fill, Fill::Solid(_)));
    }

    #[test]
    fn word_three_dimensional_pie_uses_the_manual_outer_plot_rectangle() {
        let theme = crate::theme::Theme::default();
        let colors = Colors::new(&theme, None, &[]);
        let rect = Some(FractionRect { x: 12000, y: 10000, width: 75000, height: 50000 });
        for (kind, target, word, other) in [
            ("pie3DChart", "outer", rect, None),
            ("pie3DChart", "inner", rect, rect),
            ("pie3DChart", "", rect, None),
            ("pieChart", "outer", None, None),
            ("bar3DChart", "outer", None, None),
        ] {
            let layout_target = if target.is_empty() { String::new() } else { format!(r#"<c:layoutTarget val="{target}"/>"#) };
            let xml = format!(r#"<c:chartSpace xmlns:c="{CHART_NS}"><c:chart>
                <c:view3D><c:rotX val="30"/></c:view3D>
                <c:plotArea><c:layout><c:manualLayout>
                    {layout_target}<c:xMode val="edge"/><c:yMode val="edge"/>
                    <c:x val="0.12"/><c:y val="0.10"/><c:w val="0.75"/><c:h val="0.50"/>
                </c:manualLayout></c:layout><c:{kind}/></c:plotArea>
                </c:chart></c:chartSpace>"#);
            let xml = roxmltree::Document::parse(&xml).unwrap();
            let root = xml.root_element();
            assert_eq!(read_word(root, &colors).unwrap().plot_area, word, "{kind} {target}");
            assert_eq!(read(root, &colors).unwrap().plot_area, other, "{kind} {target}");
        }
    }

    #[test]
    fn a_three_dimensional_chart_reads_its_perspective() {
        let theme = crate::theme::Theme::default();
        let colors = Colors::new(&theme, None, &[]);
        for kind in ["bar3DChart", "line3DChart", "area3DChart", "pie3DChart", "surface3DChart"] {
            let xml = format!(r#"<c:chartSpace xmlns:c="{CHART_NS}"><c:chart>
                <c:view3D><c:rAngAx val="0"/><c:perspective val="80"/></c:view3D>
                <c:plotArea><c:{kind}/></c:plotArea>
                </c:chart></c:chartSpace>"#);
            let xml = roxmltree::Document::parse(&xml).unwrap();
            let chart = read(xml.root_element(), &colors).unwrap();
            let view = chart.groups[0].three_d.unwrap();
            assert!(!view.right_angle_axes, "{kind}");
            assert_eq!(view.perspective, Some(80), "{kind}");
        }
    }

    #[test]
    fn only_an_office_perspective_element_supplies_a_default() {
        let theme = crate::theme::Theme::default();
        let colors = Colors::new(&theme, None, &[]);
        for (xml, expected) in [
            ("", None),
            ("<foreign:perspective/>", None),
            ("<c:perspective/>", Some(30)),
            (r#"<c:perspective val="241"/>"#, None),
            (r#"<c:perspective val="0"/>"#, Some(0)),
        ] {
            let xml = format!(r#"<c:chartSpace xmlns:c="{CHART_NS}" xmlns:foreign="urn:foreign">
                <c:chart><c:view3D>{xml}</c:view3D><c:plotArea><c:pie3DChart/></c:plotArea></c:chart>
                </c:chartSpace>"#);
            let xml = roxmltree::Document::parse(&xml).unwrap();
            let chart = read(xml.root_element(), &colors).unwrap();
            assert_eq!(chart.groups[0].three_d.unwrap().perspective, expected);
        }
    }

    #[test]
    fn only_word_uses_zero_as_the_default_pie_rotation() {
        let theme = crate::theme::Theme::default();
        let colors = Colors::new(&theme, None, &[]);
        let xml = format!(r#"<c:chartSpace xmlns:c="{CHART_NS}"><c:chart>
            <c:view3D><c:rotX val="35"/></c:view3D>
            <c:plotArea><c:pie3DChart/></c:plotArea>
            </c:chart></c:chartSpace>"#);
        let xml = roxmltree::Document::parse(&xml).unwrap();
        let root = xml.root_element();
        let word = read_word(root, &colors).unwrap();
        let other = read(root, &colors).unwrap();
        assert_eq!(word.groups[0].three_d.unwrap().rot_y, 0);
        assert_eq!(other.groups[0].three_d.unwrap().rot_y, 20);
    }

    #[test]
    fn only_unformatted_word_3d_charts_use_the_default_word_frame() {
        let theme = crate::theme::Theme::default();
        let colors = Colors::new(&theme, None, &[]);
        for (kind, props, default_frame) in [
            ("pie3DChart", "", true),
            ("pie3DChart", "<c:spPr/>", false),
            ("pie3DChart", r#"<c:spPr><a:solidFill><a:srgbClr val="FFFFFF"/></a:solidFill><a:ln w="9525"><a:solidFill><a:srgbClr val="898989"/></a:solidFill></a:ln></c:spPr>"#, false),
            ("pieChart", "", false),
            ("bar3DChart", "", true),
            ("bar3DChart", "<c:spPr/>", false),
            ("line3DChart", "", true),
            ("area3DChart", "", true),
            ("surface3DChart", "", true),
            ("barChart", "", false),
            ("surfaceChart", "", false),
        ] {
            let xml = format!(r#"<c:chartSpace xmlns:c="{CHART_NS}" xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main">
                <c:chart><c:plotArea><c:{kind}/></c:plotArea></c:chart>{props}
            </c:chartSpace>"#);
            let xml = roxmltree::Document::parse(&xml).unwrap();
            let word = read_word(xml.root_element(), &colors).unwrap();
            assert_eq!(word.word_3d_default_frame, default_frame, "{kind} {props}");
            if default_frame {
                assert_eq!(word.background, Fill::Solid(Color::WHITE));
                assert_eq!(word.border.unwrap().color.rgb, ibis_doc_model::Rgb(0x898989));
            } else if props == "<c:spPr/>" {
                assert_eq!(word.border, None);
            }
            let sheet = read(xml.root_element(), &colors).unwrap();
            assert!(!sheet.word_3d_default_frame);
            if props.is_empty() {
                assert_eq!(sheet.border.unwrap().color.rgb, ibis_doc_model::Rgb(0x868686));
            }
        }
    }

    #[test]
    fn word_3d_pie_fill_replaces_the_series_outline_for_that_point() {
        let theme = crate::theme::Theme::default();
        let colors = Colors::new(&theme, None, &[]);
        let xml = format!(r#"<c:chartSpace xmlns:c="{CHART_NS}" xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main">
            <c:chart><c:plotArea><c:pie3DChart><c:ser>
                <c:spPr><a:ln w="28575"><a:solidFill><a:srgbClr val="20BF0B"/></a:solidFill></a:ln></c:spPr>
                <c:dPt><c:idx val="0"/><c:spPr><a:solidFill><a:srgbClr val="3E97D5"/></a:solidFill></c:spPr></c:dPt>
                <c:dPt><c:idx val="1"/><c:spPr><a:solidFill><a:srgbClr val="3E97D5"/></a:solidFill>
                    <a:ln w="9525"><a:solidFill><a:srgbClr val="FF0000"/></a:solidFill></a:ln>
                </c:spPr></c:dPt>
                <c:dPt><c:idx val="2"/><c:explosion val="10"/></c:dPt>
            </c:ser></c:pie3DChart></c:plotArea></c:chart>
            </c:chartSpace>"#);
        let xml = roxmltree::Document::parse(&xml).unwrap();
        let word = read_word(xml.root_element(), &colors).unwrap();
        let series = &word.groups[0].series[0];
        assert_eq!(series.stroke.as_ref().unwrap().width, 28_575);
        let lines = |series: &Series| {
            series.point_strokes.iter().map(|(i, line)| (*i, line.as_ref().map(|line| line.width))).collect::<Vec<_>>()
        };
        assert_eq!(lines(series), [(0, None), (1, Some(9_525))]);
        let sheet = read(xml.root_element(), &colors).unwrap();
        assert_eq!(lines(&sheet.groups[0].series[0]), [(1, Some(9_525))]);
    }

    #[test]
    fn word_3d_pie_uses_its_series_fill_and_preserves_point_path_gradients() {
        let theme = crate::theme::Theme::default();
        let colors = Colors::new(&theme, None, &[]);
        let xml = format!(r#"<c:chartSpace xmlns:c="{CHART_NS}" xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main">
            <c:chart><c:plotArea><c:pie3DChart><c:varyColors val="1"/><c:ser>
                <c:spPr><a:solidFill><a:srgbClr val="3E97D5"/></a:solidFill></c:spPr>
                <c:dPt><c:idx val="1"/><c:spPr><a:gradFill>
                    <a:gsLst>
                        <a:gs pos="0"><a:srgbClr val="FF6600"/></a:gs>
                        <a:gs pos="100000"><a:srgbClr val="542BEE"/></a:gs>
                    </a:gsLst>
                    <a:path path="circle"><a:fillToRect l="50000" t="50000" r="50000" b="50000"/></a:path>
                </a:gradFill></c:spPr></c:dPt>
                <c:val><c:numLit><c:ptCount val="2"/><c:pt idx="0"><c:v>1</c:v></c:pt>
                    <c:pt idx="1"><c:v>1</c:v></c:pt></c:numLit></c:val>
            </c:ser></c:pie3DChart></c:plotArea></c:chart>
            </c:chartSpace>"#);
        let xml = roxmltree::Document::parse(&xml).unwrap();
        let word = read_word(xml.root_element(), &colors).unwrap();
        let series = &word.groups[0].series[0];
        assert_eq!(series.fill, Fill::Solid(Color::opaque(ibis_doc_model::Rgb(0x3E97D5))));
        assert_eq!(series.point_fills.len(), 1);
        assert!(matches!(
            &series.point_fills[..],
            [(1, Fill::Path { path: ibis_doc_model::GradientPath::Circle, focus: [50_000, 50_000, 50_000, 50_000], stops })] if stops.len() == 2
        ));
        let sheet = read(xml.root_element(), &colors).unwrap();
        let series = &sheet.groups[0].series[0];
        assert_eq!(series.point_fills.len(), 2);
        assert!(matches!(series.point_fills[0], (1, Fill::Linear { .. })));
    }

    #[test]
    fn word_stacked_columns_preserve_series_and_point_path_gradients() {
        let theme = crate::theme::Theme::default();
        let colors = Colors::new(&theme, None, &[]);
        let gradient = r#"<c:spPr><a:gradFill>
            <a:gsLst>
                <a:gs pos="0"><a:srgbClr val="B5C4FA"/></a:gs>
                <a:gs pos="90000"><a:srgbClr val="4764DE"/></a:gs>
            </a:gsLst>
            <a:path path="rect"><a:fillToRect l="100000" t="100000"/></a:path>
        </a:gradFill></c:spPr>"#;
        let xml = format!(r#"<c:chartSpace xmlns:c="{CHART_NS}" xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main">
            <c:chart><c:plotArea><c:barChart><c:barDir val="col"/><c:grouping val="stacked"/><c:ser>
                {gradient}<c:dPt><c:idx val="0"/>{gradient}</c:dPt>
                <c:val><c:numLit><c:ptCount val="1"/><c:pt idx="0"><c:v>2</c:v></c:pt></c:numLit></c:val>
            </c:ser></c:barChart></c:plotArea></c:chart>
            </c:chartSpace>"#);
        let xml = roxmltree::Document::parse(&xml).unwrap();
        let word = read_word(xml.root_element(), &colors).unwrap();
        let series = &word.groups[0].series[0];
        assert!(matches!(
            &series.fill,
            Fill::Path { path: ibis_doc_model::GradientPath::Rect, focus: [100_000, 100_000, 0, 0], stops }
                if stops.len() == 2 && stops[1].position == 90_000
        ));
        assert_eq!(series.point_fills, [(0, series.fill.clone())]);
        let sheet = read(xml.root_element(), &colors).unwrap();
        assert!(matches!(sheet.groups[0].series[0].fill, Fill::Linear { .. }));
    }

    #[test]
    fn word_chart_frame_preserves_path_gradient() {
        let theme = crate::theme::Theme::default();
        let colors = Colors::new(&theme, None, &[]);
        let xml = format!(r#"<c:chartSpace xmlns:c="{CHART_NS}" xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main">
            <c:chart><c:plotArea><c:lineChart/></c:plotArea></c:chart>
            <c:spPr><a:gradFill>
                <a:gsLst>
                    <a:gs pos="61000"><a:srgbClr val="FFFFFF"/></a:gs>
                    <a:gs pos="100000"><a:srgbClr val="E9F2FF"/></a:gs>
                </a:gsLst>
                <a:path path="circle"><a:fillToRect l="50000" t="50000" r="50000" b="50000"/></a:path>
            </a:gradFill></c:spPr>
            </c:chartSpace>"#);
        let xml = roxmltree::Document::parse(&xml).unwrap();
        let chart = read_word(xml.root_element(), &colors).unwrap();
        assert!(matches!(chart.background, Fill::Path {
            path: ibis_doc_model::GradientPath::Circle,
            focus: [50_000, 50_000, 50_000, 50_000],
            stops,
        } if stops.len() == 2 && stops[0].position == 61_000));
    }

    #[test]
    fn word_3d_chart_text_uses_the_east_asian_theme_script() {
        let theme_xml = roxmltree::Document::parse(r#"<a:theme xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main">
            <a:themeElements><a:fontScheme>
                <a:majorFont><a:latin typeface="Heading Latin"/><a:font script="Hans" typeface="Heading Hans"/></a:majorFont>
                <a:minorFont><a:latin typeface="Body Latin"/><a:ea typeface="Generic East Asian"/>
                    <a:font script="Hans" typeface="Body Hans"/><a:font script="Hant" typeface="Body Hant"/>
                    <a:font script="Jpan" typeface="Body Japanese"/>
                </a:minorFont>
            </a:fontScheme></a:themeElements>
        </a:theme>"#).unwrap();
        let theme = crate::theme::Theme::read(theme_xml.root_element());
        let colors = Colors::new(&theme, None, &[]);
        for (chart_language, run_languages, typeface, expected) in [
            ("en-US", r#"lang="zh-CN""#, "+mj-ea", "Heading Hans"),
            ("zh-TW", "", "+mn-ea", "Body Hans"),
            ("zh-CN", r#"lang="zh-TW""#, "+mn-ea", "Body Hant"),
            ("zh-CN", r#"lang="en-US" altLang="zh-TW""#, "+mn-ea", "Body Hant"),
            ("zh-CN", r#"lang="zh-CN" altLang="zh-TW""#, "+mn-ea", "Body Hans"),
            ("zh-CN", r#"lang="ja-JP" altLang="zh-TW""#, "+mn-ea", "Body Japanese"),
            ("zh-CN", r#"lang="en-US""#, "+mn-ea", "Generic East Asian"),
            ("zh-CN", r#"lang="zh-CN""#, "Explicit Typeface", "Explicit Typeface"),
        ] {
            let xml = format!(r#"<c:chartSpace xmlns:c="{CHART_NS}" xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main">
                <c:lang val="{chart_language}"/><c:chart><c:title><c:tx><c:rich><a:p>
                    <a:pPr><a:defRPr {run_languages}><a:latin typeface="+mn-lt"/><a:ea typeface="{typeface}"/></a:defRPr></a:pPr>
                    <a:r><a:t>销售额</a:t></a:r>
                </a:p></c:rich></c:tx></c:title><c:plotArea><c:pie3DChart/></c:plotArea></c:chart><c:spPr/>
            </c:chartSpace>"#);
            let xml = roxmltree::Document::parse(&xml).unwrap();
            let word = read_word(xml.root_element(), &colors).unwrap().title.unwrap().style;
            assert_eq!(word.font.as_deref(), Some("Body Latin"));
            assert_eq!(word.east_asian_font.as_deref(), Some(expected), "{run_languages}, {typeface}");
            let other = read(xml.root_element(), &colors).unwrap().title.unwrap().style;
            assert_eq!(other.east_asian_font, theme.typeface(typeface));
        }
    }
}

#[cfg(test)]
mod trendline_tests {
    use super::*;

    #[test]
    fn word_prefers_labels_on_an_equivalent_fit() {
        let theme = crate::theme::Theme::default();
        let colors = Colors::new(&theme, None, &[]);
        let xml = format!(r#"<c:chartSpace xmlns:c="{CHART_NS}"><c:chart><c:plotArea>
            <c:lineChart><c:ser>
                <c:trendline><c:trendlineType val="linear"/></c:trendline>
                <c:trendline><c:trendlineType val="linear"/><c:intercept val="0"/><c:dispEq/></c:trendline>
                <c:trendline><c:trendlineType val="linear"/><c:dispEq/><c:dispRSqr val="1"/></c:trendline>
            </c:ser></c:lineChart>
        </c:plotArea></c:chart></c:chartSpace>"#);
        let doc = roxmltree::Document::parse(&xml).unwrap();
        let word = read_word(doc.root_element(), &colors).unwrap();
        let chart = read(doc.root_element(), &colors).unwrap();
        let word_fit = word.groups[0].series[0].trendline.as_ref().unwrap();
        assert!(word_fit.disp_eq && word_fit.disp_r_sqr);
        let other_fit = chart.groups[0].series[0].trendline.as_ref().unwrap();
        assert!(!other_fit.disp_eq && !other_fit.disp_r_sqr);
    }
}

/// `read`; `legacy_border`: a chart of the old defaults has their thin grey
/// border (Excel draws it; PowerPoint draws none, as measured on PCHT).
pub(crate) fn read_in(space: Node, colors: &Colors, legacy_border: bool) -> Option<Chart> {
    read_with_layout(space, colors, legacy_border, false, &mut |_| None)
}

fn read_with_layout(
    space: Node,
    colors: &Colors,
    legacy_border: bool,
    word_layout: bool,
    media: &mut dyn FnMut(&str) -> Option<(MediaId, MediaFormat)>,
) -> Option<Chart> {
    if crate::chart_ex::is_chart_ex(space) {
        let mut chart = crate::chart_ex::read(space, colors, legacy_border, word_layout)?;
        chart.word_layout = word_layout;
        if word_layout && path(space, &["spPr", "ln"]).is_none() {
            // Word gives ChartEx a thin chart-area outline when the part omits it.
            chart.border = Some(Stroke::solid(Color::opaque(ibis_doc_model::Rgb(0xd9d9d9)), Stroke::DEFAULT_WIDTH));
        }
        if word_layout && let Some(plot) = path(space, &["chart", "plotArea"]) {
            // Each ChartEx axis declared in Word has a thin default line. Keep
            // explicit line styles, including noFill, after synthesizing legacy axes.
            for (kind, scaling) in [(AxisKind::Category, "catScaling"), (AxisKind::Value, "valScaling")] {
                let source_axes = children(plot, "axis").filter(|axis| child(*axis, scaling).is_some());
                let axes = chart.axes.iter_mut().filter(|axis| axis.kind == kind);
                for (axis, source) in axes.zip(source_axes) {
                    axis.deleted = matches!(attr(source, "hidden"), Some("1" | "true"));
                    axis.show_labels = child(source, "tickLabels").is_some();
                    axis.line = shape_props(child(source, "spPr"), colors).1.unwrap_or_else(|| {
                        Some(Stroke::solid(Color::opaque(ibis_doc_model::Rgb(0xd9d9d9)), Stroke::DEFAULT_WIDTH))
                    });
                }
            }
        }
        return Some(chart);
    }
    let chart = child(space, "chart")?;
    let plot = child(chart, "plotArea")?;
    let mut word_colors;
    let colors = if word_layout && elements(plot).any(|node| {
        node.tag_name().namespace() == plot.tag_name().namespace()
            && matches!(node.tag_name().name(), "bar3DChart" | "line3DChart" | "area3DChart" | "pie3DChart" | "surface3DChart")
    }) {
        word_colors = colors.clone();
        word_colors.word_3d_chart_fonts = true;
        &word_colors
    } else {
        colors
    };
    // A chart with no formatting of its own (as Excel 2007 wrote them) takes
    // that version's defaults: black text, an 18 pt bold title, a thin grey
    // border, and black axis lines and gridlines. (Its text may still have
    // a size of its own, `c:txPr`: PowerPoint draws such a chart so too, as
    // measured on the coverage suite PCHT.)
    let legacy = child(space, "spPr").is_none();
    // A chart Excel itself wrote names its style twice, in
    // `mc:AlternateContent` (`c14:style` and a `c:style` fallback); the
    // coverage suite's generated charts have none, and openpyxl writes a bare
    // `c:style` (its 10 pt titles are measured in a user's private workbook).
    let excel_wrote = space.descendants().any(|n| n.is_element() && n.tag_name().name() == "AlternateContent" && n.descendants().any(|m| m.is_element() && m.tag_name().name() == "style"));
    // A slide's chart that names its style (PowerPoint's `c14:style` 102 / `c:style` 2) has that style's formats: lines of the theme's text colour tinted 75%, bold titles
    // (PowerPoint 16.0.20527.20088's PDF of a chart with no `c:spPr` anywhere; one that names no style has black lines and titles of regular weight).
    let powerpoint_styled = legacy && !legacy_border && excel_wrote;
    // Its text is in the theme's body fonts (MS P Gothic for Japanese when
    // the theme names no East Asian font).
    let default_text = if legacy {
        let theme = colors.theme();
        let latin = theme.typeface("+mn-lt");
        let east_asian = theme.typeface("+mn-ea").filter(|f| Some(f) != latin.as_ref()).or_else(|| {
            val(space, "lang").is_some_and(|l| l.starts_with("ja")).then(|| "ＭＳ Ｐゴシック".to_string())
        });
        ChartText { color: Some(Color::opaque(ibis_doc_model::Rgb::BLACK)), font: latin, east_asian_font: east_asian, ..ChartText::default() }
    } else {
        ChartText::default()
    };
    let base = text_style(child(space, "txPr"), &default_text, colors);
    let style = child(space, "style")
        .or_else(|| path(space, &["AlternateContent", "Fallback", "style"]))
        .or_else(|| path(space, &["AlternateContent", "Choice", "style"]))
        .and_then(|n| attr(n, "val"))
        .and_then(|v| {
            let num = v.trim().parse::<u32>().ok()?;
            Some(if num > 100 { num - 100 } else { num })
        });
    let mono_accent = style
        .filter(|s| (1..=48).contains(s) && (2..=7).contains(&((s - 1) % 8)))
        .map(|s| ((s - 1) % 8 - 1) as usize);

    let chart_ns = chart.tag_name().namespace();
    let view = elements(chart).find(|v| v.has_tag_name("view3D") && v.tag_name().namespace() == chart_ns);
    let view_child = |name: &str| {
        view.and_then(|v| elements(v).find(|p| p.has_tag_name(name) && p.tag_name().namespace() == chart_ns))
    };
    let view_value = |name: &str| view_child(name).and_then(unqualified_val).map(str::trim);

    let mut groups = Vec::new();
    let mut series_index = 0usize;
    for node in elements(plot) {
        let kind = match node.tag_name().name() {
            "barChart" | "bar3DChart" => {
                let grouping = grouping(node);
                let stacked = grouping != Grouping::Standard;
                ChartType::Bar {
                    horizontal: val(node, "barDir") == Some("bar"),
                    gap_width: val_f64(node, "gapWidth").unwrap_or(150.0).max(0.0) as u32,
                    overlap: val_f64(node, "overlap")
                        .unwrap_or(if stacked && !(word_layout && node.has_tag_name("barChart")) { 100.0 } else { 0.0 }) as i32,
                }
            }
            "ofPieChart" => ChartType::OfPie { kind: match val(node, "ofPieType") {
                Some("pie") => Some(OfPieKind::Pie),
                Some("bar") => Some(OfPieKind::Bar),
                _ => None,
            } },
            "radarChart" => ChartType::Radar { style: match val(node, "radarStyle") {
                Some("standard") => Some(RadarStyle::Standard),
                Some("marker") => Some(RadarStyle::Marker),
                Some("filled") => Some(RadarStyle::Filled),
                // Original XML preserves absence, val-less and unknown forms.
                _ => None,
            } },
            "lineChart" | "line3DChart" => ChartType::Line,
            "areaChart" | "area3DChart" => ChartType::Area,
            "pieChart" | "pie3DChart" => ChartType::Pie { first_angle: val_f64(node, "firstSliceAng").unwrap_or(0.0) as u32 },
            "doughnutChart" => ChartType::Doughnut {
                first_angle: val_f64(node, "firstSliceAng").unwrap_or(0.0) as u32,
                hole: val_f64(node, "holeSize").unwrap_or(50.0).clamp(0.0, 90.0) as u32,
            },
            "scatterChart" => {
                let style_smooth = matches!(val(node, "scatterStyle"), Some("smooth" | "smoothMarker"));
                // Desktop WPS draws curves when this chart-level element is
                // present, including charts that store val="0".
                let smooth = style_smooth || (word_layout
                    && elements(node).any(|n| n.has_tag_name((CHART_NS, "smooth"))));
                ChartType::Scatter { smooth }
            }
            "bubbleChart" => ChartType::Bubble { scale: val_f64(node, "bubbleScale").unwrap_or(100.0).clamp(0.0, 300.0) as u32 },
            "stockChart" => ChartType::Stock {
                up_down_bars: child(node, "upDownBars").is_some(),
                hi_low_lines: child(node, "hiLowLines").is_some(),
                drop_lines: child(node, "dropLines").is_some(),
            },
            "surfaceChart" => ChartType::Surface {
                is_3d: false,
                wireframe: val_bool(node, "wireframe").unwrap_or(false),
            },
            "surface3DChart" => ChartType::Surface {
                is_3d: true,
                wireframe: val_bool(node, "wireframe").unwrap_or(false),
            },
            _ => continue,
        };
        // Colours by point apply to a single series (a pie's always).
        let single = children(node, "ser").count() == 1 || matches!(kind, ChartType::Pie { .. } | ChartType::Doughnut { .. } | ChartType::OfPie { .. });
        let vary = single && if node.has_tag_name("ofPieChart") {
            // Retention-only OfPie must not interpret an invalid Boolean as true.
            child(node, "varyColors").and_then(|n| attr_bool(n, "val").or_else(|| attr(n, "val").is_none().then_some(true))).unwrap_or(false)
        } else { val_bool(node, "varyColors").unwrap_or(false) };
        // A scatter's series are lines with markers unless its style says
        // markers only (`marker`: no line unless the series has one).
        let markers_only = node.has_tag_name("scatterChart") && matches!(val(node, "scatterStyle"), Some("marker" | "none"));
        let line_like = matches!(kind, ChartType::Line) || (matches!(kind, ChartType::Scatter { .. }) && !markers_only);
        // Retained-only groups must not advance supported groups' palette/name
        // fallback indices (these groups used to be skipped by this reader).
        let retained_only = matches!(kind, ChartType::Radar { .. } | ChartType::OfPie { .. });
        let word_pie = word_layout && node.has_tag_name("pie3DChart");
        let word_bar = word_layout && node.has_tag_name("barChart");
        let mut picture_fill = |props: Node<'_, '_>| {
            let blip = word_bar.then(|| drawing_child(props, "blipFill")).flatten()?;
            crate::drawing_props::fill(colors, blip, None, None, media)
        };
        let group_labels = if word_pie { child(node, "dLbls") } else { None };
        let mut retained_index = 0;
        let mut last_categories = None;
        let series = children(node, "ser")
            .map(|ser| {
                let index = val_f64(ser, "idx").map(|v| v as usize).unwrap_or(if retained_only { retained_index } else { series_index });
                retained_index += 1;
                if !retained_only { series_index += 1; }
                // A series label block overrides the chart's labels, including when it deletes them.
                let labels = child(ser, "dLbls").or(group_labels)
                    .and_then(|d| read_labels_with_range(d, &base, colors, &dlbl_range_cache(ser)));
                let mut series = read_series(ser, index, line_like, vary, labels, colors, mono_accent, &mut last_categories, word_layout, word_pie, word_bar, &mut picture_fill);
                if node.has_tag_name((CHART_NS, "lineChart")) {
                    let smooth = |owner| elements(owner).find(|n| n.has_tag_name((CHART_NS, "smooth")))
                        .map(|n| attr_bool(n, "val").unwrap_or(true));
                    series.smooth = smooth(ser).or_else(|| smooth(node)).unwrap_or(false);
                }
                if word_layout && vary && matches!(kind, ChartType::OfPie { .. }) {
                    // The primary plot's aggregate is styled as the point after the cached values.
                    let index = series.values.len();
                    if !series.point_fills.iter().any(|(point, _)| *point == index) {
                        series.point_fills.push((index, Fill::Solid(varied_color(index, colors))));
                    }
                }
                // Excel for Mac draws no marker for a series of an unformatted
                // chart whose `c:marker` names a symbol but gives it no `spPr`
                // (measured on a user's private workbook: four line
                // charts of 69 points, the truth PDF has plain lines).
                if legacy && legacy_border && excel_wrote && ser_marker_unformatted(ser) {
                    if let Some(m) = series.marker.as_mut() {
                        m.symbol = MarkerSymbol::None;
                    }
                }
                if matches!(kind, ChartType::Line) && series.marker.is_none() && val_bool(node, "marker").unwrap_or(false) {
                    series.marker = Some(auto_marker(index, colors, mono_accent));
                }
                let scatter = matches!(kind, ChartType::Scatter { .. } | ChartType::Bubble { .. });
                if scatter {
                    // The x values (text ones count 1, 2, 3, …), and bubbles' sizes.
                    let numbers = |name: &str| -> Vec<Option<Number>> {
                        child(ser, name)
                            .map(cache_points)
                            .map(|(v, _)| v.into_iter().map(|v| v.and_then(|t| t.trim().parse().ok()).map(Number)).collect())
                            .unwrap_or_default()
                    };
                    let x = numbers("xVal");
                    series.x_values = if x.iter().all(Option::is_some) { x } else { Vec::new() };
                    series.bubble_sizes = numbers("bubbleSize");
                    series.bubble_3d = matches!(kind, ChartType::Bubble { .. }) && child(ser, "bubble3D").is_some_and(|n| attr_bool(n, "val").unwrap_or(true));
                    // Scatter markers: the series' own, else the automatic
                    // ones (marker-only styles, and lines with markers).
                    let style = val(node, "scatterStyle").unwrap_or("marker");
                    if series.marker.is_none() && matches!(kind, ChartType::Scatter { .. }) && !matches!(style, "line" | "smooth" | "none") {
                        series.marker = Some(auto_marker(index, colors, mono_accent));
                    }
                    if matches!(kind, ChartType::Bubble { .. }) {
                        series.stroke = None;
                    }
                    if markers_only && child(ser, "spPr").and_then(|p| child(p, "ln")).is_none() {
                        series.stroke = None;
                    }
                }
                // A series without a name is called by its number, in the
                // chart's language ("系列1" in Japanese).
                if series.name.is_empty() && child(ser, "tx").is_none() {
                    let number = val_f64(ser, "idx").unwrap_or(index as f64) as usize + 1;
                    let japanese = val(space, "lang").is_some_and(|l| l.starts_with("ja"));
                    series.name = if japanese { format!("系列{number}") } else { format!("Series{number}") };
                }
                series
            })
            .collect();
        let axes = children(node, "axId").filter(|a| a.tag_name().namespace() == Some(CHART_NS)).filter_map(|a| unqualified_val(a).and_then(parse_axis_id)).collect();
        let of_pie = if node.has_tag_name("ofPieChart") {
            Some(OfPieSettings {
                split: match val(node, "splitType") {
                    Some("cust") => Some(OfPieSplit::Custom),
                    Some("percent") => Some(OfPieSplit::Percent),
                    Some("pos") => Some(OfPieSplit::Position),
                    Some("val") => Some(OfPieSplit::Value),
                    _ => None,
                },
                split_position: val(node, "splitPos").and_then(|v| v.parse().ok()).map(Number),
                second_size: val(node, "secondPieSize").and_then(|v| v.parse().ok()),
                gap_width: val(node, "gapWidth").and_then(|v| v.parse().ok()),
                vary_colors: child(node, "varyColors").and_then(|n| attr_bool(n, "val").or_else(|| attr(n, "val").is_none().then_some(true))),
                custom_points: child(node, "custSplit").map(|n| children(n, "secondPiePt").map(|p| attr(p, "val").and_then(|v| v.parse().ok())).collect()),
                connector: child(node, "serLines").map(|n| path(n, &["spPr", "ln"]).and_then(|ln| stroke(ln, colors))),
            })
        } else if matches!(node.tag_name().name(), "barChart" | "bar3DChart") {
            child(node, "serLines").map(|n| OfPieSettings {
                connector: Some(path(n, &["spPr", "ln"]).and_then(|ln| stroke(ln, colors))),
                ..OfPieSettings::default()
            })
        } else {
            None
        };
        let three_d = node.tag_name().name().ends_with("3DChart")
            && (word_layout || !node.has_tag_name("surface3DChart") || view.is_some());
        let three_d = three_d.then(|| {
            let get = |name: &str| view_value(name).and_then(|v| v.parse::<f64>().ok()).filter(|v| v.is_finite());
            let word_pie = word_layout && matches!(kind, ChartType::Pie { .. });
            ibis_doc_model::View3D {
                implicit: word_pie && view.is_none(),
                rot_x: get("rotX").unwrap_or(if word_pie { 30.0 } else { 15.0 }) as i32,
                rot_y: get("rotY").unwrap_or(if word_pie { 0.0 } else { 20.0 }) as i32,
                right_angle_axes: !matches!(view_value("rAngAx"), Some("0" | "false" | "off")),
                perspective: view_child("perspective").and_then(|p| {
                    unqualified_val(p).map_or(Some(30), |s| s.trim().parse::<u8>().ok().filter(|&n| n <= 240))
                }),
                depth_percent: get("depthPercent").unwrap_or(100.0).clamp(20.0, 2000.0) as u32,
                height_percent: get("hPercent").map(|v| v.clamp(5.0, 500.0) as u32),
                series_in_depth: val(node, "grouping") == Some("standard"),
                gap_depth: val_f64(node, "gapDepth").map_or(150, |v| v.clamp(0.0, 500.0) as u32),
            }
        });
        groups.push(ChartGroup { kind, of_pie, grouping: grouping(node), series, axes, three_d });
    }
    if groups.is_empty() {
        return None;
    }

    // A declared Word axis title without a text element displays a placeholder.
    let axis_title_placeholder = word_layout.then(|| {
        if val(space, "lang").and_then(theme_script) == Some("Hans") { "坐标轴标题" } else { "Axis Title" }
    });
    let mut axes: Vec<Axis> = elements(plot)
        .filter(|n| n.tag_name().namespace() == Some(CHART_NS) && matches!(n.tag_name().name(), "catAx" | "valAx" | "dateAx" | "serAx"))
        .map(|n| read_axis(n, &base, colors, legacy, legacy_border && excel_wrote, powerpoint_styled, word_layout, axis_title_placeholder))
        .collect();
    // A category axis of several levels (`c:multiLvlStrRef`): the outer levels, over the labels of the innermost.
    if let Some(axis) = axes.iter_mut().find(|a| a.kind == AxisKind::Category && !a.deleted) {
        axis.category_levels = outer_levels(plot);
    }

    // A category axis with a minimum or maximum (1-based category numbers)
    // shows only those categories.
    for axis in elements(plot).filter(|n| n.has_tag_name((CHART_NS, "catAx"))) {
        let scaling = child(axis, "scaling");
        let min = scaling.and_then(|s| val_f64(s, "min")).map(|v| (v.max(1.0) as usize) - 1);
        let max = scaling.and_then(|s| val_f64(s, "max")).map(|v| v.max(1.0) as usize);
        if min.is_none() && max.is_none() {
            continue;
        }
        // Groups on a deleted secondary category axis follow the shown one.
        let id = axis_val(axis, "axId").and_then(parse_axis_id).unwrap_or_default();
        let hidden: Vec<u32> = elements(plot)
            .filter(|n| n.has_tag_name((CHART_NS, "catAx")) && val_bool(*n, "delete").unwrap_or(false))
            .filter_map(|n| axis_val(n, "axId").and_then(parse_axis_id))
            .collect();
        for group in groups.iter_mut().filter(|g| !matches!(g.kind, ChartType::Radar { .. } | ChartType::OfPie { .. }) && (g.axes.contains(&id) || g.axes.iter().any(|a| hidden.contains(a)))) {
            for series in &mut group.series {
                let end = max.unwrap_or(usize::MAX);
                let start = min.unwrap_or(0);
                let cut = |len: usize| (start.min(len), end.min(len).max(start.min(len)));
                let (a, b) = cut(series.values.len());
                series.values = series.values[a..b].to_vec();
                let (a, b) = cut(series.categories.len());
                series.categories = series.categories[a..b].to_vec();
                series.point_fills = series.point_fills.iter().filter(|(i, _)| *i >= start).map(|(i, f)| (i - start, f.clone())).collect();
                if let Some(labels) = &mut series.labels {
                    labels.points = labels.points.iter().filter(|p| p.index >= start).cloned().map(|mut p| {
                        p.index -= start;
                        p
                    }).collect();
                }
            }
        }
    }

    // A date axis places categories by their dates: the points without a
    // date (rows past the data) and those outside its minimum and maximum
    // are not shown.
    let deleted_dates: Vec<u32> = elements(plot)
        .filter(|n| n.has_tag_name((CHART_NS, "dateAx")) && val_bool(*n, "delete").unwrap_or(false))
        .filter_map(|n| axis_val(n, "axId").and_then(parse_axis_id))
        .collect();
    let shown_date = elements(plot).any(|n| n.has_tag_name((CHART_NS, "dateAx")) && !val_bool(n, "delete").unwrap_or(false));
    for axis in elements(plot).filter(|n| n.has_tag_name((CHART_NS, "dateAx"))) {
        let id = axis_val(axis, "axId").and_then(parse_axis_id).unwrap_or_default();
        // Groups on a deleted secondary date axis follow the shown one.
        if shown_date && deleted_dates.contains(&id) {
            continue;
        }
        let on_axis = |g: &ChartGroup| !matches!(g.kind, ChartType::Radar { .. } | ChartType::OfPie { .. }) && (g.axes.contains(&id) || (shown_date && g.axes.iter().any(|a| deleted_dates.contains(a))));
        let scaling = child(axis, "scaling");
        let (min, max) = (scaling.and_then(|s| val_f64(s, "min")), scaling.and_then(|s| val_f64(s, "max")));
        let dates: Option<Vec<Option<f64>>> = elements(plot)
            .filter(|n| children(*n, "axId").filter(|a| a.tag_name().namespace() == Some(CHART_NS)).any(|a| unqualified_val(a).and_then(parse_axis_id) == Some(id)))
            .flat_map(|n| children(n, "ser"))
            .find_map(|ser| child(ser, "cat"))
            .map(|cat| cache_points(cat).0.into_iter().map(|p| p.and_then(|v| v.trim().parse::<f64>().ok())).collect());
        let Some(dates) = dates else { continue };
        let keep: Vec<bool> =
            dates.iter().map(|d| d.is_some_and(|d| min.is_none_or(|m| d >= m) && max.is_none_or(|m| d <= m))).collect();
        // The time scale, with the dates of the points shown.
        let unit = |v: Option<&str>| match v {
            Some("months") => TimeUnit::Months,
            Some("years") => TimeUnit::Years,
            _ => TimeUnit::Days,
        };
        if let Some(a) = axes.iter_mut().find(|a| a.id == id) {
            let base = unit(val(axis, "baseTimeUnit"));
            let is_auto = val_bool(axis, "auto").unwrap_or(false);
            let major = if is_auto {
                None
            } else {
                val_f64(axis, "majorUnit").map(|u| (Number(u), val(axis, "majorTimeUnit").map_or(base, |m| unit(Some(m)))))
            };
            let shown = dates.iter().zip(&keep).filter(|(_, k)| **k).map(|(d, _)| d.map(Number)).collect();
            a.time = Some(TimeScale { base, major, dates: shown });
            // Japanese Excel shows the built-in short date (m/d/yy) year
            // first.
            if matches!(a.format.as_str(), "m/d/yy" | "m/d/yyyy" | "mm-dd-yy") && val(space, "lang").is_some_and(|l| l.starts_with("ja")) {
                a.format = "yyyy/m/d".into();
            }
            if a.format == "General" {
                // Linked to the source: the cached dates' format.
                if let Some(code) = elements(plot)
                    .flat_map(|n| children(n, "ser"))
                    .find_map(|ser| child(ser, "cat"))
                    .and_then(|c| c.descendants().find(|n| n.is_element() && n.tag_name().name() == "formatCode"))
                    .and_then(|n| n.text())
                {
                    a.format = code.to_string();
                }
            }
        }
        // The axis's own number format, unless it follows the data's.
        let format = child(axis, "numFmt")
            .filter(|f| !attr_bool(*f, "sourceLinked").unwrap_or(false))
            .and_then(|f| attr(f, "formatCode"))
            .map(str::to_string);
        if let Some(code) = &format {
            let labels: Vec<String> = dates.iter().map(|d| d.map(|d| ibis_doc_model::format_number(d, code)).unwrap_or_default()).collect();
            for group in groups.iter_mut().filter(|g| on_axis(g)) {
                for series in &mut group.series {
                    if !series.categories.is_empty() {
                        series.categories = labels.clone();
                    }
                }
            }
        }
        if keep.iter().all(|k| *k) {
            continue;
        }
        let kept = |i: usize| keep.get(i).copied().unwrap_or(false);
        // New indices of the points kept.
        let renumber: Vec<Option<usize>> = {
            let mut next = 0;
            (0..keep.len()).map(|i| kept(i).then(|| { next += 1; next - 1 })).collect()
        };
        let new_index = |i: usize| renumber.get(i).copied().flatten();
        for group in groups.iter_mut().filter(|g| on_axis(g)) {
            for series in &mut group.series {
                series.values = series.values.iter().enumerate().filter(|(i, _)| kept(*i)).map(|(_, v)| *v).collect();
                series.categories = series.categories.iter().enumerate().filter(|(i, _)| kept(*i)).map(|(_, c)| c.clone()).collect();
                series.point_fills = series.point_fills.iter().filter_map(|(i, f)| Some((new_index(*i)?, f.clone()))).collect();
                series.point_strokes = series.point_strokes.iter().filter_map(|(i, f)| Some((new_index(*i)?, f.clone()))).collect();
                series.point_explosions = series.point_explosions.iter().filter_map(|(i, e)| Some((new_index(*i)?, *e))).collect();
                if let Some(labels) = &mut series.labels {
                    labels.points = labels
                        .points
                        .iter()
                        .filter_map(|p| {
                            let mut p = p.clone();
                            p.index = new_index(p.index)?;
                            Some(p)
                        })
                        .collect();
                }
            }
        }
    }

    let legend = elements(chart).find(|n| n.has_tag_name((CHART_NS, "legend"))).map(|l| Legend {
        source_position: match axis_val(l, "legendPos") {
            Some("b") => Some(LegendPosition::Bottom),
            Some("l") => Some(LegendPosition::Left),
            Some("r") => Some(LegendPosition::Right),
            Some("t") => Some(LegendPosition::Top),
            Some("tr") => Some(LegendPosition::TopRight),
            _ => None,
        },
        side: side(axis_val(l, "legendPos").unwrap_or("r")),
        // A present Boolean element without val follows the existing true default;
        // invalid values stay unsupported, not silently converted to true.
        overlay: child(l, "overlay").and_then(|n| attr_bool(n, "val").or_else(|| attr(n, "val").is_none().then_some(true))),
        layout: path(l, &["layout", "manualLayout"]).and_then(manual_rect),
        text: text_style(child(l, "txPr"), &base, colors),
        // Desktop WPS shows series keys for a monochrome Word doughnut.
        use_series_names: word_layout && groups.len() == 1 && elements(plot).any(|node| {
            node.has_tag_name((CHART_NS, "doughnutChart"))
                && matches!(axis_val(node, "varyColors"), Some("0" | "false" | "off"))
        }),
        hidden: children(l, "legendEntry")
            .filter(|e| val_bool(*e, "delete").unwrap_or(false))
            .filter_map(|e| val_f64(e, "idx").map(|v| v as usize))
            .collect(),
    });

    // The title: its own text, or the only series' name.
    let title = child(chart, "title").filter(|_| !val_bool(chart, "autoTitleDeleted").unwrap_or(false)).and_then(|t| {
        let mut title_colors;
        let colors = if word_layout && !colors.word_3d_chart_fonts {
            title_colors = colors.clone();
            title_colors.word_3d_chart_fonts = true;
            &title_colors
        } else {
            colors
        };
        let title_default = if legacy { ChartText { size: 1800, bold: legacy_border || excel_wrote, ..base.clone() } } else { ChartText { size: 1400, ..base.clone() } };
        let mut style = text_style(child(t, "txPr"), &title_default, colors);
        let rich = path(t, &["tx", "rich"]);
        if let Some(def) = rich.and_then(|r| r.descendants().find(|n| n.is_element() && n.tag_name().name() == "defRPr")) {
            style = run_style(def, &style, colors);
        }
        if let Some(rpr) = rich.and_then(|r| r.descendants().find(|n| n.is_element() && n.tag_name().name() == "rPr")) {
            style = run_style(rpr, &style, colors);
        }
        // A title of text of its own, with no size stated, is in the body's
        // size in the old defaults (Excel draws openpyxl's titles so: 10 pt
        // bold; the 18 pt is of an automatic title).
        // A chart Excel itself wrote keeps its automatic 18 pt (measured on
        // a user's private workbook: an 18 pt bold title with an empty `rPr`).
        if legacy && !excel_wrote && rich.is_some_and(|r| !r.descendants().any(|n| n.is_element() && matches!(n.tag_name().name(), "defRPr" | "rPr") && attr(n, "sz").is_some())) && child(t, "txPr").is_none() {
            style.size = base.size;
        }
        let text = match rich {
            Some(r) => children(r, "p")
                .map(|p| p.descendants().filter(|n| n.is_element() && n.tag_name().name() == "t").filter_map(|n| n.text()).collect::<String>())
                .collect::<Vec<_>>()
                .join("\n"),
            None => {
                if let Some(tx) = child(t, "tx") {
                    cache_points(tx).0.into_iter().flatten().collect::<Vec<_>>().join("\n")
                } else {
                    let series: Vec<&Series> = groups.iter().flat_map(|g| &g.series).collect();
                    if series.len() == 1 && !series[0].name.is_empty() {
                        series[0].name.clone()
                    } else if word_layout && val(space, "lang").and_then(theme_script) == Some("Hans") {
                        "图表标题".to_string()
                    } else {
                        "Chart Title".to_string()
                    }
                }
            }
        };
        let at = path(t, &["layout", "manualLayout"]).and_then(|m| Some((fraction(val_f64(m, "x")?), fraction(val_f64(m, "y")?))));
        (!text.trim().is_empty()).then_some(ChartTitle { text, style, at })
    });

    let word_3d_pie = word_layout && matches!(groups.as_slice(), [group]
        if matches!(group.kind, ChartType::Pie { .. }) && group.three_d.is_some());
    // A Word 3-D pie has no axes outside its plot. WPS uses the same manual
    // rectangle for both layout targets, including when the target is omitted.
    let plot_area = path(plot, &["layout", "manualLayout"])
        .filter(|m| match val(*m, "layoutTarget") {
            Some("inner") => true,
            None | Some("outer") => word_3d_pie,
            _ => false,
        })
        .and_then(manual_rect);
    let word_3d_default_frame = word_layout && legacy && groups.iter().any(|group| group.three_d.is_some());
    let frame_props = child(space, "spPr");
    let (background, border) = shape_props_with_path_gradients(frame_props, colors, word_layout);
    let outer_shadow = crate::drawing_props::effects(colors, frame_props.and_then(|props| child(props, "effectLst")), None).shadow;
    let border = match (legacy, border) {
        (true, None) if word_3d_default_frame => Some(Some(Stroke::solid(Color::opaque(ibis_doc_model::Rgb(0x898989)), 9_525))),
        (true, None) if legacy_border => Some(Some(Stroke::solid(Color::opaque(ibis_doc_model::Rgb(0x868686)), 9_525))),
        (_, border) => border,
    };
    // Word defaults the chart area to white even when its shape properties
    // only specify a border. An explicit a:noFill remains transparent.
    let background = background.or((word_layout || legacy && legacy_border).then_some(Fill::Solid(Color::WHITE)));

    let plot_props = child(plot, "spPr");
    let word_pie_default_frame = legacy && word_3d_pie;
    let (plot_background, plot_border) = shape_props_with_path_gradients(plot_props, colors, word_pie_default_frame);
    let plot_outer_shadow = crate::drawing_props::effects(colors, plot_props.and_then(|props| child(props, "effectLst")), None).shadow;
    let plot_border = plot_border.flatten();
    // A 3-D chart's walls (`c:backWall`, else `c:sideWall`) are its plot's ground.
    // (A 3-D chart's plot area has `a:noFill` as a rule, which is not the walls' ground: the walls' fill is the one that shows, Excel 16's PDF of `x5a-bar3d-walls`.)
    let walls = ["backWall", "sideWall"].into_iter().find_map(|wall| child(chart, wall).and_then(|w| shape_props(child(w, "spPr"), colors).0));
    let plot_background = if child(chart, "view3D").is_some() { walls.or(plot_background) } else { plot_background.or(walls) };
    let disp_blanks_as = child(chart, "dispBlanksAs").and_then(|n| attr(n, "val")).and_then(|v| match v {
        "span" => Some(ibis_doc_model::DispBlanksAs::Span),
        "zero" => Some(ibis_doc_model::DispBlanksAs::Zero),
        "gap" => Some(ibis_doc_model::DispBlanksAs::Gap),
        _ => None,
    });
    let plot_vis_only = child(chart, "plotVisOnly").and_then(|n| attr_bool(n, "val")).unwrap_or(true);
    let data_table = child(plot, "dTable").map(|dt| ChartDataTable {
        show_horz_border: val_bool(dt, "showHorzBorder").unwrap_or(true),
        show_vert_border: val_bool(dt, "showVertBorder").unwrap_or(true),
        show_outline: val_bool(dt, "showOutline").unwrap_or(true),
        show_keys: val_bool(dt, "showKeys").unwrap_or(false),
        border: shape_props(child(dt, "spPr"), colors).1,
    });
    let pivot_source = child(space, "pivotSource")
        .or_else(|| child(chart, "pivotSource"))
        .and_then(|ps| child(ps, "name"))
        .and_then(|n| n.text().map(|t| t.to_string()));
    let groups_len: usize = groups.iter().map(|g| g.series.len()).sum();
    // A trendline with no format of its own: a thin solid line in the text colour (the PDF of a chart that names style 2: 0.75pt, black).
    if powerpoint_styled {
        let text = colors.scheme("tx1").unwrap_or(ibis_doc_model::Rgb::BLACK);
        for series in groups.iter_mut().flat_map(|g| g.series.iter_mut()) {
            if let Some(trendline) = series.trendline.as_mut().filter(|t| t.stroke.is_none()) {
                trendline.stroke = Some(Stroke::solid(Color::opaque(text), 9_525));
            }
        }
    }
    Some(Chart {
        groups,
        axes,
        legend,
        title,
        plot_area,
        background: background.unwrap_or_default(),
        border: border.flatten(),
        outer_shadow,
        plot_background: plot_background.unwrap_or_default(),
        plot_border,
        plot_outer_shadow,
        disp_blanks_as,
        plot_vis_only,
        data_table,
        style,
        pivot_source,
        // An absent element is a square chart area (the schema's default is
        // true, but Excel writes it when it means round).
        rounded_corners: val_bool(space, "roundedCorners").unwrap_or(false),
        title_overlay: child(chart, "title").and_then(|t| val_bool(t, "overlay")).unwrap_or(false),
        ex: None,
        ex_format: None,
        excel_layout: false,
        word_layout,
        word_3d_default_frame,
        cell_refs: cell_refs(plot, &groups_len),
        ex_source: None,
    })
}

/// The references (`c:f`) of each series of the plot area, in the order the groups hold them; none when they are not
/// as many as the series read.
fn cell_refs(plot: Node, series_read: &usize) -> Vec<ibis_doc_model::SeriesCells> {
    let formula = |node: Option<Node>| node.and_then(|n| n.descendants().find(|d| d.is_element() && d.tag_name().name() == "f")).and_then(|f| f.text()).map(|t| t.to_string()).filter(|t| !t.is_empty());
    let refs: Vec<ibis_doc_model::SeriesCells> = elements(plot)
        .filter(|g| crate::save::pptx_chart::GROUP_ELEMENTS.contains(&g.tag_name().name()))
        .flat_map(|g| elements(g).filter(|s| s.tag_name().name() == "ser").collect::<Vec<_>>())
        .map(|ser| ibis_doc_model::SeriesCells {
            name: formula(child(ser, "tx")),
            categories: formula(child(ser, "cat").or_else(|| child(ser, "xVal"))),
            values: formula(child(ser, "val").or_else(|| child(ser, "yVal"))),
            sizes: formula(child(ser, "bubbleSize")),
        })
        .collect();
    if refs.len() == *series_read && refs.iter().any(|r| r.values.is_some() || r.categories.is_some()) { refs } else { Vec::new() }
}

fn grouping(node: Node) -> Grouping {
    match val(node, "grouping") {
        Some("stacked") => Grouping::Stacked,
        Some("percentStacked") => Grouping::PercentStacked,
        _ => Grouping::Standard,
    }
}

pub(crate) fn side(value: &str) -> Side {
    match value {
        "l" => Side::Left,
        "r" => Side::Right,
        "t" | "tr" => Side::Top,
        _ => Side::Bottom,
    }
}

fn fraction(v: f64) -> i32 {
    (v * 100_000.0).round() as i32
}

fn manual_rect(layout: Node) -> Option<FractionRect> {
    Some(FractionRect {
        x: fraction(val_f64(layout, "x")?),
        y: fraction(val_f64(layout, "y")?),
        width: fraction(val_f64(layout, "w")?),
        height: fraction(val_f64(layout, "h")?),
    })
}

/// Fill and outline from `c:spPr`. The outer `None`s mean "not stated".
pub(crate) fn shape_props(sp_pr: Option<Node>, colors: &Colors) -> (Option<Fill>, Option<Option<Stroke>>) {
    shape_props_with_path_gradients(sp_pr, colors, false)
}

fn shape_props_with_path_gradients(sp_pr: Option<Node>, colors: &Colors, path_gradients: bool) -> (Option<Fill>, Option<Option<Stroke>>) {
    let Some(sp_pr) = sp_pr else { return (None, None) };
    let fill = elements(sp_pr).find_map(|n| {
        if path_gradients && n.tag_name().name() == "gradFill" && drawing_child(n, "path").is_some() {
            crate::drawing_props::parse_grad_fill(colors, n, None)
        } else {
            fill(n, colors)
        }
    });
    let stroke = child(sp_pr, "ln").map(|ln| stroke(ln, colors));
    (fill, stroke)
}

fn fill(node: Node, colors: &Colors) -> Option<Fill> {
    match node.tag_name().name() {
        "noFill" => Some(Fill::None),
        "solidFill" => colors.in_parent(node, None).map(Fill::Solid),
        "gradFill" => {
            let mut stops: Vec<GradientStop> = child(node, "gsLst")
                .into_iter()
                .flat_map(|l| children(l, "gs"))
                .filter_map(|gs| {
                    Some(GradientStop {
                        position: attr_i64(gs, "pos").unwrap_or(0).clamp(0, 100_000) as u32,
                        color: colors.in_parent(gs, None)?,
                    })
                })
                .collect();
            stops.sort_by_key(|s| s.position);
            let lin = child(node, "lin");
            let angle = lin.and_then(|l| attr_i64(l, "ang")).unwrap_or(5_400_000) as i32;
            let scaled = lin.and_then(|l| attr(l, "scaled")).map_or(false, |v| v == "1" || v == "true");
            (!stops.is_empty()).then_some(Fill::Linear { angle, scaled, stops })
        }
        "pattFill" => {
            let fg = child(node, "fgClr").and_then(|c| colors.in_parent(c, None)).unwrap_or(Color::BLACK);
            let bg = child(node, "bgClr").and_then(|c| colors.in_parent(c, None)).unwrap_or(Color::WHITE);
            let preset = attr(node, "prst").unwrap_or("pct5");
            Some(match ibis_doc_model::pattern_tile(preset) {
                Some(_) => Fill::Pattern { preset: preset.to_string(), foreground: fg, background: bg },
                None => Fill::Solid(fg),
            })
        }
        _ => None,
    }
}

/// `a:ln`; `None` for "no line".
fn stroke(ln: Node, colors: &Colors) -> Option<Stroke> {
    let paint = elements(ln).find_map(|n| fill(n, colors));
    let color = match &paint {
        Some(Fill::Solid(c)) => *c,
        Some(Fill::Linear { stops, .. }) => stops.first()?.color,
        Some(_) => return None,
        // An outline without a fill stated uses the text colour.
        None => Color::opaque(ibis_doc_model::Rgb(0x595959)),
    };
    let end = |name| {
        let e = child(ln, name);
        LineEnd::parse(e.and_then(|e| attr(e, "type")), e.and_then(|e| attr(e, "w")), e.and_then(|e| attr(e, "len")))
    };
    let dash = val(ln, "prstDash").and_then(ibis_doc_model::LineDash::parse).unwrap_or_default();
    let cap = match attr(ln, "cap") {
        Some("rnd") => ibis_doc_model::LineCap::Round,
        Some("sq") => ibis_doc_model::LineCap::Square,
        _ => ibis_doc_model::LineCap::Flat,
    };
    let join = if child(ln, "round").is_some() {
        ibis_doc_model::LineJoin::Round
    } else if child(ln, "bevel").is_some() {
        ibis_doc_model::LineJoin::Bevel
    } else {
        ibis_doc_model::LineJoin::Miter
    };
    Some(Stroke {
        color,
        width: attr_i64(ln, "w").unwrap_or(Stroke::DEFAULT_WIDTH),
        dashed: dash != ibis_doc_model::LineDash::Solid,
        head: end("headEnd"),
        tail: end("tailEnd"),
        dash,
        cap,
        join,
        compound: attr(ln, "cmpd").and_then(ibis_doc_model::LineCompound::parse).unwrap_or_default(),
        alignment: attr(ln, "algn").and_then(ibis_doc_model::LineAlignment::parse).unwrap_or_default(),
        fill: paint.filter(|fill| matches!(fill, Fill::Linear { .. })),
        min_drawn_width: 0,
    })
}

/// Text formatting from a `c:txPr` (its first paragraph's `a:defRPr`), over `base`.
fn text_style(tx_pr: Option<Node>, base: &ChartText, colors: &Colors) -> ChartText {
    let Some(def) = tx_pr.and_then(|t| path(t, &["p", "pPr", "defRPr"])) else { return base.clone() };
    run_style(def, base, colors)
}

fn theme_script(language: &str) -> Option<&'static str> {
    let mut subtags = language.split('-');
    let primary = subtags.next()?;
    if primary.eq_ignore_ascii_case("ja") {
        return Some("Jpan");
    }
    if primary.eq_ignore_ascii_case("ko") {
        return Some("Hang");
    }
    if !primary.eq_ignore_ascii_case("zh") {
        return None;
    }
    let mut traditional = false;
    for subtag in subtags {
        if subtag.eq_ignore_ascii_case("Hans") {
            return Some("Hans");
        }
        if subtag.eq_ignore_ascii_case("Hant") {
            return Some("Hant");
        }
        traditional |= ["TW", "HK", "MO"].iter().any(|region| subtag.eq_ignore_ascii_case(region));
    }
    Some(if traditional { "Hant" } else { "Hans" })
}

fn word_chart_theme_font(rpr: Node, run: &RunProps, colors: &Colors) -> Option<String> {
    let major = match child(rpr, "ea").and_then(|n| attr(n, "typeface"))? {
        "+mj-ea" => true,
        "+mn-ea" => false,
        _ => return None,
    };
    // WPS resolves a run's East Asian language from lang, then altLang.
    // In the Chinese WPS export, an untagged run uses Hans regardless of c:lang.
    let (lang, alt) = (run.lang.as_deref(), run.alt_lang.as_deref());
    let script = lang.and_then(theme_script)
        .or_else(|| alt.and_then(theme_script))
        .or_else(|| (lang.is_none() && alt.is_none()).then_some("Hans"))?;
    colors.theme().script_font(major, script).map(str::to_string)
}

fn run_style(rpr: Node, base: &ChartText, colors: &Colors) -> ChartText {
    let mut run = RunProps::default();
    run.merge(rpr, colors);
    let hidden = child(rpr, "noFill").is_some();
    let east_asian = if colors.word_3d_chart_fonts { word_chart_theme_font(rpr, &run, colors) } else { None };
    ChartText {
        size: run.size.unwrap_or(base.size),
        bold: run.bold.unwrap_or(base.bold),
        color: if hidden { None } else { run.color.or(base.color) },
        // Each script's typeface falls back to the inherited one, not to the
        // other script's.
        font: run.latin.or_else(|| base.font.clone()),
        east_asian_font: east_asian.or(run.east_asian).or_else(|| base.east_asian_font.clone()),
        spacing: run.spacing.unwrap_or(base.spacing),
        glow: run.glow.unwrap_or(base.glow),
    }
}

/// Category labels or values of a `c:cat` / `c:val` / `c:tx`, by point index.
/// The outer levels of the first series' categories of several levels (`c:multiLvlStrCache`: its first `c:lvl` is
/// the innermost, which is what the series' categories are), nearest first: each level's groups as (first
/// category, how many categories, name) for the groups that start at a named point and run to the next one.
fn outer_levels(plot: Node) -> Vec<Vec<(usize, usize, String)>> {
    let Some(cache) = plot.descendants().find(|n| n.is_element() && n.tag_name().name() == "multiLvlStrCache") else { return Vec::new() };
    let total = val_f64(cache, "ptCount").unwrap_or(0.0).max(0.0) as usize;
    children(cache, "lvl")
        .skip(1)
        .map(|lvl| {
            let mut starts: Vec<(usize, String)> = children(lvl, "pt")
                .filter_map(|pt| Some((attr_i64(pt, "idx")?.max(0) as usize, child(pt, "v")?.text()?.to_string())))
                .collect();
            starts.sort_by_key(|(i, _)| *i);
            (0..starts.len())
                .map(|k| {
                    let end = starts.get(k + 1).map_or(total, |next| next.0);
                    (starts[k].0, end.saturating_sub(starts[k].0).max(1), starts[k].1.clone())
                })
                .collect()
        })
        .collect()
}

/// A chart's cache holds the points of one range of cells: at most the rows of a sheet (`ptCount` and `idx` of a hostile file are cut by it; GitHub issues #350, #351).
pub(crate) const MAX_CACHE_POINTS: usize = ibis_doc_model::sheet_limits::MAX_ROWS as usize;

fn cache_points(node: Node) -> (Vec<Option<String>>, Option<String>) {
    let cache = node.descendants().find(|n| {
        n.is_element() && matches!(n.tag_name().name(), "strCache" | "numCache" | "strLit" | "numLit" | "lvl")
    });
    let Some(cache) = cache else {
        // A literal value, as in `c:tx/c:v`.
        return (vec![child(node, "v").and_then(|v| v.text()).map(str::to_string)], None);
    };
    let count = (val_f64(cache, "ptCount").unwrap_or(0.0).max(0.0) as usize).min(MAX_CACHE_POINTS);
    let mut points = vec![None; count];
    for pt in children(cache, "pt") {
        let idx = attr_i64(pt, "idx").unwrap_or(0).max(0) as usize;
        if idx >= MAX_CACHE_POINTS {
            continue;
        }
        if idx >= points.len() {
            points.resize(idx + 1, None);
        }
        points[idx] = child(pt, "v").and_then(|v| v.text()).map(str::to_string);
    }
    let format = child(cache, "formatCode").and_then(|f| f.text()).map(str::to_string);
    (points, format)
}

fn default_color(index: usize, colors: &Colors, mono_accent: Option<usize>) -> Color {
    colors.named(&format!("accent{}", mono_accent.unwrap_or(index % 6 + 1)))
}

/// The colour of point `index` when the colours vary by point: the six
/// accents, then each again darker and lighter by turns (Excel's: the second
/// round 76 % of the colour, the third mixed with white at 77 %, then 53 %,
/// 54 %, …).
fn varied_color(index: usize, colors: &Colors) -> Color {
    let base = default_color(index, colors, None);
    let round = index / 6;
    if round == 0 {
        return base;
    }
    let step = (round + 1) / 2;
    let rgb = base.rgb;
    let map = |c: u8| -> u8 {
        if round % 2 == 1 {
            // Darker: shade.
            let f = (0.76f32).powi(step as i32).max(0.5);
            (c as f32 * f).round() as u8
        } else {
            // Lighter: tint.
            let t = (0.77f32).powi(step as i32).max(0.45);
            (255.0 - (255.0 - c as f32) * t).round() as u8
        }
    };
    Color { rgb: ibis_doc_model::Rgb(((map((rgb.0 >> 16) as u8) as u32) << 16) | ((map((rgb.0 >> 8) as u8) as u32) << 8) | map(rgb.0 as u8) as u32), ..base }
}

/// The categories of the series read last: its points and format code, and
/// the labels made of them (a chart's series share their categories, and
/// formatting thousands of dates for each takes long).
type LastCategories = Option<((Vec<Option<String>>, Option<String>, bool), Vec<String>)>;

fn read_series(ser: Node, index: usize, line_like: bool, vary: bool, labels: Option<DataLabels>, colors: &Colors, mono_accent: Option<usize>, last: &mut LastCategories, word_layout: bool, word_pie: bool, word_bar: bool, picture_fill: &mut dyn FnMut(Node) -> Option<Fill>) -> Series {
    let name = child(ser, "tx").map(|t| cache_points(t).0.into_iter().flatten().collect::<Vec<_>>().join(" ")).unwrap_or_default();
    // Numeric categories (such as dates) are shown with their format code.
    let categories = child(ser, "cat")
        .map(|c| {
            let (points, format) = cache_points(c);
            let numeric = c.descendants().any(|n| n.is_element() && matches!(n.tag_name().name(), "numCache" | "numLit"));
            let key = (points, format, numeric);
            if let Some((k, labels)) = last.as_ref()
                && *k == key
            {
                return labels.clone();
            }
            let labels: Vec<String> = key
                .0
                .iter()
                .map(|p| match (numeric, p.as_deref().and_then(|v| v.trim().parse::<f64>().ok()), &key.1) {
                    (true, Some(v), Some(code)) => ibis_doc_model::format_number(v, code),
                    _ => p.clone().unwrap_or_default(),
                })
                .collect();
            *last = Some((key, labels.clone()));
            labels
        })
        .unwrap_or_default();
    let (values, format) = child(ser, "val").or_else(|| child(ser, "yVal")).map(cache_points).unwrap_or_default();
    let values = values.into_iter().map(|v| v.and_then(|t| t.trim().parse().ok()).map(Number)).collect::<Vec<_>>();

    let mut series_shape_props = |node| {
        let props = child(node, "spPr");
        let (fill, stroke) = shape_props_with_path_gradients(props, colors, word_pie || word_bar);
        (props.and_then(&mut *picture_fill).or(fill), stroke)
    };
    let (fill, stroke_props) = series_shape_props(ser);
    // Picture fills and explicit Word pie series fills are inherited by points.
    let vary = vary && !(word_pie && fill.is_some()) && fill.as_ref().and_then(Fill::media).is_none();
    let accent = default_color(index, colors, mono_accent);
    let (fill, stroke) = if line_like {
        // A line series is drawn by its outline; 2.25 pt in the theme colour by default.
        // A line without a width stated is 2.25 pt, as without a line at all.
        let stroke = match stroke_props {
            Some(Some(mut stroke)) => {
                let ln = child(ser, "spPr").and_then(|p| child(p, "ln"));
                if ln.and_then(|ln| attr_i64(ln, "w")).is_none() {
                    stroke.width = 28_575;
                }
                // A line of no colour stated (`<a:ln><a:prstDash/></a:ln>`) is
                // the automatic one: the series' colour.
                if ln.is_some_and(|ln| !elements(ln).any(|n| matches!(n.tag_name().name(), "solidFill" | "gradFill" | "pattFill"))) {
                    stroke.color = accent;
                }
                Some(stroke)
            }
            Some(None) => None,
            None => Some(Stroke::solid(accent, 28_575)),
        };
        (Fill::None, stroke)
    } else {
        // An outline of no colour stated (`<a:ln><a:prstDash/></a:ln>`) is
        // the automatic one: none round a bar (Excel draws none).
        let automatic = child(ser, "spPr").and_then(|p| child(p, "ln")).is_some_and(|ln| !elements(ln).any(|n| matches!(n.tag_name().name(), "solidFill" | "noFill" | "gradFill" | "pattFill")));
        (fill.unwrap_or(Fill::Solid(accent)), if automatic { None } else { stroke_props.flatten() })
    };

    let mut point_strokes = Vec::new();
    let mut point_fills = Vec::new();
    for point in children(ser, "dPt") {
        let Some(index) = val_f64(point, "idx") else { continue };
        let (fill, outline) = series_shape_props(point);
        // A Word pie point's own fill replaces the series styling, including its inherited outline.
        if let Some(outline) = outline.or_else(|| (word_pie && fill.is_some() && stroke.is_some()).then_some(None)) {
            point_strokes.push((index as usize, outline));
        }
        if let Some(fill) = fill {
            point_fills.push((index as usize, fill));
        }
    }
    let explosion = val_f64(ser, "explosion").unwrap_or(0.0).clamp(0.0, 400.0) as u32;
    let point_explosions: Vec<(usize, u32)> = children(ser, "dPt")
        .filter_map(|p| Some((val_f64(p, "idx")? as usize, val_f64(p, "explosion")?.clamp(0.0, 400.0) as u32)))
        .collect();
    let shape_3d = |node| {
        let props = path(node, &["spPr", "sp3d"])?;
        Some(ChartShape3D {
            flat_material: props.attribute("prstMaterial").map(|material| material == "flat"),
            contour_width: attr_i64(props, "contourW").unwrap_or(0).max(0),
        })
    };
    let point_shapes_3d = children(ser, "dPt")
        .filter_map(|p| Some((val_f64(p, "idx")? as usize, shape_3d(p)?)))
        .collect();
    if vary {
        let word_line = word_layout && ser.parent().is_some_and(|group| group.has_tag_name((CHART_NS, "lineChart")));
        let color_for_point = |index| {
            if word_line && (6..12).contains(&index) {
                // Word starts the second set of automatic line colors with
                // lighter theme accents. Excel starts with shades instead.
                let base = default_color(index, colors, None);
                Color { rgb: base.rgb.tinted(400_000), ..base }
            } else {
                varied_color(index, colors)
            }
        };
        // Each point takes the next theme colour unless it has its own.
        for i in 0..values.len() {
            if !point_fills.iter().any(|(idx, _)| *idx == i) {
                point_fills.push((i, Fill::Solid(color_for_point(i))));
            }
        }
        // A line's segments take them too (the line leading to the point).
        if line_like && let Some(line) = &stroke {
            for i in 1..values.len() {
                if point_strokes.iter().any(|(index, _)| *index == i) {
                    continue;
                }
                let mut s = line.clone();
                s.color = color_for_point(i);
                point_strokes.push((i, Some(s)));
            }
        }
    }

    let marker = elements(ser).find(|n| n.has_tag_name((CHART_NS, "marker"))).map(|m| {
        let symbol = match axis_val(m, "symbol") {
            Some("none") => MarkerSymbol::None,
            Some("square") => MarkerSymbol::Square,
            Some("diamond") => MarkerSymbol::Diamond,
            Some("triangle") => MarkerSymbol::Triangle,
            _ => MarkerSymbol::Circle,
        };
        let (fill, edge) = shape_props(child(m, "spPr"), colors);
        let fill = fill.unwrap_or(Fill::Solid(accent));
        let edge = if word_layout { edge.flatten() } else { None };
        let source = MarkerSource {
            symbol: match axis_val(m, "symbol") {
                Some("auto") => Some(MarkerSourceSymbol::Auto),
                Some("circle") => Some(MarkerSourceSymbol::Circle),
                Some("dash") => Some(MarkerSourceSymbol::Dash),
                Some("diamond") => Some(MarkerSourceSymbol::Diamond),
                Some("dot") => Some(MarkerSourceSymbol::Dot),
                Some("none") => Some(MarkerSourceSymbol::None),
                Some("picture") => Some(MarkerSourceSymbol::Picture),
                Some("plus") => Some(MarkerSourceSymbol::Plus),
                Some("square") => Some(MarkerSourceSymbol::Square),
                Some("star") => Some(MarkerSourceSymbol::Star),
                Some("triangle") => Some(MarkerSourceSymbol::Triangle),
                Some("x") => Some(MarkerSourceSymbol::Cross),
                _ => None,
            },
            size: axis_val(m, "size").and_then(|v| v.parse().ok()),
        };
        Marker { source: Some(source), symbol, size: axis_val(m, "size").and_then(|v| v.trim().parse::<f64>().ok()).unwrap_or(5.0).clamp(2.0, 72.0) as u32, fill, edge }
    });
    let trendline = child(ser, "trendline").map(|first| {
        // The chart model keeps one fit per series. Word documents may repeat
        // the same fit with its equation and R² enabled only on a later entry.
        let shows_fit = |node| val_bool(node, "dispEq") == Some(true) || val_bool(node, "dispRSqr") == Some(true);
        let same_fit = |candidate: Node| {
            candidate.has_tag_name((CHART_NS, "trendline"))
                && ["trendlineType", "order", "period", "forward", "backward", "intercept"]
                    .iter().all(|name| axis_val(candidate, name) == axis_val(first, name))
        };
        let t = if word_layout && !shows_fit(first) {
            elements(ser).find(|&candidate| same_fit(candidate) && shows_fit(candidate)).unwrap_or(first)
        } else {
            first
        };
        let kind = axis_val(t, "trendlineType")
            .and_then(TrendlineType::from_ooxml_str)
            .unwrap_or(TrendlineType::Linear);
        let order = axis_val(t, "order")
            .and_then(|v| v.parse().ok())
            .unwrap_or(2)
            .clamp(2, 6);
        let period = axis_val(t, "period")
            .and_then(|v| v.parse().ok())
            .unwrap_or(2)
            .max(2);
        let display_flag = |name| {
            if word_layout {
                val_bool(t, name).unwrap_or(false)
            } else {
                child(t, name).and_then(|n| n.attribute("val")).is_some_and(|v| v == "1" || v == "true")
            }
        };
        // Later copies of the same line paint over earlier ones. Keep their
        // stroke and the display flags from the record that defines the label.
        let stroke_node = if t != first {
            elements(ser).filter(|&candidate| same_fit(candidate) && path(candidate, &["spPr", "ln"]).is_some())
                .last().unwrap_or(t)
        } else {
            t
        };
        let stroke = shape_props(child(stroke_node, "spPr"), colors).1.flatten();
        Trendline {
            kind,
            order,
            period,
            disp_eq: display_flag("dispEq"),
            disp_r_sqr: display_flag("dispRSqr"),
            stroke,
        }
    });
    let error_bars = child(ser, "errBars").map(|e| {
        let direction = axis_val(e, "errDir")
            .and_then(ErrorBarDirection::from_ooxml_str)
            .unwrap_or(ErrorBarDirection::Y);
        let bar_type = axis_val(e, "errBarType")
            .and_then(ErrorBarType::from_ooxml_str)
            .unwrap_or(ErrorBarType::Both);
        let val_type = axis_val(e, "errValType")
            .and_then(ErrorBarValueType::from_ooxml_str)
            .unwrap_or(ErrorBarValueType::FixedValue);
        let no_end_cap = child(e, "noEndCap")
            .map(|n| attr_bool(n, "val").unwrap_or(true))
            .unwrap_or(false);
        let value = val_f64(e, "val").map(Number);
        let stroke = shape_props(child(e, "spPr"), colors).1.flatten();
        let numbers_of = |tag: &str| -> Vec<Option<Number>> {
            child(e, tag)
                .map(cache_points)
                .map(|(pts, _)| pts.into_iter().map(|p| p.and_then(|t| t.trim().parse::<f64>().ok()).filter(|v| v.is_finite()).map(Number)).collect())
                .unwrap_or_default()
        };
        let plus = numbers_of("plus");
        let minus = numbers_of("minus");
        ErrorBars {
            direction,
            bar_type,
            val_type,
            no_end_cap,
            value,
            stroke,
            plus,
            minus,
        }
    });
    let effects = crate::drawing_props::effects(colors, child(ser, "spPr").and_then(|p| child(p, "effectLst")), None);
    let point_outer_shadows = children(ser, "dPt")
        .filter_map(|p| {
            let index = val_f64(p, "idx")? as usize;
            let props = child(p, "spPr")?;
            Some((index, crate::drawing_props::effects(colors, child(props, "effectLst"), None).shadow))
        })
        .collect();
    Series {
        name,
        categories,
        values,
        format: format.unwrap_or_else(|| "General".into()),
        fill,
        stroke,
        point_fills,
        point_strokes,
        explosion,
        outer_shadow: effects.shadow,
        point_outer_shadows,
        inner_shadow: effects.inner_shadow,
        glow: effects.glow,
        point_explosions,
        shape_3d: shape_3d(ser).unwrap_or_default(),
        point_shapes_3d,
        marker,
        smooth: false,
        labels,
        trendline,
        error_bars,
        x_values: Vec::new(),
        bubble_sizes: Vec::new(),
        bubble_3d: false,
        has_format: child(ser, "spPr").is_some(),
        has_outline: child(ser, "spPr").and_then(|p| child(p, "ln")).is_some(),
    }
}

/// The marker PowerPoint gives a series that names none (`c:marker` left
/// out): by the series' number, a diamond, a square, a triangle, then
/// circles, 7 pt, in the series' colour.
fn auto_marker(index: usize, colors: &Colors, mono_accent: Option<usize>) -> Marker {
    let symbol = match index % 4 {
        0 => MarkerSymbol::Diamond,
        1 => MarkerSymbol::Square,
        2 => MarkerSymbol::Triangle,
        _ => MarkerSymbol::Circle,
    };
    Marker { source: None, symbol, size: 7, fill: Fill::Solid(default_color(index, colors, mono_accent)), edge: None }
}

fn label_position(value: &str) -> LabelPosition {
    match value {
        "ctr" => LabelPosition::Center,
        "inEnd" => LabelPosition::InsideEnd,
        "inBase" => LabelPosition::InsideBase,
        "outEnd" => LabelPosition::OutsideEnd,
        "t" => LabelPosition::Above,
        "b" => LabelPosition::Below,
        "l" => LabelPosition::Left,
        "r" => LabelPosition::Right,
        _ => LabelPosition::BestFit,
    }
}

fn dlbl_range_cache(ser: Node) -> std::collections::HashMap<usize, String> {
    let Some(cache) = ser.descendants().find(|n| n.is_element() && n.tag_name().name() == "dlblRangeCache") else {
        return std::collections::HashMap::new();
    };
    children(cache, "pt")
        .filter_map(|pt| {
            let idx: usize = attr(pt, "idx")?.trim().parse().ok()?;
            let v = child(pt, "v").and_then(|v| v.text()).unwrap_or("").to_string();
            Some((idx, v))
        })
        .collect()
}

#[cfg(test)]
fn read_labels(node: Node, base: &ChartText, colors: &Colors) -> Option<DataLabels> {
    read_labels_with_range(node, base, colors, &std::collections::HashMap::new())
}

fn read_label_insets(body: Option<Node>, inherited: Insets) -> Option<Insets> {
    let body = body?;
    let (left, top, right, bottom) = (attr_i64(body, "lIns"), attr_i64(body, "tIns"), attr_i64(body, "rIns"), attr_i64(body, "bIns"));
    if left.is_none() && top.is_none() && right.is_none() && bottom.is_none() {
        return None;
    }
    Some(Insets {
        left: left.unwrap_or(inherited.left),
        top: top.unwrap_or(inherited.top),
        right: right.unwrap_or(inherited.right),
        bottom: bottom.unwrap_or(inherited.bottom),
    })
}

fn read_label_wrap(body: Option<Node>) -> Option<bool> {
    match attr(body?, "wrap") {
        Some("square") => Some(true),
        Some("none") => Some(false),
        _ => None,
    }
}

fn read_labels_with_range(node: Node, base: &ChartText, colors: &Colors, cell_range: &std::collections::HashMap<usize, String>) -> Option<DataLabels> {
    if val_bool(node, "delete").unwrap_or(false) {
        return None;
    }
    let style = text_style(child(node, "txPr"), base, colors);
    let body = path(node, &["txPr", "bodyPr"]);
    let insets = read_label_insets(body, DataLabels::WORD_DEFAULT_INSETS);
    let inherited_insets = insets.unwrap_or(DataLabels::WORD_DEFAULT_INSETS);
    let (fill, border) = shape_props(child(node, "spPr"), colors);
    let fill = fill.unwrap_or_default();
    let border = border.flatten();
    let effects = |node| {
        path(node, &["spPr", "effectLst"]).map(|list| crate::drawing_props::effects(colors, Some(list), None))
    };
    let series_effects = effects(node).unwrap_or_default();
    let rounded = child(node, "extLst").is_some_and(|list| {
        list.descendants()
            .filter(|n| n.has_tag_name(("http://schemas.microsoft.com/office/drawing/2012/chart", "spPr")))
            .any(|n| matches!(child(n, "prstGeom").and_then(|g| attr(g, "prst")), Some("roundRect" | "wedgeRoundRectCallout")))
    });
    let format = child(node, "numFmt")
        .filter(|f| !attr_bool(*f, "sourceLinked").unwrap_or(false))
        .and_then(|f| attr(f, "formatCode"))
        .map(str::to_string);
    let series_show_value = val_bool(node, "showVal").unwrap_or(false);
    let series_show_percent = val_bool(node, "showPercent").unwrap_or(false);
    let series_show_category = val_bool(node, "showCatName").unwrap_or(false);
    let series_show_series_name = val_bool(node, "showSerName").unwrap_or(false);
    let points = children(node, "dLbl")
        .filter_map(|d| {
            let index = val_f64(d, "idx")? as usize;
            if val_bool(d, "delete").unwrap_or(false) {
                return Some(PointLabel { index, deleted: true, ..Default::default() });
            }
            let offset = path(d, &["layout", "manualLayout"])
                .map(|m| (fraction(val_f64(m, "x").unwrap_or(0.0)), fraction(val_f64(m, "y").unwrap_or(0.0))))
                .unwrap_or((0, 0));
            let rich = path(d, &["tx", "rich"]);
            let text = rich.map(|r| rich_pieces(r, cell_range.get(&index).map(String::as_str)));
            let first_run = rich.and_then(|r| r.descendants().find(|n| n.is_element() && n.tag_name().name() == "rPr"));
            let point_style = first_run
                .map(|rpr| run_style(rpr, &text_style(child(d, "txPr"), &style, colors), colors))
                .or_else(|| child(d, "txPr").map(|t| text_style(Some(t), &style, colors)));
            let point_body = path(d, &["txPr", "bodyPr"]);
            let rich_body = rich.and_then(|r| child(r, "bodyPr"));
            let point_insets = read_label_insets(point_body, inherited_insets);
            let rich_insets = read_label_insets(rich_body, point_insets.unwrap_or(inherited_insets));
            let (point_fill, point_border) = shape_props(child(d, "spPr"), colors);
            let point_effects = effects(d);
            let show_value = val_bool(d, "showVal");
            let show_percent = val_bool(d, "showPercent");
            let show_category = val_bool(d, "showCatName");
            let show_series_name = val_bool(d, "showSerName");
            // A point's label may be switched off with showVal = 0 and nothing else.
            let shows_anything = show_value.unwrap_or(series_show_value)
                || show_percent.unwrap_or(series_show_percent)
                || show_category.unwrap_or(series_show_category)
                || show_series_name.unwrap_or(series_show_series_name);
            Some(PointLabel {
                index,
                deleted: text.is_none() && !shows_anything,
                show_value,
                show_percent,
                show_category,
                show_series_name,
                offset,
                text,
                style: point_style,
                insets: rich_insets.or(point_insets),
                wrap: read_label_wrap(rich_body).or_else(|| read_label_wrap(point_body)),
                fill: point_fill,
                border: point_border,
                outer_shadow: point_effects.as_ref().map(|effects| effects.shadow),
                soft_edge: point_effects.map(|effects| effects.soft_edge),
                position: val(d, "dLblPos").map(label_position),
            })
        })
        .collect();
    let chart_2012 = "http://schemas.microsoft.com/office/drawing/2012/chart";
    let leader_extension = |name| child(node, "extLst").and_then(|list| {
        elements(list).flat_map(elements).find(|item| item.has_tag_name((chart_2012, name)))
    });
    let leader_line = leader_extension("showLeaderLines")
        .map(|flag| attr_bool(flag, "val").unwrap_or(true))
        .or_else(|| val_bool(node, "showLeaderLines"))
        .filter(|enabled| *enabled)
        .and_then(|_| {
            let outline = leader_extension("leaderLines").or_else(|| child(node, "leaderLines"))
                .and_then(|lines| child(lines, "spPr")).and_then(|sp| child(sp, "ln"));
            match outline {
                Some(line) => stroke(line, colors),
                None => Some(Stroke::solid(Color::opaque(ibis_doc_model::Rgb(0xa6a6a6)), 9_525)),
            }
        });
    Some(DataLabels {
        show_value: series_show_value,
        show_percent: series_show_percent,
        show_category: series_show_category,
        show_series_name: series_show_series_name,
        leader_line,
        separator: child(node, "separator").and_then(|s| s.text()).map(str::to_string),
        position: val(node, "dLblPos").map(label_position),
        format,
        style,
        insets,
        wrap: read_label_wrap(body),
        fill,
        border,
        rounded,
        outer_shadow: series_effects.shadow,
        soft_edge: series_effects.soft_edge,
        points,
    })
}

/// The text of a rich data label, fields kept as fields.
fn rich_pieces(rich: Node, cell_range: Option<&str>) -> Vec<LabelPiece> {
    let mut pieces = Vec::new();
    for (i, p) in children(rich, "p").enumerate() {
        if i > 0 {
            pieces.push(LabelPiece::Text("\n".into()));
        }
        for n in elements(p) {
            match n.tag_name().name() {
                "r" => pieces.push(LabelPiece::Text(child(n, "t").and_then(|t| t.text()).unwrap_or("").to_string())),
                "fld" => pieces.push(match attr(n, "type") {
                    Some("VALUE") => LabelPiece::Value,
                    Some("PERCENTAGE") => LabelPiece::Percent,
                    Some("CATEGORYNAME") => LabelPiece::Category,
                    Some("SERIESNAME") => LabelPiece::SeriesName,
                    Some("CELLRANGE") => LabelPiece::Text(
                        cell_range
                            .map(str::to_string)
                            .unwrap_or_else(|| child(n, "t").and_then(|t| t.text()).unwrap_or("").to_string()),
                    ),
                    _ => LabelPiece::Text(child(n, "t").and_then(|t| t.text()).unwrap_or("").to_string()),
                }),
                "br" => pieces.push(LabelPiece::Text("\n".into())),
                _ => {}
            }
        }
    }
    pieces
}

/// The divisor of `c:dispUnits`.
fn display_unit(node: Node) -> Option<f64> {
    if let Some(custom) = val_f64(node, "custUnit") {
        return (custom > 0.0).then_some(custom);
    }
    Some(match val(node, "builtInUnit")? {
        "hundreds" => 1e2,
        "thousands" => 1e3,
        "tenThousands" => 1e4,
        "hundredThousands" => 1e5,
        "millions" => 1e6,
        "tenMillions" => 1e7,
        "hundredMillions" => 1e8,
        "billions" => 1e9,
        "trillions" => 1e12,
        _ => return None,
    })
}

/// Every how many categories a label is shown: `c:tickLblSkip`, or a date
/// axis's major unit counted in its base unit.
fn label_skip(node: Node) -> u32 {
    if let Some(skip) = val_f64(node, "tickLblSkip") {
        return skip.max(1.0) as u32;
    }
    if node.has_tag_name((CHART_NS, "dateAx")) {
        let base = val(node, "baseTimeUnit").unwrap_or("days");
        let major = val(node, "majorTimeUnit").unwrap_or(base);
        if let Some(unit) = val_f64(node, "majorUnit") {
            let factor = match (base, major) {
                (b, m) if b == m => 1.0,
                ("months", "years") => 12.0,
                ("days", "months") => 30.0,
                ("days", "years") => 365.0,
                _ => 1.0,
            };
            return (unit * factor).round().max(1.0) as u32;
        }
    }
    0
}

fn ser_marker_unformatted(ser: Node) -> bool {
    child(ser, "marker").is_some_and(|m| child(m, "spPr").is_none_or(|p| child(p, "solidFill").is_none() && child(p, "ln").and_then(|l| child(l, "solidFill")).is_none()))
}

/// The theme's text colour tinted 75% (`a:schemeClr tx1` with `a:tint 75000`): the lines (gridlines, axes, tick marks) of PowerPoint's chart style 2
/// (0x898989 on black text: the 0.537 gray of PowerPoint 16.0.20527.20088's PDF of a chart that names style 2).
fn styled_line_color(colors: &Colors) -> Color {
    let xml = r#"<a:schemeClr xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main" val="tx1"><a:tint val="75000"/></a:schemeClr>"#;
    roxmltree::Document::parse(xml).ok().and_then(|doc| colors.resolve(doc.root_element(), None)).unwrap_or(Color::opaque(ibis_doc_model::Rgb(0x898989)))
}

fn read_axis(node: Node, base: &ChartText, colors: &Colors, legacy: bool, legacy_border: bool, powerpoint_styled: bool, word_layout: bool, title_placeholder: Option<&str>) -> Axis {
    let scaling = child(node, "scaling");
    let major_tick = val(node, "majorTickMark");
    // Lines with no format: black in a chart of the old defaults.
    // Excel draws them grey (measured on the same file: gridlines and axis
    // line match the chart border's 0x868686).
    let plain = if legacy && legacy_border { ibis_doc_model::Rgb(0x868686) } else if legacy { ibis_doc_model::Rgb::BLACK } else { ibis_doc_model::Rgb(0xd9d9d9) };
    let styled_line = powerpoint_styled.then(|| styled_line_color(colors));
    let plain_color = styled_line.unwrap_or(Color::opaque(plain));
    let gridlines = child(node, "majorGridlines").map(|g| {
        path(g, &["spPr", "ln"]).map(|ln| stroke(ln, colors)).unwrap_or_else(|| Some(Stroke::solid(plain_color, 9_525)))
    });
    // A chart of the old defaults on a slide has its minor gridlines BCBCBC, as wide as the major ones (PowerPoint's PDF and screen: `tasks/doc/requests/2026-11-21-225-chart-stripes-result.md`).
    let minor_gridlines = child(node, "minorGridlines").map(|g| {
        path(g, &["spPr", "ln"])
            .map(|ln| stroke(ln, colors))
            .unwrap_or_else(|| Some(Stroke::solid(Color::opaque(ibis_doc_model::Rgb(if legacy && !legacy_border { 0xbcbcbc } else { 0xf2f2f2 })), 9_525)))
    });
    let source_id = axis_val(node, "axId").and_then(parse_axis_id);
    Axis {
        id: source_id.unwrap_or_default(),
        source_id,
        source_kind: match node.tag_name().name() {
            "valAx" => AxisSourceKind::Value,
            "dateAx" => AxisSourceKind::Date,
            "serAx" => AxisSourceKind::Series,
            _ => AxisSourceKind::Category,
        },
        crosses: match axis_val(node, "crosses") {
            Some("autoZero") => Some(AxisCrosses::AutoZero),
            Some("max") => Some(AxisCrosses::Maximum),
            Some("min") => Some(AxisCrosses::Minimum),
            _ => None,
        },
        crosses_at: axis_val(node, "crossesAt").and_then(|v| v.trim().parse::<f64>().ok()).filter(|v| v.is_finite()).map(Number),
        cross_axis_id: axis_val(node, "crossAx").and_then(parse_axis_id),
        kind: if node.has_tag_name((CHART_NS, "valAx")) { AxisKind::Value } else if node.has_tag_name((CHART_NS, "serAx")) { AxisKind::Series } else { AxisKind::Category },
        side: side(val(node, "axPos").unwrap_or("b")),
        deleted: val_bool(node, "delete").unwrap_or(false),
        reversed: scaling.and_then(|s| val(s, "orientation")) == Some("maxMin"),
        log_base: scaling.and_then(|s| val_f64(s, "logBase")).map(Number),
        min: scaling.and_then(|s| val_f64(s, "min")).map(Number),
        max: scaling.and_then(|s| val_f64(s, "max")).map(Number),
        major_unit: val_f64(node, "majorUnit").map(Number),
        display_unit: child(node, "dispUnits").and_then(display_unit).map(Number),
        format: child(node, "numFmt").and_then(|f| attr(f, "formatCode")).unwrap_or("General").to_string(),
        show_labels: val(node, "tickLblPos") != Some("none"),
        labels_high: val(node, "tickLblPos") == Some("high"),
        labels_low: val(node, "tickLblPos") == Some("low"),
        label_offset: val(node, "lblOffset").and_then(|v| v.parse().ok()).unwrap_or(100),
        // −60 000 000 is "not set"; the chart's own layout decides.
        label_rotation: path(node, &["txPr", "bodyPr"])
            .and_then(|b| attr_i64(b, "rot"))
            .filter(|r| *r != -60_000_000)
            .unwrap_or(0) as i32,
        fixed_label_rotation: path(node, &["txPr", "bodyPr"])
            .and_then(|b| attr_i64(b, "rot"))
            .is_some_and(|r| r != -60_000_000),
        label_skip: label_skip(node),
        date: node.has_tag_name((CHART_NS, "dateAx")),
        time: None,
        ticks_outside: matches!(major_tick, Some("out" | "cross")),
        ticks_inside: matches!(major_tick, Some("in" | "cross")),
        cross_between: match val(node, "crossBetween") {
            Some("between") => Some(true),
            Some("midCat") => Some(false),
            _ => None,
        },
        line: match child(node, "spPr") {
            // (A vertical value axis of the old defaults has no line of its own; Word and Excel draw the
            // horizontal axis only: measured against Word with DCHT.)
            None if legacy && !powerpoint_styled && node.has_tag_name((CHART_NS, "valAx")) && matches!(val(node, "axPos"), Some("l" | "r")) => None,
            None if legacy => Some(Stroke::solid(if powerpoint_styled { plain_color } else { Color::opaque(if legacy_border { ibis_doc_model::Rgb(0x868686) } else { ibis_doc_model::Rgb::BLACK }) }, 9_525)),
            sp if word_layout && matches!(major_tick, Some("in" | "out" | "cross"))
                && sp.and_then(|props| child(props, "ln")).is_none() => {
                Some(Stroke::solid(Color::opaque(ibis_doc_model::Rgb(0x898989)), 9_525))
            }
            sp => shape_props(sp, colors).1.flatten(),
        },
        gridlines: gridlines.flatten(),
        minor_gridlines: minor_gridlines.flatten(),
        minor_unit: val_f64(node, "minorUnit").filter(|u| *u > 0.0).map(Number),
        text: text_style(child(node, "txPr"), base, colors),
        title: child(node, "title").and_then(|t| {
            let title_default = ChartText { size: 1000, bold: powerpoint_styled, ..base.clone() };
            let mut style = text_style(child(t, "txPr"), &title_default, colors);
            let rich = path(t, &["tx", "rich"]);
            if let Some(def) = rich.and_then(|r| r.descendants().find(|n| n.is_element() && n.tag_name().name() == "defRPr")) {
                style = run_style(def, &style, colors);
            }
            if let Some(rpr) = rich.and_then(|r| r.descendants().find(|n| n.is_element() && n.tag_name().name() == "rPr")) {
                style = run_style(rpr, &style, colors);
            }
            let text = match rich {
                Some(r) => children(r, "p")
                    .map(|p| p.descendants().filter(|n| n.is_element() && n.tag_name().name() == "t").filter_map(|n| n.text()).collect::<String>())
                    .collect::<Vec<_>>()
                    .join("\n"),
                None => match child(t, "tx") {
                    Some(tx) => path(tx, &["strRef", "strCache"])
                        .map(|sc| children(sc, "pt").filter_map(|pt| child(pt, "v").and_then(|v| v.text())).collect::<Vec<_>>().join("\n"))
                        .unwrap_or_default(),
                    None => title_placeholder.unwrap_or_default().to_owned(),
                },
            };
            let at = path(t, &["layout", "manualLayout"]).and_then(|m| Some((fraction(val_f64(m, "x")?), fraction(val_f64(m, "y")?))));
            (!text.trim().is_empty()).then_some(ChartTitle { text, style, at })
        }),
        stagger_labels: false,
        title_rotation: child(node, "title").and_then(|t| {
            path(t, &["tx", "rich", "bodyPr"]).and_then(|b| attr_i64(b, "rot")).or_else(|| {
                title_placeholder.filter(|_| child(t, "tx").is_none())
                    .and_then(|_| path(t, &["txPr", "bodyPr"]))
                    .and_then(|b| attr_i64(b, "rot"))
            })
        }).map(|r| r as i32),
        category_levels: Vec::new(),
    }
}

#[cfg(test)]
mod word_chart_ex_axis_tests {
    use super::read_with_layout;
    use crate::theme::{Colors, Theme};
    use ibis_doc_model::{AxisKind, Rgb};

    #[test]
    fn word_pareto_preserves_primary_and_secondary_axis_lines() {
        let xml = r#"<cx:chartSpace xmlns:cx="http://schemas.microsoft.com/office/drawing/2014/chartex" xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main">
          <cx:chartData><cx:data id="0"><cx:strDim type="cat"><cx:lvl ptCount="1"><cx:pt idx="0">First</cx:pt></cx:lvl></cx:strDim>
            <cx:numDim type="val"><cx:lvl ptCount="1"><cx:pt idx="0">10</cx:pt></cx:lvl></cx:numDim></cx:data></cx:chartData>
          <cx:chart><cx:plotArea><cx:plotAreaRegion><cx:series layoutId="pareto"><cx:dataId val="0"/></cx:series></cx:plotAreaRegion>
            <cx:axis id="0"><cx:catScaling/><cx:tickLabels/></cx:axis>
            <cx:axis id="1"><cx:valScaling/><cx:tickLabels/></cx:axis>
            <cx:axis id="2"><cx:valScaling/><cx:tickLabels/><cx:spPr><a:ln><a:noFill/></a:ln></cx:spPr></cx:axis>
          </cx:plotArea></cx:chart>
        </cx:chartSpace>"#;
        let doc = roxmltree::Document::parse(xml).unwrap();
        let theme = Theme::default();
        let colors = Colors::new(&theme, None, &[]);
        let chart = read_with_layout(doc.root_element(), &colors, true, true, &mut |_| None).unwrap();
        let axes: Vec<_> = chart.axes.iter().filter(|a| a.kind == AxisKind::Value).collect();
        assert_eq!(axes[0].line.as_ref().map(|line| line.color.rgb), Some(Rgb(0xd9d9d9)));
        assert!(axes[1].line.is_none());

        let chart = read_with_layout(doc.root_element(), &colors, true, false, &mut |_| None).unwrap();
        assert!(chart.axes.iter().filter(|a| a.kind == AxisKind::Value).all(|axis| axis.line.is_none()));
    }

    #[test]
    fn word_funnel_has_a_default_category_axis_line() {
        let xml = r#"<cx:chartSpace xmlns:cx="http://schemas.microsoft.com/office/drawing/2014/chartex" xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main">
          <cx:chartData><cx:data id="0"><cx:strDim type="cat"><cx:lvl ptCount="1"><cx:pt idx="0">First</cx:pt></cx:lvl></cx:strDim>
            <cx:numDim type="val"><cx:lvl ptCount="1"><cx:pt idx="0">10</cx:pt></cx:lvl></cx:numDim></cx:data></cx:chartData>
          <cx:chart><cx:plotArea><cx:plotAreaRegion><cx:series layoutId="funnel"><cx:dataId val="0"/></cx:series></cx:plotAreaRegion>
            <cx:axis id="1"><cx:catScaling gapWidth="0.06"/><cx:tickLabels/></cx:axis></cx:plotArea></cx:chart>
        </cx:chartSpace>"#;
        let doc = roxmltree::Document::parse(xml).unwrap();
        let theme = Theme::default();
        let colors = Colors::new(&theme, None, &[]);
        let chart = read_with_layout(doc.root_element(), &colors, true, true, &mut |_| None).unwrap();
        let axis = chart.axes.iter().find(|a| a.kind == AxisKind::Category).unwrap();
        assert_eq!(axis.line.as_ref().map(|line| line.color.rgb), Some(Rgb(0xd9d9d9)));
        assert!(axis.show_labels && !axis.deleted);

        let chart = read_with_layout(doc.root_element(), &colors, true, false, &mut |_| None).unwrap();
        assert!(chart.axes.iter().find(|a| a.kind == AxisKind::Category).unwrap().line.is_none());

        let explicit = xml.replace("<cx:tickLabels/>", r#"<cx:tickLabels/><cx:spPr><a:ln><a:noFill/></a:ln></cx:spPr>"#);
        let explicit = roxmltree::Document::parse(&explicit).unwrap();
        let chart = read_with_layout(explicit.root_element(), &colors, true, true, &mut |_| None).unwrap();
        assert!(chart.axes.iter().find(|a| a.kind == AxisKind::Category).unwrap().line.is_none());
    }
}

#[cfg(test)]
mod label_separator_tests {
    use super::read_labels;
    use crate::theme::Colors;
    use ibis_doc_model::{ChartText, Insets};

    #[test]
    fn separator_is_read_as_written() {
        let xml = r#"<c:dLbls xmlns:c="http://schemas.openxmlformats.org/drawingml/2006/chart"><c:showVal val="1"/><c:showPercent val="1"/><c:separator>
</c:separator></c:dLbls>"#;
        let doc = roxmltree::Document::parse(xml).unwrap();
        let labels = read_labels(doc.root_element(), &ChartText::default(), &Colors::new(&crate::theme::Theme::default(), None, &[])).unwrap();
        assert_eq!(labels.separator.as_deref(), Some("\n"));
    }

    #[test]
    fn data_label_body_properties_inherit_and_rich_text_takes_priority() {
        let xml = r#"<c:dLbls xmlns:c="http://schemas.openxmlformats.org/drawingml/2006/chart" xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main">
          <c:dLbl><c:idx val="0"/><c:txPr><a:bodyPr lIns="19050" wrap="square"/></c:txPr></c:dLbl>
          <c:dLbl><c:idx val="1"/><c:txPr><a:bodyPr/></c:txPr></c:dLbl>
          <c:dLbl><c:idx val="2"/><c:tx><c:rich><a:bodyPr rIns="0" tIns="0" wrap="none"/><a:p><a:r><a:t>8.2</a:t></a:r></a:p></c:rich></c:tx>
            <c:txPr><a:bodyPr lIns="19050" rIns="38100" wrap="square"/></c:txPr></c:dLbl>
          <c:txPr><a:bodyPr lIns="76200" rIns="76200" bIns="76200" wrap="none"/></c:txPr><c:showVal val="1"/>
        </c:dLbls>"#;
        let doc = roxmltree::Document::parse(xml).unwrap();
        let labels = read_labels(doc.root_element(), &ChartText::default(), &Colors::new(&crate::theme::Theme::default(), None, &[])).unwrap();
        let inherited = Insets { left: 76_200, top: 19_050, right: 76_200, bottom: 76_200 };
        assert_eq!(labels.insets, Some(inherited));
        assert_eq!(labels.points[0].insets, Some(Insets { left: 19_050, ..inherited }));
        assert_eq!(labels.points[1].insets, None);
        assert_eq!(labels.points[2].insets, Some(Insets { left: 19_050, top: 0, right: 0, bottom: 76_200 }));
        assert_eq!(labels.wrap, Some(false));
        assert_eq!(labels.points.iter().map(|p| p.wrap).collect::<Vec<_>>(), [Some(true), None, Some(false)]);
    }
}

#[cfg(test)]
mod multi_level_axis_tests {
    use super::read_in;
    use crate::theme::Colors;
    use ibis_doc_model::{AxisKind, LineDash};

    fn read(xml: &str) -> ibis_doc_model::Chart {
        let doc = roxmltree::Document::parse(xml).unwrap();
        read_in(doc.root_element(), &Colors::new(&crate::theme::Theme::default(), None, &[]), false).expect("a chart")
    }

    const HEAD: &str = r#"<c:chartSpace xmlns:c="http://schemas.openxmlformats.org/drawingml/2006/chart" xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main"><c:chart><c:plotArea>"#;

    #[test]
    fn negative_axis_ids_keep_series_and_crossings_on_their_own_axes() {
        let chart = read(&format!(
            r#"{HEAD}<c:barChart><c:barDir val="bar"/><c:ser><c:idx val="0"/></c:ser><c:axId val="-1"/><c:axId val="-2"/></c:barChart>
            <c:catAx><c:axId val="-1"/><c:axPos val="l"/><c:crossAx val="-2"/></c:catAx>
            <c:valAx><c:axId val="-2"/><c:axPos val="b"/><c:majorUnit val="0.5"/><c:crossAx val="-1"/></c:valAx>
            </c:plotArea></c:chart></c:chartSpace>"#
        ));
        assert_ne!(chart.axes[0].id, chart.axes[1].id);
        assert_eq!(chart.groups[0].axes, [chart.axes[0].id, chart.axes[1].id]);
        assert_eq!(chart.axes[0].cross_axis_id, Some(chart.axes[1].id));
        assert_eq!(chart.axes[1].cross_axis_id, Some(chart.axes[0].id));
    }

    #[test]
    fn word_axis_titles_use_localized_placeholders_only_when_text_is_omitted() {
        let xml = format!(
            r#"{HEAD}<c:barChart><c:barDir val="bar"/><c:ser><c:idx val="0"/></c:ser></c:barChart>
            <c:catAx><c:axId val="1"/><c:axPos val="l"/><c:title><c:txPr><a:bodyPr rot="-5400000"/></c:txPr></c:title></c:catAx>
            <c:valAx><c:axId val="2"/><c:axPos val="b"/><c:title><c:tx><c:rich><a:p/></c:rich></c:tx></c:title></c:valAx>
            <c:valAx><c:axId val="3"/><c:axPos val="t"/></c:valAx></c:plotArea></c:chart><c:lang val="zh-CN"/></c:chartSpace>"#
        );
        let doc = roxmltree::Document::parse(&xml).unwrap();
        let theme = crate::theme::Theme::default();
        let colors = Colors::new(&theme, None, &[]);
        let chart = super::read_with_layout(doc.root_element(), &colors, true, true, &mut |_| None).unwrap();
        assert_eq!(chart.axes[0].title.as_ref().map(|title| title.text.as_str()), Some("坐标轴标题"));
        assert_eq!(chart.axes[0].title_rotation, Some(-5_400_000));
        assert!(chart.axes[1..].iter().all(|axis| axis.title.is_none()));
        assert!(read(&xml).axes.iter().all(|axis| axis.title.is_none()));
    }

    /// GitHub #22 (xlsx 109): a year over its months (`c:multiLvlStrRef`), a value axis' title set upright at its
    /// own place, and the plot area's outline.
    #[test]
    fn a_category_axis_of_two_levels_a_horizontal_axis_title_and_a_plot_outline() {
        let chart = read(&format!(
            r#"{HEAD}<c:barChart><c:barDir val="col"/><c:grouping val="clustered"/><c:ser><c:idx val="0"/><c:order val="0"/>
            <c:cat><c:multiLvlStrRef><c:f>S!$A$1:$B$3</c:f><c:multiLvlStrCache><c:ptCount val="3"/>
              <c:lvl><c:pt idx="0"><c:v>7月</c:v></c:pt><c:pt idx="1"><c:v>8月</c:v></c:pt><c:pt idx="2"><c:v>1月</c:v></c:pt></c:lvl>
              <c:lvl><c:pt idx="0"><c:v>2025年</c:v></c:pt><c:pt idx="2"><c:v>2026年</c:v></c:pt></c:lvl>
            </c:multiLvlStrCache></c:multiLvlStrRef></c:cat>
            <c:val><c:numRef><c:f>S!$C$1:$C$3</c:f><c:numCache><c:ptCount val="3"/><c:pt idx="0"><c:v>1</c:v></c:pt><c:pt idx="1"><c:v>2</c:v></c:pt><c:pt idx="2"><c:v>3</c:v></c:pt></c:numCache></c:numRef></c:val></c:ser>
            <c:axId val="1"/><c:axId val="2"/></c:barChart>
            <c:catAx><c:axId val="1"/><c:scaling><c:orientation val="minMax"/></c:scaling><c:delete val="0"/><c:axPos val="b"/><c:crossAx val="2"/></c:catAx>
            <c:valAx><c:axId val="2"/><c:scaling><c:orientation val="minMax"/></c:scaling><c:delete val="0"/><c:axPos val="l"/>
              <c:title><c:tx><c:rich><a:bodyPr rot="0" vert="horz"/><a:p><a:r><a:t>％</a:t></a:r></a:p></c:rich></c:tx>
                <c:layout><c:manualLayout><c:xMode val="edge"/><c:yMode val="edge"/><c:x val="0.0146"/><c:y val="0.0526"/></c:manualLayout></c:layout></c:title>
              <c:crossAx val="1"/></c:valAx>
            <c:spPr><a:noFill/><a:ln w="12700"><a:solidFill><a:srgbClr val="000000"/></a:solidFill></a:ln></c:spPr>
            </c:plotArea></c:chart></c:chartSpace>"#
        ));
        let category = chart.axes.iter().find(|a| a.kind == AxisKind::Category).unwrap();
        assert_eq!(category.category_levels, vec![vec![(0, 2, "2025年".to_string()), (2, 1, "2026年".to_string())]]);
        // The series' categories are the innermost level's.
        assert_eq!(chart.groups[0].series[0].categories, vec!["7月", "8月", "1月"]);
        let value = chart.axes.iter().find(|a| a.kind == AxisKind::Value).unwrap();
        assert_eq!(value.title_rotation, Some(0));
        assert!(value.title.as_ref().is_some_and(|t| t.at.is_some()));
        assert_eq!(chart.plot_border.as_ref().map(|b| b.width), Some(12700));
    }

    /// GitHub #22 (xlsx 111): a series' line of `a:prstDash` "dash" keeps its dash.
    #[test]
    fn a_series_line_keeps_its_dash() {
        let chart = read(&format!(
            r#"{HEAD}<c:lineChart><c:grouping val="standard"/><c:ser><c:idx val="0"/><c:order val="0"/>
            <c:spPr><a:ln w="12700"><a:solidFill><a:srgbClr val="FF0000"/></a:solidFill><a:prstDash val="dash"/></a:ln></c:spPr>
            <c:val><c:numLit><c:ptCount val="2"/><c:pt idx="0"><c:v>1</c:v></c:pt><c:pt idx="1"><c:v>2</c:v></c:pt></c:numLit></c:val></c:ser>
            <c:axId val="1"/><c:axId val="2"/></c:lineChart>
            <c:catAx><c:axId val="1"/><c:scaling><c:orientation val="minMax"/></c:scaling><c:delete val="0"/><c:axPos val="b"/><c:crossAx val="2"/></c:catAx>
            <c:valAx><c:axId val="2"/><c:scaling><c:orientation val="minMax"/></c:scaling><c:delete val="0"/><c:axPos val="l"/><c:crossAx val="1"/></c:valAx>
            </c:plotArea></c:chart></c:chartSpace>"#
        ));
        assert_eq!(chart.groups[0].series[0].stroke.as_ref().map(|s| s.dash), Some(LineDash::Dash));
    }

    /// Every line type (`a:prstDash`) of a series' line, a value axis' gridlines and the axes' lines is read, at each
    /// of the places the chart draws a line from.
    #[test]
    fn every_dash_type_is_read_for_a_series_the_gridlines_and_the_axes() {
        let types = [
            ("solid", LineDash::Solid), ("dot", LineDash::Dot), ("dash", LineDash::Dash), ("lgDash", LineDash::LgDash),
            ("dashDot", LineDash::DashDot), ("lgDashDot", LineDash::LgDashDot), ("lgDashDotDot", LineDash::LgDashDotDot),
            ("sysDash", LineDash::SysDash), ("sysDot", LineDash::SysDot), ("sysDashDot", LineDash::SysDashDot),
            ("sysDashDotDot", LineDash::SysDashDotDot),
        ];
        for (name, want) in types {
            let ln = |width: i64| format!(r#"<c:spPr><a:ln w="{width}"><a:solidFill><a:srgbClr val="808080"/></a:solidFill><a:prstDash val="{name}"/></a:ln></c:spPr>"#);
            let chart = read(&format!(
                r#"{HEAD}<c:lineChart><c:grouping val="standard"/><c:ser><c:idx val="0"/><c:order val="0"/>{series}
                <c:val><c:numLit><c:ptCount val="2"/><c:pt idx="0"><c:v>1</c:v></c:pt><c:pt idx="1"><c:v>2</c:v></c:pt></c:numLit></c:val></c:ser>
                <c:axId val="1"/><c:axId val="2"/></c:lineChart>
                <c:catAx><c:axId val="1"/><c:scaling><c:orientation val="minMax"/></c:scaling><c:delete val="0"/><c:axPos val="b"/>{cat_line}<c:crossAx val="2"/></c:catAx>
                <c:valAx><c:axId val="2"/><c:scaling><c:orientation val="minMax"/></c:scaling><c:delete val="0"/><c:axPos val="l"/>
                  <c:majorGridlines>{grid}</c:majorGridlines>{val_line}<c:crossAx val="1"/></c:valAx>
                </c:plotArea></c:chart></c:chartSpace>"#,
                series = ln(12_700), cat_line = ln(9_525), grid = ln(3_175), val_line = ln(6_350),
            ));
            let dash = |s: &Option<ibis_doc_model::Stroke>| s.as_ref().map(|s| s.dash);
            assert_eq!(dash(&chart.groups[0].series[0].stroke), Some(want), "series {name}");
            let cat = chart.axes.iter().find(|a| a.kind == AxisKind::Category).unwrap();
            let val = chart.axes.iter().find(|a| a.kind == AxisKind::Value).unwrap();
            assert_eq!(dash(&cat.line), Some(want), "category axis {name}");
            assert_eq!(dash(&val.line), Some(want), "value axis {name}");
            assert_eq!(dash(&val.gridlines), Some(want), "gridlines {name}");
            // Each at its own width.
            assert_eq!(val.gridlines.as_ref().map(|s| s.width), Some(3_175), "gridlines' width {name}");
            assert_eq!(chart.groups[0].series[0].stroke.as_ref().map(|s| s.width), Some(12_700), "series' width {name}");
        }
    }
}

