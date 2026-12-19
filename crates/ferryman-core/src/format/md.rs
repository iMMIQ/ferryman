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

impl MdDoc {
    pub fn open(path: &Path) -> Result<Self> {
        let source =
            fs::read_to_string(path).with_context(|| format!("read md {}", path.display()))?;
        Ok(Self::parse(source))
    }

    fn parse(source: String) -> Self {
        let first = source.lines().next().unwrap_or("").trim();
        let offset = if matches!(first, "---" | "+++") {
            let mut end = 0;
            let mut closed = false;
            for (i, line) in source.split_inclusive('\n').enumerate() {
                end += line.len();
                if i > 0 && line.trim() == first {
                    closed = true;
                    break;
                }
            }
            if closed { end } else { 0 }
        } else {
            0
        };
        let opts = Options::ENABLE_TABLES
            | Options::ENABLE_STRIKETHROUGH
            | Options::ENABLE_TASKLISTS
            | Options::ENABLE_FOOTNOTES;
        let (mut blocks, mut spans) = (Vec::new(), Vec::new());
        let (mut depth, mut opaque, mut block) = (0usize, 0usize, None);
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
                    }
                    depth += 1;
                    if matches!(
                        tag,
                        Tag::CodeBlock(_)
                            | Tag::HtmlBlock
                            | Tag::MetadataBlock(_)
                            | Tag::Link {
                                link_type: LinkType::Autolink | LinkType::Email,
                                ..
                            }
                    ) {
                        opaque += 1;
                    }
                }
                Event::End(tag) => {
                    if matches!(
                        tag,
                        TagEnd::CodeBlock
                            | TagEnd::HtmlBlock
                            | TagEnd::MetadataBlock(_)
                            | TagEnd::Link
                    ) && opaque > 0
                    {
                        opaque -= 1;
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
                    let start = range.start + raw.len() - raw.trim_start().len();
                    let end = range.end - (raw.len() - raw.trim_end().len());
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
    }
}
