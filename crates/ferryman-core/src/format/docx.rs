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

struct ParChunk {
    text: String,
    runs: Vec<TextRun>,
    controls: Vec<Range<usize>>,
    break_start: Option<usize>,
}

struct Par {
    range: Range<usize>,
    end_tag_start: Option<usize>,
    has_sect_pr: bool,
    chunks: Vec<ParChunk>,
}

struct TextRun {
    range: Range<usize>,
    opening: String,
    name: String,
    weight: usize,
}

struct DocxPart {
    entry_idx: usize,
    xml: String,
    paragraphs: Vec<Par>,
}

pub struct DocxDoc {
    parts: Vec<DocxPart>,
    seg_index: Vec<(usize, usize, usize)>,
    zip: ZipDoc,
}

fn resolve_docx_parts(zip: &ZipDoc) -> Result<Vec<usize>> {
    let mut part_paths = Vec::new();
    let main_path = zip
        .read_text("_rels/.rels")
        .ok()
        .and_then(|rels_xml| {
            let doc = roxmltree::Document::parse(&rels_xml).ok()?;
            doc.descendants()
                .find(|n| {
                    n.is_element()
                        && n.tag_name().name() == "Relationship"
                        && n.attribute("TargetMode") != Some("External")
                        && n.attribute("Type")
                            .is_some_and(|t| t.ends_with("/officeDocument"))
                })
                .and_then(|n| n.attribute("Target"))
                .map(|t| normalize_zip_rel("", t))
        })
        .unwrap_or_else(|| "word/document.xml".to_string());

    let main_idx = zip
        .find(&main_path)
        .or_else(|| zip.find("word/document.xml"))
        .ok_or_else(|| anyhow!("docx has no main document part ({main_path})"))?;
    part_paths.push(zip.entries[main_idx].name.clone());

    let main_name = &zip.entries[main_idx].name;
    let (main_dir, main_file) = main_name
        .rsplit_once('/')
        .map_or(("", main_name.as_str()), |(d, f)| (d, f));
    let rels_path = if main_dir.is_empty() {
        format!("_rels/{main_file}.rels")
    } else {
        format!("{main_dir}/_rels/{main_file}.rels")
    };
    if let Ok(rels_xml) = zip.read_text(&rels_path)
        && let Ok(doc) = roxmltree::Document::parse(&rels_xml)
    {
        for rel in doc
            .descendants()
            .filter(|n| n.is_element() && n.tag_name().name() == "Relationship")
        {
            let Some(ty) = rel.attribute("Type") else {
                continue;
            };
            if rel.attribute("TargetMode") == Some("External") {
                continue;
            }
            if (ty.ends_with("/header")
                || ty.ends_with("/footer")
                || ty.ends_with("/footnotes")
                || ty.ends_with("/endnotes"))
                && let Some(target) = rel.attribute("Target")
            {
                let resolved = normalize_zip_rel(main_dir, target);
                if !part_paths.contains(&resolved) {
                    part_paths.push(resolved);
                }
            }
        }
    }

    let mut indices = Vec::with_capacity(part_paths.len());
    for p in part_paths {
        if let Some(idx) = zip.find(&p)
            && !indices.contains(&idx)
        {
            indices.push(idx);
        }
    }
    Ok(indices)
}

fn normalize_zip_rel(base_dir: &str, target: &str) -> String {
    let path = target.split(['#', '?']).next().unwrap_or(target);
    let target = percent_encoding::percent_decode_str(path)
        .decode_utf8_lossy()
        .replace('\\', "/");
    let mut parts = Vec::new();
    let iter: Box<dyn Iterator<Item = &str>> = if let Some(abs) = target.strip_prefix('/') {
        Box::new(abs.split('/'))
    } else {
        Box::new(base_dir.split('/').chain(target.split('/')))
    };
    for seg in iter {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            s => parts.push(s),
        }
    }
    parts.join("/")
}

impl DocxDoc {
    pub fn open(path: &Path) -> Result<Self> {
        let zip = ZipDoc::load(path)?;
        let part_indices = resolve_docx_parts(&zip)?;
        let mut parts = Vec::with_capacity(part_indices.len());
        let mut seg_index = Vec::new();
        for entry_idx in part_indices {
            let xml = String::from_utf8_lossy(&zip.entries[entry_idx].data).into_owned();
            let paragraphs = parse_paragraphs(&xml)?;
            let part_i = parts.len();
            for (p_i, par) in paragraphs.iter().enumerate() {
                for (c_i, chunk) in par.chunks.iter().enumerate() {
                    if !chunk.text.trim().is_empty() {
                        seg_index.push((part_i, p_i, c_i));
                    }
                }
            }
            parts.push(DocxPart {
                entry_idx,
                xml,
                paragraphs,
            });
        }
        Ok(Self {
            parts,
            seg_index,
            zip,
        })
    }
}

fn parse_paragraphs(xml: &str) -> Result<Vec<Par>> {
    let doc = roxmltree::Document::parse(xml).context("parse document.xml")?;
    let mut paragraphs = Vec::new();
    for node in doc
        .descendants()
        .filter(|n| n.is_element() && n.has_tag_name((W_NS, "p")))
    {
        let mut chunks = vec![ParChunk {
            text: String::new(),
            runs: Vec::new(),
            controls: Vec::new(),
            break_start: None,
        }];
        let has_sect_pr = node
            .children()
            .find(|c| c.is_element() && c.has_tag_name((W_NS, "pPr")))
            .is_some_and(|ppr| {
                ppr.children()
                    .any(|c| c.is_element() && c.has_tag_name((W_NS, "sectPr")))
            });
        for t in node.descendants().filter(|n| n.is_element()) {
            if t.ancestors().skip(1).find(|n| n.has_tag_name((W_NS, "p"))) != Some(node) {
                continue;
            }
            if t.ancestors().skip(1).take_while(|a| *a != node).any(|a| {
                a.has_tag_name((W_NS, "pPr"))
                    || a.has_tag_name((W_NS, "rPr"))
                    || a.has_tag_name((W_NS, "t"))
                    || a.has_tag_name((W_NS, "del"))
                    || a.has_tag_name((W_NS, "moveFrom"))
            }) {
                continue;
            }
            let cur = chunks.last_mut().unwrap();
            if t.has_tag_name((W_NS, "t")) {
                let value: String = t
                    .children()
                    .filter(|c| c.is_text())
                    .filter_map(|c| c.text())
                    .collect();
                cur.text.push_str(&value);
                if !value.is_empty() {
                    cur.runs.push(text_run(xml, t, &value));
                }
            } else if t.has_tag_name((W_NS, "tab")) {
                cur.text.push('\t');
                cur.controls.push(t.range());
            } else if t.has_tag_name((W_NS, "br")) || t.has_tag_name((W_NS, "cr")) {
                if t.attribute((W_NS, "type"))
                    .is_none_or(|kind| kind == "textWrapping")
                {
                    cur.text.push('\n');
                    cur.controls.push(t.range());
                } else {
                    // Preserve page/column breaks intact and split runs into independent chunks
                    // so Replace and Bilingual modes keep text on its original page/column.
                    cur.break_start = Some(t.range().start);
                    chunks.push(ParChunk {
                        text: String::new(),
                        runs: Vec::new(),
                        controls: Vec::new(),
                        break_start: None,
                    });
                }
            }
        }
        let range = node.range();
        let end_tag_start = xml[range.clone()].rfind("</").map(|rel| range.start + rel);
        paragraphs.push(Par {
            range,
            end_tag_start,
            has_sect_pr,
            chunks,
        });
    }
    Ok(paragraphs)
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

fn bilingual_content_ns(text: &str, with_ns: bool) -> String {
    let norm = text.replace("\r\n", "\n").replace('\r', "\n");
    let ns = if with_ns {
        format!(" xmlns:w=\"{W_NS}\"")
    } else {
        String::new()
    };
    let mut out = String::new();
    for part in norm.split_inclusive(['\n', '\t']) {
        let ctrl = part.chars().last().filter(|c| matches!(c, '\n' | '\t'));
        let body = if ctrl.is_some() {
            &part[..part.len() - 1]
        } else {
            part
        };
        if !body.is_empty() {
            out.push_str(&format!("<w:t{ns} xml:space=\"preserve\">"));
            out.push_str(&xml_escape(body));
            out.push_str("</w:t>");
        }
        if let Some(c) = ctrl {
            let tag = if c == '\n' { "br" } else { "tab" };
            out.push_str(&format!("<w:{tag}{ns}/>"));
        }
    }
    out
}

fn bilingual_content(text: &str) -> String {
    bilingual_content_ns(text, false)
}

impl Document for DocxDoc {
    fn format_name(&self) -> &'static str {
        "docx"
    }

    fn segments(&self) -> Vec<Segment> {
        self.seg_index
            .iter()
            .enumerate()
            .map(|(id, &(part_i, p_i, c_i))| Segment {
                id,
                text: self.parts[part_i].paragraphs[p_i].chunks[c_i].text.clone(),
            })
            .collect()
    }

    fn write(
        &mut self,
        translations: &[(SegmentId, String)],
        out: &Path,
        mode: OutputMode,
    ) -> Result<()> {
        let mut tr_by_part: Vec<HashMap<(usize, usize), &str>> =
            vec![HashMap::new(); self.parts.len()];
        for (id, tr) in translations {
            if let Some(&(part_i, p_i, c_i)) = self.seg_index.get(*id) {
                tr_by_part[part_i].insert((p_i, c_i), tr.as_str());
            }
        }
        let mut overrides = HashMap::with_capacity(self.parts.len());
        for (part_i, part) in self.parts.iter().enumerate() {
            let tr_map = &tr_by_part[part_i];
            if tr_map.is_empty() {
                continue;
            }
            let mut edits: Vec<(Range<usize>, String)> = Vec::new();
            for (p_i, p) in part.paragraphs.iter().enumerate() {
                match mode {
                    OutputMode::Bilingual => {
                        let mut trailing_chunks = Vec::new();
                        for (c_i, chunk) in p.chunks.iter().enumerate() {
                            let Some(&text) = tr_map.get(&(p_i, c_i)) else {
                                continue;
                            };
                            if let Some(brk_pos) = chunk.break_start {
                                edits.push((
                                    brk_pos..brk_pos,
                                    format!(
                                        "<w:br xmlns:w=\"{W_NS}\"/>{}",
                                        bilingual_content_ns(text, true)
                                    ),
                                ));
                            } else {
                                trailing_chunks.push(text);
                            }
                        }
                        if !trailing_chunks.is_empty() {
                            let combined = trailing_chunks.join("\n");
                            if p.has_sect_pr
                                && let Some(end_pos) = p.end_tag_start
                            {
                                edits.push((
                                    end_pos..end_pos,
                                    format!(
                                        "<w:r xmlns:w=\"{W_NS}\"><w:rPr><w:color w:val=\"6A6A9A\"/><w:i/><w:sz w:val=\"21\"/></w:rPr>\
                                         <w:br/>{}</w:r>",
                                        bilingual_content(&combined)
                                    ),
                                ));
                            } else {
                                edits.push((
                                    p.range.end..p.range.end,
                                    format!(
                                        "<w:p xmlns:w=\"{W_NS}\"><w:pPr><w:spacing w:after=\"160\"/></w:pPr>\
                                         <w:r><w:rPr><w:color w:val=\"6A6A9A\"/><w:i/><w:sz w:val=\"21\"/></w:rPr>\
                                         {}</w:r></w:p>",
                                        bilingual_content(&combined)
                                    ),
                                ));
                            }
                        }
                    }
                    OutputMode::Replace => {
                        for (c_i, chunk) in p.chunks.iter().enumerate() {
                            let Some(&text) = tr_map.get(&(p_i, c_i)) else {
                                continue;
                            };
                            let norm = text.replace("\r\n", "\n").replace('\r', "\n");
                            let weights: Vec<usize> = chunk.runs.iter().map(|r| r.weight).collect();
                            edits.extend(
                                chunk
                                    .runs
                                    .iter()
                                    .zip(distribute_graphemes(&norm, &weights))
                                    .map(|(r, s)| (r.range.clone(), translated_run(r, s)))
                                    .chain(
                                        chunk.controls.iter().map(|r| (r.clone(), String::new())),
                                    ),
                            );
                        }
                    }
                }
            }
            overrides.insert(part.entry_idx, apply_edits(&part.xml, edits).into_bytes());
        }
        self.zip.write_with_overrides(out, false, &overrides)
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

        // Nested <w:t> must not panic in Replace mode, and page breaks stay isolated.
        let edge_in = dir.path().join("edge.docx");
        let edge_xml = format!(
            r#"<w:document xmlns:w="{W_NS}"><w:body><w:p><w:r><w:t>Outer<w:t>Inner</w:t></w:t></w:r></w:p><w:p><w:r><w:t>Page1</w:t><w:br w:type="page"/><w:t>Page2</w:t></w:r></w:p></w:body></w:document>"#
        );
        let mut zw3 = zip::ZipWriter::new(std::fs::File::create(&edge_in).unwrap());
        zw3.start_file("word/document.xml", SimpleFileOptions::default())
            .unwrap();
        zw3.write_all(edge_xml.as_bytes()).unwrap();
        zw3.finish().unwrap();
        let mut edge_doc = DocxDoc::open(&edge_in).unwrap();
        let edge_segs = edge_doc.segments();
        assert_eq!(edge_segs.len(), 3);
        assert_eq!(edge_segs[1].text, "Page1");
        assert_eq!(edge_segs[2].text, "Page2");
        let edge_out = dir.path().join("edge-rep.docx");
        edge_doc
            .write(
                &[
                    (0, "外层".into()),
                    (1, "第一页".into()),
                    (2, "第二页".into()),
                ],
                &edge_out,
                OutputMode::Replace,
            )
            .unwrap();
        let edge_out_xml = ZipDoc::load(&edge_out)
            .unwrap()
            .read_text("word/document.xml")
            .unwrap();
        assert!(roxmltree::Document::parse(&edge_out_xml).is_ok());
        assert!(edge_out_xml.contains(r#"<w:br w:type="page"/>"#));
        assert!(edge_out_xml.contains("第一页") && edge_out_xml.contains("第二页"));

        // Percent-encoded relationship targets decode to the underlying ZIP entry name.
        assert_eq!(
            normalize_zip_rel("word", "header%201.xml#frag"),
            "word/header 1.xml"
        );

        // Tracked deletions (<w:del>) keep their controls intact, and Bilingual keeps page/section breaks aligned.
        let trk_in = dir.path().join("tracked.docx");
        let trk_xml = format!(
            r#"<w:document xmlns:w="{W_NS}"><w:body><w:p><w:r><w:t>Keep</w:t></w:r><w:del><w:r><w:delText>Old</w:delText><w:tab/><w:br/></w:r></w:del></w:p><w:p><w:r><w:t>Page1</w:t><w:br w:type="page"/><w:t>Page2</w:t></w:r></w:p><w:p><w:pPr><w:sectPr/></w:pPr><w:r><w:t>Sec1</w:t></w:r></w:p></w:body></w:document>"#
        );
        let mut zw4 = zip::ZipWriter::new(std::fs::File::create(&trk_in).unwrap());
        zw4.start_file("word/document.xml", SimpleFileOptions::default())
            .unwrap();
        zw4.write_all(trk_xml.as_bytes()).unwrap();
        zw4.finish().unwrap();
        let mut trk_doc = DocxDoc::open(&trk_in).unwrap();
        let trk_segs: Vec<String> = trk_doc.segments().into_iter().map(|s| s.text).collect();
        assert_eq!(trk_segs, vec!["Keep", "Page1", "Page2", "Sec1"]);

        let trk_rep = dir.path().join("tracked-rep.docx");
        trk_doc
            .write(&[(0, "保留".into())], &trk_rep, OutputMode::Replace)
            .unwrap();
        let trk_rep_xml = ZipDoc::load(&trk_rep)
            .unwrap()
            .read_text("word/document.xml")
            .unwrap();
        assert!(
            trk_rep_xml
                .contains("<w:del><w:r><w:delText>Old</w:delText><w:tab/><w:br/></w:r></w:del>")
        );

        let trk_bi = dir.path().join("tracked-bi.docx");
        trk_doc
            .write(
                &[
                    (1, "第一页".into()),
                    (2, "第二页".into()),
                    (3, "第一节".into()),
                ],
                &trk_bi,
                OutputMode::Bilingual,
            )
            .unwrap();
        let trk_bi_xml = ZipDoc::load(&trk_bi)
            .unwrap()
            .read_text("word/document.xml")
            .unwrap();
        assert!(roxmltree::Document::parse(&trk_bi_xml).is_ok());
        let p1_pos = trk_bi_xml.find("第一页").unwrap();
        let br_pos = trk_bi_xml.find(r#"<w:br w:type="page"/>"#).unwrap();
        let p2_pos = trk_bi_xml.find("第二页").unwrap();
        assert!(p1_pos < br_pos && br_pos < p2_pos, "xml={trk_bi_xml}");
        let s1_pos = trk_bi_xml.find("第一节").unwrap();
        let sect_p_end = trk_bi_xml.rfind("</w:p>").unwrap();
        assert!(s1_pos < sect_p_end, "xml={trk_bi_xml}");
    }
}
