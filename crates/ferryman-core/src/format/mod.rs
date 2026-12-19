//! Format-agnostic document abstraction and shared editing primitives.

use crate::error::CoreError;
use crate::format::docx::DocxDoc;
use crate::format::epub::EpubDoc;
use crate::format::md::MdDoc;
use crate::format::pdf::PdfDoc;
use crate::format::plain::{PlainDoc, PlainKind};
use anyhow::Result;
use std::ops::Range;
use std::path::Path;
use unicode_segmentation::UnicodeSegmentation;

pub mod docx;
pub mod epub;
pub mod md;
pub mod pdf;
pub mod plain;

pub type SegmentId = usize;

#[derive(Clone, Debug)]
pub struct Segment {
    pub id: SegmentId,
    pub text: String,
}

/// How translations are written back.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[cfg_attr(feature = "cli", derive(clap::ValueEnum))]
#[serde(rename_all = "snake_case")]
pub enum OutputMode {
    #[cfg_attr(feature = "cli", value(name = "bilingual"))]
    Bilingual,
    #[cfg_attr(feature = "cli", value(name = "replace"))]
    Replace,
}

impl std::str::FromStr for OutputMode {
    type Err = CoreError;
    fn from_str(value: &str) -> std::result::Result<Self, Self::Err> {
        match value {
            "bilingual" => Ok(Self::Bilingual),
            "replace" => Ok(Self::Replace),
            _ => Err(CoreError::InvalidOutputMode(value.to_string())),
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub enum Strategy {
    Independent,
    Batched { batch_size: usize, context: usize },
}

pub trait Document {
    fn format_name(&self) -> &'static str;
    fn segments(&self) -> Vec<Segment>;
    fn write(
        &mut self,
        translations: &[(SegmentId, String)],
        out: &Path,
        mode: OutputMode,
    ) -> Result<()>;
    fn strategy(&self) -> Strategy {
        Strategy::Independent
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    Epub,
    Srt,
    Vtt,
    Ass,
    Lrc,
    Txt,
    Md,
    Docx,
    Pdf,
}

impl Format {
    pub fn from_path(path: &Path) -> std::result::Result<Format, CoreError> {
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .map(str::to_ascii_lowercase);
        match ext.as_deref() {
            Some("epub") => Ok(Format::Epub),
            Some("srt") => Ok(Format::Srt),
            Some("vtt") => Ok(Format::Vtt),
            Some("ass" | "ssa") => Ok(Format::Ass),
            Some("lrc") => Ok(Format::Lrc),
            Some("txt") => Ok(Format::Txt),
            Some("md" | "markdown") => Ok(Format::Md),
            Some("docx") => Ok(Format::Docx),
            Some("pdf") => Ok(Format::Pdf),
            other => Err(CoreError::UnsupportedFormat {
                extension: other.unwrap_or("(none)").to_string(),
                path: path.display().to_string(),
            }),
        }
    }
}

pub fn open(path: &Path, hint: Option<Format>) -> Result<Box<dyn Document + Send>> {
    match hint.map_or_else(|| Format::from_path(path), Ok)? {
        Format::Epub => Ok(Box::new(EpubDoc::open(path)?)),
        Format::Srt => Ok(Box::new(PlainDoc::open(path, PlainKind::Srt)?)),
        Format::Vtt => Ok(Box::new(PlainDoc::open(path, PlainKind::Vtt)?)),
        Format::Ass => Ok(Box::new(PlainDoc::open(path, PlainKind::Ass)?)),
        Format::Lrc => Ok(Box::new(PlainDoc::open(path, PlainKind::Lrc)?)),
        Format::Txt => Ok(Box::new(PlainDoc::open(path, PlainKind::Txt)?)),
        Format::Md => Ok(Box::new(MdDoc::open(path)?)),
        Format::Docx => Ok(Box::new(DocxDoc::open(path)?)),
        Format::Pdf => Ok(Box::new(PdfDoc::open(path)?)),
    }
}

/// Apply non-overlapping source byte-range replacements in a single pass.
pub(crate) fn apply_edits(source: &str, mut edits: Vec<(Range<usize>, String)>) -> String {
    edits.sort_by_key(|(r, _)| (r.start, r.end));
    let mut out = String::with_capacity(source.len());
    let mut cursor = 0;
    for (range, replacement) in edits {
        if range.start < cursor || range.end < range.start || range.end > source.len() {
            continue;
        }
        out.push_str(&source[cursor..range.start]);
        out.push_str(&replacement);
        cursor = range.end;
    }
    out.push_str(&source[cursor..]);
    out
}

/// Proportionally slice `translation` along Unicode grapheme boundaries according to `weights`.
pub(crate) fn distribute_graphemes<'a>(translation: &'a str, weights: &[usize]) -> Vec<&'a str> {
    let total: usize = weights.iter().sum();
    if total == 0 {
        return Vec::new();
    }
    let mut bounds: Vec<usize> = translation.grapheme_indices(true).map(|(i, _)| i).collect();
    bounds.push(translation.len());
    let n = (bounds.len() - 1) as u128;
    let mut consumed = 0usize;
    let mut start = 0usize;
    weights
        .iter()
        .map(|&w| {
            consumed += w;
            let end = ((consumed as u128 * n) / total as u128) as usize;
            let slice = &translation[bounds[start]..bounds[end]];
            start = end;
            slice
        })
        .collect()
}

/// Strip XML 1.0 forbidden control characters and non-characters.
pub(crate) fn strip_xml_forbidden(s: &str) -> String {
    s.chars()
        .filter(|&c| {
            let cp = c as u32;
            (cp >= 0x20 || matches!(c, '\t' | '\n' | '\r')) && !matches!(cp, 0xFFFE | 0xFFFF)
        })
        .collect()
}

/// Escape text for XML/HTML element content and strip XML 1.0 forbidden controls/non-characters.
#[cfg(test)]
pub(crate) fn xml_escape(s: &str) -> String {
    html_escape::encode_text(&strip_xml_forbidden(s)).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_detection_and_shared_helpers() {
        assert_eq!(
            Format::from_path(Path::new("BOOK.EPUB")).unwrap(),
            Format::Epub
        );
        assert_eq!(
            Format::from_path(Path::new("sub.ssa")).unwrap(),
            Format::Ass
        );
        assert_eq!(
            Format::from_path(Path::new("doc.markdown")).unwrap(),
            Format::Md
        );
        assert!(Format::from_path(Path::new("a.rtf")).is_err());
        assert_eq!(
            apply_edits(
                "hello world",
                vec![(6..11, "rust".into()), (0..5, "hi".into())]
            ),
            "hi rust"
        );
        assert_eq!(
            distribute_graphemes("你好世界", &[1, 1]),
            vec!["你好", "世界"]
        );
        assert_eq!(
            xml_escape("a<b&c>\u{0000}\u{FFFE}\u{FFFF}\n"),
            "a&lt;b&amp;c&gt;\n"
        );
        assert_eq!(
            apply_edits("abcdef", vec![(1..5, "X".into()), (2..4, "Y".into())]),
            "aXf"
        );
    }
}
