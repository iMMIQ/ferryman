//! DOCX backend (`.docx`) — OOXML ZIP + `quick-xml` namespace-aware event-stream rewriting.

use crate::archive::ZipDoc;
use crate::format::{
    Document, OutputMode, Segment, SegmentId, distribute_graphemes, strip_xml_forbidden,
};
use anyhow::{Context, Result, anyhow};
use quick_xml::NsReader;
use quick_xml::Writer;
use quick_xml::events::{BytesEnd, BytesRef, BytesStart, BytesText, Event};
use quick_xml::name::{Namespace, QName, ResolveResult};
use std::collections::HashMap;
use std::path::Path;
use unicode_segmentation::UnicodeSegmentation;

const W_NS: &str = "http://schemas.openxmlformats.org/wordprocessingml/2006/main";
const W_NS_STRICT: &str = "http://purl.oclc.org/ooxml/wordprocessingml/main";
const XML_NS: &str = "http://www.w3.org/XML/1998/namespace";

struct TextRun {
    start_idx: usize,
    end_idx: usize,
    weight: usize,
}

struct ParChunk {
    text: String,
    runs: Vec<TextRun>,
    controls: Vec<(usize, usize)>,
    break_idx: Option<usize>,
}

struct Par {
    end_idx: Option<usize>,
    has_sect_pr: bool,
    chunks: Vec<ParChunk>,
}

struct DocxPart {
    entry_idx: usize,
    has_bom: bool,
    w_ns: &'static str,
    events: Vec<Event<'static>>,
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

fn resolve_w_ns(ns: &ResolveResult<'_>) -> Option<&'static str> {
    match ns {
        ResolveResult::Bound(Namespace(W_NS)) => Some(W_NS),
        ResolveResult::Bound(Namespace(W_NS_STRICT)) => Some(W_NS_STRICT),
        _ => None,
    }
}

fn is_w(ns: &ResolveResult<'_>, qname: QName<'_>, local: &str) -> bool {
    resolve_w_ns(ns).is_some() && qname.local_name().as_ref() == local
}

fn decode_general_ref(r: &BytesRef<'_>) -> String {
    if let Ok(Some(ch)) = r.resolve_char_ref() {
        return ch.to_string();
    }
    let entity = format!("&{};", &**r);
    html_escape::decode_html_entities(&entity).into_owned()
}

struct OpenRun {
    start_idx: usize,
    text: String,
}

struct OpenPar {
    par_idx: usize,
    in_ppr_depth: usize,
    suppress_depth: usize,
    in_t_depth: usize,
    open_run: Option<OpenRun>,
    open_control: Option<usize>,
}

fn parse_part(entry_idx: usize, raw_xml: &str) -> Result<DocxPart> {
    let (has_bom, xml) = match raw_xml.strip_prefix('\u{FEFF}') {
        Some(stripped) => (true, stripped),
        None => (false, raw_xml),
    };
    let mut reader = NsReader::from_str(xml);
    let mut events = Vec::new();
    let mut paragraphs: Vec<Par> = Vec::new();
    let mut p_stack: Vec<OpenPar> = Vec::new();
    let mut deleted_depth: usize = 0;
    let mut detected_w_ns: Option<&'static str> = None;

    loop {
        let (ns, event) = reader
            .read_resolved_event()
            .context("parse WordprocessingML XML")?;
        if matches!(event, Event::Eof) {
            break;
        }
        if detected_w_ns.is_none()
            && let Some(w) = resolve_w_ns(&ns)
        {
            detected_w_ns = Some(w);
        }
        let ev_idx = events.len();
        match &event {
            Event::Start(e) => {
                let q = e.name();
                if is_w(&ns, q, "del") || is_w(&ns, q, "moveFrom") {
                    deleted_depth += 1;
                    if let Some(top) = p_stack.last_mut() {
                        top.suppress_depth += 1;
                    }
                } else if is_w(&ns, q, "p") {
                    let par_idx = paragraphs.len();
                    paragraphs.push(Par {
                        end_idx: None,
                        has_sect_pr: false,
                        chunks: vec![ParChunk {
                            text: String::new(),
                            runs: Vec::new(),
                            controls: Vec::new(),
                            break_idx: None,
                        }],
                    });
                    p_stack.push(OpenPar {
                        par_idx,
                        in_ppr_depth: 0,
                        suppress_depth: usize::from(deleted_depth > 0),
                        in_t_depth: 0,
                        open_run: None,
                        open_control: None,
                    });
                } else if let Some(top) = p_stack.last_mut() {
                    if is_w(&ns, q, "pPr") {
                        top.in_ppr_depth += 1;
                        top.suppress_depth += 1;
                    } else if is_w(&ns, q, "rPr") {
                        top.suppress_depth += 1;
                    } else if top.in_ppr_depth > 0 && is_w(&ns, q, "sectPr") {
                        paragraphs[top.par_idx].has_sect_pr = true;
                    } else if top.suppress_depth == 0 {
                        if is_w(&ns, q, "t") {
                            if top.in_t_depth == 0 {
                                top.open_run = Some(OpenRun {
                                    start_idx: ev_idx,
                                    text: String::new(),
                                });
                            }
                            top.in_t_depth += 1;
                        } else if top.in_t_depth == 0 {
                            if is_w(&ns, q, "tab") {
                                let cur = paragraphs[top.par_idx].chunks.last_mut().unwrap();
                                cur.text.push('\t');
                                top.open_control = Some(ev_idx);
                            } else if is_w(&ns, q, "br") || is_w(&ns, q, "cr") {
                                handle_break(
                                    &reader,
                                    e,
                                    ev_idx,
                                    &mut paragraphs[top.par_idx],
                                    top,
                                    false,
                                );
                            }
                        }
                    }
                }
            }
            Event::Empty(e) => {
                let q = e.name();
                if let Some(top) = p_stack.last_mut() {
                    if top.in_ppr_depth > 0 && is_w(&ns, q, "sectPr") {
                        paragraphs[top.par_idx].has_sect_pr = true;
                    } else if top.suppress_depth == 0 && top.in_t_depth == 0 {
                        if is_w(&ns, q, "tab") {
                            let cur = paragraphs[top.par_idx].chunks.last_mut().unwrap();
                            cur.text.push('\t');
                            cur.controls.push((ev_idx, ev_idx));
                        } else if is_w(&ns, q, "br") || is_w(&ns, q, "cr") {
                            handle_break(
                                &reader,
                                e,
                                ev_idx,
                                &mut paragraphs[top.par_idx],
                                top,
                                true,
                            );
                        }
                    }
                }
            }
            Event::Text(t) => {
                if let Some(top) = p_stack.last_mut()
                    && top.suppress_depth == 0
                    && top.in_t_depth == 1
                    && let Some(run) = top.open_run.as_mut()
                {
                    run.text.push_str(&t.xml10_content());
                }
            }
            Event::CData(c) => {
                if let Some(top) = p_stack.last_mut()
                    && top.suppress_depth == 0
                    && top.in_t_depth == 1
                    && let Some(run) = top.open_run.as_mut()
                {
                    run.text.push_str(&c.xml10_content());
                }
            }
            Event::GeneralRef(r) => {
                if let Some(top) = p_stack.last_mut()
                    && top.suppress_depth == 0
                    && top.in_t_depth == 1
                    && let Some(run) = top.open_run.as_mut()
                {
                    run.text.push_str(&decode_general_ref(r));
                }
            }
            Event::End(e) => {
                let q = e.name();
                if is_w(&ns, q, "del") || is_w(&ns, q, "moveFrom") {
                    deleted_depth = deleted_depth.saturating_sub(1);
                    if let Some(top) = p_stack.last_mut() {
                        top.suppress_depth = top.suppress_depth.saturating_sub(1);
                    }
                } else if is_w(&ns, q, "p") {
                    if let Some(frame) = p_stack.pop() {
                        paragraphs[frame.par_idx].end_idx = Some(ev_idx);
                    }
                } else if let Some(top) = p_stack.last_mut() {
                    if is_w(&ns, q, "pPr") {
                        top.in_ppr_depth = top.in_ppr_depth.saturating_sub(1);
                        top.suppress_depth = top.suppress_depth.saturating_sub(1);
                    } else if is_w(&ns, q, "rPr") {
                        top.suppress_depth = top.suppress_depth.saturating_sub(1);
                    } else if top.suppress_depth == 0 {
                        if is_w(&ns, q, "t") && top.in_t_depth > 0 {
                            top.in_t_depth -= 1;
                            if top.in_t_depth == 0
                                && let Some(run) = top.open_run.take()
                                && !run.text.is_empty()
                            {
                                let cur = paragraphs[top.par_idx].chunks.last_mut().unwrap();
                                cur.text.push_str(&run.text);
                                cur.runs.push(TextRun {
                                    start_idx: run.start_idx,
                                    end_idx: ev_idx,
                                    weight: run.text.graphemes(true).count(),
                                });
                            }
                        } else if (is_w(&ns, q, "tab") || is_w(&ns, q, "br") || is_w(&ns, q, "cr"))
                            && let Some(start_idx) = top.open_control.take()
                        {
                            let cur = paragraphs[top.par_idx].chunks.last_mut().unwrap();
                            cur.controls.push((start_idx, ev_idx));
                        }
                    }
                }
            }
            _ => {}
        }
        events.push(event.into_owned());
    }

    Ok(DocxPart {
        entry_idx,
        has_bom,
        w_ns: detected_w_ns.unwrap_or(W_NS),
        events,
        paragraphs,
    })
}

fn handle_break(
    reader: &NsReader<&[u8]>,
    e: &BytesStart<'_>,
    ev_idx: usize,
    par: &mut Par,
    top: &mut OpenPar,
    is_empty: bool,
) {
    let break_type = e.attributes().flatten().find_map(|a| {
        let (ans, local) = reader.resolver().resolve_attribute(a.key);
        if resolve_w_ns(&ans).is_some() && local.as_ref() == "type" {
            a.normalized_value(quick_xml::XmlVersion::default())
                .ok()
                .map(|v| v.into_owned())
        } else {
            None
        }
    });
    let cur = par.chunks.last_mut().unwrap();
    if break_type.as_deref().is_none_or(|k| k == "textWrapping") {
        cur.text.push('\n');
        if is_empty {
            cur.controls.push((ev_idx, ev_idx));
        } else {
            top.open_control = Some(ev_idx);
        }
    } else {
        // Preserve page/column breaks intact and split runs into independent chunks
        // so Replace and Bilingual modes keep text on its original page/column.
        cur.break_idx = Some(ev_idx);
        par.chunks.push(ParChunk {
            text: String::new(),
            runs: Vec::new(),
            controls: Vec::new(),
            break_idx: None,
        });
    }
}

impl DocxDoc {
    pub fn open(path: &Path) -> Result<Self> {
        let zip = ZipDoc::load(path)?;
        let part_indices = resolve_docx_parts(&zip)?;
        let mut parts = Vec::with_capacity(part_indices.len());
        let mut seg_index = Vec::new();
        for entry_idx in part_indices {
            let xml = String::from_utf8_lossy(&zip.entries[entry_idx].data).into_owned();
            let part = parse_part(entry_idx, &xml)?;
            let part_i = parts.len();
            for (p_i, par) in part.paragraphs.iter().enumerate() {
                for (c_i, chunk) in par.chunks.iter().enumerate() {
                    if !chunk.text.trim().is_empty() {
                        seg_index.push((part_i, p_i, c_i));
                    }
                }
            }
            parts.push(part);
        }
        Ok(Self {
            parts,
            seg_index,
            zip,
        })
    }
}

fn clone_start_with_space_preserve(orig: &BytesStart<'_>) -> Result<BytesStart<'static>> {
    let name = orig.name().as_ref().to_owned();
    let mut start = BytesStart::new(name);
    for attr in orig.attributes() {
        let attr = attr.context("parse XML attribute")?;
        let key = attr.key.as_ref();
        let is_xml_space =
            key == "xml:space" || (key.ends_with(":space") && key.starts_with(XML_NS));
        if !is_xml_space {
            // `quick-xml` wraps pushed attribute values in double quotes without re-escaping,
            // so escape any literal `"` preserved from single-quoted attributes.
            let escaped = attr.value.replace('"', "&quot;");
            start.push_attribute((key, escaped.as_str()));
        }
    }
    start.push_attribute(("xml:space", "preserve"));
    Ok(start)
}

fn write_translated_run(
    writer: &mut Writer<Vec<u8>>,
    orig_start: &BytesStart<'_>,
    text: &str,
    w_ns: &str,
) -> Result<()> {
    let open = clone_start_with_space_preserve(orig_start)?;
    let close_name = open.name().as_ref().to_owned();
    let close = BytesEnd::new(close_name);
    if text.is_empty() {
        writer.write_event(Event::Start(open))?;
        writer.write_event(Event::End(close))?;
        return Ok(());
    }
    for part in text.split_inclusive(['\n', '\t']) {
        let ctrl = part.chars().last().filter(|c| matches!(c, '\n' | '\t'));
        let body = if ctrl.is_some() {
            &part[..part.len() - 1]
        } else {
            part
        };
        let clean = strip_xml_forbidden(body);
        writer.write_event(Event::Start(open.clone()))?;
        if !clean.is_empty() {
            writer.write_event(Event::Text(BytesText::new(&clean)))?;
        }
        writer.write_event(Event::End(close.clone()))?;
        if let Some(c) = ctrl {
            let mut empty = BytesStart::new(if c == '\n' { "w:br" } else { "w:tab" });
            empty.push_attribute(("xmlns:w", w_ns));
            writer.write_event(Event::Empty(empty))?;
        }
    }
    Ok(())
}

fn push_bilingual_content(out: &mut Vec<Event<'static>>, text: &str, with_ns: bool, w_ns: &str) {
    let norm = text.replace("\r\n", "\n").replace('\r', "\n");
    for part in norm.split_inclusive(['\n', '\t']) {
        let ctrl = part.chars().last().filter(|c| matches!(c, '\n' | '\t'));
        let body = if ctrl.is_some() {
            &part[..part.len() - 1]
        } else {
            part
        };
        let clean = strip_xml_forbidden(body);
        if !clean.is_empty() {
            let mut t_start = BytesStart::new("w:t");
            if with_ns {
                t_start.push_attribute(("xmlns:w", w_ns));
            }
            t_start.push_attribute(("xml:space", "preserve"));
            out.push(Event::Start(t_start));
            out.push(Event::Text(BytesText::new(&clean).into_owned()));
            out.push(Event::End(BytesEnd::new("w:t")));
        }
        if let Some(c) = ctrl {
            let mut empty = BytesStart::new(if c == '\n' { "w:br" } else { "w:tab" });
            if with_ns {
                empty.push_attribute(("xmlns:w", w_ns));
            }
            out.push(Event::Empty(empty));
        }
    }
}

fn push_bilingual_rpr(out: &mut Vec<Event<'static>>) {
    out.push(Event::Start(BytesStart::new("w:rPr")));
    let mut color = BytesStart::new("w:color");
    color.push_attribute(("w:val", "6A6A9A"));
    out.push(Event::Empty(color));
    out.push(Event::Empty(BytesStart::new("w:i")));
    let mut sz = BytesStart::new("w:sz");
    sz.push_attribute(("w:val", "21"));
    out.push(Event::Empty(sz));
    out.push(Event::End(BytesEnd::new("w:rPr")));
}

fn build_bilingual_inline_run(text: &str, w_ns: &str) -> Vec<Event<'static>> {
    let mut out = Vec::new();
    let mut r = BytesStart::new("w:r");
    r.push_attribute(("xmlns:w", w_ns));
    out.push(Event::Start(r));
    push_bilingual_rpr(&mut out);
    out.push(Event::Empty(BytesStart::new("w:br")));
    push_bilingual_content(&mut out, text, false, w_ns);
    out.push(Event::End(BytesEnd::new("w:r")));
    out
}

fn build_bilingual_paragraph(text: &str, w_ns: &str) -> Vec<Event<'static>> {
    let mut out = Vec::new();
    let mut p = BytesStart::new("w:p");
    p.push_attribute(("xmlns:w", w_ns));
    out.push(Event::Start(p));
    out.push(Event::Start(BytesStart::new("w:pPr")));
    let mut spacing = BytesStart::new("w:spacing");
    spacing.push_attribute(("w:after", "160"));
    out.push(Event::Empty(spacing));
    out.push(Event::End(BytesEnd::new("w:pPr")));
    out.push(Event::Start(BytesStart::new("w:r")));
    push_bilingual_rpr(&mut out);
    push_bilingual_content(&mut out, text, false, w_ns);
    out.push(Event::End(BytesEnd::new("w:r")));
    out.push(Event::End(BytesEnd::new("w:p")));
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
            let mut buf = Vec::new();
            if part.has_bom {
                buf.extend_from_slice("\u{FEFF}".as_bytes());
            }
            let mut writer = Writer::new(buf);

            match mode {
                OutputMode::Bilingual => {
                    let mut before: HashMap<usize, Vec<Event<'static>>> = HashMap::new();
                    let mut after: HashMap<usize, Vec<Event<'static>>> = HashMap::new();
                    for (p_i, p) in part.paragraphs.iter().enumerate() {
                        let mut trailing_chunks = Vec::new();
                        for (c_i, chunk) in p.chunks.iter().enumerate() {
                            let Some(&text) = tr_map.get(&(p_i, c_i)) else {
                                continue;
                            };
                            if let Some(brk_idx) = chunk.break_idx {
                                let ins = before.entry(brk_idx).or_default();
                                let mut br = BytesStart::new("w:br");
                                br.push_attribute(("xmlns:w", part.w_ns));
                                ins.push(Event::Empty(br));
                                push_bilingual_content(ins, text, true, part.w_ns);
                            } else {
                                trailing_chunks.push(text);
                            }
                        }
                        if !trailing_chunks.is_empty()
                            && let Some(end_idx) = p.end_idx
                        {
                            let combined = trailing_chunks.join("\n");
                            if p.has_sect_pr {
                                before
                                    .entry(end_idx)
                                    .or_default()
                                    .extend(build_bilingual_inline_run(&combined, part.w_ns));
                            } else {
                                after
                                    .entry(end_idx)
                                    .or_default()
                                    .extend(build_bilingual_paragraph(&combined, part.w_ns));
                            }
                        }
                    }
                    for (idx, ev) in part.events.iter().enumerate() {
                        if let Some(evs) = before.get(&idx) {
                            for extra in evs {
                                writer.write_event(extra.borrow())?;
                            }
                        }
                        writer.write_event(ev.borrow())?;
                        if let Some(evs) = after.get(&idx) {
                            for extra in evs {
                                writer.write_event(extra.borrow())?;
                            }
                        }
                    }
                }
                OutputMode::Replace => {
                    let mut run_repls: HashMap<usize, (usize, String)> = HashMap::new();
                    let mut skip_ranges: HashMap<usize, usize> = HashMap::new();
                    for (p_i, p) in part.paragraphs.iter().enumerate() {
                        for (c_i, chunk) in p.chunks.iter().enumerate() {
                            let Some(&text) = tr_map.get(&(p_i, c_i)) else {
                                continue;
                            };
                            let norm = text.replace("\r\n", "\n").replace('\r', "\n");
                            let weights: Vec<usize> = chunk.runs.iter().map(|r| r.weight).collect();
                            for (run, piece) in
                                chunk.runs.iter().zip(distribute_graphemes(&norm, &weights))
                            {
                                run_repls.insert(run.start_idx, (run.end_idx, piece.to_owned()));
                            }
                            for &(s, e) in &chunk.controls {
                                skip_ranges.insert(s, e);
                            }
                        }
                    }
                    let mut idx = 0;
                    while idx < part.events.len() {
                        if let Some((end_idx, piece)) = run_repls.get(&idx) {
                            if let Event::Start(orig_start) = &part.events[idx] {
                                write_translated_run(&mut writer, orig_start, piece, part.w_ns)?;
                            }
                            idx = end_idx + 1;
                            continue;
                        }
                        if let Some(&end_idx) = skip_ranges.get(&idx) {
                            idx = end_idx + 1;
                            continue;
                        }
                        writer.write_event(part.events[idx].borrow())?;
                        idx += 1;
                    }
                }
            }
            overrides.insert(part.entry_idx, writer.into_inner());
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

        // Strict OOXML namespace and single-quoted attribute containing `"` roundtrip cleanly.
        let strict_in = dir.path().join("strict.docx");
        let mut zw5 = zip::ZipWriter::new(std::fs::File::create(&strict_in).unwrap());
        zw5.start_file("word/document.xml", SimpleFileOptions::default())
            .unwrap();
        zw5.write_all(
            concat!(
                r#"<w:document xmlns:w="http://purl.oclc.org/ooxml/wordprocessingml/main" xmlns:x="urn:x">"#,
                r#"<w:body><w:p><w:r><w:t x:a='foo"bar'>Strict hello</w:t></w:r></w:p></w:body></w:document>"#
            )
            .as_bytes(),
        )
        .unwrap();
        zw5.finish().unwrap();
        let mut strict_doc = DocxDoc::open(&strict_in).unwrap();
        assert_eq!(strict_doc.segments().len(), 1);
        assert_eq!(strict_doc.segments()[0].text, "Strict hello");
        let strict_rep = dir.path().join("strict-rep.docx");
        strict_doc
            .write(
                &[(0, "严格模式你好".into())],
                &strict_rep,
                OutputMode::Replace,
            )
            .unwrap();
        let strict_rep_xml = ZipDoc::load(&strict_rep)
            .unwrap()
            .read_text("word/document.xml")
            .unwrap();
        assert!(
            roxmltree::Document::parse(&strict_rep_xml).is_ok(),
            "invalid xml: {strict_rep_xml}"
        );
        assert!(strict_rep_xml.contains("严格模式你好"));
    }
}
