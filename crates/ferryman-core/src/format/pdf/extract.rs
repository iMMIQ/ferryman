//! Geometric PDF text extraction, CID /W normalization, and paragraph reconstruction.

use super::{ASCENT, DESCENT};
use lopdf::{Object, ObjectId};
use pdf_extract::OutputDev;
use std::collections::BTreeMap;

const LIGATURES: &[(char, &str)] = &[
    ('\u{FB00}', "ff"),
    ('\u{FB01}', "fi"),
    ('\u{FB02}', "fl"),
    ('\u{FB03}', "ffi"),
    ('\u{FB04}', "ffl"),
    ('\u{FB05}', "st"),
    ('\u{FB06}', "st"),
];
pub(super) type MediaBoxGeo = (f64, f64, f64, f64);

pub(super) fn rot(angle: f64, x: f64, y: f64) -> (f64, f64) {
    let (s, c) = angle.sin_cos();
    (x * c - y * s, x * s + y * c)
}

pub(super) fn normalize_line(raw: &str) -> (String, bool) {
    let (mut out, mut chars, mut leader) = (
        String::with_capacity(raw.len()),
        raw.chars().peekable(),
        false,
    );
    let sp = |o: &mut String| {
        if !o.is_empty() && !o.ends_with(' ') {
            o.push(' ');
        }
    };
    while let Some(c) = chars.next() {
        if matches!(c, '.' | '·') {
            let mut dots = 1usize;
            for n in chars.clone() {
                if matches!(n, '.' | '·') {
                    dots += 1;
                } else if n != ' ' {
                    break;
                }
            }
            if dots >= 4 {
                leader = true;
                sp(&mut out);
                while matches!(chars.peek(), Some('.' | '·' | ' ')) {
                    chars.next();
                }
                continue;
            }
        }
        match c {
            '\u{00AD}' | '\u{FEFF}' => {}
            ' ' | '\u{00A0}' | '\u{2007}'..='\u{200A}' | '\u{202F}' => sp(&mut out),
            c if (c as u32) < 0x20 || (0x7F..0xA0).contains(&(c as u32)) => {}
            c => match LIGATURES.iter().find(|(l, _)| *l == c) {
                Some((_, exp)) => out.push_str(exp),
                None => out.push(c),
            },
        }
    }
    (out.trim_end().to_string(), leader)
}

#[derive(Debug, Clone)]
pub(super) struct RawLine {
    pub(super) text: String,
    pub(super) x0: f64,
    pub(super) x1: f64,
    pub(super) y: f64,
    pub(super) size: f64,
    pub(super) angle: f64,
    pub(super) max_gap: f64,
}

#[derive(Default)]
pub(super) struct GeoCollector {
    pub(super) pages: Vec<(MediaBoxGeo, Vec<RawLine>)>,
    media: Option<MediaBoxGeo>,
    lines: Vec<RawLine>,
    buf: String,
    x0: f64,
    y: f64,
    size: f64,
    angle: f64,
    max_gap: f64,
    run_ws: f64,
    last_x1: f64,
}

impl GeoCollector {
    fn flush(&mut self) {
        if self.buf.is_empty() {
            return;
        }
        let (text, leader) = normalize_line(&self.buf);
        if !text.is_empty() {
            self.lines.push(RawLine {
                text,
                x0: self.x0,
                x1: self.last_x1,
                y: self.y,
                size: self.size,
                angle: self.angle,
                max_gap: if leader {
                    self.size * 8.0
                } else {
                    self.max_gap
                },
            });
        }
        self.buf.clear();
        (self.max_gap, self.run_ws) = (0.0, 0.0);
    }
}

impl OutputDev for GeoCollector {
    fn begin_page(
        &mut self,
        _: u32,
        mb: &pdf_extract::MediaBox,
        _: Option<(f64, f64, f64, f64)>,
    ) -> Result<(), pdf_extract::OutputError> {
        self.flush();
        self.media = Some((
            mb.llx.min(mb.urx),
            mb.lly.min(mb.ury),
            mb.llx.max(mb.urx),
            mb.lly.max(mb.ury),
        ));
        Ok(())
    }
    fn end_page(&mut self) -> Result<(), pdf_extract::OutputError> {
        self.flush();
        if let Some(m) = self.media.take() {
            self.lines.sort_by(|a, b| {
                ((b.y * 2.0).round() as i64)
                    .cmp(&((a.y * 2.0).round() as i64))
                    .then_with(|| a.x0.total_cmp(&b.x0))
            });
            self.pages.push((m, std::mem::take(&mut self.lines)));
        }
        Ok(())
    }
    fn output_character(
        &mut self,
        trm: &pdf_extract::Transform,
        width: f64,
        spacing: f64,
        font_size: f64,
        ch: &str,
    ) -> Result<(), pdf_extract::OutputError> {
        if ch.is_empty() {
            return Ok(());
        }
        let size = font_size
            * (trm.m11 * trm.m22 - trm.m12 * trm.m21)
                .abs()
                .sqrt()
                .max(1e-6);
        if !size.is_finite() || size <= 0.0 {
            return Ok(());
        }
        let size = size.clamp(0.5, 1000.0);
        let angle = trm.m12.atan2(trm.m11);
        let (x, y) = rot(-angle, trm.m31, trm.m32);
        let adv = width * size;
        let same = !self.buf.is_empty()
            && (y - self.y).abs() <= size.max(self.size) * 0.35
            && (angle - self.angle).abs() <= 0.1
            && x >= self.last_x1 - size * 0.25
            && x - self.last_x1 <= size * 1.7;
        if !same {
            self.flush();
            (self.x0, self.y, self.size, self.angle) = (x, y, size, angle);
        } else if ch == " " {
            self.run_ws += adv + spacing;
        } else {
            let gap = x - self.last_x1;
            if gap > size * 0.14 && !self.buf.ends_with(' ') {
                self.buf.push(' ');
                self.run_ws += gap;
            }
            self.max_gap = self.max_gap.max(self.run_ws);
            self.run_ws = 0.0;
        }
        self.buf.push_str(ch);
        self.size = self.size.max(size);
        self.last_x1 = x + adv;
        Ok(())
    }
    fn begin_word(&mut self) -> Result<(), pdf_extract::OutputError> {
        Ok(())
    }
    fn end_word(&mut self) -> Result<(), pdf_extract::OutputError> {
        Ok(())
    }
    fn end_line(&mut self) -> Result<(), pdf_extract::OutputError> {
        Ok(())
    }
}

pub(super) fn normalize_cid_widths(doc: &mut lopdf::Document) {
    let num = |o: &Object| match o {
        Object::Integer(i) => Some(*i as f64),
        Object::Real(r) => Some(*r as f64),
        _ => None,
    };
    let ids: Vec<ObjectId> = doc
        .objects
        .iter()
        .filter(|(_, o)| {
            o.as_dict()
                .is_ok_and(|d| d.has(b"CIDSystemInfo") && d.get(b"W").is_ok())
        })
        .map(|(id, _)| *id)
        .collect();
    for id in ids {
        let entries = match doc.get_object(id).and_then(|o| o.as_dict()?.get(b"W")) {
            Ok(Object::Reference(r)) => doc
                .get_object(*r)
                .and_then(|o| o.as_array().cloned())
                .unwrap_or_default(),
            Ok(Object::Array(a)) => a.clone(),
            _ => continue,
        };
        const MAX_CID: i64 = 65_535;
        const MAX_CID_ENTRIES: usize = 65_536;
        let (mut widths, mut i) = (BTreeMap::new(), 0);
        while i + 1 < entries.len() && widths.len() < MAX_CID_ENTRIES {
            let Ok(c) = entries[i].as_i64() else { break };
            if let Ok(wa) = entries[i + 1].as_array() {
                for (j, w) in wa.iter().enumerate() {
                    if widths.len() >= MAX_CID_ENTRIES {
                        break;
                    }
                    if let (Some(g), Some(v)) = (c.checked_add(j as i64), num(w))
                        && (0..=MAX_CID).contains(&g)
                    {
                        widths.insert(g, v);
                    }
                }
                i += 2;
            } else if let (Ok(last), Some(w)) =
                (entries[i + 1].as_i64(), entries.get(i + 2).and_then(num))
            {
                let start = c.max(0);
                let end = last.min(MAX_CID);
                if start <= end {
                    for g in start..=end {
                        if widths.len() >= MAX_CID_ENTRIES {
                            break;
                        }
                        widths.insert(g, w);
                    }
                }
                i += 3;
            } else {
                break;
            }
        }
        if widths.is_empty() {
            continue;
        }
        let (mut new_w, mut run): (Vec<Object>, Vec<(i64, f64)>) = (Vec::new(), Vec::new());
        for (g, v) in widths {
            if run
                .last()
                .is_some_and(|&(last, _)| last + 1 != g || run.len() >= 100)
            {
                new_w.push(Object::Integer(run[0].0));
                new_w.push(Object::Array(
                    run.drain(..)
                        .map(|(_, v)| {
                            if (v - v.round()).abs() < 1e-6 {
                                Object::Integer(v.round() as i64)
                            } else {
                                Object::Real(v as f32)
                            }
                        })
                        .collect(),
                ));
            }
            run.push((g, v));
        }
        if !run.is_empty() {
            new_w.push(Object::Integer(run[0].0));
            new_w.push(Object::Array(
                run.into_iter()
                    .map(|(_, v)| {
                        if (v - v.round()).abs() < 1e-6 {
                            Object::Integer(v.round() as i64)
                        } else {
                            Object::Real(v as f32)
                        }
                    })
                    .collect(),
            ));
        }
        if let Ok(d) = doc.get_object_mut(id).and_then(Object::as_dict_mut) {
            d.set(b"W", Object::Array(new_w));
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub(super) struct PageCols {
    pub(super) x0: f64,
    pub(super) x1: f64,
    pub(super) leading: f64,
}

pub(super) fn page_cols<'a>(lines: impl IntoIterator<Item = &'a RawLine>) -> Option<PageCols> {
    let list: Vec<&RawLine> = lines.into_iter().collect();
    if list.is_empty() {
        return None;
    }
    let (mut starts, mut sizes): (Vec<_>, Vec<_>) = list.iter().map(|l| (l.x0, l.size)).unzip();
    starts.sort_by(f64::total_cmp);
    sizes.sort_by(f64::total_cmp);
    let mid = starts.len() / 2;
    let body = sizes[mid];
    let mut deltas: Vec<f64> = list
        .windows(2)
        .map(|w| w[0].y - w[1].y)
        .filter(|&d| d > body * 0.3 && d < body * 3.0)
        .collect();
    deltas.sort_by(f64::total_cmp);
    let leading = deltas
        .get(deltas.len().saturating_sub(1) / 2)
        .copied()
        .unwrap_or(body * 1.35)
        .max(body * 0.9);
    Some(PageCols {
        x0: starts[mid],
        x1: list.iter().map(|l| l.x1).fold(f64::MIN, f64::max),
        leading,
    })
}

fn is_page_num(s: &str) -> bool {
    let t = s.trim();
    !t.is_empty()
        && t.chars().count() <= 5
        && (t.chars().all(|c| c.is_ascii_digit()) || t.chars().all(|c| "ivxlcdm".contains(c)))
}

fn can_continue(
    l: &RawLine,
    b: &RawLine,
    prev_x1: f64,
    next_x0: f64,
    lead_ref: Option<f64>,
) -> bool {
    let smax = l.size.max(b.size);
    (l.size - b.size).abs() <= 0.18 * smax
        && (l.angle - b.angle).abs() <= 0.1
        && l.max_gap <= 6.0 * smax
        && b.max_gap <= 6.0 * smax
        && !is_page_num(&l.text)
        && !is_page_num(&b.text)
        && l.x1 >= prev_x1 - l.size * 1.7
        && b.x0 <= next_x0 + 0.6 * b.size
        && lead_ref.is_none_or(|r| {
            let d = l.y - b.y;
            d >= 0.35 * smax && d <= 2.0 * r
        })
}

pub(super) fn join_lines(a: &str, b: &str) -> String {
    if let Some(h) = a.strip_suffix('-')
        && b.chars().next().is_some_and(char::is_lowercase)
    {
        return format!("{h}{b}");
    }
    format!("{a} {b}")
}

pub(super) struct Para {
    pub(super) lines: Vec<RawLine>,
    pub(super) text: String,
    pub(super) x0: f64,
    pub(super) x1: f64,
    pub(super) top: f64,
    pub(super) bot: f64,
    pub(super) size: f64,
    pub(super) translatable: bool,
    pub(super) merged_into: Option<(usize, usize)>,
}

impl Para {
    fn new(lines: Vec<RawLine>) -> Self {
        let mut sizes: Vec<f64> = lines.iter().map(|l| l.size).collect();
        sizes.sort_by(f64::total_cmp);
        let text = lines.iter().fold(String::new(), |acc, l| {
            if acc.is_empty() {
                l.text.clone()
            } else {
                join_lines(&acc, &l.text)
            }
        });
        Self {
            x0: lines.iter().map(|l| l.x0).fold(f64::MAX, f64::min),
            x1: lines.iter().map(|l| l.x1).fold(f64::MIN, f64::max),
            top: lines.first().map_or(0.0, |l| l.y + l.size * ASCENT),
            bot: lines.last().map_or(0.0, |l| l.y - l.size * DESCENT),
            size: sizes[sizes.len() / 2],
            translatable: text.chars().any(char::is_alphabetic),
            lines,
            text,
            merged_into: None,
        }
    }
}

pub(super) fn build_paragraphs(lines: Vec<RawLine>) -> Vec<Para> {
    let Some(cols) = page_cols(&lines) else {
        return Vec::new();
    };
    let mut groups: Vec<Vec<RawLine>> = Vec::new();
    for line in lines {
        if groups
            .last()
            .and_then(|g| g.last())
            .is_some_and(|p| can_continue(p, &line, cols.x1, cols.x0, Some(cols.leading)))
        {
            groups.last_mut().unwrap().push(line);
        } else {
            groups.push(vec![line]);
        }
    }
    groups.into_iter().map(Para::new).collect()
}

pub(super) fn merge_across_pages(pages: &mut [(MediaBoxGeo, Vec<Para>)]) {
    let cols: Vec<_> = pages
        .iter()
        .map(|(_, ps)| page_cols(ps.iter().flat_map(|p| &p.lines)))
        .collect();
    for i in 1..pages.len() {
        let (Some(pc), Some(cc)) = (cols[i - 1], cols[i]) else {
            continue;
        };
        let merge = match (pages[i - 1].1.last(), pages[i].1.first()) {
            (Some(p), Some(c)) => {
                can_continue(p.lines.last().unwrap(), &c.lines[0], pc.x1, cc.x0, None)
            }
            _ => false,
        };
        if merge {
            let text = pages[i].1[0].text.clone();
            let prev = (i - 1, pages[i - 1].1.len() - 1);
            let owner = pages[prev.0].1[prev.1].merged_into.unwrap_or(prev);
            let first = &mut pages[owner.0].1[owner.1];
            first.text = join_lines(&first.text, &text);
            first.translatable = first.text.chars().any(char::is_alphabetic);
            pages[i].1[0].merged_into = Some(owner);
        }
    }
}
