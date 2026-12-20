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

pub(super) fn angle_diff(a: f64, b: f64) -> f64 {
    let mut d = (a - b) % std::f64::consts::TAU;
    if d > std::f64::consts::PI {
        d -= std::f64::consts::TAU;
    } else if d < -std::f64::consts::PI {
        d += std::f64::consts::TAU;
    }
    d.abs()
}

fn angle_bucket(angle: f64) -> i64 {
    let norm = if angle <= -std::f64::consts::PI + 0.1 {
        angle + std::f64::consts::TAU
    } else {
        angle
    };
    (norm / 0.2).round() as i64
}

fn is_rtl_char(c: char) -> bool {
    matches!(
        unicode_bidi::bidi_class(c),
        unicode_bidi::BidiClass::R | unicode_bidi::BidiClass::AL
    )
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
    rtl_run: bool,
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
                x1: self.last_x1.max(self.x0),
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
        (self.max_gap, self.run_ws, self.rtl_run) = (0.0, 0.0, false);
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
        let (llx, lly, urx, ury) = if mb.llx.is_finite()
            && mb.lly.is_finite()
            && mb.urx.is_finite()
            && mb.ury.is_finite()
            && (mb.llx as f32).is_finite()
            && (mb.lly as f32).is_finite()
            && (mb.urx as f32).is_finite()
            && (mb.ury as f32).is_finite()
        {
            (
                mb.llx.min(mb.urx),
                mb.lly.min(mb.ury),
                mb.llx.max(mb.urx),
                mb.lly.max(mb.ury),
            )
        } else {
            (0.0, 0.0, 612.0, 792.0)
        };
        self.media = Some((llx, lly, urx, ury));
        Ok(())
    }
    fn end_page(&mut self) -> Result<(), pdf_extract::OutputError> {
        self.flush();
        if let Some(m) = self.media.take() {
            let mut lines = std::mem::take(&mut self.lines);
            sort_lines_reading_order(&mut lines, m);
            self.pages.push((m, lines));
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
        let size = font_size.abs()
            * (trm.m11 * trm.m22 - trm.m12 * trm.m21)
                .abs()
                .sqrt()
                .max(1e-6);
        if !size.is_finite() || size <= 0.0 || !width.is_finite() || !spacing.is_finite() {
            return Ok(());
        }
        let size = size.clamp(0.5, 1000.0);
        let angle = trm.m12.atan2(trm.m11);
        let (x, y) = rot(-angle, trm.m31, trm.m32);
        let adv = width.max(0.0) * size;
        if !angle.is_finite()
            || !x.is_finite()
            || !y.is_finite()
            || !adv.is_finite()
            || !(x as f32).is_finite()
            || !(y as f32).is_finite()
            || !((x + adv) as f32).is_finite()
        {
            return Ok(());
        }
        let same_baseline = !self.buf.is_empty()
            && (y - self.y).abs() <= size.max(self.size) * 0.35
            && angle_diff(angle, self.angle) <= 0.1;
        let is_combining = same_baseline
            && adv <= f64::EPSILON
            && x >= self.x0 - size * 0.25
            && x <= self.last_x1 + size * 0.25;
        let same_ltr = is_combining
            || (same_baseline && x >= self.last_x1 - size * 0.25 && x - self.last_x1 <= size * 1.7);
        let rtl_gap = self.x0 - (x + adv);
        let same_rtl = same_baseline
            && !same_ltr
            && rtl_gap >= -size * 0.25
            && rtl_gap <= size * 1.7
            && (self.rtl_run || self.buf.chars().any(is_rtl_char) || ch.chars().any(is_rtl_char));
        if !same_ltr && !same_rtl {
            self.flush();
            (self.x0, self.y, self.size, self.angle) = (x, y, size, angle);
            self.last_x1 = x + adv;
            self.rtl_run = ch.chars().any(is_rtl_char);
        } else {
            if same_rtl {
                self.rtl_run = true;
            }
            if ch == " " {
                self.run_ws += adv + spacing;
            } else if !is_combining {
                let gap = if same_rtl { rtl_gap } else { x - self.last_x1 };
                if gap > size * 0.14 && !self.buf.ends_with(' ') {
                    self.buf.push(' ');
                    self.run_ws += gap;
                }
                self.max_gap = self.max_gap.max(self.run_ws);
                self.run_ws = 0.0;
            }
            self.x0 = self.x0.min(x);
            self.last_x1 = self.last_x1.max(x + adv);
        }
        self.buf.push_str(ch);
        self.size = self.size.max(size);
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
        let (mut widths, mut i, mut valid) = (BTreeMap::new(), 0, true);
        while i + 1 < entries.len() && widths.len() < MAX_CID_ENTRIES {
            let Ok((_, c_obj)) = doc.dereference(&entries[i]) else {
                valid = false;
                break;
            };
            let Ok(c) = c_obj.as_i64() else {
                valid = false;
                break;
            };
            let Ok((_, next_obj)) = doc.dereference(&entries[i + 1]) else {
                valid = false;
                break;
            };
            if let Ok(wa) = next_obj.as_array() {
                for (j, w_raw) in wa.iter().enumerate() {
                    if widths.len() >= MAX_CID_ENTRIES {
                        break;
                    }
                    let Ok((_, w)) = doc.dereference(w_raw) else {
                        valid = false;
                        break;
                    };
                    if let (Some(g), Some(v)) = (c.checked_add(j as i64), num(w))
                        && (0..=MAX_CID).contains(&g)
                    {
                        widths.insert(g, v);
                    }
                }
                if !valid {
                    break;
                }
                i += 2;
            } else if let (Ok(last), Some(w)) = (
                next_obj.as_i64(),
                entries
                    .get(i + 2)
                    .and_then(|o| doc.dereference(o).ok().and_then(|(_, d)| num(d))),
            ) {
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
                valid = false;
                break;
            }
        }
        if !valid || widths.is_empty() {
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
        && angle_diff(l.angle, b.angle) <= 0.1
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

fn is_cjk_join(c: char) -> bool {
    matches!(
        c as u32,
        0x3000..=0x303F
            | 0x3040..=0x30FF
            | 0x3400..=0x4DBF
            | 0x4E00..=0x9FFF
            | 0xAC00..=0xD7AF
            | 0xF900..=0xFAFF
            | 0xFF01..=0xFF60
            | 0xFFE0..=0xFFE6
    )
}

pub(super) fn join_lines(a: &str, b: &str) -> String {
    if let Some(h) = a.strip_suffix('-')
        && b.chars().next().is_some_and(char::is_lowercase)
    {
        return format!("{h}{b}");
    }
    if a.chars().last().is_some_and(is_cjk_join) && b.chars().next().is_some_and(is_cjk_join) {
        return format!("{a}{b}");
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

fn sort_top_down(lines: &mut [RawLine]) {
    lines.sort_by(|a, b| {
        ((b.y * 2.0).round() as i64)
            .cmp(&((a.y * 2.0).round() as i64))
            .then_with(|| a.x0.total_cmp(&b.x0))
    });
}

pub(super) fn find_two_column_gutter(lines: &[RawLine], media: MediaBoxGeo) -> Option<f64> {
    let page_w = (media.2 - media.0).max(1.0);
    let min_x = media.0 + page_w * 0.25;
    let max_x = media.0 + page_w * 0.75;
    let min_gutter = (page_w * 0.025).max(8.0);

    // Collect narrow horizontal lines (< 60% of page width) to locate a clean vertical column gutter.
    let narrow: Vec<&RawLine> = lines
        .iter()
        .filter(|l| l.angle.abs() <= 0.1 && (l.x1 - l.x0) < page_w * 0.6)
        .collect();
    if narrow.len() < 4 {
        return None;
    }
    let mut intervals: Vec<(f64, f64)> = narrow.iter().map(|l| (l.x0, l.x1)).collect();
    intervals.sort_by(|a, b| a.0.total_cmp(&b.0));

    let mut best_gutter: Option<(f64, f64)> = None;
    let mut max_end = intervals[0].1;
    for &(x0, x1) in &intervals[1..] {
        if x0 - max_end >= min_gutter {
            let mid = (max_end + x0) * 0.5;
            if mid >= min_x && mid <= max_x {
                let left_ys: Vec<f64> =
                    narrow.iter().filter(|l| l.x1 <= mid).map(|l| l.y).collect();
                let right_ys: Vec<f64> =
                    narrow.iter().filter(|l| l.x0 >= mid).map(|l| l.y).collect();
                if left_ys.len() >= 2 && right_ys.len() >= 2 {
                    let l_min = left_ys.iter().copied().fold(f64::INFINITY, f64::min);
                    let l_max = left_ys.iter().copied().fold(f64::NEG_INFINITY, f64::max);
                    let r_min = right_ys.iter().copied().fold(f64::INFINITY, f64::min);
                    let r_max = right_ys.iter().copied().fold(f64::NEG_INFINITY, f64::max);
                    if l_min.max(r_min) <= l_max.min(r_max) + 12.0 {
                        let gap = x0 - max_end;
                        if best_gutter.is_none_or(|(_, g)| gap > g) {
                            best_gutter = Some((mid, gap));
                        }
                    }
                }
            }
        }
        max_end = max_end.max(x1);
    }
    best_gutter.map(|(mid, _)| mid)
}

fn sort_lines_reading_order(lines: &mut Vec<RawLine>, media: MediaBoxGeo) {
    let mut horiz = Vec::new();
    let mut rotated: BTreeMap<i64, Vec<RawLine>> = BTreeMap::new();
    for l in lines.drain(..) {
        if l.angle.abs() <= 0.1 {
            horiz.push(l);
        } else {
            rotated.entry(angle_bucket(l.angle)).or_default().push(l);
        }
    }

    if let Some(gutter) = find_two_column_gutter(&horiz, media) {
        let mut left = Vec::new();
        let mut right = Vec::new();
        let mut spans = Vec::new();
        for l in horiz {
            if l.x1 <= gutter {
                left.push(l);
            } else if l.x0 >= gutter {
                right.push(l);
            } else {
                spans.push(l);
            }
        }
        let col_top = left
            .iter()
            .chain(&right)
            .map(|l| l.y)
            .fold(f64::NEG_INFINITY, f64::max);
        let col_bot = left
            .iter()
            .chain(&right)
            .map(|l| l.y)
            .fold(f64::INFINITY, f64::min);
        let mut top_spans = Vec::new();
        let mut mid_spans = Vec::new();
        let mut bot_spans = Vec::new();
        for l in spans {
            if l.y > col_top {
                top_spans.push(l);
            } else if l.y < col_bot {
                bot_spans.push(l);
            } else {
                mid_spans.push(l);
            }
        }
        sort_top_down(&mut top_spans);
        sort_top_down(&mut left);
        sort_top_down(&mut right);
        sort_top_down(&mut mid_spans);
        sort_top_down(&mut bot_spans);
        lines.extend(top_spans);
        lines.extend(left);
        lines.extend(right);
        lines.extend(mid_spans);
        lines.extend(bot_spans);
    } else {
        sort_top_down(&mut horiz);
        lines.extend(horiz);
    }

    for (_, mut group) in rotated {
        sort_top_down(&mut group);
        lines.extend(group);
    }
}

pub(super) fn build_paragraphs(lines: Vec<RawLine>, media: MediaBoxGeo) -> Vec<Para> {
    if lines.is_empty() {
        return Vec::new();
    }
    let gutter = find_two_column_gutter(&lines, media);
    let col_key = |l: &RawLine| -> i64 {
        if l.angle.abs() > 0.1 {
            return 100 + angle_bucket(l.angle);
        }
        if let Some(g) = gutter {
            if l.x1 <= g {
                return 1;
            }
            if l.x0 >= g {
                return 2;
            }
        }
        0
    };
    let mut keys: Vec<i64> = lines.iter().map(col_key).collect();
    keys.sort_unstable();
    keys.dedup();
    let mut cols_by_key: BTreeMap<i64, PageCols> = BTreeMap::new();
    for key in keys {
        let subset: Vec<&RawLine> = lines.iter().filter(|l| col_key(l) == key).collect();
        if let Some(c) = page_cols(subset) {
            cols_by_key.insert(key, c);
        }
    }
    let fallback_cols = page_cols(&lines).unwrap();
    let mut groups: Vec<Vec<RawLine>> = Vec::new();
    for line in lines {
        let key = col_key(&line);
        let cols = cols_by_key.get(&key).copied().unwrap_or(fallback_cols);
        if groups.last().and_then(|g| g.last()).is_some_and(|p| {
            col_key(p) == key && can_continue(p, &line, cols.x1, cols.x0, Some(cols.leading))
        }) {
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
        .map(|(_, ps)| {
            page_cols(
                ps.iter()
                    .flat_map(|p| &p.lines)
                    .filter(|l| l.angle.abs() <= 0.1),
            )
        })
        .collect();
    for i in 1..pages.len() {
        let (Some(pc), Some(cc)) = (cols[i - 1], cols[i]) else {
            continue;
        };
        let prev_idx = pages[i - 1]
            .1
            .iter()
            .rposition(|p| p.lines[0].angle.abs() <= 0.1);
        let next_idx = pages[i]
            .1
            .iter()
            .position(|p| p.lines[0].angle.abs() <= 0.1);
        let (Some(pi), Some(ni)) = (prev_idx, next_idx) else {
            continue;
        };
        let merge = can_continue(
            pages[i - 1].1[pi].lines.last().unwrap(),
            &pages[i].1[ni].lines[0],
            pc.x1,
            cc.x0,
            None,
        );
        if merge {
            let text = pages[i].1[ni].text.clone();
            let prev = (i - 1, pi);
            let owner = pages[prev.0].1[prev.1].merged_into.unwrap_or(prev);
            let first = &mut pages[owner.0].1[owner.1];
            first.text = join_lines(&first.text, &text);
            first.translatable = first.text.chars().any(char::is_alphabetic);
            pages[i].1[ni].merged_into = Some(owner);
        }
    }
}
