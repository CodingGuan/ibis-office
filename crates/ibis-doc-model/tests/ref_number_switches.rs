use ibis_doc_model::flow::*;
use ibis_doc_model::flow_command::{
    FlowPos, apply_to, evaluate_field_instruction, updated_fields, updated_fields_on_open,
};

#[test]
fn ref_number_switches_use_the_bookmarked_list_label() {
    let mut doc = FlowDocument::default();
    let numbering = &mut std::sync::Arc::make_mut(&mut doc.styles).numbering;
    numbering.nums.insert(1, ListInstance::default());
    numbering.abstracts.insert(
        0,
        AbstractList {
            levels: vec![ListLevel {
                start: 3,
                format: "decimal".into(),
                text: "[%1]".into(),
                ..Default::default()
            }],
            ..Default::default()
        },
    );
    let target = FlowParagraph {
        id: doc.new_id(),
        bookmarks: vec!["source".into()],
        list: Some(ListRef {
            num_id: 1,
            level: 0,
        }),
        runs: vec![FlowRun::new(
            FlowRunKind::Text("Full reference text".into()),
            FlowRunStyle::default(),
        )],
        ..Default::default()
    };
    let field_id = doc.new_id();
    let instructions = [r"REF source \n \h", r"REF source \w \h", "REF source"];
    let expected = ["[3]", "[3]", "Full reference text"];
    doc.body.push(Block::Paragraph(FlowParagraph {
        id: field_id,
        runs: instructions
            .iter()
            .map(|instruction| {
                FlowRun::new(
                    FlowRunKind::Field {
                        instruction: (*instruction).into(),
                        shown: "[9]".into(),
                    },
                    FlowRunStyle {
                        position: VerticalPosition::Superscript,
                        ..Default::default()
                    },
                )
            })
            .collect(),
        ..Default::default()
    }));
    doc.body.push(Block::Paragraph(target));

    let mut opened = doc.clone();
    for command in updated_fields_on_open(&opened) {
        apply_to(&mut opened, command).unwrap();
    }
    let Block::Paragraph(fields) = &opened.body[0] else {
        panic!()
    };
    assert!(matches!(&fields.runs[0].kind, FlowRunKind::Field { shown, .. } if shown == "[9]"));
    assert!(matches!(&fields.runs[1].kind, FlowRunKind::Field { shown, .. } if shown == "[9]"));
    assert!(
        matches!(&fields.runs[2].kind, FlowRunKind::Field { shown, .. } if shown == "Full reference text")
    );

    opened.update_fields = true;
    for command in updated_fields_on_open(&opened) {
        apply_to(&mut opened, command).unwrap();
    }
    let Block::Paragraph(fields) = &opened.body[0] else {
        panic!()
    };
    assert!(matches!(&fields.runs[0].kind, FlowRunKind::Field { shown, .. } if shown == "[3]"));
    assert!(matches!(&fields.runs[1].kind, FlowRunKind::Field { shown, .. } if shown == "[3]"));

    for command in updated_fields(&doc) {
        apply_to(&mut doc, command).unwrap();
    }
    let Block::Paragraph(fields) = &doc.body[0] else {
        panic!()
    };
    for ((run, instruction), expected) in fields.runs.iter().zip(instructions).zip(expected) {
        assert!(
            matches!(&run.kind, FlowRunKind::Field { shown, .. } if shown == expected),
            "{instruction}: {:?}",
            run.kind
        );
        assert_eq!(run.style.position, VerticalPosition::Superscript);
        assert_eq!(
            evaluate_field_instruction(instruction, &doc, FlowPos::new(field_id, 0)),
            expected
        );
    }
}
