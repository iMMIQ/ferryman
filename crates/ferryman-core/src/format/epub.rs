//! EPUB backend: OPF spine resolution + single-pass lol_html extraction & byte-range rewriting.

use crate::archive::ZipDoc;
use crate::format::{
    Document, OutputMode, Segment, SegmentId, apply_edits, distribute_graphemes, xml_escape,
};
use anyhow::{Context, Result, anyhow, ensure};
use lol_html::{HtmlRewriter, Settings, doc_text, element, end_tag};
use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::path::Path;
use std::rc::Rc;
use unicode_segmentation::UnicodeSegmentation;

const STYLE_HTML: &str = "<style type=\"text/css\">.hy-zh{display:block;margin:.4em 0 .9em;\
    padding:.15em 0 .15em .7em;border-left:2px solid #8aa;color:#3a3a3a;font-size:.96em;\
    line-height:1.5;}</style>";

fn local_tag_name(tag: &str) -> &str {
    tag.rsplit(':').next().unwrap_or(tag)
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

fn decode_source_range(raw: &str) -> Cow<'_, str> {
    if let Some(inner) = raw
        .strip_prefix("<![CDATA[")
        .and_then(|s| s.strip_suffix("]]>"))
    {
        Cow::Borrowed(inner)
    } else {
        html_escape::decode_html_entities(raw)
    }
}

struct Block {
    text: String,
    tag: String,
    leaf: bool,
    end: Option<usize>,
    ranges: Vec<Range<usize>>,
}
struct FileIr {
    entry_idx: usize,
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
            if let Ok((head_end, blocks)) = extract_html(&src) {
                files.push(FileIr {
                    entry_idx: idx,
                    head_end,
                    blocks,
                });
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
            let src = String::from_utf8_lossy(&self.zip.entries[file.entry_idx].data).into_owned();
            let mut edits = Vec::new();
            if mode == OutputMode::Bilingual
                && let Some(p) = file.head_end
            {
                edits.push((p..p, STYLE_HTML.into()));
            }
            for (bi, b) in file.blocks.iter().enumerate().filter(|(_, b)| b.leaf) {
                let Some(&tr) = per_file[fi].get(&bi) else {
                    continue;
                };
                if mode == OutputMode::Bilingual {
                    if let Some(p) = b.end {
                        let wt = match b.tag.as_str() {
                            "dt" | "dd" | "span" => b.tag.as_str(),
                            _ => "p",
                        };
                        edits.push((
                            p..p,
                            format!("<{wt} class=\"hy-zh\">{}</{wt}>", xml_escape(tr)),
                        ));
                    }
                } else {
                    let weights: Vec<usize> = b
                        .ranges
                        .iter()
                        .map(|r| {
                            let d = decode_source_range(&src[r.clone()]);
                            if d.trim().is_empty() {
                                0
                            } else {
                                d.graphemes(true).count()
                            }
                        })
                        .collect();
                    for ((r, &w), s) in b
                        .ranges
                        .iter()
                        .zip(&weights)
                        .zip(distribute_graphemes(tr, &weights))
                    {
                        if w == 0 {
                            continue;
                        }
                        edits.push((r.clone(), xml_escape(s)));
                    }
                }
            }
            overrides.insert(file.entry_idx, apply_edits(&src, edits).into_bytes());
        }
        self.zip.write_with_overrides(out, true, &overrides)
    }
}

fn is_html_void_tag(tag: &str) -> bool {
    matches!(
        tag,
        "area"
            | "base"
            | "br"
            | "col"
            | "embed"
            | "hr"
            | "img"
            | "input"
            | "link"
            | "meta"
            | "param"
            | "source"
            | "track"
            | "wbr"
    )
}

fn find_ascii_ci(haystack: &[u8], needle_lower: &[u8]) -> Option<usize> {
    if needle_lower.is_empty() || haystack.len() < needle_lower.len() {
        return None;
    }
    haystack.windows(needle_lower.len()).position(|w| {
        w.iter()
            .zip(needle_lower)
            .all(|(a, b)| a.to_ascii_lowercase() == *b)
    })
}

fn find_closing_raw_tag(bytes: &[u8], tag_lower: &str) -> Option<usize> {
    let prefix = format!("</{tag_lower}");
    let prefix_bytes = prefix.as_bytes();
    let mut offset = 0;
    while let Some(rel) = find_ascii_ci(&bytes[offset..], prefix_bytes) {
        let mut j = offset + rel + prefix_bytes.len();
        while j < bytes.len() && bytes[j].is_ascii_whitespace() {
            j += 1;
        }
        if j < bytes.len() && bytes[j] == b'>' {
            return Some(j + 1);
        }
        offset = offset + rel + 2;
    }
    None
}

fn is_blank_html_text(raw: &str) -> bool {
    html_escape::decode_html_entities(raw).trim().is_empty()
}

fn advance_past_inline_close_tags(html: &str, mut pos: usize) -> usize {
    let bytes = html.as_bytes();
    loop {
        let rest = &bytes[pos..];
        let ws = rest.iter().take_while(|b| b.is_ascii_whitespace()).count();
        let after_ws = &bytes[pos + ws..];
        if !after_ws.starts_with(b"</") {
            break;
        }
        let name_start = pos + ws + 2;
        let mut name_end = name_start;
        while name_end < bytes.len()
            && (bytes[name_end].is_ascii_alphanumeric()
                || matches!(bytes[name_end], b'-' | b':' | b'_'))
        {
            name_end += 1;
        }
        let tag = html[name_start..name_end].to_ascii_lowercase();
        if !matches!(
            local_tag_name(&tag),
            "a" | "abbr"
                | "b"
                | "bdi"
                | "bdo"
                | "cite"
                | "code"
                | "data"
                | "del"
                | "dfn"
                | "em"
                | "i"
                | "ins"
                | "kbd"
                | "mark"
                | "q"
                | "rb"
                | "rp"
                | "rt"
                | "rtc"
                | "ruby"
                | "s"
                | "samp"
                | "small"
                | "span"
                | "strong"
                | "sub"
                | "sup"
                | "time"
                | "u"
                | "var"
        ) {
            break;
        }
        let mut j = name_end;
        while j < bytes.len() && bytes[j].is_ascii_whitespace() {
            j += 1;
        }
        if j < bytes.len() && bytes[j] == b'>' {
            pos = j + 1;
        } else {
            break;
        }
    }
    pos
}

/// Replaces XHTML self-closing non-void tags (`<title/>`, `<p/>`, `<code/>`, etc.) with `<!---->`
/// and unwraps `<![CDATA[...]]>` into escaped text so the HTML5 parser preserves XHTML text and
/// never enters broken rawtext/RCDATA states, while returning a monotonic `(sanitized_pos, orig_pos)`
/// map to recover exact source byte offsets.
fn neutralize_xhtml_self_closing(html: &str) -> (String, Vec<(usize, usize)>) {
    let bytes = html.as_bytes();
    let mut out = String::with_capacity(html.len());
    let mut map = vec![(0usize, 0usize)];
    let (mut i, mut last_copy) = (0usize, 0usize);

    while i < bytes.len() {
        if bytes[i] != b'<' {
            i += 1;
            continue;
        }
        if bytes[i..].starts_with(b"<!--") {
            i = match find_ascii_ci(&bytes[i + 4..], b"-->") {
                Some(rel) => i + 4 + rel + 3,
                None => bytes.len(),
            };
            continue;
        }
        if bytes[i..].starts_with(b"<![CDATA[") {
            if let Some(rel) = find_ascii_ci(&bytes[i + 9..], b"]]>") {
                let cdata_end = i + 9 + rel + 3;
                let inner = &html[i + 9..i + 9 + rel];
                out.push_str(&html[last_copy..i]);
                map.push((out.len(), i));
                out.push_str(&xml_escape(inner));
                map.push((out.len(), cdata_end));
                last_copy = cdata_end;
                i = cdata_end;
            } else {
                i = bytes.len();
            }
            continue;
        }
        if bytes[i..].starts_with(b"<?") {
            i = match find_ascii_ci(&bytes[i + 2..], b"?>") {
                Some(rel) => i + 2 + rel + 2,
                None => bytes.len(),
            };
            continue;
        }
        let name_start = i + 1;
        if name_start >= bytes.len() || !bytes[name_start].is_ascii_alphabetic() {
            i += 1;
            continue;
        }
        let mut name_end = name_start;
        while name_end < bytes.len()
            && (bytes[name_end].is_ascii_alphanumeric()
                || matches!(bytes[name_end], b'-' | b':' | b'_'))
        {
            name_end += 1;
        }
        let tag_lower = html[name_start..name_end].to_ascii_lowercase();
        let (mut j, mut quote) = (name_end, None::<u8>);
        while j < bytes.len() {
            match (quote, bytes[j]) {
                (Some(q), b) if b == q => quote = None,
                (None, b'"' | b'\'') => quote = Some(bytes[j]),
                (None, b'>') => break,
                _ => {}
            }
            j += 1;
        }
        if j >= bytes.len() {
            break;
        }
        let tag_end = j + 1;
        let mut prev = j;
        while prev > name_end && bytes[prev - 1].is_ascii_whitespace() {
            prev -= 1;
        }
        let self_closing = prev > name_end && bytes[prev - 1] == b'/';
        let local_lower = local_tag_name(&tag_lower);
        if self_closing && !is_html_void_tag(local_lower) {
            out.push_str(&html[last_copy..i]);
            out.push_str("<!---->");
            map.push((out.len(), tag_end));
            last_copy = tag_end;
            i = tag_end;
        } else if !self_closing && matches!(local_lower, "script" | "style") {
            i = match find_closing_raw_tag(&bytes[tag_end..], &tag_lower) {
                Some(rel_end) => tag_end + rel_end,
                None => bytes.len(),
            };
        } else {
            i = tag_end;
        }
    }
    out.push_str(&html[last_copy..]);
    (out, map)
}

fn map_offset(map: &[(usize, usize)], pos: usize) -> usize {
    let idx = map.partition_point(|&(s, _)| s <= pos).saturating_sub(1);
    let (s_base, o_base) = map[idx];
    let mapped = o_base + (pos - s_base);
    if let Some(&(_, next_o)) = map.get(idx + 1) {
        mapped.min(next_o)
    } else {
        mapped
    }
}

fn extract_html(html: &str) -> Result<(Option<usize>, Vec<Block>)> {
    let (sanitized, offsets) = neutralize_xhtml_self_closing(html);
    let offsets = Rc::new(offsets);
    let html_rc = Rc::new(html.to_string());
    #[derive(Default)]
    struct St {
        head_end: Option<usize>,
        blocks: Vec<Block>,
        stack: Vec<(usize, bool)>,
        sup_stack: Vec<(usize, usize)>,
        next_sup_id: usize,
        body_depth: usize,
    }
    let st = Rc::new(RefCell::new(St::default()));
    let (se, stext) = (st.clone(), st.clone());
    let (oe, otext) = (offsets.clone(), offsets);
    let he = html_rc;
    let cfg = Settings::new()
        .append_element_content_handler(element!("*", move |el| {
            let tag_name = el.tag_name();
            let local = local_tag_name(&tag_name).to_ascii_lowercase();
            if local == "head" {
                let s = se.clone();
                let o = oe.clone();
                let _ = el.on_end_tag(end_tag!(move |end| {
                    s.borrow_mut().head_end =
                        Some(map_offset(&o, end.source_location().bytes().start));
                    Ok(())
                }));
            }
            if local == "body" && el.can_have_content() {
                se.borrow_mut().body_depth += 1;
                let s = se.clone();
                let _ = el.on_end_tag(end_tag!(move |_| {
                    let mut st = s.borrow_mut();
                    st.body_depth = st.body_depth.saturating_sub(1);
                    Ok(())
                }));
                return Ok(());
            }
            if local == "br" {
                let mut s = se.borrow_mut();
                if s.sup_stack.is_empty()
                    && let Some(&(id, _)) = s.stack.last()
                {
                    s.blocks[id].text.push('\n');
                }
                return Ok(());
            }
            if is_suppress_tag(&local) {
                if el.can_have_content() {
                    let s = se.clone();
                    let sup_id = {
                        let mut st = se.borrow_mut();
                        let id = st.next_sup_id;
                        st.next_sup_id += 1;
                        id
                    };
                    if el
                        .on_end_tag(end_tag!(move |_| {
                            let mut st = s.borrow_mut();
                            if let Some(pos) =
                                st.sup_stack.iter().rposition(|&(id, _)| id == sup_id)
                            {
                                st.sup_stack.truncate(pos);
                            }
                            Ok(())
                        }))
                        .is_ok()
                    {
                        let mut st = se.borrow_mut();
                        let depth = st.stack.len();
                        st.sup_stack.push((sup_id, depth));
                    }
                }
                return Ok(());
            }
            if is_block_tag(&local) {
                if !el.can_have_content() {
                    return Ok(());
                }
                let mut s = se.borrow_mut();
                if !s.sup_stack.is_empty() {
                    return Ok(());
                }
                if let Some(top) = s.stack.last_mut() {
                    let parent_id = top.0;
                    top.1 = true;
                    if !is_blank_html_text(&s.blocks[parent_id].text)
                        && let Some(last_end) = s.blocks[parent_id].ranges.last().map(|r| r.end)
                    {
                        let text = std::mem::take(&mut s.blocks[parent_id].text);
                        let ranges = std::mem::take(&mut s.blocks[parent_id].ranges);
                        let insert_end = advance_past_inline_close_tags(&he, last_end);
                        s.blocks.push(Block {
                            text,
                            tag: "span".into(),
                            leaf: true,
                            end: Some(insert_end),
                            ranges,
                        });
                    }
                }
                let el_id = s.blocks.len();
                let insert_inside = matches!(local.as_str(), "li" | "td" | "th" | "caption");
                s.blocks.push(Block {
                    text: String::new(),
                    tag: local,
                    leaf: false,
                    end: None,
                    ranges: Vec::new(),
                });
                s.stack.push((el_id, false));
                let sb = se.clone();
                let ob = oe.clone();
                let hb = he.clone();
                let _ = el.on_end_tag(end_tag!(move |end| {
                    let mut s = sb.borrow_mut();
                    let Some(pos) = s.stack.iter().rposition(|&(sid, _)| sid == el_id) else {
                        return Ok(());
                    };
                    while s.stack.len() > pos + 1 {
                        if let Some((orphan_id, orphan_nested)) = s.stack.pop()
                            && !is_blank_html_text(&s.blocks[orphan_id].text)
                            && let Some(last_end) = s.blocks[orphan_id].ranges.last().map(|r| r.end)
                        {
                            let insert_end = advance_past_inline_close_tags(&hb, last_end);
                            if orphan_nested {
                                let text = std::mem::take(&mut s.blocks[orphan_id].text);
                                let ranges = std::mem::take(&mut s.blocks[orphan_id].ranges);
                                s.blocks.push(Block {
                                    text,
                                    tag: "span".into(),
                                    leaf: true,
                                    end: Some(insert_end),
                                    ranges,
                                });
                            } else {
                                s.blocks[orphan_id].tag = "span".into();
                                s.blocks[orphan_id].leaf = true;
                                s.blocks[orphan_id].end = Some(insert_end);
                            }
                        }
                    }
                    let (id, nested) = s.stack.pop().unwrap();
                    let new_depth = s.stack.len();
                    s.sup_stack.retain(|&(_, d)| d <= new_depth);
                    if !is_blank_html_text(&s.blocks[id].text) {
                        if !nested {
                            s.blocks[id].leaf = true;
                            let loc = end.source_location().bytes();
                            let pos = if insert_inside { loc.start } else { loc.end };
                            s.blocks[id].end = Some(map_offset(&ob, pos));
                        } else if let Some(last_end) = s.blocks[id].ranges.last().map(|r| r.end) {
                            let text = std::mem::take(&mut s.blocks[id].text);
                            let ranges = std::mem::take(&mut s.blocks[id].ranges);
                            let insert_end = advance_past_inline_close_tags(&hb, last_end);
                            s.blocks.push(Block {
                                text,
                                tag: "span".into(),
                                leaf: true,
                                end: Some(insert_end),
                                ranges,
                            });
                        }
                    }
                    Ok(())
                }));
            }
            Ok(())
        }))
        .append_document_content_handler(doc_text!(move |tc| {
            let mut s = stext.borrow_mut();
            if s.body_depth == 0 || !s.sup_stack.is_empty() {
                return Ok(());
            }
            if let Some(&(id, _)) = s.stack.last() {
                s.blocks[id].text.push_str(tc.as_str());
                let raw_r = tc.source_location().bytes();
                let r = map_offset(&otext, raw_r.start)..map_offset(&otext, raw_r.end);
                if !r.is_empty() {
                    let rs = &mut s.blocks[id].ranges;
                    if let Some(last) = rs.last_mut().filter(|l| l.end == r.start) {
                        last.end = r.end;
                    } else {
                        rs.push(r);
                    }
                }
            }
            Ok(())
        }));
    let mut rw = HtmlRewriter::new(cfg, |_: &[u8]| {});
    rw.write(sanitized.as_bytes())?;
    rw.end()?;
    let mut state = Rc::try_unwrap(st).ok().unwrap().into_inner();
    while let Some((orphan_id, orphan_nested)) = state.stack.pop() {
        if !is_blank_html_text(&state.blocks[orphan_id].text)
            && let Some(last_end) = state.blocks[orphan_id].ranges.last().map(|r| r.end)
        {
            let insert_end = advance_past_inline_close_tags(html, last_end);
            if orphan_nested {
                let text = std::mem::take(&mut state.blocks[orphan_id].text);
                let ranges = std::mem::take(&mut state.blocks[orphan_id].ranges);
                state.blocks.push(Block {
                    text,
                    tag: "span".into(),
                    leaf: true,
                    end: Some(insert_end),
                    ranges,
                });
            } else {
                state.blocks[orphan_id].tag = "span".into();
                state.blocks[orphan_id].leaf = true;
                state.blocks[orphan_id].end = Some(insert_end);
            }
        }
    }
    for b in &mut state.blocks {
        b.text = html_escape::decode_html_entities(&b.text).into_owned();
        if b.text.trim().is_empty() {
            b.leaf = false;
        }
    }
    Ok((state.head_end, state.blocks))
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
        let (head_end, blocks) = extract_html(
            r#"<html><head><title/></head><body><svg width="10" height="10"/><code/><p/><p>After self-closing</p><li>Chapter 1<ol><li>Section 1.1</li></ol></li></body></html>"#,
        )
        .unwrap();
        assert!(head_end.is_some());
        let leaves: Vec<&str> = blocks
            .iter()
            .filter(|b| b.leaf)
            .map(|b| b.text.as_str())
            .collect();
        assert_eq!(
            leaves,
            vec!["After self-closing", "Chapter 1", "Section 1.1"]
        );

        // Calling write() twice on the same EpubDoc must not corrupt stored byte offsets.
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
        let (_, edge_blocks) = extract_html(edge_html).unwrap();
        let edge_leaves: Vec<&str> = edge_blocks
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
        // Mixed-content <li><a ...>Chapter 1</a><ol> must place bilingual span outside </a>.
        let ch1 = edge_blocks
            .iter()
            .find(|b| b.leaf && b.text == "Chapter 1")
            .unwrap();
        let ch1_end = ch1.end.unwrap();
        assert!(edge_html[ch1_end..].starts_with("<ol>"));

        // Unclosed block elements at EOF and mixed-content container reading order.
        let unclosed_html = "<html><body><p>Para 1<p>Para 2</body></html>";
        let (_, unclosed_blocks) = extract_html(unclosed_html).unwrap();
        let unclosed_leaves: Vec<&str> = unclosed_blocks
            .iter()
            .filter(|b| b.leaf)
            .map(|b| b.text.as_str())
            .collect();
        assert_eq!(unclosed_leaves, vec!["Para 1", "Para 2"]);

        let mixed_html = "<html><body><div>Intro<p>Body</p>Outro</div></body></html>";
        let (_, mixed_blocks) = extract_html(mixed_html).unwrap();
        let mixed_leaves: Vec<&str> = mixed_blocks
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
        let (ns_head, ns_blocks) = extract_html(ns_html).unwrap();
        assert!(ns_head.is_some());
        let ns_leaves: Vec<&str> = ns_blocks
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
        assert!(ws_html.contains("</b> <i>"), "ws_html={ws_html}");
        assert!(
            ws_html.contains("<em>") && !ws_html.contains("<em></em>"),
            "ws_html={ws_html}"
        );
    }
}
