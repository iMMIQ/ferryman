//! EPUB backend: OPF spine resolution + single-pass lol_html extraction & byte-range rewriting.

use crate::archive::ZipDoc;
use crate::format::{
    Document, OutputMode, Segment, SegmentId, apply_edits, distribute_graphemes, xml_escape,
};
use anyhow::{Context, Result, anyhow, ensure};
use lol_html::{HtmlRewriter, Settings, element, end_tag, text};
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::path::Path;
use std::rc::Rc;
use unicode_segmentation::UnicodeSegmentation;

const STYLE_HTML: &str = "<style type=\"text/css\">.hy-zh{display:block;margin:.4em 0 .9em;\
    padding:.15em 0 .15em .7em;border-left:2px solid #8aa;color:#3a3a3a;font-size:.96em;\
    line-height:1.5;}</style>";
const BLOCK_SEL: &str = "p, h1, h2, h3, h4, h5, h6, li, blockquote, figcaption, dt, dd";
const SUPPRESS_SEL: &str = "head, title, script, style, pre, code, nav, textarea, svg";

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
                            "li" | "dt" | "dd" | "span" => b.tag.as_str(),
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
                            let d = html_escape::decode_html_entities(&src[r.clone()]);
                            if d.trim().is_empty() {
                                0
                            } else {
                                d.graphemes(true).count()
                            }
                        })
                        .collect();
                    for (r, s) in b.ranges.iter().zip(distribute_graphemes(tr, &weights)) {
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

/// Replaces XHTML self-closing non-void tags (`<title/>`, `<p/>`, `<code/>`, etc.) with `<!---->`
/// so the HTML5 parser does not enter rawtext/RCDATA mode or leave unclosed tags on the stack,
/// while returning a monotonic `(sanitized_pos, orig_pos)` map to recover exact source byte offsets.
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
            i = match find_ascii_ci(&bytes[i + 9..], b"]]>") {
                Some(rel) => i + 9 + rel + 3,
                None => bytes.len(),
            };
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
        if self_closing && !is_html_void_tag(&tag_lower) {
            out.push_str(&html[last_copy..i]);
            out.push_str("<!---->");
            map.push((out.len(), tag_end));
            last_copy = tag_end;
            i = tag_end;
        } else if !self_closing && matches!(tag_lower.as_str(), "script" | "style") {
            let close = format!("</{tag_lower}>");
            i = match find_ascii_ci(&bytes[tag_end..], close.as_bytes()) {
                Some(rel) => tag_end + rel + close.len(),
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
    o_base + (pos - s_base)
}

fn extract_html(html: &str) -> Result<(Option<usize>, Vec<Block>)> {
    let (sanitized, offsets) = neutralize_xhtml_self_closing(html);
    let offsets = Rc::new(offsets);
    #[derive(Default)]
    struct St {
        head_end: Option<usize>,
        blocks: Vec<Block>,
        stack: Vec<(usize, bool)>,
        sup: i32,
    }
    let st = Rc::new(RefCell::new(St::default()));
    let (s1, s2, s3, s4, s5) = (st.clone(), st.clone(), st.clone(), st.clone(), st.clone());
    let (o2, o4, o5) = (offsets.clone(), offsets.clone(), offsets);
    let handlers = vec![
        element!(SUPPRESS_SEL, move |el| {
            if el.can_have_content() {
                let s = s1.clone();
                if el
                    .on_end_tag(end_tag!(move |_| {
                        let mut st = s.borrow_mut();
                        st.sup = st.sup.saturating_sub(1);
                        Ok(())
                    }))
                    .is_ok()
                {
                    s1.borrow_mut().sup += 1;
                }
            }
            Ok(())
        }),
        element!(BLOCK_SEL, move |el| {
            if !el.can_have_content() {
                return Ok(());
            }
            let mut s = s2.borrow_mut();
            if s.sup > 0 {
                return Ok(());
            }
            if let Some(top) = s.stack.last_mut() {
                let parent_id = top.0;
                top.1 = true;
                if !s.blocks[parent_id].text.trim().is_empty()
                    && let Some(last_end) = s.blocks[parent_id].ranges.last().map(|r| r.end)
                {
                    let text = std::mem::take(&mut s.blocks[parent_id].text);
                    let ranges = std::mem::take(&mut s.blocks[parent_id].ranges);
                    s.blocks.push(Block {
                        text,
                        tag: "span".into(),
                        leaf: true,
                        end: Some(last_end),
                        ranges,
                    });
                }
            }
            let id = s.blocks.len();
            s.blocks.push(Block {
                text: String::new(),
                tag: el.tag_name(),
                leaf: false,
                end: None,
                ranges: Vec::new(),
            });
            s.stack.push((id, false));
            let sb = s2.clone();
            let ob = o2.clone();
            let _ = el.on_end_tag(end_tag!(move |end| {
                let mut s = sb.borrow_mut();
                if let Some((id, nested)) = s.stack.pop()
                    && !s.blocks[id].text.trim().is_empty()
                {
                    if !nested {
                        s.blocks[id].leaf = true;
                        s.blocks[id].end = Some(map_offset(&ob, end.source_location().bytes().end));
                    } else if let Some(last_end) = s.blocks[id].ranges.last().map(|r| r.end) {
                        s.blocks[id].tag = "span".into();
                        s.blocks[id].leaf = true;
                        s.blocks[id].end = Some(last_end);
                    }
                }
                Ok(())
            }));
            Ok(())
        }),
        element!("br", move |_| {
            let mut s = s3.borrow_mut();
            if s.sup == 0
                && let Some(&(id, _)) = s.stack.last()
            {
                s.blocks[id].text.push('\n');
            }
            Ok(())
        }),
        element!("head", move |el| {
            let s = s4.clone();
            let o = o4.clone();
            let _ = el.on_end_tag(end_tag!(move |end| {
                s.borrow_mut().head_end = Some(map_offset(&o, end.source_location().bytes().start));
                Ok(())
            }));
            Ok(())
        }),
        text!("body", move |tc| {
            let mut s = s5.borrow_mut();
            if s.sup > 0 {
                return Ok(());
            }
            if let Some(&(id, _)) = s.stack.last() {
                s.blocks[id].text.push_str(tc.as_str());
                let raw_r = tc.source_location().bytes();
                let r = map_offset(&o5, raw_r.start)..map_offset(&o5, raw_r.end);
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
        }),
    ];
    let cfg = handlers
        .into_iter()
        .fold(Settings::new(), Settings::append_element_content_handler);
    let mut rw = HtmlRewriter::new(cfg, |_: &[u8]| {});
    rw.write(sanitized.as_bytes())?;
    rw.end()?;
    let mut state = Rc::try_unwrap(st).ok().unwrap().into_inner();
    for b in &mut state.blocks {
        b.text = html_escape::decode_html_entities(&b.text).into_owned();
    }
    Ok((state.head_end, state.blocks))
}

fn spine_content_files(zip: &ZipDoc) -> Result<Vec<String>> {
    let container = zip
        .read_text("META-INF/container.xml")
        .context("EPUB missing META-INF/container.xml")?;
    let opf_path = roxmltree::Document::parse(&container)?
        .descendants()
        .find(|n| n.has_tag_name("rootfile"))
        .and_then(|n| n.attribute("full-path"))
        .ok_or_else(|| anyhow!("container.xml has no rootfile/@full-path"))?
        .to_string();
    let opf_dir = opf_path.rsplit_once('/').map_or("", |(d, _)| d);
    let opf_xml = zip
        .read_text(&opf_path)
        .with_context(|| format!("read OPF {opf_path}"))?;
    let opf = roxmltree::Document::parse(&opf_xml).context("parse OPF")?;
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
    for seg in dir.split('/').chain(dec.split('/')) {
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
    }
}
