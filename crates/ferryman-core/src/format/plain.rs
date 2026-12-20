//! Unified line/block text backend for SRT, VTT, ASS/SSA, LRC, and TXT.

use crate::format::{Document, OutputMode, Segment, SegmentId, Strategy};
use anyhow::{Context, Result};
use std::collections::HashMap;
use std::fs;
use std::path::Path;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlainKind {
    Srt,
    Vtt,
    Ass,
    Lrc,
    Txt,
}

impl PlainKind {
    fn name(self) -> &'static str {
        match self {
            Self::Srt => "srt",
            Self::Vtt => "vtt",
            Self::Ass => "ass",
            Self::Lrc => "lrc",
            Self::Txt => "txt",
        }
    }
}

struct Cue {
    framing: String,
    text: String,
    timed: bool,
}
impl Cue {
    fn pass(line: impl Into<String>) -> Self {
        Self {
            framing: line.into(),
            text: String::new(),
            timed: false,
        }
    }
}

pub struct PlainDoc {
    kind: PlainKind,
    has_bom: bool,
    cues: Vec<Cue>,
}

impl PlainDoc {
    pub fn open(path: &Path, kind: PlainKind) -> Result<Self> {
        let src = fs::read_to_string(path)
            .with_context(|| format!("read {} {}", kind.name(), path.display()))?;
        Ok(Self::parse(&src, kind))
    }

    fn parse(src: &str, kind: PlainKind) -> Self {
        let (has_bom, stripped) = match src.strip_prefix('\u{FEFF}') {
            Some(s) => (true, s),
            None => (false, src),
        };
        let norm = stripped.replace("\r\n", "\n").replace('\r', "\n");
        let cues = match kind {
            PlainKind::Srt | PlainKind::Vtt => parse_timed(&norm),
            PlainKind::Ass => parse_ass(norm.strip_suffix('\n').unwrap_or(&norm)),
            PlainKind::Lrc => parse_lrc(&norm),
            PlainKind::Txt => norm
                .split('\n')
                .map(|l| {
                    if l.trim().is_empty() || is_txt_section_header(l) {
                        Cue::pass(l)
                    } else {
                        Cue {
                            framing: String::new(),
                            text: l.to_string(),
                            timed: true,
                        }
                    }
                })
                .collect(),
        };
        Self {
            kind,
            has_bom,
            cues,
        }
    }

    fn render(&self, tr: &HashMap<usize, String>, mode: OutputMode) -> String {
        let mut out = Vec::with_capacity(self.cues.len());
        for (i, c) in self.cues.iter().enumerate() {
            if !c.timed {
                out.push(c.framing.clone());
                continue;
            }
            let bi = mode == OutputMode::Bilingual && !c.text.is_empty();
            match (self.kind, tr.get(&i)) {
                (PlainKind::Srt | PlainKind::Vtt, None) if c.text.is_empty() => {
                    out.push(c.framing.clone())
                }
                (PlainKind::Srt | PlainKind::Vtt, None) => {
                    out.push(format!("{}\n{}", c.framing, c.text))
                }
                (PlainKind::Srt | PlainKind::Vtt, Some(t)) => {
                    let clean = sanitize_timed_translation(t);
                    out.push(if bi {
                        format!("{}\n{}\n{clean}", c.framing, c.text)
                    } else {
                        format!("{}\n{clean}", c.framing)
                    });
                }
                (PlainKind::Ass, None) => out.push(format!("{}{}", c.framing, c.text)),
                (PlainKind::Ass, Some(t)) => {
                    let clean = sanitize_ass_translation(t);
                    out.push(if bi {
                        format!("{}{}\\N{clean}", c.framing, c.text)
                    } else {
                        format!("{}{clean}", c.framing)
                    });
                }
                (PlainKind::Lrc | PlainKind::Txt, None) => {
                    out.push(format!("{}{}", c.framing, c.text))
                }
                (PlainKind::Lrc, Some(t)) => {
                    let clean = sanitize_lrc_translation(t);
                    if bi {
                        out.push(format!("{}{}", c.framing, c.text));
                    }
                    out.push(format!("{}{clean}", c.framing));
                }
                (PlainKind::Txt, Some(t)) => {
                    let clean = t.replace("\r\n", "\n").replace('\r', "\n");
                    if bi {
                        out.push(format!("{}{}", c.framing, c.text));
                    }
                    out.push(format!("{}{clean}", c.framing));
                }
            }
        }
        let body = match self.kind {
            PlainKind::Srt | PlainKind::Vtt => out.join("\n\n") + "\n",
            PlainKind::Ass => out.join("\n") + "\n",
            PlainKind::Lrc | PlainKind::Txt => out.join("\n"),
        };
        if self.has_bom {
            format!("\u{FEFF}{body}")
        } else {
            body
        }
    }
}

impl Document for PlainDoc {
    fn format_name(&self) -> &'static str {
        self.kind.name()
    }
    fn segments(&self) -> Vec<Segment> {
        self.cues
            .iter()
            .enumerate()
            .filter(|(_, c)| c.timed && !c.text.trim().is_empty())
            .map(|(id, c)| Segment {
                id,
                text: c.text.clone(),
            })
            .collect()
    }
    fn write(&mut self, tr: &[(SegmentId, String)], out: &Path, mode: OutputMode) -> Result<()> {
        let map: HashMap<_, _> = tr.iter().cloned().collect();
        fs::write(out, self.render(&map, mode))
            .with_context(|| format!("write {} {}", self.kind.name(), out.display()))
    }
    fn strategy(&self) -> Strategy {
        Strategy::Batched {
            batch_size: 25,
            context: 5,
        }
    }
}

fn is_txt_section_header(line: &str) -> bool {
    let t = line.trim();
    t.len() >= 2
        && t.starts_with('[')
        && t.ends_with(']')
        && !t[1..t.len() - 1].contains(['[', ']'])
        && !t[1..t.len() - 1].contains(char::is_whitespace)
}

fn sanitize_timed_translation(text: &str) -> String {
    let mut clean = text.replace("\r\n", "\n").replace('\r', "\n");
    while clean.contains("-->") {
        clean = clean.replace("-->", "->");
    }
    clean
        .lines()
        .filter(|l| !l.trim().is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

fn sanitize_ass_translation(text: &str) -> String {
    text.replace("\r\n", "\n")
        .replace('\r', "\n")
        .replace('\n', "\\N")
}

fn sanitize_lrc_translation(text: &str) -> String {
    text.replace("\r\n", "\n")
        .replace('\r', "\n")
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

fn parse_timed(norm: &str) -> Vec<Cue> {
    let (mut cues, mut block) = (Vec::new(), Vec::new());
    let flush = |block: &mut Vec<&str>, cues: &mut Vec<Cue>| {
        if block.iter().any(|l| !l.trim().is_empty()) {
            let is_vtt_non_cue = block
                .iter()
                .find(|l| !l.trim().is_empty())
                .is_some_and(|l| {
                    let t = l.trim_start();
                    ["WEBVTT", "NOTE", "STYLE", "REGION"].iter().any(|kw| {
                        t == *kw
                            || t.strip_prefix(kw)
                                .is_some_and(|r| r.starts_with([' ', '\t']))
                    })
                });
            if !is_vtt_non_cue && let Some(t) = block.iter().position(|l| l.contains("-->")) {
                cues.push(Cue {
                    framing: block[..=t].join("\n"),
                    text: block[t + 1..].join("\n"),
                    timed: true,
                });
            } else {
                cues.push(Cue::pass(block.join("\n")));
            }
        }
        block.clear();
    };
    for line in norm.split('\n') {
        if line.trim().is_empty() {
            flush(&mut block, &mut cues);
        } else {
            block.push(line);
        }
    }
    flush(&mut block, &mut cues);
    cues
}

fn parse_ass(norm: &str) -> Vec<Cue> {
    let (mut cues, mut sec, mut commas) = (Vec::new(), "", 9usize);
    for line in norm.split('\n') {
        let t = line.trim();
        if t.starts_with('[') && t.ends_with(']') {
            sec = t;
        } else if sec.eq_ignore_ascii_case("[events]") {
            if let Some(fmt) = t.strip_prefix("Format:") {
                let fs: Vec<_> = fmt.split(',').map(str::trim).collect();
                commas = fs
                    .iter()
                    .rposition(|f| f.eq_ignore_ascii_case("Text"))
                    .unwrap_or(fs.len().saturating_sub(1));
            } else if let Some(rest) = line.strip_prefix("Dialogue:") {
                let mut pos = 0;
                for _ in 0..commas {
                    if let Some(i) = rest[pos..].find(',') {
                        pos += i + 1;
                    } else {
                        pos = rest.len();
                        break;
                    }
                }
                let (head, tf) = (&rest[..pos], &rest[pos..]);
                let mut end = 0;
                while let Some(r) = tf[end..].strip_prefix('{') {
                    if let Some(c) = r.find('}') {
                        end += c + 2;
                    } else {
                        break;
                    }
                }
                if is_ass_drawing_override(&tf[..end]) {
                    cues.push(Cue::pass(line));
                    continue;
                }
                cues.push(Cue {
                    framing: format!("Dialogue:{head}{}", &tf[..end]),
                    text: tf[end..].to_string(),
                    timed: true,
                });
                continue;
            }
        }
        cues.push(Cue::pass(line));
    }
    cues
}

fn is_ass_drawing_override(overrides: &str) -> bool {
    let mut drawing = false;
    let bytes = overrides.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 2 < bytes.len() && bytes[i + 1] == b'p' {
            let mut j = i + 2;
            while j < bytes.len() && bytes[j].is_ascii_digit() {
                j += 1;
            }
            if j > i + 2 && (j == bytes.len() || matches!(bytes[j], b'\\' | b'}' | b' ' | b'\t')) {
                let level = overrides[i + 2..j].parse::<u32>().unwrap_or(0);
                drawing = level > 0;
            }
            i = j;
        } else {
            i += 1;
        }
    }
    drawing
}

fn parse_lrc(norm: &str) -> Vec<Cue> {
    norm.split('\n')
        .map(|line| {
            let (mut prefix, mut rest) = (String::new(), line);
            while let Some(after) = rest.strip_prefix('[') {
                let Some(close) = after.find(']') else { break };
                let tag = &after[..close];
                let mut parts = tag.split(':');
                if !parts
                    .next()
                    .is_some_and(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
                    || parts.next().is_none()
                {
                    break;
                }
                prefix.push_str(&format!("[{tag}]"));
                rest = &after[close + 1..];
            }
            if prefix.is_empty() {
                Cue::pass(line)
            } else {
                Cue {
                    framing: prefix,
                    text: rest.to_string(),
                    timed: true,
                }
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn srt_vtt_ass_lrc_and_txt_roundtrip_both_modes() {
        let srt = PlainDoc::parse(
            "1\r\n00:00:01,000 --> 00:00:02,000\r\nHello\r\n",
            PlainKind::Srt,
        );
        let m = HashMap::from([(srt.segments()[0].id, "你好".into())]);
        assert!(
            srt.render(&m, OutputMode::Bilingual)
                .contains("Hello\n你好")
                && !srt.render(&m, OutputMode::Replace).contains("Hello")
        );

        let vtt = PlainDoc::parse(
            "WEBVTT\n\n00:00:01.000 --> 00:00:02.000\nHi\n",
            PlainKind::Vtt,
        );
        let out = vtt.render(
            &HashMap::from([(vtt.segments()[0].id, "嗨".into())]),
            OutputMode::Bilingual,
        );
        assert!(out.starts_with("WEBVTT\n\n") && out.contains("Hi\n嗨"));

        let ass = PlainDoc::parse(
            "[Events]\nFormat: Start, Text\nDialogue: 0:00:01,{\\an5}Line, with comma\nComment: 0:00:02,skip\n",
            PlainKind::Ass,
        );
        let segs = ass.segments();
        assert_eq!(segs[0].text, "Line, with comma");
        let out = ass.render(
            &HashMap::from([(segs[0].id, "译文".into())]),
            OutputMode::Bilingual,
        );
        assert!(
            out.contains("Dialogue: 0:00:01,{\\an5}Line, with comma\\N译文")
                && out.contains("Comment: 0:00:02,skip")
        );

        let lrc = PlainDoc::parse("[ti:Song]\n[00:01.00][00:02.00]Lyric\n", PlainKind::Lrc);
        assert_eq!(
            lrc.render(
                &HashMap::from([(lrc.segments()[0].id, "歌词".into())]),
                OutputMode::Bilingual
            ),
            "[ti:Song]\n[00:01.00][00:02.00]Lyric\n[00:01.00][00:02.00]歌词\n"
        );

        let txt = PlainDoc::parse("[header]\nHello\n\nWorld\n", PlainKind::Txt);
        assert_eq!(
            txt.render(
                &HashMap::from([(txt.segments()[0].id, "你好".into())]),
                OutputMode::Bilingual
            ),
            "[header]\nHello\n你好\n\nWorld\n"
        );

        // Model newlines must not corrupt ASS, LRC, or SRT cue boundaries.
        let ass_nl = ass.render(
            &HashMap::from([(segs[0].id, "第一行\n第二行".into())]),
            OutputMode::Replace,
        );
        assert!(ass_nl.contains("Dialogue: 0:00:01,{\\an5}第一行\\N第二行\n"));
        assert!(!ass_nl.contains("第一行\n第二行"));

        let lrc_nl = lrc.render(
            &HashMap::from([(lrc.segments()[0].id, "歌词一\n歌词二".into())]),
            OutputMode::Replace,
        );
        assert_eq!(lrc_nl, "[ti:Song]\n[00:01.00][00:02.00]歌词一 歌词二\n");

        let srt_nl = srt.render(
            &HashMap::from([(srt.segments()[0].id, "第一行\n\n第二行".into())]),
            OutputMode::Replace,
        );
        assert!(srt_nl.contains("第一行\n第二行") && !srt_nl.contains("第一行\n\n第二行"));

        // UTF-8 BOM in LRC, single trailing newline in ASS, and WebVTT NOTE containing -->.
        let bom_lrc = PlainDoc::parse("\u{FEFF}[00:01.00]Lyric\n", PlainKind::Lrc);
        assert_eq!(bom_lrc.segments().len(), 1);
        assert_eq!(bom_lrc.segments()[0].text, "Lyric");
        assert!(!out.ends_with("\n\n"));

        let note_vtt = PlainDoc::parse(
            "WEBVTT\n\nNOTE ignore 00:00:01.000 --> 00:00:02.000\nstill note\n\nSTYLE\n/* a --> b */\n\n00:00:03.000 --> 00:00:04.000\nReal cue\n",
            PlainKind::Vtt,
        );
        assert_eq!(note_vtt.segments().len(), 1);
        assert_eq!(note_vtt.segments()[0].text, "Real cue");
        let vtt_arrow = note_vtt.render(
            &HashMap::from([(note_vtt.segments()[0].id, "A ---> B ----> C".into())]),
            OutputMode::Replace,
        );
        assert!(vtt_arrow.contains("A -> B -> C") && !vtt_arrow.contains("-->\nA"));
        assert!(!vtt_arrow.lines().last().unwrap().contains("-->"));

        // .txt translates bracketed citations/speakers while keeping standalone [header].
        let txt_br = PlainDoc::parse(
            "[header]\n[1] Citation text\n[Alice]: Hello\n",
            PlainKind::Txt,
        );
        let txt_texts: Vec<_> = txt_br.segments().into_iter().map(|s| s.text).collect();
        assert_eq!(txt_texts, vec!["[1] Citation text", "[Alice]: Hello"]);

        // ASS vector drawing commands ({\p1}) are passed through untranslated.
        let ass_draw = PlainDoc::parse(
            "[Events]\nFormat: Start, Text\nDialogue: 0:00:01,{\\p1}m 0 0 l 100 0\nDialogue: 0:00:02,{\\an5}Hello\n",
            PlainKind::Ass,
        );
        assert_eq!(ass_draw.segments().len(), 1);
        assert_eq!(ass_draw.segments()[0].text, "Hello");

        // Plain TXT normalizes CRLF/CR in translations to LF.
        let txt_cr = PlainDoc::parse("Hello\n", PlainKind::Txt);
        let txt_cr_out = txt_cr.render(
            &HashMap::from([(txt_cr.segments()[0].id, "第一行\r\n第二行\r第三行".into())]),
            OutputMode::Replace,
        );
        assert_eq!(txt_cr_out, "第一行\n第二行\n第三行\n");

        // WebVTT header line containing `-->` must pass through untranslated.
        let vtt_hdr = PlainDoc::parse(
            "WEBVTT - EN --> ZH\nKind: captions\nLanguage: en\n\n00:00:01.000 --> 00:00:02.000\nHello\n",
            PlainKind::Vtt,
        );
        assert_eq!(
            vtt_hdr
                .segments()
                .into_iter()
                .map(|s| s.text)
                .collect::<Vec<_>>(),
            vec!["Hello"]
        );
    }
}
