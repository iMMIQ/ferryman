//! PDF font discovery, Unicode bidi/script shaping, and UAX #14 line wrapping.

use anyhow::{Context, Result, anyhow, bail};
use krilla::text::{Font as KrillaFont, GlyphId, KrillaGlyph};
use std::fs;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use unicode_bidi::{BidiClass::*, BidiInfo, Level};
use unicode_script::{Script, UnicodeScript};
use unicode_segmentation::UnicodeSegmentation;

#[derive(Clone)]
pub struct PdfFont {
    pub(super) data: Arc<Vec<u8>>,
    pub(super) index: u32,
    pub(super) krilla: KrillaFont,
}

impl PdfFont {
    pub fn shared() -> Result<&'static Self> {
        static SHARED: OnceLock<PdfFont> = OnceLock::new();
        if let Some(f) = SHARED.get() {
            return Ok(f);
        }
        let env = std::env::var_os("FERRYMAN_PDF_FONT")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from);
        let defaults = [
            "/app/fonts/NotoSansCJK-Regular.ttc",
            "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc",
            "/usr/share/fonts/truetype/noto/NotoSansCJK-Regular.ttc",
            "/usr/share/fonts/google-noto-cjk/NotoSansCJK-Regular.ttc",
            "/usr/share/fonts/noto-cjk/NotoSansCJK-Regular.ttc",
            "/usr/share/fonts/opentype/noto/NotoSerifCJK-Regular.ttc",
            "/usr/share/fonts/truetype/wqy/wqy-zenhei.ttc",
            "/usr/share/fonts/truetype/wqy/wqy-microhei.ttc",
            "/usr/share/fonts/droid/DroidSansFallbackFull.ttf",
            "/usr/share/fonts/droid/DroidSansFallback.ttf",
        ];
        let path = env
            .into_iter()
            .chain(defaults.into_iter().map(PathBuf::from))
            .find(|p| p.is_file())
            .ok_or_else(|| {
                anyhow!("no PDF font found; install fonts-noto-cjk or set FERRYMAN_PDF_FONT")
            })?;
        let font =
            Self::load(&path).with_context(|| format!("load pdf font {}", path.display()))?;
        Ok(SHARED.get_or_init(|| font))
    }

    pub(super) fn load(path: &Path) -> Result<Self> {
        let data = Arc::new(fs::read(path).with_context(|| format!("read {}", path.display()))?);
        let index = preferred_face_index(&data);
        ttf_parser::Face::parse(&data, index)
            .map_err(|e| anyhow!("invalid PDF font {}: {e:?}", path.display()))?;
        let krilla = KrillaFont::new(Arc::clone(&data).into(), index)
            .ok_or_else(|| anyhow!("invalid PDF font {}", path.display()))?;
        Ok(Self {
            data,
            index,
            krilla,
        })
    }
}

fn preferred_face_index(data: &[u8]) -> u32 {
    let mut first_cjk = None;
    for i in 0.. {
        let Ok(face) = ttf_parser::Face::parse(data, i) else {
            break;
        };
        let name = face
            .names()
            .into_iter()
            .filter(|n| n.name_id == ttf_parser::name::name_id::FULL_NAME && n.is_unicode())
            .find_map(|n| n.to_string())
            .unwrap_or_default();
        if name.contains("CJK SC") || name.contains(" SC") {
            return i;
        }
        if first_cjk.is_none() && name.contains("CJK") {
            first_cjk = Some(i);
        }
    }
    first_cjk.unwrap_or(0)
}

pub(super) struct Fonts {
    pub(super) fonts: Vec<PdfFont>,
}
pub(super) struct ShapedPiece {
    pub(super) font: usize,
    pub(super) text: String,
    pub(super) glyphs: Vec<KrillaGlyph>,
    pub(super) width: f64,
}
pub(super) struct Line {
    pub(super) pieces: Vec<ShapedPiece>,
    pub(super) width: f64,
}
pub(super) struct Layout {
    pub(super) size: f64,
    pub(super) lines: Vec<Line>,
}

fn ignorable(ch: char) -> bool {
    ch.is_control()
        || matches!(
            unicode_bidi::bidi_class(ch),
            BN | LRE | RLE | PDF | LRO | RLO | LRI | RLI | FSI | PDI
        )
        || matches!(
            ch,
            '\u{061C}'
                | '\u{200E}'
                | '\u{200F}'
                | '\u{2060}'..='\u{2064}'
                | '\u{fe00}'..='\u{fe0f}'
                | '\u{e0100}'..='\u{e01ef}'
        )
}

fn normalize_pdf_text(text: &str, keep_newlines: bool) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\t' => out.push(' '),
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                out.push(if keep_newlines { '\n' } else { ' ' });
            }
            '\n' | '\u{2028}' | '\u{2029}' => out.push(if keep_newlines { '\n' } else { ' ' }),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

impl Fonts {
    pub(super) fn new(primary: PdfFont) -> Result<Self> {
        let mut fonts = vec![primary];
        if let Some(paths) = std::env::var_os("FERRYMAN_PDF_FALLBACK_FONTS") {
            for p in std::env::split_paths(&paths) {
                if p.as_os_str().is_empty() {
                    continue;
                }
                fonts.push(PdfFont::load(&p)?);
            }
        }
        for name in [
            "NotoSans-Regular.ttf",
            "NotoSansArabic-Regular.ttf",
            "NotoSansHebrew-Regular.ttf",
            "NotoSansDevanagari-Regular.ttf",
            "NotoSansThai-Regular.ttf",
            "DejaVuSans.ttf",
        ] {
            if let Some(p) = [
                "/app/fonts",
                "/usr/share/fonts/truetype/noto",
                "/usr/share/fonts/truetype/dejavu",
            ]
            .iter()
            .map(|r| PathBuf::from(r).join(name))
            .find(|p| p.is_file())
            {
                match PdfFont::load(&p) {
                    Ok(font) => fonts.push(font),
                    Err(err) => {
                        tracing::warn!(path = %p.display(), %err, "skipping unreadable system fallback PDF font");
                    }
                }
            }
        }
        Ok(Self { fonts })
    }

    fn build_faces(&self) -> Result<Vec<rustybuzz::Face<'_>>> {
        self.fonts
            .iter()
            .map(|f| {
                rustybuzz::Face::from_slice(&f.data, f.index)
                    .ok_or_else(|| anyhow!("invalid PDF shaping font"))
            })
            .collect()
    }

    pub(super) fn shape(&self, text: &str) -> Result<Line> {
        let clean = normalize_pdf_text(text, false);
        let faces = self.build_faces()?;
        self.shape_dir(&faces, &clean, None)
    }

    fn shape_dir(
        &self,
        faces: &[rustybuzz::Face<'_>],
        text: &str,
        base: Option<Level>,
    ) -> Result<Line> {
        let bidi = BidiInfo::new(text, base);
        let mut shaped_pieces = Vec::new();
        for p in &bidi.paragraphs {
            let (levels, runs) = bidi.visual_runs(p, p.range.clone());
            for run in runs {
                let rtl = levels[run.start].is_rtl();
                let mut script = text[run.clone()]
                    .chars()
                    .map(|c| c.script())
                    .find(|s| !matches!(s, Script::Common | Script::Inherited | Script::Unknown))
                    .unwrap_or(Script::Latin);
                let mut pieces: Vec<(Range<usize>, usize, Script)> = Vec::new();
                for (st, g) in text[run.clone()].grapheme_indices(true) {
                    let range = st + run.start..st + run.start + g.len();
                    if let Some(s) = g.chars().map(|c| c.script()).find(|s| {
                        !matches!(s, Script::Common | Script::Inherited | Script::Unknown)
                    }) {
                        script = s;
                    }
                    let font = faces
                        .iter()
                        .position(|f| {
                            g.chars()
                                .all(|c| ignorable(c) || f.glyph_index(c).is_some())
                        })
                        .ok_or_else(|| {
                            anyhow!("PDF font cannot render {g:?}; set FERRYMAN_PDF_FALLBACK_FONTS")
                        })?;
                    if let Some((prev, pf, ps)) = pieces
                        .last_mut()
                        .filter(|(_, pf, ps)| *pf == font && *ps == script)
                    {
                        let _ = (pf, ps);
                        prev.end = range.end;
                    } else {
                        pieces.push((range, font, script));
                    }
                }
                if rtl {
                    pieces.reverse();
                }
                for (range, font, script) in pieces {
                    let (part, face) = (&text[range], &faces[font]);
                    let mut buf = rustybuzz::UnicodeBuffer::new();
                    buf.push_str(part);
                    buf.set_direction(if rtl {
                        rustybuzz::Direction::RightToLeft
                    } else {
                        rustybuzz::Direction::LeftToRight
                    });
                    if let Ok(sc) = script.short_name().parse() {
                        buf.set_script(sc);
                    }
                    buf.guess_segment_properties();
                    let sh = rustybuzz::shape(face, &[], buf);
                    let mut cl: Vec<usize> = sh
                        .glyph_infos()
                        .iter()
                        .map(|i| i.cluster as usize)
                        .chain([part.len()])
                        .collect();
                    cl.sort_unstable();
                    cl.dedup();
                    let (upem, mut glyphs, mut width) = (
                        face.units_per_em() as f32,
                        Vec::with_capacity(sh.len()),
                        0.0,
                    );
                    for (info, pos) in sh.glyph_infos().iter().zip(sh.glyph_positions()) {
                        let start = info.cluster as usize;
                        let end = cl
                            .iter()
                            .copied()
                            .find(|&e| e > start)
                            .unwrap_or(part.len());
                        if info.glyph_id == 0 {
                            if !part[start..end].chars().all(ignorable) {
                                bail!(
                                    "PDF font lacks a shaped glyph for {:?}; set FERRYMAN_PDF_FALLBACK_FONTS",
                                    &part[start..end]
                                );
                            }
                            continue;
                        }
                        let adv = pos.x_advance as f32 / upem;
                        width += adv as f64;
                        glyphs.push(KrillaGlyph::new(
                            GlyphId::new(info.glyph_id),
                            adv,
                            pos.x_offset as f32 / upem,
                            pos.y_offset as f32 / upem,
                            pos.y_advance as f32 / upem,
                            start..end,
                            None,
                        ));
                    }
                    shaped_pieces.push(ShapedPiece {
                        font,
                        text: part.to_owned(),
                        glyphs,
                        width,
                    });
                }
            }
        }
        let width = shaped_pieces.iter().map(|p| p.width).sum();
        Ok(Line {
            pieces: shaped_pieces,
            width,
        })
    }

    pub(super) fn layout(&self, text: &str, width: f64, height: f64, init: f64) -> Result<Layout> {
        let clean = normalize_pdf_text(text, true);
        let text = clean.as_str();
        let safe_init = if init.is_finite() && init > 0.0 {
            init.min(1000.0)
        } else {
            12.0
        };
        let width = if width.is_finite() && width > 0.0 {
            width
        } else {
            100.0
        };
        let height = if height.is_finite() && height > 0.0 {
            height
        } else {
            100.0
        };
        let faces = self.build_faces()?;
        let mut size = safe_init.max(super::TR_MIN_SIZE);
        loop {
            let mut lines = Vec::new();
            let bidi = BidiInfo::new(text, None);
            for p in &bidi.paragraphs {
                for l in wrap(&text[p.range.clone()], width / size, |s| {
                    Ok(self.shape_dir(&faces, s, Some(p.level))?.width)
                })? {
                    lines.push(self.shape_dir(&faces, &l, Some(p.level))?);
                }
            }
            if lines.len() as f64 * size * super::TR_LEADING <= height || size <= super::TR_MIN_SIZE
            {
                return Ok(Layout { size, lines });
            }
            let next = (size * 0.94).max(super::TR_MIN_SIZE);
            if next >= size {
                return Ok(Layout { size, lines });
            }
            size = next;
        }
    }
}

pub(super) fn wrap(
    text: &str,
    max_w: f64,
    measure: impl Fn(&str) -> Result<f64>,
) -> Result<Vec<String>> {
    let (mut lines, mut start, mut last_fit) = (Vec::new(), 0, 0);
    for (end, kind) in unicode_linebreak::linebreaks(text) {
        while start < end && measure(text[start..end].trim_end())? > max_w {
            let split = if last_fit > start {
                last_fit
            } else {
                let mut fit = start;
                for (off, g) in text[start..end].grapheme_indices(true) {
                    let next = start + off + g.len();
                    if fit > start && measure(text[start..next].trim_end())? > max_w {
                        break;
                    }
                    fit = next;
                }
                fit
            };
            lines.push(text[start..split].trim_end().to_owned());
            start = split;
            while start < end && text[start..].starts_with([' ', '\t']) {
                start += 1;
            }
            last_fit = start;
        }
        last_fit = end;
        if kind == unicode_linebreak::BreakOpportunity::Mandatory && start < end {
            lines.push(text[start..end].trim_end().to_owned());
            start = end;
        }
    }
    Ok(lines)
}
