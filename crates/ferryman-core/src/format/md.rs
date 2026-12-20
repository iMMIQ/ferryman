//! CommonMark backend with source-range edits protecting code, URLs, and frontmatter.

use crate::format::{Document, OutputMode, Segment, SegmentId, Strategy, apply_edits};
use anyhow::{Context, Result};
use pulldown_cmark::{Event, LinkType, Options, Parser, Tag, TagEnd};
use std::collections::HashMap;
use std::fs;
use std::ops::Range;
use std::path::Path;

pub struct MdDoc {
    source: String,
    blocks: Vec<Block>,
    spans: Vec<Span>,
}
struct Block {
    footnote: bool,
    range: Range<usize>,
    spans: Range<usize>,
}
struct Span {
    range: Range<usize>,
    text: String,
}

fn line_indent(line: &str) -> usize {
    line.bytes()
        .take_while(|&b| b == b' ' || b == b'\t')
        .count()
}

fn is_yaml_block_scalar_header(trimmed: &str) -> bool {
    let after = if let Some((_, v)) = trimmed.split_once(':') {
        v
    } else if let Some(v) = trimmed.strip_prefix('-') {
        if v.is_empty() || v.starts_with([' ', '\t']) {
            v
        } else {
            return false;
        }
    } else {
        return false;
    };
    let val = after.trim_start();
    let Some(rest) = val.strip_prefix('|').or_else(|| val.strip_prefix('>')) else {
        return false;
    };
    let rest_no_comment = match rest.find('#') {
        Some(idx) if idx == 0 || rest.as_bytes()[idx - 1].is_ascii_whitespace() => &rest[..idx],
        _ => rest,
    };
    let indicator = rest_no_comment.trim();
    indicator.len() <= 2
        && indicator
            .bytes()
            .all(|b| matches!(b, b'+' | b'-' | b'1'..=b'9'))
}

fn strip_toml_inline_comment(trimmed: &str) -> &str {
    let bytes = trimmed.as_bytes();
    let mut i = 0;
    let mut quote: Option<u8> = None;
    while i < bytes.len() {
        if let Some(q) = quote {
            if q == b'"' && bytes[i] == b'\\' {
                i += 2;
                continue;
            }
            if bytes[i] == q {
                quote = None;
            }
        } else {
            match bytes[i] {
                b'"' | b'\'' => quote = Some(bytes[i]),
                b'#' => return trimmed[..i].trim_end(),
                _ => {}
            }
        }
        i += 1;
    }
    trimmed
}

fn update_frontmatter_delims(
    line: &str,
    is_yaml: bool,
    bracket_depth: &mut usize,
    multi_quote: &mut Option<&'static str>,
    open_quote: &mut Option<char>,
) {
    let bytes = line.as_bytes();
    let mut i = 0;
    let mut can_start_token = true;
    while i < bytes.len() {
        if let Some(delim) = *multi_quote {
            if bytes[i..].starts_with(delim.as_bytes()) {
                *multi_quote = None;
                can_start_token = false;
                i += 3;
            } else if delim == "\"\"\"" && bytes[i] == b'\\' {
                i += 2;
            } else {
                i += 1;
            }
            continue;
        }
        if let Some(q) = *open_quote {
            if q == '"' && bytes[i] == b'\\' {
                i += 2;
                continue;
            }
            if q == '\'' && is_yaml && bytes[i..].starts_with(b"''") {
                i += 2;
                continue;
            }
            if bytes[i] == q as u8 {
                *open_quote = None;
                can_start_token = false;
            }
            i += 1;
            continue;
        }
        if bytes[i] == b'#' && (i == 0 || bytes[i - 1].is_ascii_whitespace()) {
            break;
        }
        if !is_yaml && bytes[i..].starts_with(b"\"\"\"") {
            *multi_quote = Some("\"\"\"");
            can_start_token = false;
            i += 3;
            continue;
        }
        if !is_yaml && bytes[i..].starts_with(b"'''") {
            *multi_quote = Some("'''");
            can_start_token = false;
            i += 3;
            continue;
        }
        match bytes[i] {
            b' ' | b'\t' => {}
            b'"' if !is_yaml || can_start_token => {
                *open_quote = Some('"');
                can_start_token = false;
            }
            b'\'' if !is_yaml || can_start_token => {
                *open_quote = Some('\'');
                can_start_token = false;
            }
            b'[' | b'{' if !is_yaml || can_start_token || *bracket_depth > 0 => {
                *bracket_depth += 1;
                can_start_token = true;
            }
            b']' | b'}' if !is_yaml || *bracket_depth > 0 => {
                *bracket_depth = bracket_depth.saturating_sub(1);
                can_start_token = false;
            }
            b',' => {
                can_start_token = true;
            }
            b':' if is_yaml && (i + 1 == bytes.len() || bytes[i + 1].is_ascii_whitespace()) => {
                can_start_token = true;
            }
            b'-' if is_yaml
                && can_start_token
                && (i + 1 == bytes.len() || bytes[i + 1].is_ascii_whitespace()) =>
            {
                can_start_token = true;
            }
            _ => {
                can_start_token = false;
            }
        }
        i += 1;
    }
    // Single-line quotes in TOML cannot span lines.
    if !is_yaml {
        *open_quote = None;
    }
}

impl MdDoc {
    pub fn open(path: &Path) -> Result<Self> {
        let source =
            fs::read_to_string(path).with_context(|| format!("read md {}", path.display()))?;
        Ok(Self::parse(source))
    }

    fn parse(source: String) -> Self {
        let bom_len = if source.starts_with('\u{FEFF}') {
            '\u{FEFF}'.len_utf8()
        } else {
            0
        };
        let body = &source[bom_len..];
        let first = body.lines().next().unwrap_or("").trim();
        let offset = if matches!(first, "---" | "+++") {
            let is_yaml = first == "---";
            let sep = if is_yaml { ':' } else { '=' };
            let mut end = 0;
            let mut closed = false;
            let mut has_kv = false;
            let mut valid = true;
            let mut bracket_depth: usize = 0;
            let mut multi_quote: Option<&'static str> = None;
            let mut open_quote: Option<char> = None;
            let mut block_scalar_indent: Option<usize> = None;
            for (i, line) in body.split_inclusive('\n').enumerate() {
                end += line.len();
                if i == 0 {
                    continue;
                }
                let trimmed = line.trim();
                let indent = line_indent(line);
                if let Some(base_indent) = block_scalar_indent {
                    if trimmed.is_empty() || indent > base_indent {
                        continue;
                    }
                    block_scalar_indent = None;
                }
                if multi_quote.is_none()
                    && open_quote.is_none()
                    && bracket_depth == 0
                    && (trimmed == first || (is_yaml && trimmed == "..."))
                {
                    closed = true;
                    break;
                }
                if i == 1 && trimmed.is_empty() {
                    valid = false;
                    break;
                }
                let in_multiline =
                    multi_quote.is_some() || open_quote.is_some() || bracket_depth > 0;
                if !in_multiline && (trimmed.is_empty() || trimmed.starts_with('#')) {
                    continue;
                }
                let indented = indent > 0;
                if !in_multiline {
                    let toml_head = if is_yaml {
                        ""
                    } else {
                        strip_toml_inline_comment(trimmed)
                    };
                    if trimmed.contains(sep) {
                        has_kv = true;
                    } else if !indented
                        && !(is_yaml && (trimmed == "-" || trimmed.starts_with("- ")))
                        && !(!is_yaml && toml_head.starts_with('[') && toml_head.ends_with(']'))
                    {
                        valid = false;
                        break;
                    }
                }
                if is_yaml && !in_multiline && is_yaml_block_scalar_header(trimmed) {
                    block_scalar_indent = Some(indent);
                    continue;
                }
                update_frontmatter_delims(
                    trimmed,
                    is_yaml,
                    &mut bracket_depth,
                    &mut multi_quote,
                    &mut open_quote,
                );
            }
            if closed && valid && has_kv {
                bom_len + end
            } else {
                bom_len
            }
        } else {
            bom_len
        };
        let opts = Options::ENABLE_TABLES
            | Options::ENABLE_STRIKETHROUGH
            | Options::ENABLE_TASKLISTS
            | Options::ENABLE_FOOTNOTES;
        let (mut blocks, mut spans) = (Vec::new(), Vec::new());
        let (mut depth, mut opaque, mut block) = (0usize, 0usize, None);
        let mut opaque_refs = Vec::new();
        for (event, range) in Parser::new_ext(&source[offset..], opts).into_offset_iter() {
            let range = range.start + offset..range.end + offset;
            match event {
                Event::Start(tag) => {
                    if depth == 0 {
                        block = Some((
                            range,
                            spans.len(),
                            matches!(tag, Tag::FootnoteDefinition(_)),
                        ));
                    } else if matches!(tag, Tag::FootnoteDefinition(_))
                        && let Some(b) = block.as_mut()
                    {
                        b.2 = true;
                    }
                    depth += 1;
                    match tag {
                        Tag::CodeBlock(_) | Tag::HtmlBlock | Tag::MetadataBlock(_) => {
                            opaque += 1;
                        }
                        Tag::Link { link_type, .. } | Tag::Image { link_type, .. } => {
                            let is_opaque = matches!(
                                link_type,
                                LinkType::Autolink
                                    | LinkType::Email
                                    | LinkType::Shortcut
                                    | LinkType::Collapsed
                            );
                            opaque_refs.push(is_opaque);
                            if is_opaque {
                                opaque += 1;
                            }
                        }
                        _ => {}
                    }
                }
                Event::End(tag) => {
                    match tag {
                        TagEnd::CodeBlock | TagEnd::HtmlBlock | TagEnd::MetadataBlock(_) => {
                            opaque = opaque.saturating_sub(1);
                        }
                        TagEnd::Link | TagEnd::Image if opaque_refs.pop().unwrap_or(false) => {
                            opaque = opaque.saturating_sub(1);
                        }
                        _ => {}
                    }
                    depth -= 1;
                    if depth == 0
                        && let Some((mut r, start, footnote)) = block.take()
                    {
                        r.end = r.start + source[r.clone()].trim_end_matches(['\r', '\n']).len();
                        if spans.len() > start {
                            blocks.push(Block {
                                footnote,
                                range: r,
                                spans: start..spans.len(),
                            });
                        }
                    }
                }
                Event::Text(text) if opaque == 0 && !text.trim().is_empty() => {
                    let raw = &source[range.clone()];
                    let mut start = range.start + raw.len() - raw.trim_start().len();
                    let end = range.end - (raw.len() - raw.trim_end().len());
                    let block_start = block.as_ref().map_or(offset, |(r, _, _)| r.start);
                    if start < end
                        && start > block_start
                        && source.as_bytes()[start].is_ascii_punctuation()
                        && spans
                            .last()
                            .is_none_or(|prev: &Span| prev.range.end < start)
                    {
                        let bs = source.as_bytes()[block_start..start]
                            .iter()
                            .rev()
                            .take_while(|&&b| b == b'\\')
                            .count();
                        if bs % 2 == 1 {
                            start -= 1;
                        }
                    }
                    spans.push(Span {
                        range: start..end,
                        text: text.trim().to_owned(),
                    });
                }
                _ => {}
            }
        }
        Self {
            source,
            blocks,
            spans,
        }
    }

    fn render(&self, tr: &HashMap<usize, String>, mode: OutputMode) -> String {
        let nl = if self.source.contains("\r\n") {
            "\r\n"
        } else {
            "\n"
        };
        let mut edits = Vec::new();
        for block in &self.blocks {
            let mut inner_edits = Vec::new();
            for idx in block.spans.clone() {
                let span = &self.spans[idx];
                let Some(text) = tr
                    .get(&idx)
                    .filter(|t| !t.trim().is_empty() && t.trim() != span.text)
                else {
                    continue;
                };
                let mut escaped = String::new();
                if block.footnote && mode == OutputMode::Bilingual {
                    escaped.push_str(&self.source[span.range.clone()]);
                    escaped.push_str(" / ");
                }
                for ch in text.trim().chars() {
                    if "\\`*_{}[]<>#!|~-+.&".contains(ch) {
                        escaped.push('\\');
                    }
                    escaped.push(if matches!(ch, '\n' | '\r') { ' ' } else { ch });
                }
                inner_edits.push((
                    span.range.start - block.range.start..span.range.end - block.range.start,
                    escaped,
                ));
            }
            if inner_edits.is_empty() {
                continue;
            }
            let orig = &self.source[block.range.clone()];
            let translated = apply_edits(orig, inner_edits);
            let replacement = if mode == OutputMode::Bilingual && !block.footnote {
                let sep = if orig.ends_with('\n') { "" } else { nl };
                format!("{orig}{sep}{nl}{translated}")
            } else {
                translated
            };
            edits.push((block.range.clone(), replacement));
        }
        apply_edits(&self.source, edits)
    }
}

impl Document for MdDoc {
    fn format_name(&self) -> &'static str {
        "md"
    }
    fn segments(&self) -> Vec<Segment> {
        self.spans
            .iter()
            .enumerate()
            .map(|(id, s)| Segment {
                id,
                text: s.text.clone(),
            })
            .collect()
    }
    fn write(&mut self, tr: &[(SegmentId, String)], out: &Path, mode: OutputMode) -> Result<()> {
        let map: HashMap<usize, String> = tr.iter().cloned().collect();
        fs::write(out, self.render(&map, mode))
            .with_context(|| format!("write md {}", out.display()))
    }
    fn strategy(&self) -> Strategy {
        Strategy::Batched {
            batch_size: 25,
            context: 5,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn md_protects_frontmatter_code_and_handles_footnotes() {
        let src = "---\ntitle: Keep\n---\n\nHello **world**[^n].\n\n```rs\nlet x = 1;\n```\n\n[^n]: Note text.\n";
        let doc = MdDoc::parse(src.into());
        let segs = doc.segments();
        assert!(
            segs.iter()
                .all(|s| !s.text.contains("Keep") && !s.text.contains("let x"))
        );
        let tr: HashMap<_, _> = segs
            .iter()
            .map(|s| (s.id, format!("T:{}", s.text)))
            .collect();
        let bi = doc.render(&tr, OutputMode::Bilingual);
        assert!(bi.starts_with("---\ntitle: Keep\n---"));
        assert!(bi.contains("```rs\nlet x = 1;\n```"));
        assert_eq!(bi.matches("[^n]:").count(), 1);

        // Leading horizontal rule without a closing delimiter must not swallow the document.
        let hr_doc = MdDoc::parse("---\n\nParagraph after rule.\n".into());
        assert_eq!(hr_doc.segments().len(), 1);
        assert_eq!(hr_doc.segments()[0].text, "Paragraph after rule.");

        // Two thematic breaks must not swallow content between them.
        let two_hr = MdDoc::parse("---\n\nChapter 1\n\n---\n\nChapter 2\n".into());
        let texts: Vec<_> = two_hr.segments().into_iter().map(|s| s.text).collect();
        assert_eq!(texts, vec!["Chapter 1", "Chapter 2"]);

        // UTF-8 BOM before YAML frontmatter still protects frontmatter.
        let bom_doc = MdDoc::parse("\u{FEFF}---\ntitle: Keep\n---\n\nBody.\n".into());
        assert_eq!(bom_doc.segments().len(), 1);
        assert_eq!(bom_doc.segments()[0].text, "Body.");

        // Shortcut and collapsed reference links & images stay intact.
        let ref_doc = MdDoc::parse(
            "See [Example], [Other][], ![Logo], and ![Diagram][].\n\n[Example]: https://example.com\n[Other]: https://other.test\n[Logo]: logo.png\n[Diagram]: diagram.png\n"
                .into(),
        );
        let ref_segs = ref_doc.segments();
        assert!(
            ref_segs
                .iter()
                .all(|s| !matches!(s.text.as_str(), "Example" | "Other" | "Logo" | "Diagram"))
        );

        // YAML frontmatter closed by `...` is protected, while prose between `---` rules is kept.
        let dots_fm = MdDoc::parse("---\ntitle: Keep\n...\n\nVisible.\n".into());
        assert_eq!(
            dots_fm
                .segments()
                .into_iter()
                .map(|s| s.text)
                .collect::<Vec<_>>(),
            vec!["Visible."]
        );
        let prose_hr = MdDoc::parse("---\nChapter 1: Intro\n\nBody text.\n---\n".into());
        assert!(prose_hr.segments().iter().any(|s| s.text == "Body text."));

        // Footnote inside blockquote must not duplicate [^q]: in Bilingual mode.
        let bq_fn = MdDoc::parse("> [^q]: Quoted note.\n".into());
        let bq_tr: HashMap<_, _> = bq_fn
            .segments()
            .iter()
            .map(|s| (s.id, format!("T:{}", s.text)))
            .collect();
        let bq_out = bq_fn.render(&bq_tr, OutputMode::Bilingual);
        assert_eq!(bq_out.matches("[^q]:").count(), 1);

        // Backslash-escaped GFM table pipes and ordered-list periods must not leave stray `\`.
        let esc_tbl = MdDoc::parse("| Col |\n| --- |\n| a \\| b |\n".into());
        let esc_tr: HashMap<_, _> = esc_tbl
            .segments()
            .iter()
            .map(|s| (s.id, s.text.replace('b', "乙")))
            .collect();
        let rendered_tbl = esc_tbl.render(&esc_tr, OutputMode::Replace);
        assert!(
            rendered_tbl.contains("| a \\| 乙 |") && !rendered_tbl.contains("\\\\|"),
            "rendered_tbl={rendered_tbl}"
        );

        let esc_num = MdDoc::parse("1\\. Item\n".into());
        let num_tr: HashMap<_, _> = esc_num
            .segments()
            .iter()
            .map(|s| (s.id, "第一项".into()))
            .collect();
        let rendered_num = esc_num.render(&num_tr, OutputMode::Replace);
        assert!(!rendered_num.contains('\\'), "rendered_num={rendered_num}");

        // Multi-line unindented TOML arrays and triple-quoted strings stay protected in frontmatter.
        let toml_fm = MdDoc::parse(
            "+++\ntitle = \"Keep\"\n[params] # inline comment on table header\ndark = true\ntags = [\n\"rust\",\n\"docs\"\n]\ndesc = \"\"\"\nline 1\nline 2\n\"\"\"\n+++\n\nTranslate me.\n"
                .into(),
        );
        let toml_segs: Vec<String> = toml_fm.segments().into_iter().map(|s| s.text).collect();
        assert_eq!(toml_segs, vec!["Translate me."]);

        // Unquoted apostrophes and YAML block scalars in frontmatter must not swallow body sections.
        let yaml_apos = MdDoc::parse(
            "---\ntitle: It's a Guide to Rust\ndescription: |\n  Don't panic.\n---\n\nFirst section: don't skip this!\n\n---\n\nSecond section.\n"
                .into(),
        );
        let yaml_segs: Vec<String> = yaml_apos.segments().into_iter().map(|s| s.text).collect();
        assert_eq!(
            yaml_segs,
            vec!["First section: don't skip this!", "Second section."]
        );
    }
}
