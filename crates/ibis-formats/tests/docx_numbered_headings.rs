// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (c) ibis inc.
// Additional terms under AGPL-3.0 section 7(b): see NOTICE.
use ibis_doc_model::{Block, SectionBreak};

#[test]
fn chapter_after_numbered_section_break() {
    let mut package = ibis_ooxml::Package::open(ibis_formats::blank_file(ibis_formats::Kind::Document).unwrap()).unwrap();
    let mut xml = String::from_utf8(package.read("word/document.xml").unwrap()).unwrap();
    let at = xml.rfind("<w:sectPr").unwrap();
    xml.insert_str(at, r#"
        <w:p><w:pPr><w:pStyle w:val="ChapterProbe"/></w:pPr><w:r><w:t>绪论</w:t></w:r></w:p>
        <w:p><w:pPr><w:pStyle w:val="ChapterProbe"/><w:sectPr/></w:pPr><w:bookmarkStart w:id="87" w:name="ChapterProbe"/></w:p>
        <w:p><w:pPr><w:pStyle w:val="ChapterProbe"/></w:pPr><w:r><w:rPr><w:rFonts w:ascii="Times New Roman" w:hAnsi="Times New Roman"/></w:rPr><w:t>相关概念与理论基础</w:t></w:r><w:bookmarkEnd w:id="87"/></w:p>"#);
    package.set_bytes("word/document.xml", xml.into_bytes());
    let mut styles = String::from_utf8(package.read("word/styles.xml").unwrap()).unwrap();
    styles.insert_str(styles.rfind("</w:styles>").unwrap(), r#"
        <w:style w:type="paragraph" w:styleId="ChapterProbe"><w:name w:val="Chapter probe"/>
        <w:pPr><w:numPr><w:ilvl w:val="0"/><w:numId w:val="977"/></w:numPr><w:ind w:left="0" w:firstLine="0"/><w:jc w:val="center"/><w:outlineLvl w:val="0"/></w:pPr>
        <w:rPr><w:rFonts w:eastAsia="黑体"/><w:b/></w:rPr></w:style>"#);
    package.set_bytes("word/styles.xml", styles.into_bytes());
    let rels = String::from_utf8(package.read("word/_rels/document.xml.rels").unwrap()).unwrap()
        .replace("</Relationships>", r#"<Relationship Id="rId3" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/numbering" Target="numbering.xml"/></Relationships>"#);
    package.set_bytes("word/_rels/document.xml.rels", rels.into_bytes());
    package.set_bytes("word/numbering.xml", r#"
        <w:numbering xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">
        <w:abstractNum w:abstractNumId="977"><w:lvl w:ilvl="0"><w:start w:val="1"/><w:numFmt w:val="decimal"/>
        <w:pStyle w:val="ChapterProbe"/><w:lvlText w:val="第%1章 "/><w:suff w:val="nothing"/><w:pPr><w:ind w:left="4968" w:hanging="432"/></w:pPr>
        <w:rPr><w:rFonts w:ascii="Times New Roman" w:eastAsia="宋体"/></w:rPr></w:lvl></w:abstractNum>
        <w:num w:numId="977"><w:abstractNumId w:val="977"/></w:num></w:numbering>"#.as_bytes().to_vec());
    let bytes = package.save(ibis_ooxml::SaveOptions::default()).unwrap();
    let flow = ibis_formats::read(&bytes).unwrap().flow.unwrap();
    let labels = ibis_doc_model::list_labels(&flow);
    let chapters: Vec<_> = flow.body.iter().filter_map(|block| match block {
        Block::Paragraph(p) if p.style.as_deref() == Some("ChapterProbe") => Some(p),
        _ => None,
    }).collect();
    assert_eq!(chapters.len(), 3);
    assert_eq!(chapters[1].section_break, SectionBreak::NextPage);
    assert!(!labels.contains_key(&chapters[1].id));
    let heading = chapters[2];
    assert_eq!(labels[&heading.id], "第2章 ");
    assert_eq!((heading.left, heading.first_line), (0, 0));
    assert_eq!(heading.align, ibis_doc_model::FlowAlign::Center);
    assert!(heading.runs[0].style.bold);
    assert_eq!(heading.runs[0].style.font_for('相'), Some("黑体"));
    assert_eq!(heading.list_style.font_for('第'), Some("宋体"));
    assert_eq!(heading.list_style.font_for('2'), Some("Times New Roman"));
}
