//! EPUB backend: OPF spine resolution + `quick-xml` XHTML event-stream extraction & rewriting.

use crate::archive::ZipDoc;
use crate::format::{
    Document, OutputMode, Segment, SegmentId, distribute_graphemes, strip_xml_forbidden,
};
use anyhow::{Context, Result, anyhow, ensure};
use quick_xml::Reader;
use quick_xml::Writer;
use quick_xml::events::{BytesEnd, BytesRef, BytesStart, BytesText, Event};
use std::collections::{HashMap, HashSet};
use std::path::Path;
use unicode_segmentation::UnicodeSegmentation;

const STYLE_CSS: &str = ".hy-zh{display:block;margin:.4em 0 .9em;\
    padding:.15em 0 .15em .7em;border-left:2px solid #8aa;color:#3a3a3a;font-size:.96em;\
    line-height:1.5;}";

fn local_tag_name(raw: &str) -> String {
    raw.rsplit(':').next().unwrap_or(raw).to_ascii_lowercase()
}

fn is_block_tag(local: &str) -> bool {
    matches!(
        local,
        "p" | "h1"
            | "h2"
            | "h3"
            | "h4"
            | "h5"
            | "h6"
            | "li"
            | "blockquote"
            | "figcaption"
            | "dt"
            | "dd"
            | "div"
            | "td"
            | "th"
            | "caption"
    )
}

fn is_suppress_tag(local: &str) -> bool {
    matches!(
        local,
        "head" | "title" | "script" | "style" | "pre" | "nav" | "textarea" | "svg" | "math"
    )
}

fn is_container_tag(local: &str) -> bool {
    matches!(
        local,
        "ol" | "ul"
            | "dl"
            | "table"
            | "thead"
            | "tbody"
            | "tfoot"
            | "tr"
            | "section"
            | "article"
            | "aside"
            | "header"
            | "footer"
            | "figure"
            | "hr"
    )
}

fn decode_general_ref(r: &BytesRef<'_>) -> String {
    if let Ok(Some(ch)) = r.resolve_char_ref() {
        return ch.to_string();
    }
    let entity = format!("&{};", &**r);
    html_escape::decode_html_entities(&entity).into_owned()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum InsertPos {
    Before(usize),
    After(usize),
}

struct TextRun {
    start_idx: usize,
    end_idx: usize,
    weight: usize,
}

struct Block {
    text: String,
    tag: String,
    leaf: bool,
    insert: Option<InsertPos>,
    runs: Vec<TextRun>,
}

struct FileIr {
    entry_idx: usize,
    has_bom: bool,
    events: Vec<Event<'static>>,
    head_end: Option<usize>,
    blocks: Vec<Block>,
}

pub struct EpubDoc {
    zip: ZipDoc,
    files: Vec<FileIr>,
    seg_index: Vec<(usize, usize)>,
}

impl EpubDoc {
    pub fn open(path: &Path) -> Result<Self> {
        let zip = ZipDoc::load(path)?;
        let content = spine_content_files(&zip)?;
        let mut files = Vec::with_capacity(content.len());
        for cpath in &content {
            let Some(idx) = zip.find(cpath) else { continue };
            let src = String::from_utf8_lossy(&zip.entries[idx].data);
            if let Ok(file_ir) = parse_xhtml(idx, &src) {
                files.push(file_ir);
            }
        }
        ensure!(
            !files.is_empty(),
            "EPUB spine contains no readable content documents"
        );
        let seg_index = files
            .iter()
            .enumerate()
            .flat_map(|(fi, f)| {
                f.blocks
                    .iter()
                    .enumerate()
                    .filter(|(_, b)| b.leaf)
                    .map(move |(bi, _)| (fi, bi))
            })
            .collect();
        Ok(Self {
            zip,
            files,
            seg_index,
        })
    }
}

fn build_style_events() -> Vec<Event<'static>> {
    let mut start = BytesStart::new("style");
    start.push_attribute(("type", "text/css"));
    vec![
        Event::Start(start),
        Event::Text(BytesText::from_escaped(STYLE_CSS).into_owned()),
        Event::End(BytesEnd::new("style")),
    ]
}

fn build_bilingual_events(tag: &str, translation: &str) -> Vec<Event<'static>> {
    let wt: &'static str = match tag {
        "dt" => "dt",
        "dd" => "dd",
        "span" => "span",
        _ => "p",
    };
    let mut start = BytesStart::new(wt);
    start.push_attribute(("class", "hy-zh"));
    let clean = strip_xml_forbidden(translation);
    vec![
        Event::Start(start),
        Event::Text(BytesText::new(&clean).into_owned()),
        Event::End(BytesEnd::new(wt)),
    ]
}

impl Document for EpubDoc {
    fn format_name(&self) -> &'static str {
        "epub"
    }

    fn segments(&self) -> Vec<Segment> {
        self.seg_index
            .iter()
            .enumerate()
            .map(|(id, &(f, b))| Segment {
                id,
                text: self.files[f].blocks[b].text.clone(),
            })
            .collect()
    }

    fn write(&mut self, trs: &[(SegmentId, String)], out: &Path, mode: OutputMode) -> Result<()> {
        let mut per_file: Vec<HashMap<usize, &str>> = vec![HashMap::new(); self.files.len()];
        for (id, tr) in trs {
            if let Some(&(f, b)) = self.seg_index.get(*id) {
                per_file[f].insert(b, tr.as_str());
            }
        }
        let mut overrides = HashMap::with_capacity(self.files.len());
        for (fi, file) in self.files.iter().enumerate() {
            let mut buf = Vec::new();
            if file.has_bom {
                buf.extend_from_slice("\u{FEFF}".as_bytes());
            }
            let mut writer = Writer::new(buf);

            match mode {
                OutputMode::Bilingual => {
                    let mut before: HashMap<usize, Vec<Event<'static>>> = HashMap::new();
                    let mut after: HashMap<usize, Vec<Event<'static>>> = HashMap::new();
                    if let Some(head_end) = file.head_end {
                        before
                            .entry(head_end)
                            .or_default()
                            .extend(build_style_events());
                    }
                    for (bi, b) in file.blocks.iter().enumerate().filter(|(_, b)| b.leaf) {
                        let Some(&tr) = per_file[fi].get(&bi) else {
                            continue;
                        };
                        if let Some(pos) = b.insert {
                            let evs = build_bilingual_events(&b.tag, tr);
                            match pos {
                                InsertPos::Before(idx) => {
                                    before.entry(idx).or_default().extend(evs)
                                }
                                InsertPos::After(idx) => after.entry(idx).or_default().extend(evs),
                            }
                        }
                    }
                    for (idx, ev) in file.events.iter().enumerate() {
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
                    for (bi, b) in file.blocks.iter().enumerate().filter(|(_, b)| b.leaf) {
                        let Some(&tr) = per_file[fi].get(&bi) else {
                            continue;
                        };
                        let weights: Vec<usize> = b.runs.iter().map(|r| r.weight).collect();
                        for (run, piece) in b.runs.iter().zip(distribute_graphemes(tr, &weights)) {
                            if run.weight == 0 {
                                continue;
                            }
                            run_repls.insert(run.start_idx, (run.end_idx, piece.to_owned()));
                        }
                    }
                    let mut idx = 0;
                    while idx < file.events.len() {
                        if let Some((end_idx, piece)) = run_repls.get(&idx) {
                            let clean = strip_xml_forbidden(piece);
                            if !clean.is_empty() {
                                writer.write_event(Event::Text(BytesText::new(&clean)))?;
                            }
                            idx = end_idx + 1;
                            continue;
                        }
                        writer.write_event(file.events[idx].borrow())?;
                        idx += 1;
                    }
                }
            }
            overrides.insert(file.entry_idx, writer.into_inner());
        }
        self.zip.write_with_overrides(out, true, &overrides)
    }
}

struct OpenBlock {
    block_idx: usize,
    tag: String,
    had_child_block: bool,
    pending_run_start: Option<usize>,
    pending_run_text: String,
}

impl OpenBlock {
    fn flush_run(&mut self, blocks: &mut [Block], last_idx: usize) {
        if let Some(start_idx) = self.pending_run_start.take() {
            let decoded = std::mem::take(&mut self.pending_run_text);
            let weight = if decoded.trim().is_empty() {
                0
            } else {
                decoded.graphemes(true).count()
            };
            blocks[self.block_idx].runs.push(TextRun {
                start_idx,
                end_idx: last_idx,
                weight,
            });
        }
    }
}

fn flush_mixed_leaf(frame: &mut OpenBlock, blocks: &mut Vec<Block>, insert_before_idx: usize) {
    if let Some(last_end) = blocks[frame.block_idx].runs.last().map(|r| r.end_idx) {
        frame.flush_run(blocks, last_end);
    }
    if blocks[frame.block_idx].text.trim().is_empty() {
        return;
    }
    let text = std::mem::take(&mut blocks[frame.block_idx].text);
    let runs = std::mem::take(&mut blocks[frame.block_idx].runs);
    blocks.push(Block {
        text,
        tag: "span".into(),
        leaf: true,
        insert: Some(InsertPos::Before(insert_before_idx)),
        runs,
    });
}

fn close_orphan(mut frame: OpenBlock, blocks: &mut Vec<Block>, insert_before_idx: usize) {
    if let Some(start) = frame.pending_run_start {
        let last = insert_before_idx.saturating_sub(1).max(start);
        frame.flush_run(blocks, last);
    }
    if blocks[frame.block_idx].text.trim().is_empty() {
        return;
    }
    if frame.had_child_block {
        let text = std::mem::take(&mut blocks[frame.block_idx].text);
        let runs = std::mem::take(&mut blocks[frame.block_idx].runs);
        blocks.push(Block {
            text,
            tag: "span".into(),
            leaf: true,
            insert: Some(InsertPos::Before(insert_before_idx)),
            runs,
        });
    } else {
        let b = &mut blocks[frame.block_idx];
        b.tag = "span".into();
        b.leaf = true;
        b.insert = Some(InsertPos::Before(insert_before_idx));
    }
}

fn parse_xhtml(entry_idx: usize, raw_html: &str) -> Result<FileIr> {
    let (has_bom, html) = match raw_html.strip_prefix('\u{FEFF}') {
        Some(stripped) => (true, stripped),
        None => (false, raw_html),
    };
    let mut reader = Reader::from_str(html);
    reader.config_mut().check_end_names = false;

    let mut events = Vec::new();
    let mut head_end = None;
    let mut blocks: Vec<Block> = Vec::new();
    let mut block_stack: Vec<OpenBlock> = Vec::new();
    let mut sup_stack: Vec<(String, usize)> = Vec::new();
    let mut body_depth: usize = 0;

    loop {
        let ev = reader.read_event().context("parse XHTML")?;
        if matches!(ev, Event::Eof) {
            break;
        }
        let ev_idx = events.len();
        match &ev {
            Event::Text(_) | Event::CData(_) | Event::GeneralRef(_) => {
                if body_depth > 0
                    && sup_stack.is_empty()
                    && let Some(top) = block_stack.last_mut()
                {
                    let piece = match &ev {
                        Event::Text(t) => t.xml10_content().into_owned(),
                        Event::CData(c) => c.xml10_content().into_owned(),
                        Event::GeneralRef(r) => decode_general_ref(r),
                        _ => unreachable!(),
                    };
                    if !piece.is_empty() {
                        blocks[top.block_idx].text.push_str(&piece);
                        if top.pending_run_start.is_none() {
                            top.pending_run_start = Some(ev_idx);
                        }
                        top.pending_run_text.push_str(&piece);
                    }
                }
            }
            _ => {
                // Any non-text event terminates a contiguous text run in the active block.
                if let Some(top) = block_stack.last_mut()
                    && top.pending_run_start.is_some()
                {
                    top.flush_run(&mut blocks, ev_idx.saturating_sub(1));
                }
                match &ev {
                    Event::Start(e) => {
                        let local = local_tag_name(e.name().as_ref());
                        if local == "body" {
                            body_depth += 1;
                        } else if local == "br" {
                            if body_depth > 0
                                && sup_stack.is_empty()
                                && let Some(top) = block_stack.last()
                            {
                                blocks[top.block_idx].text.push('\n');
                            }
                        } else if is_suppress_tag(&local) {
                            sup_stack.push((local, block_stack.len()));
                        } else if is_container_tag(&local) && body_depth > 0 && sup_stack.is_empty()
                        {
                            if let Some(parent) = block_stack.last_mut() {
                                parent.had_child_block = true;
                                flush_mixed_leaf(parent, &mut blocks, ev_idx);
                            }
                        } else if is_block_tag(&local) && body_depth > 0 && sup_stack.is_empty() {
                            // Implicitly close an unclosed `<p>` when another `<p>` starts.
                            if local == "p"
                                && block_stack.last().is_some_and(|top| top.tag == "p")
                                && let Some(prev_p) = block_stack.pop()
                            {
                                close_orphan(prev_p, &mut blocks, ev_idx);
                            }
                            if let Some(parent) = block_stack.last_mut() {
                                parent.had_child_block = true;
                                flush_mixed_leaf(parent, &mut blocks, ev_idx);
                            }
                            let block_idx = blocks.len();
                            blocks.push(Block {
                                text: String::new(),
                                tag: local.clone(),
                                leaf: false,
                                insert: None,
                                runs: Vec::new(),
                            });
                            block_stack.push(OpenBlock {
                                block_idx,
                                tag: local,
                                had_child_block: false,
                                pending_run_start: None,
                                pending_run_text: String::new(),
                            });
                        }
                    }
                    Event::Empty(e) => {
                        let local = local_tag_name(e.name().as_ref());
                        if local == "br"
                            && body_depth > 0
                            && sup_stack.is_empty()
                            && let Some(top) = block_stack.last()
                        {
                            blocks[top.block_idx].text.push('\n');
                        }
                    }
                    Event::End(e) => {
                        let local = local_tag_name(e.name().as_ref());
                        if local == "head" {
                            head_end = Some(ev_idx);
                        }
                        if is_suppress_tag(&local)
                            && let Some(pos) = sup_stack.iter().rposition(|(t, _)| *t == local)
                        {
                            sup_stack.truncate(pos);
                        } else if local == "body" {
                            while let Some(orphan) = block_stack.pop() {
                                close_orphan(orphan, &mut blocks, ev_idx);
                            }
                            body_depth = body_depth.saturating_sub(1);
                        } else if is_block_tag(&local)
                            && sup_stack.is_empty()
                            && let Some(pos) = block_stack.iter().rposition(|b| b.tag == local)
                        {
                            while block_stack.len() > pos + 1 {
                                if let Some(orphan) = block_stack.pop() {
                                    close_orphan(orphan, &mut blocks, ev_idx);
                                }
                            }
                            let frame = block_stack.pop().unwrap();
                            let new_depth = block_stack.len();
                            sup_stack.retain(|&(_, d)| d <= new_depth);
                            if !blocks[frame.block_idx].text.trim().is_empty() {
                                if !frame.had_child_block {
                                    let insert_inside =
                                        matches!(local.as_str(), "li" | "td" | "th" | "caption");
                                    let b = &mut blocks[frame.block_idx];
                                    b.leaf = true;
                                    b.insert = Some(if insert_inside {
                                        InsertPos::Before(ev_idx)
                                    } else {
                                        InsertPos::After(ev_idx)
                                    });
                                } else {
                                    let text = std::mem::take(&mut blocks[frame.block_idx].text);
                                    let runs = std::mem::take(&mut blocks[frame.block_idx].runs);
                                    blocks.push(Block {
                                        text,
                                        tag: "span".into(),
                                        leaf: true,
                                        insert: Some(InsertPos::Before(ev_idx)),
                                        runs,
                                    });
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        events.push(ev.into_owned());
    }

    let end_idx = events.len();
    while let Some(orphan) = block_stack.pop() {
        close_orphan(orphan, &mut blocks, end_idx);
    }

    Ok(FileIr {
        entry_idx,
        has_bom,
        events,
        head_end,
        blocks,
    })
}

fn spine_content_files(zip: &ZipDoc) -> Result<Vec<String>> {
    let container = zip
        .read_text("META-INF/container.xml")
        .context("EPUB missing META-INF/container.xml")?;
    let container_doc = roxmltree::Document::parse_with_options(
        &container,
        roxmltree::ParsingOptions {
            allow_dtd: true,
            ..Default::default()
        },
    )?;
    let raw_opf_path = container_doc
        .descendants()
        .find(|n| {
            n.has_tag_name("rootfile")
                && n.attribute("media-type") == Some("application/oebps-package+xml")
                && n.attribute("full-path").is_some()
        })
        .or_else(|| {
            container_doc
                .descendants()
                .find(|n| n.has_tag_name("rootfile") && n.attribute("full-path").is_some())
        })
        .and_then(|n| n.attribute("full-path"))
        .ok_or_else(|| anyhow!("container.xml has no rootfile/@full-path"))?;
    let opf_path = join_opf_path("", raw_opf_path);
    let opf_dir = opf_path.rsplit_once('/').map_or("", |(d, _)| d);
    let opf_xml = zip
        .read_text(&opf_path)
        .with_context(|| format!("read OPF {opf_path}"))?;
    let opf = roxmltree::Document::parse_with_options(
        &opf_xml,
        roxmltree::ParsingOptions {
            allow_dtd: true,
            ..Default::default()
        },
    )
    .context("parse OPF")?;
    let items: HashMap<&str, (&str, &str, &str)> = opf
        .descendants()
        .filter(|n| n.has_tag_name("item"))
        .filter_map(|n| {
            Some((
                n.attribute("id")?,
                (
                    n.attribute("href").unwrap_or(""),
                    n.attribute("media-type").unwrap_or(""),
                    n.attribute("properties").unwrap_or(""),
                ),
            ))
        })
        .collect();
    let (mut seen, mut res) = (HashSet::new(), Vec::new());
    for n in opf.descendants().filter(|n| n.has_tag_name("itemref")) {
        let Some(&(href, mt, props)) = n.attribute("idref").and_then(|id| items.get(id)) else {
            continue;
        };
        if mt == "application/xhtml+xml" && !props.split_whitespace().any(|p| p == "nav") {
            let p = join_opf_path(opf_dir, href);
            if seen.insert(p.clone()) {
                res.push(p);
            }
        }
    }
    ensure!(
        !res.is_empty(),
        "OPF spine yielded no xhtml content items; check {opf_path}"
    );
    Ok(res)
}

fn join_opf_path(dir: &str, href: &str) -> String {
    let path = href.split(['#', '?']).next().unwrap_or(href);
    let dec = percent_encoding::percent_decode_str(path)
        .decode_utf8_lossy()
        .replace('\\', "/");
    let mut parts = Vec::new();
    let iter: Box<dyn Iterator<Item = &str>> = if let Some(abs) = dec.strip_prefix('/') {
        Box::new(abs.split('/'))
    } else {
        Box::new(dir.split('/').chain(dec.split('/')))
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use zip::{CompressionMethod, ZipWriter, write::SimpleFileOptions};

    #[test]
    fn epub_bilingual_and_replace_preserve_markup_and_mimetype() {
        assert_eq!(join_opf_path("OEBPS", "../ch%201.xhtml#p1"), "ch 1.xhtml");
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("book.epub");
        let mut zw = ZipWriter::new(std::fs::File::create(&src).unwrap());
        zw.start_file(
            "mimetype",
            SimpleFileOptions::default().compression_method(CompressionMethod::Stored),
        )
        .unwrap();
        zw.write_all(b"application/epub+zip").unwrap();
        for (name, body) in [
            (
                "META-INF/container.xml",
                r#"<container><rootfiles><rootfile full-path="OEBPS/content.opf"/></rootfiles></container>"#,
            ),
            (
                "OEBPS/content.opf",
                r#"<package><manifest><item id="c1" href="ch1.xhtml" media-type="application/xhtml+xml"/></manifest><spine><itemref idref="c1"/></spine></package>"#,
            ),
            (
                "OEBPS/ch1.xhtml",
                r#"<html><head><title>T</title></head><body><p>Hello <em>world</em>!</p><pre>code</pre></body></html>"#,
            ),
        ] {
            zw.start_file(name, SimpleFileOptions::default()).unwrap();
            zw.write_all(body.as_bytes()).unwrap();
        }
        zw.finish().unwrap();
        for mode in [OutputMode::Bilingual, OutputMode::Replace] {
            let out = dir.path().join(format!("{mode:?}.epub"));
            let mut doc = EpubDoc::open(&src).unwrap();
            assert_eq!(doc.segments()[0].text, "Hello world!");
            doc.write(&[(0, "你好世界".into())], &out, mode).unwrap();
            let oz = ZipDoc::load(&out).unwrap();
            assert_eq!(oz.entries[0].name, "mimetype");
            let html = oz.read_text("OEBPS/ch1.xhtml").unwrap();
            assert!(
                roxmltree::Document::parse(&html).is_ok(),
                "invalid xml: {html}"
            );
            assert!(html.contains("<pre>code</pre>"));
            if mode == OutputMode::Bilingual {
                assert!(
                    html.contains(".hy-zh") && html.contains("<p class=\"hy-zh\">你好世界</p>")
                );
            } else {
                assert!(html.contains("<em>") && !html.contains("Hello") && html.contains("你好"));
            }
        }

        // Self-closing XHTML tags (<title/>, <code/>, <p/>, <svg/>) and mixed-content <li>.
        let file = parse_xhtml(
            0,
            r#"<html><head><title/></head><body><svg width="10" height="10"/><code/><p/><p>After self-closing</p><li>Chapter 1<ol><li>Section 1.1</li></ol></li></body></html>"#,
        )
        .unwrap();
        assert!(file.head_end.is_some());
        let leaves: Vec<&str> = file
            .blocks
            .iter()
            .filter(|b| b.leaf)
            .map(|b| b.text.as_str())
            .collect();
        assert_eq!(
            leaves,
            vec!["After self-closing", "Chapter 1", "Section 1.1"]
        );

        // Calling write() twice on the same EpubDoc must be pure and idempotent.
        let mut reuse = EpubDoc::open(&src).unwrap();
        let out1 = dir.path().join("reuse-bi.epub");
        let out2 = dir.path().join("reuse-rep.epub");
        reuse
            .write(&[(0, "你好世界".into())], &out1, OutputMode::Bilingual)
            .unwrap();
        reuse
            .write(&[(0, "你好世界".into())], &out2, OutputMode::Replace)
            .unwrap();
        let html2 = ZipDoc::load(&out2)
            .unwrap()
            .read_text("OEBPS/ch1.xhtml")
            .unwrap();
        assert!(html2.contains("你好") && !html2.contains("Hello") && !html2.contains(".hy-zh"));

        // Mismatched tags, inline <code>, &nbsp; spacers, tables, <div>, CDATA, </script > whitespace, and <a> inside mixed <li>.
        let edge_html = concat!(
            r#"<html><head><script >var x = 1;</script ><title/></head><body>"#,
            r#"<p>&nbsp;</p><p>&#160;</p>"#,
            r#"<p>Call <code>foo()</code> now.</p>"#,
            r#"<blockquote><p>Unclosed</blockquote><p>After mismatch</p>"#,
            r#"<table><tr><td>Cell text</td></tr></table><div>Div paragraph</div>"#,
            r#"<p><![CDATA[A & B]]></p>"#,
            r#"<ol><li><a href="c1.xhtml">Chapter 1</a><ol><li>Sub item</li></ol></li></ol>"#,
            r#"</body></html>"#
        );
        let edge_file = parse_xhtml(0, edge_html).unwrap();
        let edge_leaves: Vec<&str> = edge_file
            .blocks
            .iter()
            .filter(|b| b.leaf)
            .map(|b| b.text.as_str())
            .collect();
        assert_eq!(
            edge_leaves,
            vec![
                "Call foo() now.",
                "Unclosed",
                "After mismatch",
                "Cell text",
                "Div paragraph",
                "A & B",
                "Chapter 1",
                "Sub item",
            ]
        );
        // Mixed-content <li><a ...>Chapter 1</a><ol> must place bilingual span right before <ol> (outside </a>).
        let ch1 = edge_file
            .blocks
            .iter()
            .find(|b| b.leaf && b.text == "Chapter 1")
            .unwrap();
        let InsertPos::Before(ch1_idx) = ch1.insert.unwrap() else {
            panic!("expected InsertPos::Before for mixed-content <li>");
        };
        assert!(matches!(
            &edge_file.events[ch1_idx],
            Event::Start(e) if local_tag_name(e.name().as_ref()) == "ol"
        ));

        // Unclosed block elements at EOF and mixed-content container reading order.
        let unclosed_file = parse_xhtml(0, "<html><body><p>Para 1<p>Para 2</body></html>").unwrap();
        let unclosed_leaves: Vec<&str> = unclosed_file
            .blocks
            .iter()
            .filter(|b| b.leaf)
            .map(|b| b.text.as_str())
            .collect();
        assert_eq!(unclosed_leaves, vec!["Para 1", "Para 2"]);

        let mixed_file = parse_xhtml(
            0,
            "<html><body><div>Intro<p>Body</p>Outro</div></body></html>",
        )
        .unwrap();
        let mixed_leaves: Vec<&str> = mixed_file
            .blocks
            .iter()
            .filter(|b| b.leaf)
            .map(|b| b.text.as_str())
            .collect();
        assert_eq!(mixed_leaves, vec!["Intro", "Body", "Outro"]);

        // Leading `/` in OPF manifest href resolves from archive root.
        assert_eq!(
            join_opf_path("OEBPS", "/OEBPS/ch1.xhtml"),
            "OEBPS/ch1.xhtml"
        );
        assert_eq!(
            join_opf_path("OEBPS", "ch%201.xhtml#top"),
            "OEBPS/ch 1.xhtml"
        );

        // Namespace-prefixed MathML/SVG are suppressed and prefixed XHTML blocks are extracted.
        let ns_html = concat!(
            r#"<xhtml:html xmlns:xhtml="http://www.w3.org/1999/xhtml" xmlns:m="http://www.w3.org/1998/Math/MathML" xmlns:svg="http://www.w3.org/2000/svg">"#,
            r#"<xhtml:head><xhtml:title>T</xhtml:title></xhtml:head><xhtml:body>"#,
            r#"<xhtml:p>Formula <m:math><m:mi>x</m:mi><m:mo>+</m:mo><m:mn>1</m:mn></m:math> end.</xhtml:p>"#,
            r#"<xhtml:p>Figure <svg:svg><svg:text>Label</svg:text></svg:svg> caption.</xhtml:p>"#,
            r#"</xhtml:body></xhtml:html>"#
        );
        let ns_file = parse_xhtml(0, ns_html).unwrap();
        assert!(ns_file.head_end.is_some());
        let ns_leaves: Vec<&str> = ns_file
            .blocks
            .iter()
            .filter(|b| b.leaf)
            .map(|b| b.text.as_str())
            .collect();
        assert_eq!(ns_leaves, vec!["Formula  end.", "Figure  caption."]);

        // Replace mode preserves inter-element spaces and does not count CDATA delimiters in weights.
        let ws_src = dir.path().join("ws.epub");
        let mut zw2 = ZipWriter::new(std::fs::File::create(&ws_src).unwrap());
        for (name, body) in [
            (
                "META-INF/container.xml",
                r#"<container><rootfiles><rootfile full-path="OEBPS/content.opf"/></rootfiles></container>"#,
            ),
            (
                "OEBPS/content.opf",
                r#"<package><manifest><item id="c1" href="ch1.xhtml" media-type="application/xhtml+xml"/></manifest><spine><itemref idref="c1"/></spine></package>"#,
            ),
            (
                "OEBPS/ch1.xhtml",
                r#"<html><body><p><b>Hello</b> <i>world</i></p><p><![CDATA[Hi]]> <em>there</em></p></body></html>"#,
            ),
        ] {
            zw2.start_file(name, SimpleFileOptions::default()).unwrap();
            zw2.write_all(body.as_bytes()).unwrap();
        }
        zw2.finish().unwrap();
        let ws_out = dir.path().join("ws-rep.epub");
        let mut ws_doc = EpubDoc::open(&ws_src).unwrap();
        ws_doc
            .write(
                &[(0, "你好世界".into()), (1, "嗨，那里".into())],
                &ws_out,
                OutputMode::Replace,
            )
            .unwrap();
        let ws_html = ZipDoc::load(&ws_out)
            .unwrap()
            .read_text("OEBPS/ch1.xhtml")
            .unwrap();
        assert!(
            roxmltree::Document::parse(&ws_html).is_ok(),
            "invalid xml: {ws_html}"
        );
        assert!(ws_html.contains("</b> <i>"), "ws_html={ws_html}");
        assert!(
            ws_html.contains("<em>") && !ws_html.contains("<em></em>"),
            "ws_html={ws_html}"
        );
    }
}
