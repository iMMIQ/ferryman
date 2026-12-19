//! DOCX backend (`.docx`) — OOXML ZIP + `word/document.xml` source-range editing.

use crate::archive::ZipDoc;
use crate::format::{
    Document, OutputMode, Segment, SegmentId, apply_edits, distribute_graphemes, xml_escape,
};
use anyhow::{Context, Result, anyhow};
use std::collections::HashMap;
use std::ops::Range;
use std::path::Path;
use unicode_segmentation::UnicodeSegmentation;

const W_NS: &str = "http://schemas.openxmlformats.org/wordprocessingml/2006/main";

struct Par {
    range: Range<usize>,
    text: String,
    runs: Vec<TextRun>,
    controls: Vec<Range<usize>>,
}

struct TextRun {
    range: Range<usize>,
    opening: String,
    name: String,
    weight: usize,
}

pub struct DocxDoc {
    xml: String,
    paragraphs: Vec<Par>,
    seg_index: Vec<usize>,
    zip: ZipDoc,
    doc_idx: usize,
}

impl DocxDoc {
    pub fn open(path: &Path) -> Result<Self> {
        let zip = ZipDoc::load(path)?;
        let doc_idx = zip
            .find("word/document.xml")
            .ok_or_else(|| anyhow!("docx has no word/document.xml"))?;
        let xml = String::from_utf8_lossy(&zip.entries[doc_idx].data).into_owned();
        let (paragraphs, seg_index) = parse_paragraphs(&xml)?;
        Ok(Self {
            xml,
            paragraphs,
            seg_index,
            zip,
            doc_idx,
        })
    }
}

fn parse_paragraphs(xml: &str) -> Result<(Vec<Par>, Vec<usize>)> {
    let doc = roxmltree::Document::parse(xml).context("parse document.xml")?;
    let mut paragraphs = Vec::new();
    let mut seg_index = Vec::new();
    for node in doc
        .descendants()
        .filter(|n| n.is_element() && n.has_tag_name((W_NS, "p")))
    {
        let (mut text, mut runs, mut controls) = (String::new(), Vec::new(), Vec::new());
        for t in node.descendants().filter(|n| n.is_element()) {
            if t.ancestors().skip(1).find(|n| n.has_tag_name((W_NS, "p"))) != Some(node) {
                continue;
            }
            if t.ancestors()
                .take_while(|a| *a != node)
                .any(|a| a.has_tag_name((W_NS, "pPr")) || a.has_tag_name((W_NS, "rPr")))
            {
                continue;
            }
            if t.has_tag_name((W_NS, "t")) {
                let value: String = t
                    .children()
                    .filter(|c| c.is_text())
                    .filter_map(|c| c.text())
                    .collect();
                text.push_str(&value);
                if !value.is_empty() {
                    runs.push(text_run(xml, t, &value));
                }
            } else if t.has_tag_name((W_NS, "tab")) {
                text.push('\t');
                controls.push(t.range());
            } else if t.has_tag_name((W_NS, "br")) || t.has_tag_name((W_NS, "cr")) {
                text.push('\n');
                if t.attribute((W_NS, "type"))
                    .is_none_or(|kind| kind == "textWrapping")
                {
                    controls.push(t.range());
                }
            }
        }
        if !text.trim().is_empty() {
            seg_index.push(paragraphs.len());
        }
        paragraphs.push(Par {
            range: node.range(),
            text,
            runs,
            controls,
        });
    }
    Ok((paragraphs, seg_index))
}

fn text_run(xml: &str, node: roxmltree::Node<'_, '_>, value: &str) -> TextRun {
    let range = node.range();
    let raw = &xml[range.clone()];
    let name = raw[1..]
        .split(|c: char| c.is_whitespace() || matches!(c, '>' | '/'))
        .next()
        .unwrap()
        .to_owned();
    let mut quote = None;
    let end = raw
        .bytes()
        .enumerate()
        .find_map(|(i, b)| match (quote, b) {
            (Some(q), b) if b == q => {
                quote = None;
                None
            }
            (None, b'\'' | b'"') => {
                quote = Some(b);
                None
            }
            (None, b'>') => Some(i + 1),
            _ => None,
        })
        .expect("parsed XML element has '>'");
    let mut opening = raw[..end].to_owned();
    if let Some(space) = node.attributes().find(|a| {
        a.namespace() == Some("http://www.w3.org/XML/1998/namespace") && a.name() == "space"
    }) {
        let vr = space.range_value();
        opening.replace_range(vr.start - range.start..vr.end - range.start, "preserve");
    } else {
        opening.insert_str(opening.len() - 1, " xml:space=\"preserve\"");
    }
    TextRun {
        range,
        opening,
        name,
        weight: value.graphemes(true).count(),
    }
}

fn translated_run(run: &TextRun, text: &str) -> String {
    let mut out = run.opening.clone();
    if text.is_empty() {
        out.push_str(&format!("</{}>", run.name));
        return out;
    }
    for (idx, part) in text.split_inclusive(['\n', '\t']).enumerate() {
        if idx > 0 {
            out.push_str(&run.opening);
        }
        let ctrl = part.chars().last().filter(|c| matches!(c, '\n' | '\t'));
        let body = if ctrl.is_some() {
            &part[..part.len() - 1]
        } else {
            part
        };
        out.push_str(&xml_escape(body));
        out.push_str(&format!("</{}>", run.name));
        if let Some(c) = ctrl {
            let tag = if c == '\n' { "br" } else { "tab" };
            out.push_str(&format!("<w:{tag} xmlns:w=\"{W_NS}\"/>"));
        }
    }
    out
}

fn bilingual_content(text: &str) -> String {
    let norm = text.replace("\r\n", "\n").replace('\r', "\n");
    let mut out = String::new();
    for part in norm.split_inclusive(['\n', '\t']) {
        let ctrl = part.chars().last().filter(|c| matches!(c, '\n' | '\t'));
        let body = if ctrl.is_some() {
            &part[..part.len() - 1]
        } else {
            part
        };
        if !body.is_empty() {
            out.push_str("<w:t xml:space=\"preserve\">");
            out.push_str(&xml_escape(body));
            out.push_str("</w:t>");
        }
        if let Some(c) = ctrl {
            let tag = if c == '\n' { "br" } else { "tab" };
            out.push_str(&format!("<w:{tag}/>"));
        }
    }
    out
}

impl Document for DocxDoc {
    fn format_name(&self) -> &'static str {
        "docx"
    }

    fn segments(&self) -> Vec<Segment> {
        self.seg_index
            .iter()
            .enumerate()
            .map(|(id, &pidx)| Segment {
                id,
                text: self.paragraphs[pidx].text.clone(),
            })
            .collect()
    }

    fn write(
        &mut self,
        translations: &[(SegmentId, String)],
        out: &Path,
        mode: OutputMode,
    ) -> Result<()> {
        let tr_by_par: HashMap<usize, &str> = translations
            .iter()
            .filter_map(|(id, tr)| self.seg_index.get(*id).map(|&p| (p, tr.as_str())))
            .collect();
        let edits: Vec<(Range<usize>, String)> = tr_by_par
            .iter()
            .flat_map(|(&idx, &text)| {
                let p = &self.paragraphs[idx];
                match mode {
                    OutputMode::Bilingual => vec![(
                        p.range.end..p.range.end,
                        format!(
                            "<w:p xmlns:w=\"{W_NS}\"><w:pPr><w:spacing w:after=\"160\"/></w:pPr>\
                             <w:r><w:rPr><w:color w:val=\"6A6A9A\"/><w:i/><w:sz w:val=\"21\"/></w:rPr>\
                             {}</w:r></w:p>",
                            bilingual_content(text)
                        ),
                    )],
                    OutputMode::Replace => {
                        let norm = text.replace("\r\n", "\n").replace('\r', "\n");
                        let weights: Vec<usize> = p.runs.iter().map(|r| r.weight).collect();
                        p.runs
                            .iter()
                            .zip(distribute_graphemes(&norm, &weights))
                            .map(|(r, s)| (r.range.clone(), translated_run(r, s)))
                            .chain(p.controls.iter().map(|r| (r.clone(), String::new())))
                            .collect()
                    }
                }
            })
            .collect();
        self.zip.entries[self.doc_idx].data = apply_edits(&self.xml, edits).into_bytes();
        self.zip.write(out, false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use zip::write::SimpleFileOptions;

    #[test]
    fn docx_nested_textboxes_bilingual_and_replace_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("in.docx");
        let xml = format!(
            r#"<x:document xmlns:x="{W_NS}" xmlns:v="urn:schemas-microsoft-com:vml"><x:body><x:p><x:r><x:t>Hello</x:t><x:tab/><x:t>world</x:t><x:pict><v:shape><v:textbox><x:txbxContent><x:p><x:r><x:t>Box</x:t></x:r></x:p></x:txbxContent></v:textbox></v:shape></x:pict></x:r></x:p></x:body></x:document>"#
        );
        let mut zw = zip::ZipWriter::new(std::fs::File::create(&input).unwrap());
        zw.start_file("word/document.xml", SimpleFileOptions::default())
            .unwrap();
        zw.write_all(xml.as_bytes()).unwrap();
        zw.finish().unwrap();

        for mode in [OutputMode::Bilingual, OutputMode::Replace] {
            let output = dir.path().join(format!("{mode:?}.docx"));
            let mut doc = DocxDoc::open(&input).unwrap();
            let segs = doc.segments();
            assert_eq!(segs.len(), 2);
            assert_eq!(segs[0].text, "Hello\tworld");
            assert_eq!(segs[1].text, "Box");
            doc.write(
                &[(0, "你好\t世界\n第二行".into()), (1, "文本框".into())],
                &output,
                mode,
            )
            .unwrap();
            let out_xml = ZipDoc::load(&output)
                .unwrap()
                .read_text("word/document.xml")
                .unwrap();
            assert!(roxmltree::Document::parse(&out_xml).is_ok());
            assert!(out_xml.contains("文本框"));
            assert!(out_xml.contains("<w:tab") && out_xml.contains("<w:br"));
            if mode == OutputMode::Replace {
                assert!(!out_xml.contains("Hello"));
            } else {
                assert!(
                    out_xml.contains("Hello")
                        && out_xml.contains("你好")
                        && out_xml.contains("世界")
                        && out_xml.contains("第二行")
                );
            }
        }

        // XML comments inside <w:t> must not drop trailing text.
        let comment_in = dir.path().join("comment.docx");
        let comment_xml = format!(
            r#"<w:document xmlns:w="{W_NS}"><w:body><w:p><w:r><w:t>Hello<!-- note --> world</w:t></w:r></w:p></w:body></w:document>"#
        );
        let mut zw2 = zip::ZipWriter::new(std::fs::File::create(&comment_in).unwrap());
        zw2.start_file("word/document.xml", SimpleFileOptions::default())
            .unwrap();
        zw2.write_all(comment_xml.as_bytes()).unwrap();
        zw2.finish().unwrap();
        let comment_doc = DocxDoc::open(&comment_in).unwrap();
        assert_eq!(comment_doc.segments()[0].text, "Hello world");
    }
}
