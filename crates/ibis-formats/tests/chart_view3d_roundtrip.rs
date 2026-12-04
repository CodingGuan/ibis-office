// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (c) ibis inc.
// Additional terms under AGPL-3.0 section 7(b): see NOTICE.

use ibis_doc_model::{Block, Chart, Color, Command, Document, EmuSize, Fill, FlowCommand, FlowPos, FlowRunKind, GradientPath, LineAlignment, LineCap, Number, Presentation, Rgb, ShapeId, ShapeKind};
use ibis_formats::{Kind, NewChartKind, SaveOptions};
use ibis_ooxml::Package;

fn inline_chart(presentation: &Presentation) -> (FlowPos, &Chart) {
    let Block::Paragraph(paragraph) = &presentation.flow.as_ref().unwrap().body[0] else { panic!("expected a paragraph") };
    let FlowRunKind::Shape(shape) = &paragraph.runs[0].kind else { panic!("expected a shape") };
    let ShapeKind::Chart(chart) = &shape.kind else { panic!("expected a chart") };
    (FlowPos::new(paragraph.id, 0), chart)
}

#[test]
fn docx_chart_view_survives_insert_and_data_edit() {
    let blank = ibis_formats::open(ibis_formats::blank_file(Kind::Document).unwrap()).unwrap();
    let Block::Paragraph(paragraph) = &blank.presentation.flow.as_ref().unwrap().body[0] else { panic!("expected a paragraph") };
    let at = FlowPos::new(paragraph.id, 0);
    let mut shape = blank.source.new_doc_chart(&blank.presentation, at, ShapeId(500), EmuSize::new(4_000_000, 2_400_000), NewChartKind::ClusteredColumn3D).unwrap();
    let ShapeKind::Chart(chart) = &mut shape.kind else { panic!("expected a chart") };
    let mut camera = chart.groups[0].three_d.unwrap();
    camera.rot_x = 37;
    camera.rot_y = 255;
    camera.right_angle_axes = false;
    camera.perspective = Some(80);
    camera.depth_percent = 155;
    camera.height_percent = Some(90);
    chart.groups[0].three_d = Some(camera);

    let mut document = Document::new(blank.presentation.clone());
    document.execute(vec![Command::Flow(FlowCommand::InsertChart { at, shape: Box::new(shape) })]).unwrap();
    let saved = blank.source.save(document.presentation(), SaveOptions::default()).unwrap();
    let opened = ibis_formats::open(saved).unwrap();
    let (at, chart) = inline_chart(&opened.presentation);
    assert_eq!(chart.groups[0].three_d, Some(camera));

    let mut edited_chart = chart.clone();
    edited_chart.groups[0].series[0].values[0] = Some(Number(9.25));
    let mut document = Document::new(opened.presentation.clone());
    document.execute(vec![Command::Flow(FlowCommand::SetChart { at, chart: Box::new(edited_chart) })]).unwrap();
    let saved = opened.source.save(document.presentation(), SaveOptions::default()).unwrap();
    let reopened = ibis_formats::read(&saved).unwrap();
    let (_, chart) = inline_chart(&reopened);
    assert_eq!(chart.groups[0].three_d, Some(camera));
    assert_eq!(chart.groups[0].series[0].values[0], Some(Number(9.25)));

    let package = Package::open(saved).unwrap();
    let part = package.names().find(|name| name.starts_with("word/charts/") && name.ends_with(".xml")).unwrap();
    let xml = String::from_utf8(package.read(part).unwrap()).unwrap();
    assert!(xml.contains("<c:bar3DChart>"));
    assert!(xml.contains(r#"<c:perspective val="80"/>"#));
}

#[test]
fn docx_pie_distinguishes_a_missing_camera_from_an_empty_camera() {
    let blank = ibis_formats::open(ibis_formats::blank_file(Kind::Document).unwrap()).unwrap();
    let Block::Paragraph(paragraph) = &blank.presentation.flow.as_ref().unwrap().body[0] else { panic!("expected a paragraph") };
    let at = FlowPos::new(paragraph.id, 0);
    let shape = blank.source.new_doc_chart(&blank.presentation, at, ShapeId(501), EmuSize::new(4_000_000, 2_400_000), NewChartKind::Pie3D).unwrap();
    let mut document = Document::new(blank.presentation.clone());
    document.execute(vec![Command::Flow(FlowCommand::InsertChart { at, shape: Box::new(shape) })]).unwrap();
    let saved = blank.source.save(document.presentation(), SaveOptions::default()).unwrap();
    let mut package = Package::open(saved).unwrap();
    let part = package.names().find(|name| name.starts_with("word/charts/") && name.ends_with(".xml")).unwrap().to_owned();
    let original = String::from_utf8(package.read(&part).unwrap()).unwrap();
    let start = original.find("<c:view3D>").unwrap();
    let end = original.find("</c:view3D>").unwrap() + "</c:view3D>".len();
    for camera in ["", "<c:view3D/>"] {
        let mut xml = original.clone();
        xml.replace_range(start..end, camera);
        package.set_bytes(&part, xml.into_bytes());
        let bytes = package.save(Default::default()).unwrap();
        let opened = ibis_formats::open(bytes).unwrap();
        let (at, chart) = inline_chart(&opened.presentation);
        let view = chart.groups[0].three_d.unwrap();
        assert_eq!(view.rot_x, 30, "camera markup: {camera:?}");
        assert_eq!(view.implicit, camera.is_empty());

        let mut edited = chart.clone();
        edited.groups[0].series[0].values[0] = Some(Number(9.25));
        let mut document = Document::new(opened.presentation.clone());
        document.execute(vec![Command::Flow(FlowCommand::SetChart { at, chart: Box::new(edited) })]).unwrap();
        let output = opened.source.save(document.presentation(), SaveOptions::default()).unwrap();
        let archive = Package::open(output).unwrap();
        let chart = archive.xml(&part).unwrap();
        let root = chart.root_element().unwrap();
        let chart_node = chart.child(root, "chart").unwrap();
        assert_eq!(chart.child(chart_node, "view3D").is_none(), camera.is_empty());
        let plot = chart.child(chart_node, "plotArea").unwrap();
        assert!(chart.child(plot, "pie3DChart").is_some());
    }
}

#[test]
fn docx_pie_edits_chart_level_data_labels() {
    use ibis_doc_model::{DataLabels, LabelPosition};

    let blank = ibis_formats::open(ibis_formats::blank_file(Kind::Document).unwrap()).unwrap();
    let Block::Paragraph(paragraph) = &blank.presentation.flow.as_ref().unwrap().body[0] else { panic!("expected a paragraph") };
    let at = FlowPos::new(paragraph.id, 0);
    let shape = blank.source.new_doc_chart(&blank.presentation, at, ShapeId(504), EmuSize::new(4_000_000, 2_400_000), NewChartKind::Pie3D).unwrap();
    let mut document = Document::new(blank.presentation.clone());
    document.execute(vec![Command::Flow(FlowCommand::InsertChart { at, shape: Box::new(shape) })]).unwrap();
    let saved = blank.source.save(document.presentation(), SaveOptions::default()).unwrap();
    let mut package = Package::open(saved).unwrap();
    let part = package.names().find(|name| name.starts_with("word/charts/") && name.ends_with(".xml")).unwrap().to_owned();
    let change_labels = |opened: &ibis_formats::Opened, labels: Option<DataLabels>| {
        let (at, chart) = inline_chart(&opened.presentation);
        let mut edited = chart.clone();
        edited.groups[0].series[0].labels = labels;
        let mut document = Document::new(opened.presentation.clone());
        document.execute(vec![Command::Flow(FlowCommand::SetChart { at, chart: Box::new(edited) })]).unwrap();
        ibis_formats::open(opened.source.save(document.presentation(), SaveOptions::default()).unwrap()).unwrap()
    };
    for (series_labels, position) in [
        ("", LabelPosition::Center),
        (r#"<c:dLbls><c:dLblPos val="inEnd"/><c:showVal val="1"/></c:dLbls>"#, LabelPosition::InsideEnd),
    ] {
        package.set_bytes(&part, format!(r#"<c:chartSpace xmlns:c="http://schemas.openxmlformats.org/drawingml/2006/chart">
            <c:chart><c:view3D/><c:plotArea><c:pie3DChart><c:ser><c:idx val="0"/><c:order val="0"/>{series_labels}
            <c:val><c:numLit><c:pt idx="0"><c:v>1</c:v></c:pt></c:numLit></c:val></c:ser>
            <c:dLbls><c:dLblPos val="ctr"/><c:showVal val="1"/><c:separator> / </c:separator></c:dLbls>
            </c:pie3DChart></c:plotArea></c:chart></c:chartSpace>"#).into_bytes());
        let opened = ibis_formats::open(package.save(Default::default()).unwrap()).unwrap();
        let mut labels = inline_chart(&opened.presentation).1.groups[0].series[0].labels.clone().unwrap();
        assert!(labels.show_value);
        assert_eq!(labels.position, Some(position));
        let separator = series_labels.is_empty().then_some(" / ");
        assert_eq!(labels.separator.as_deref(), separator);
        labels.position = Some(LabelPosition::OutsideEnd);

        let opened = change_labels(&opened, Some(labels.clone()));
        let actual = inline_chart(&opened.presentation).1.groups[0].series[0].labels.as_ref().unwrap();
        assert_eq!(actual, &labels);

        let opened = change_labels(&opened, None);
        assert!(inline_chart(&opened.presentation).1.groups[0].series[0].labels.is_none());
        let opened = change_labels(&opened, Some(labels));
        let actual = inline_chart(&opened.presentation).1.groups[0].series[0].labels.as_ref().unwrap();
        assert!(actual.show_value);
        assert_eq!(actual.position, Some(LabelPosition::OutsideEnd));
    }
}

#[test]
fn docx_pie_uses_its_own_theme_and_color_map() {
    let blank = ibis_formats::open(ibis_formats::blank_file(Kind::Document).unwrap()).unwrap();
    let Block::Paragraph(paragraph) = &blank.presentation.flow.as_ref().unwrap().body[0] else { panic!("expected a paragraph") };
    let at = FlowPos::new(paragraph.id, 0);
    let shape = blank.source.new_doc_chart(&blank.presentation, at, ShapeId(502), EmuSize::new(4_000_000, 2_400_000), NewChartKind::Pie3D).unwrap();
    let mut document = Document::new(blank.presentation.clone());
    document.execute(vec![Command::Flow(FlowCommand::InsertChart { at, shape: Box::new(shape) })]).unwrap();
    let saved = blank.source.save(document.presentation(), SaveOptions::default()).unwrap();
    let mut package = Package::open(saved).unwrap();
    let part = package.names().find(|name| name.starts_with("word/charts/") && name.ends_with(".xml")).unwrap().to_owned();
    package.set_bytes(&part, br#"<c:chartSpace xmlns:c="http://schemas.openxmlformats.org/drawingml/2006/chart" xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main" xmlns:c15="http://schemas.microsoft.com/office/drawing/2012/chart">
        <c:clrMapOvr accent1="accent2"/>
        <c:chart><c:view3D/><c:plotArea><c:pie3DChart><c:ser><c:idx val="0"/>
        <c:spPr><a:solidFill><a:schemeClr val="accent1"/></a:solidFill>
        <a:ln w="38100" cmpd="dbl"><a:gradFill><a:gsLst>
        <a:gs pos="100000"><a:srgbClr val="6A466B"/></a:gs>
        <a:gs pos="0"><a:schemeClr val="accent1"/></a:gs>
        </a:gsLst><a:lin ang="0" scaled="1"/></a:gradFill><a:round/></a:ln>
        <a:effectLst><a:outerShdw blurRad="25400" dist="101600" dir="4200000" algn="t" rotWithShape="0">
        <a:schemeClr val="accent1"><a:alpha val="20000"/></a:schemeClr></a:outerShdw>
        <a:glow rad="228600"><a:schemeClr val="accent1"/></a:glow></a:effectLst>
        <a:sp3d contourW="38100" prstMaterial="flat"/></c:spPr>
        <c:dPt><c:idx val="0"/><c:spPr><a:effectLst><a:outerShdw dist="12700">
        <a:schemeClr val="accent1"/></a:outerShdw></a:effectLst>
        <a:sp3d contourW="12700" prstMaterial="matte"/></c:spPr></c:dPt>
        <c:dLbls><c:dLbl><c:idx val="0"/><c:spPr><a:effectLst/></c:spPr>
        <c:txPr><a:bodyPr/><a:lstStyle/><a:p><a:pPr><a:defRPr><a:effectLst/></a:defRPr></a:pPr></a:p></c:txPr></c:dLbl>
        <c:dLbl><c:idx val="1"/></c:dLbl>
        <c:dLbl><c:idx val="2"/><c:spPr><a:effectLst><a:softEdge rad="495300"/></a:effectLst></c:spPr></c:dLbl>
        <c:spPr><a:effectLst><a:outerShdw dist="25400"><a:schemeClr val="accent1"/></a:outerShdw>
        <a:softEdge rad="38100"/></a:effectLst></c:spPr>
        <c:txPr><a:bodyPr/><a:lstStyle/><a:p><a:pPr><a:defRPr><a:effectLst>
        <a:glow rad="279400"><a:schemeClr val="accent1"/></a:glow></a:effectLst></a:defRPr></a:pPr></a:p></c:txPr>
        <c:showVal val="1"/><c:extLst><c:ext uri="{A8765BA9-456A-4DAB-B4F3-ACF838C121DE}"><c15:spPr><a:prstGeom prst="roundRect"/></c15:spPr></c:ext></c:extLst></c:dLbls>
        <c:val><c:numLit><c:pt idx="0"><c:v>1</c:v></c:pt></c:numLit></c:val>
        </c:ser></c:pie3DChart>
        <c:spPr><a:noFill/><a:effectLst><a:outerShdw blurRad="50800" dist="38100" dir="5400000">
        <a:schemeClr val="accent1"><a:alpha val="60000"/></a:schemeClr>
        </a:outerShdw></a:effectLst></c:spPr></c:plotArea></c:chart>
        <c:spPr><a:gradFill><a:gsLst>
        <a:gs pos="61000"><a:srgbClr val="FFFFFF"/></a:gs>
        <a:gs pos="100000"><a:schemeClr val="accent1"/></a:gs>
        </a:gsLst><a:path path="circle"><a:fillToRect l="50000" t="50000" r="50000" b="50000"/></a:path><a:tileRect/></a:gradFill>
        <a:ln w="6350" cap="rnd" algn="in"><a:solidFill><a:schemeClr val="accent1"/></a:solidFill></a:ln></c:spPr>
        </c:chartSpace>"#.to_vec());
    let theme = "word/theme/chartOverride.xml";
    package.set_bytes(theme, br#"<a:themeOverride xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main"><a:clrScheme name="Chart">
        <a:accent1><a:srgbClr val="000000"/></a:accent1>
        <a:accent2><a:srgbClr val="267514"/></a:accent2>
        </a:clrScheme></a:themeOverride>"#.to_vec());
    package.add_relationship(&part, "http://schemas.openxmlformats.org/officeDocument/2006/relationships/themeOverride", "../theme/chartOverride.xml", false).unwrap();
    let opened = ibis_formats::open(package.save(Default::default()).unwrap()).unwrap();
    let (at, chart) = inline_chart(&opened.presentation);
    let Fill::Path { path: GradientPath::Circle, focus, stops } = &chart.background else { panic!("expected a circular gradient") };
    assert_eq!(*focus, [50_000; 4]);
    assert_eq!(stops.iter().map(|stop| (stop.position, stop.color.rgb)).collect::<Vec<_>>(), [(61_000, Rgb(0xFFFFFF)), (100_000, Rgb(0x267514))]);
    let border = chart.border.as_ref().unwrap();
    assert_eq!((border.cap, border.alignment), (LineCap::Round, LineAlignment::Inset));
    let series = &chart.groups[0].series[0];
    assert_eq!(series.fill, Fill::Solid(Color::opaque(Rgb(0x267514))));
    let stroke = series.stroke.as_ref().unwrap();
    let Some(Fill::Linear { stops, angle: 0, scaled: true }) = &stroke.fill else { panic!("expected a gradient outline") };
    assert_eq!(stops.iter().map(|stop| (stop.position, stop.color.rgb)).collect::<Vec<_>>(), [(0, Rgb(0x267514)), (100000, Rgb(0x6A466B))]);
    assert_eq!(stroke.join, ibis_doc_model::LineJoin::Round);
    assert_eq!(stroke.compound, ibis_doc_model::LineCompound::Double);
    assert_eq!((series.shape_3d.contour_width, series.shape_3d.flat_material), (38100, Some(true)));
    let [(0, point_3d)] = series.point_shapes_3d.as_slice() else { panic!("expected a point's 3D shape properties") };
    assert_eq!((point_3d.contour_width, point_3d.flat_material), (12700, Some(false)));
    assert_eq!(series.glow, Some((Color::opaque(Rgb(0x267514)), 228600)));
    let shadow = series.outer_shadow.unwrap();
    assert_eq!((shadow.color.rgb, shadow.color.alpha), (Rgb(0x267514), 51));
    assert_eq!((shadow.blur, shadow.distance, shadow.direction), (25400, 101600, 4200000));
    let [(index, Some(point_shadow))] = series.point_outer_shadows.as_slice() else { panic!("expected a point shadow") };
    assert_eq!((*index, point_shadow.distance, point_shadow.color.rgb), (0, 12700, Rgb(0x267514)));
    let labels = series.labels.as_ref().unwrap();
    assert!(labels.rounded);
    assert_eq!(labels.outer_shadow.unwrap().color.rgb, Rgb(0x267514));
    assert_eq!(labels.points[0].outer_shadow, Some(None));
    assert_eq!(labels.soft_edge, Some(38_100));
    assert_eq!(labels.points[0].soft_edge, Some(None));
    assert_eq!(labels.points[1].soft_edge, None);
    assert_eq!(labels.points[2].soft_edge, Some(Some(495_300)));
    assert_eq!(labels.style.glow, Some((Color::opaque(Rgb(0x267514)), 279400)));
    assert_eq!(labels.points[0].style.as_ref().unwrap().glow, None);
    assert_eq!(chart.plot_background, Fill::None);
    let plot_shadow = chart.plot_outer_shadow.expect("the plot has a shadow even without a fill");
    assert_eq!((plot_shadow.color.rgb, plot_shadow.color.alpha), (Rgb(0x267514), 153));
    assert_eq!((plot_shadow.blur, plot_shadow.distance, plot_shadow.direction), (50800, 38100, 5400000));

    let mut edited = chart.clone();
    edited.groups[0].series[0].values[0] = Some(Number(9.25));
    let mut document = Document::new(opened.presentation.clone());
    document.execute(vec![Command::Flow(FlowCommand::SetChart { at, chart: Box::new(edited) })]).unwrap();
    let saved = opened.source.save(document.presentation(), SaveOptions::default()).unwrap();
    let reopened = ibis_formats::read(&saved).unwrap();
    let (_, chart) = inline_chart(&reopened);
    assert_eq!(chart.plot_outer_shadow, Some(plot_shadow));
    let reopened_series = &chart.groups[0].series[0];
    assert_eq!(reopened_series.shape_3d, series.shape_3d);
    assert_eq!(reopened_series.point_shapes_3d, series.point_shapes_3d);
    assert_eq!(reopened_series.stroke.as_ref().unwrap().compound, ibis_doc_model::LineCompound::Double);
    assert_eq!(reopened_series.labels.as_ref(), Some(labels));
}

#[test]
fn docx_pie_reads_its_picture_fill_from_the_chart_relationships() {
    let blank = ibis_formats::open(ibis_formats::blank_file(Kind::Document).unwrap()).unwrap();
    let Block::Paragraph(paragraph) = &blank.presentation.flow.as_ref().unwrap().body[0] else { panic!("expected a paragraph") };
    let at = FlowPos::new(paragraph.id, 0);
    let shape = blank.source.new_doc_chart(&blank.presentation, at, ShapeId(503), EmuSize::new(4_000_000, 2_400_000), NewChartKind::Pie3D).unwrap();
    let mut document = Document::new(blank.presentation.clone());
    document.execute(vec![Command::Flow(FlowCommand::InsertChart { at, shape: Box::new(shape) })]).unwrap();
    let saved = blank.source.save(document.presentation(), SaveOptions::default()).unwrap();
    let mut package = Package::open(saved).unwrap();
    let part = package.names().find(|name| name.starts_with("word/charts/") && name.ends_with(".xml")).unwrap().to_owned();
    let svg = br#"<svg xmlns="http://www.w3.org/2000/svg" width="1" height="1"><rect width="1" height="1"/></svg>"#;
    package.set_bytes("word/media/chart.svg", svg.to_vec());
    let image_rel = package.add_relationship(&part, "http://schemas.openxmlformats.org/officeDocument/2006/relationships/image", "../media/chart.svg", false).unwrap();
    package.set_bytes(&part, format!(r#"<c:chartSpace xmlns:c="http://schemas.openxmlformats.org/drawingml/2006/chart"
        xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships">
        <c:chart><c:view3D/><c:plotArea><c:pie3DChart><c:ser><c:idx val="0"/>
        <c:val><c:numLit><c:pt idx="0"><c:v>1</c:v></c:pt></c:numLit></c:val>
        </c:ser></c:pie3DChart><c:spPr><a:blipFill><a:blip r:embed="{image_rel}"/><a:stretch/></a:blipFill></c:spPr>
        </c:plotArea></c:chart>
        <c:spPr><a:blipFill><a:blip r:embed="{image_rel}"><a:alphaModFix amt="65000"/></a:blip><a:stretch/></a:blipFill></c:spPr>
        </c:chartSpace>"#).into_bytes());
    let opened = ibis_formats::open(package.save(Default::default()).unwrap()).unwrap();
    let (at, chart) = inline_chart(&opened.presentation);
    let Fill::Blip(picture) = &chart.background else { panic!("expected a picture with opacity") };
    assert_eq!(picture.effects.opacity, Some(65_000));
    assert_eq!(chart.plot_background, Fill::Image(picture.media));
    assert!(opened.presentation.media(picture.media).is_some());

    let mut edited = chart.clone();
    edited.groups[0].series[0].values[0] = Some(Number(9.25));
    let mut document = Document::new(opened.presentation.clone());
    document.execute(vec![Command::Flow(FlowCommand::SetChart { at, chart: Box::new(edited) })]).unwrap();
    let reopened = ibis_formats::read(&opened.source.save(document.presentation(), SaveOptions::default()).unwrap()).unwrap();
    let (_, chart) = inline_chart(&reopened);
    let Fill::Blip(picture) = &chart.background else { panic!("picture lost after editing the chart data") };
    assert_eq!(picture.effects.opacity, Some(65_000));
    assert_eq!(chart.plot_background, Fill::Image(picture.media));
    assert_eq!(chart.groups[0].series[0].values[0], Some(Number(9.25)));
}
