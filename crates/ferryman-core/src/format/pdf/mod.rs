//! PDF backend: geometric paragraph extraction + krilla rendering merged into lopdf.

use crate::format::{Document, OutputMode, Segment, SegmentId};
use anyhow::{Context, Result, anyhow, bail, ensure};
use krilla::color::rgb;
use krilla::geom::{PathBuilder, Point, Rect, Transform};
use krilla::page::PageSettings;
use krilla::paint::Fill;
use krilla::surface::Surface;
use lopdf::{Dictionary, Object, ObjectId, Stream};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::Path;

const TR_SIZE_RATIO: f64 = 0.92;
const TR_LEADING: f64 = 1.42;
const TR_MIN_SIZE: f64 = 4.5;
const ASCENT: f64 = 0.82;
const DESCENT: f64 = 0.24;
const MAX_PDF_FILE_BYTES: u64 = 128 * 1024 * 1024;
const MAX_PDF_STREAM_DECOMPRESSED_BYTES: usize = 64 * 1024 * 1024;
const MAX_PDF_TOTAL_DECOMPRESSED_BYTES: usize = 512 * 1024 * 1024;

mod extract;
mod text;

use extract::{
    GeoCollector, MediaBoxGeo, PageCols, Para, angle_diff, build_paragraphs,
    find_two_column_gutter, merge_across_pages, normalize_cid_widths, page_cols, rot,
};
pub use text::PdfFont;

struct PageData {
    media: MediaBoxGeo,
    cols: PageCols,
    gutter: Option<f64>,
    paras: Vec<Para>,
}

pub struct PdfDoc {
    fonts: text::Fonts,
    raw: Vec<u8>,
    pages: Vec<PageData>,
    seg_index: Vec<(usize, usize)>,
}

impl PdfDoc {
    pub fn open(path: &Path) -> Result<Self> {
        let meta = fs::metadata(path).with_context(|| format!("stat pdf {}", path.display()))?;
        ensure!(
            meta.len() <= MAX_PDF_FILE_BYTES,
            "PDF {} exceeds maximum file size ({} bytes > {MAX_PDF_FILE_BYTES})",
            path.display(),
            meta.len()
        );
        let raw = fs::read(path).with_context(|| format!("read pdf {}", path.display()))?;
        validate_pdf_streams(&raw)
            .with_context(|| format!("validate streams in {}", path.display()))?;
        let mut doc = lopdf::Document::load_mem(&raw)
            .map_err(|e| anyhow!("parse {}: {e}", path.display()))?;
        if doc.is_encrypted() {
            bail!(
                "{} is encrypted; encrypted PDFs are not supported",
                path.display()
            );
        }
        validate_pdf_structure(&doc)
            .with_context(|| format!("validate structure of {}", path.display()))?;
        normalize_cid_widths(&mut doc);
        let mut collector = GeoCollector::default();
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            pdf_extract::output_doc(&doc, &mut collector)
        }))
        .map_err(|p| {
            let msg = p
                .downcast_ref::<&str>()
                .map(|s| (*s).to_string())
                .or_else(|| p.downcast_ref::<String>().cloned())
                .unwrap_or_else(|| "unknown".into());
            anyhow!(
                "pdf extractor panicked while parsing {}: {msg}",
                path.display()
            )
        })?
        .map_err(|e| anyhow!("extract text from {}: {e}", path.display()))?;

        let mut pages: Vec<_> = collector
            .pages
            .into_iter()
            .map(|(m, ls)| (m, build_paragraphs(ls, m)))
            .collect();
        merge_across_pages(&mut pages);
        let (mut page_data, mut seg_index) = (Vec::with_capacity(pages.len()), Vec::new());
        for (media, paras) in pages {
            let horiz_lines: Vec<_> = paras
                .iter()
                .flat_map(|p| &p.lines)
                .filter(|l| l.angle.abs() <= 0.1)
                .cloned()
                .collect();
            let gutter = find_two_column_gutter(&horiz_lines, media);
            let cols = page_cols(horiz_lines.iter()).unwrap_or(PageCols {
                x0: media.0,
                x1: media.2,
                leading: 13.5,
            });
            for (pi, p) in paras.iter().enumerate() {
                if p.translatable && p.merged_into.is_none() {
                    seg_index.push((page_data.len(), pi));
                }
            }
            page_data.push(PageData {
                media,
                cols,
                gutter,
                paras,
            });
        }
        ensure!(
            !seg_index.is_empty(),
            "no extractable text in {} (scanned/image-only PDF?)",
            path.display()
        );
        Ok(Self {
            fonts: text::Fonts::new(PdfFont::shared()?.clone())?,
            raw,
            pages: page_data,
            seg_index,
        })
    }
}

impl Document for PdfDoc {
    fn format_name(&self) -> &'static str {
        "pdf"
    }

    fn segments(&self) -> Vec<Segment> {
        self.seg_index
            .iter()
            .enumerate()
            .map(|(id, &(pi, xi))| Segment {
                id,
                text: self.pages[pi].paras[xi].text.clone(),
            })
            .collect()
    }

    fn write(
        &mut self,
        translations: &[(SegmentId, String)],
        out: &Path,
        mode: OutputMode,
    ) -> Result<()> {
        let mut tr_by_para: HashMap<(usize, usize), &str> = HashMap::new();
        for (id, tr) in translations {
            if tr.trim().is_empty() {
                continue;
            }
            let Some(&(p, x)) = self.seg_index.get(*id) else {
                continue;
            };
            let mut frags = vec![(p, x)];
            for (pi, pg) in self.pages.iter().enumerate() {
                for (xi, para) in pg.paras.iter().enumerate() {
                    if para.merged_into == Some((p, x)) {
                        frags.push((pi, xi));
                    }
                }
            }
            let weights: Vec<usize> = frags
                .iter()
                .map(|&(pi, xi)| {
                    self.pages[pi].paras[xi]
                        .lines
                        .iter()
                        .map(|l| l.text.len())
                        .sum::<usize>()
                        .max(1)
                })
                .collect();
            for (frag, piece) in frags.into_iter().zip(split_page_translation(tr, &weights)) {
                if !piece.trim().is_empty() || mode == OutputMode::Replace {
                    tr_by_para.insert(frag, piece);
                }
            }
        }

        let mut layouts = HashMap::new();
        let mut box_bounds: HashMap<(usize, usize), (f64, f64)> = HashMap::new();
        for (&(pi, xi), &tr) in &tr_by_para {
            let (pg, para) = (&self.pages[pi], &self.pages[pi].paras[xi]);
            let angle = para.lines[0].angle;
            let right_limit = if angle.abs() > 0.1 {
                para.x1
            } else {
                let col_limit = match pg.gutter {
                    Some(g) if para.x1 <= g => (g - para.size * 0.5).max(para.x1),
                    _ => pg.cols.x1.max(para.x1),
                };
                let neighbor_right = pg
                    .paras
                    .iter()
                    .enumerate()
                    .filter(|&(j, n)| {
                        j != xi
                            && angle_diff(n.lines[0].angle, angle) <= 0.1
                            && n.x0 > para.x1 - para.size * 0.5
                            && n.top > para.bot
                            && n.bot < para.top
                    })
                    .map(|(_, n)| n.x0)
                    .fold(f64::INFINITY, f64::min);
                if neighbor_right.is_finite() {
                    (neighbor_right - para.size * 0.5)
                        .min(col_limit)
                        .max(para.x1)
                } else {
                    col_limit
                }
            };
            let wrap_w = (right_limit - para.x0).max(para.size * 4.0);
            let bot = if mode == OutputMode::Replace {
                para.bot
            } else {
                let next_below = pg
                    .paras
                    .iter()
                    .enumerate()
                    .filter(|&(j, n)| {
                        j != xi
                            && angle_diff(n.lines[0].angle, angle) <= 0.1
                            && n.top < para.top - para.size * 0.3
                            && n.x0 < para.x0 + wrap_w
                            && n.x1 > para.x0
                    })
                    .map(|(_, n)| n.top)
                    .fold(f64::NEG_INFINITY, f64::max);
                if next_below.is_finite() {
                    next_below
                } else if angle.abs() > 0.1 {
                    let (llx, lly, urx, ury) = pg.media;
                    let min_rot_y = [(llx, lly), (urx, lly), (llx, ury), (urx, ury)]
                        .into_iter()
                        .map(|(x, y)| rot(-angle, x, y).1)
                        .fold(f64::INFINITY, f64::min);
                    (min_rot_y + 22.0).min(para.bot)
                } else {
                    pg.media.1 + 22.0
                }
            };
            let avail_h = (para.top - bot).max(para.size * 0.8);
            box_bounds.insert((pi, xi), (wrap_w, avail_h));
            if tr.trim().is_empty() {
                layouts.insert(
                    (pi, xi),
                    text::Layout {
                        size: (para.size * TR_SIZE_RATIO).max(TR_MIN_SIZE),
                        lines: Vec::new(),
                    },
                );
            } else {
                layouts.insert(
                    (pi, xi),
                    self.fonts
                        .layout(tr, wrap_w, avail_h, para.size * TR_SIZE_RATIO)?,
                );
            }
        }

        let (mut kdoc, mut rendered) = (krilla::Document::new(), Vec::new());
        for (i, pg) in self.pages.iter().enumerate() {
            if !pg
                .paras
                .iter()
                .enumerate()
                .any(|(xi, _)| layouts.contains_key(&(i, xi)))
            {
                continue;
            }
            let (llx, lly, urx, ury) = pg.media;
            let mut kpage = kdoc.start_page_with(
                PageSettings::from_wh((urx - llx).max(1.0) as f32, (ury - lly).max(1.0) as f32)
                    .context("invalid page size")?,
            );
            let mut surface = kpage.surface();
            let color = if mode == OutputMode::Replace {
                (17, 17, 17)
            } else {
                (58, 58, 58)
            };
            for (xi, para) in pg.paras.iter().enumerate() {
                let Some(layout) = layouts.get(&(i, xi)) else {
                    continue;
                };
                let (wrap_w, avail_h) = box_bounds
                    .get(&(i, xi))
                    .copied()
                    .unwrap_or((para.x1 - para.x0, para.top - para.bot));
                let angle = para.lines[0].angle;
                if mode == OutputMode::Replace {
                    let max_line_w = layout
                        .lines
                        .iter()
                        .map(|l| l.width * layout.size)
                        .fold(0.0_f64, f64::max);
                    let mask_w = (para.x1 - para.x0).max(max_line_w).min(wrap_w) + 2.0;
                    let (rx, ry) = rot(angle, para.x0 - 1.0, para.top + 1.0);
                    let (kx, ky) = ((rx - llx) as f32, (ury - ry) as f32);
                    if kx.is_finite()
                        && ky.is_finite()
                        && let Some(rect) = Rect::from_xywh(
                            kx,
                            ky,
                            mask_w.max(0.5) as f32,
                            (para.top - para.bot + 2.0).max(0.5) as f32,
                        )
                    {
                        let mut pb = PathBuilder::new();
                        pb.push_rect(rect);
                        if let Some(path) = pb.finish() {
                            surface.push_transform(&Transform::from_rotate_at(
                                (-angle.to_degrees()) as f32,
                                kx,
                                ky,
                            ));
                            surface.set_fill(Some(fill_rgb((255, 255, 255))));
                            surface.draw_path(&path);
                            surface.pop();
                        }
                    }
                }
                let (mut rx, mut ry) = rot(angle, para.x0, para.top - layout.size * ASCENT);
                for (li, line) in layout.lines.iter().enumerate() {
                    if li > 0
                        && (li as f64 + 1.0) * layout.size * TR_LEADING
                            > avail_h + layout.size * 0.5
                    {
                        break;
                    }
                    draw_line(
                        &mut surface,
                        &self.fonts,
                        pg.media,
                        rx,
                        ry,
                        layout.size,
                        angle,
                        line,
                        color,
                    );
                    let (dx, dy) = rot(angle, 0.0, -layout.size * TR_LEADING);
                    (rx, ry) = (rx + dx, ry + dy);
                }
            }
            if mode == OutputMode::Bilingual {
                let m = self.fonts.shape(&format!("[p. {}]", i + 1))?;
                draw_line(
                    &mut surface,
                    &self.fonts,
                    pg.media,
                    (llx + urx) / 2.0 - m.width * 3.5,
                    ury - 9.8,
                    7.0,
                    0.0,
                    &m,
                    (122, 136, 136),
                );
            }
            surface.finish();
            kpage.finish();
            rendered.push(i);
        }

        let mut doc = lopdf::Document::load_mem(&self.raw).context("re-parse pdf for writing")?;
        if !rendered.is_empty() {
            let kbytes = kdoc
                .finish()
                .map_err(|e| anyhow!("render translated pdf: {e:?}"))?;
            let mut kpdf = lopdf::Document::load_mem(&kbytes).context("load krilla pdf")?;
            let orig_pages: Vec<ObjectId> = doc.get_pages().into_values().collect();
            ensure!(
                orig_pages.len() == self.pages.len(),
                "page tree changed between open and write"
            );
            let obj_count = u32::try_from(kpdf.objects.len())
                .context("translated PDF overlay exceeds object count limit")?;
            // Reserve headroom for post-merge add_object calls (up to 5 per rendered page
            // in Replace mode) plus lopdf::Document::save's XRef allocation (+2).
            let post_merge_headroom = u32::try_from(rendered.len())
                .ok()
                .and_then(|n| n.checked_mul(5))
                .and_then(|n| n.checked_add(2))
                .ok_or_else(|| anyhow!("PDF object IDs overflow u32"))?;
            let start_id = doc
                .max_id
                .checked_add(1)
                .filter(|s| {
                    s.checked_add(obj_count)
                        .and_then(|end| end.checked_add(post_merge_headroom))
                        .is_some()
                })
                .ok_or_else(|| anyhow!("PDF object IDs overflow u32"))?;
            kpdf.renumber_objects_with(start_id);
            let kpages: Vec<ObjectId> = kpdf.get_pages().into_values().collect();
            let k_contents: Vec<Vec<u8>> = kpages
                .iter()
                .map(|&id| kpdf.get_page_content(id).unwrap_or_default())
                .collect();
            let skip = [
                kpdf.trailer
                    .get(b"Root")
                    .ok()
                    .and_then(|o| o.as_reference().ok()),
                kpdf.catalog()
                    .ok()
                    .and_then(|c| c.get(b"Pages").ok())
                    .and_then(|o| o.as_reference().ok()),
            ];
            for (id, obj) in kpdf.objects {
                if !skip.contains(&Some(id)) {
                    doc.objects.insert(id, obj);
                }
            }
            doc.max_id = kpdf.max_id;

            if mode == OutputMode::Bilingual {
                let mut insert_after = HashMap::new();
                for (idx, (&pi, &kid)) in rendered.iter().zip(&kpages).enumerate() {
                    let orig = orig_pages[pi];
                    let (llx, lly, urx, ury) = self.pages[pi].media;
                    if llx.abs() > 1e-3 || lly.abs() > 1e-3 {
                        let mut buf = format!("q 1 0 0 1 {llx:.2} {lly:.2} cm\n").into_bytes();
                        buf.extend_from_slice(&k_contents[idx]);
                        buf.extend_from_slice(b"\nQ\n");
                        let mut st = Stream::new(Dictionary::new(), buf);
                        let _ = st.compress();
                        let cid = doc.add_object(st);
                        doc.get_object_mut(kid)?
                            .as_dict_mut()?
                            .set("Contents", Object::Reference(cid));
                    }
                    let orig_dict = doc.get_dictionary(orig).ok();
                    let rotate = orig_dict
                        .and_then(|d| inherited(&doc, d, b"Rotate").cloned())
                        .and_then(|o| doc.dereference(&o).ok().and_then(|(_, v)| v.as_i64().ok()));
                    let crop_box = orig_dict
                        .and_then(|d| inherited(&doc, d, b"CropBox").cloned())
                        .and_then(|o| doc.dereference(&o).ok().map(|(_, v)| v.clone()));
                    let user_unit = orig_dict
                        .and_then(|d| d.get(b"UserUnit").ok().cloned())
                        .and_then(|o| doc.dereference(&o).ok().map(|(_, v)| v.clone()));
                    let dict = doc.get_object_mut(kid)?.as_dict_mut()?;
                    dict.set(
                        "MediaBox",
                        vec![
                            Object::Real(llx as f32),
                            Object::Real(lly as f32),
                            Object::Real(urx as f32),
                            Object::Real(ury as f32),
                        ],
                    );
                    if let Some(cb) = crop_box {
                        dict.set("CropBox", cb);
                    }
                    if let Some(uu) = user_unit {
                        dict.set("UserUnit", uu);
                    }
                    if let Some(r) = rotate {
                        dict.set("Rotate", r);
                    }
                    insert_after.insert(orig, kid);
                }
                let root = doc.catalog()?.get(b"Pages")?.as_reference()?;
                let mut ancestors = HashSet::new();
                let mut total_nodes = 0usize;
                splice_pages(
                    &mut doc,
                    root,
                    &insert_after,
                    &mut ancestors,
                    0,
                    &mut total_nodes,
                )?;
            } else {
                for (idx, (&pi, &kid)) in rendered.iter().zip(&kpages).enumerate() {
                    let orig = orig_pages[pi];
                    let (llx, lly, urx, ury) = self.pages[pi].media;
                    let res = doc.get_dictionary(kid)?.get(b"Resources")?.clone();
                    let (res, bytes) = prefix_font_keys(&doc, res, &k_contents[idx])?;
                    let mut xdict = Dictionary::new();
                    xdict.set("Type", "XObject");
                    xdict.set("Subtype", "Form");
                    xdict.set(
                        "BBox",
                        vec![
                            0.into(),
                            0.into(),
                            Object::Real((urx - llx) as f32),
                            Object::Real((ury - lly) as f32),
                        ],
                    );
                    xdict.set("Resources", res);
                    let mut xs = Stream::new(xdict, bytes);
                    let _ = xs.compress();
                    let xid = doc.add_object(xs);
                    doc.objects.remove(&kid);
                    let xname = format!("FerOverlay_{}_{}", pi, xid.0);
                    attach_xobject(&mut doc, orig, &xname, xid)?;
                    append_overlay_isolated(
                        &mut doc,
                        orig,
                        format!("q 1 0 0 1 {llx:.2} {lly:.2} cm /{xname} Do Q\n").into_bytes(),
                    )?;
                }
            }
        }
        ensure!(doc.max_id <= u32::MAX - 2, "PDF object IDs overflow u32");
        doc.save(out)
            .with_context(|| format!("write pdf {}", out.display()))?;
        Ok(())
    }
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    let first = needle[0];
    let mut i = 0;
    let limit = haystack.len() - needle.len();
    while i <= limit {
        if let Some(rel) = haystack[i..=limit].iter().position(|&b| b == first) {
            let pos = i + rel;
            if &haystack[pos..pos + needle.len()] == needle {
                return Some(pos);
            }
            i = pos + 1;
        } else {
            break;
        }
    }
    None
}

fn bounded_deflate_size(deflate: &[u8], limit: usize) -> Result<usize> {
    if deflate.is_empty() || deflate.len() > (u32::MAX as usize - 128) {
        return Ok(0);
    }
    let c_len = deflate.len() as u32;
    let u_len = limit.saturating_add(1).min(u32::MAX as usize - 1) as u32;
    let cd_offset = 31u32 + c_len;
    let mut buf = Vec::with_capacity(deflate.len() + 100);
    // Local file header (30 + 1 bytes)
    buf.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
    buf.extend_from_slice(&20u16.to_le_bytes());
    buf.extend_from_slice(&0u16.to_le_bytes());
    buf.extend_from_slice(&8u16.to_le_bytes());
    buf.extend_from_slice(&0u16.to_le_bytes());
    buf.extend_from_slice(&0u16.to_le_bytes());
    buf.extend_from_slice(&0u32.to_le_bytes());
    buf.extend_from_slice(&c_len.to_le_bytes());
    buf.extend_from_slice(&u_len.to_le_bytes());
    buf.extend_from_slice(&1u16.to_le_bytes());
    buf.extend_from_slice(&0u16.to_le_bytes());
    buf.push(b'a');
    buf.extend_from_slice(deflate);
    // Central directory header (46 + 1 bytes)
    buf.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
    buf.extend_from_slice(&20u16.to_le_bytes());
    buf.extend_from_slice(&20u16.to_le_bytes());
    buf.extend_from_slice(&0u16.to_le_bytes());
    buf.extend_from_slice(&8u16.to_le_bytes());
    buf.extend_from_slice(&0u16.to_le_bytes());
    buf.extend_from_slice(&0u16.to_le_bytes());
    buf.extend_from_slice(&0u32.to_le_bytes());
    buf.extend_from_slice(&c_len.to_le_bytes());
    buf.extend_from_slice(&u_len.to_le_bytes());
    buf.extend_from_slice(&1u16.to_le_bytes());
    buf.extend_from_slice(&0u16.to_le_bytes());
    buf.extend_from_slice(&0u16.to_le_bytes());
    buf.extend_from_slice(&0u16.to_le_bytes());
    buf.extend_from_slice(&0u16.to_le_bytes());
    buf.extend_from_slice(&0u32.to_le_bytes());
    buf.extend_from_slice(&0u32.to_le_bytes());
    buf.push(b'a');
    // End of central directory (22 bytes)
    buf.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
    buf.extend_from_slice(&0u16.to_le_bytes());
    buf.extend_from_slice(&0u16.to_le_bytes());
    buf.extend_from_slice(&1u16.to_le_bytes());
    buf.extend_from_slice(&1u16.to_le_bytes());
    buf.extend_from_slice(&47u32.to_le_bytes());
    buf.extend_from_slice(&cd_offset.to_le_bytes());
    buf.extend_from_slice(&0u16.to_le_bytes());

    let Ok(mut za) = zip::ZipArchive::new(std::io::Cursor::new(buf)) else {
        return Ok(0);
    };
    let Ok(mut entry) = za.by_index(0) else {
        return Ok(0);
    };
    let mut total = 0usize;
    let mut scratch = [0u8; 8192];
    loop {
        match std::io::Read::read(&mut entry, &mut scratch) {
            Ok(0) => break,
            Ok(n) => {
                total = total.saturating_add(n);
                ensure!(
                    total <= limit,
                    "PDF FlateDecode stream exceeds decompressed byte limit ({limit} bytes)"
                );
            }
            Err(_) => break,
        }
    }
    Ok(total)
}

/// Pre-scan raw PDF `stream`..`endstream` payloads for FlateDecode decompression bombs
/// before `lopdf::Document::load_mem` unpacks `/ObjStm` or `pdf-extract` unpacks content streams.
fn validate_pdf_streams(raw: &[u8]) -> Result<()> {
    let mut total_decompressed = 0usize;
    let mut pos = 0usize;
    while pos < raw.len() {
        let Some(rel) = find_subslice(&raw[pos..], b"stream") else {
            break;
        };
        let kw = pos + rel;
        let preceded_ok = kw == 0
            || matches!(
                raw[kw - 1],
                b' ' | b'\t' | b'\r' | b'\n' | b'>' | b']' | b')'
            );
        let after_kw = kw + 6;
        let data_start = if preceded_ok && raw[after_kw..].starts_with(b"\r\n") {
            Some(after_kw + 2)
        } else if preceded_ok && raw[after_kw..].starts_with(b"\n") {
            Some(after_kw + 1)
        } else {
            None
        };
        let Some(start) = data_start else {
            pos = after_kw;
            continue;
        };
        let Some(end_rel) = find_subslice(&raw[start..], b"endstream") else {
            break;
        };
        let data = &raw[start..start + end_rel];
        if data.len() >= 6 {
            let (cmf, flg) = (data[0], data[1]);
            let is_zlib = (cmf & 0x0f) == 8
                && (cmf >> 4) <= 7
                && ((u16::from(cmf) * 256 + u16::from(flg)) % 31 == 0);
            if is_zlib {
                let offset = if (flg & 0x20) != 0 { 6 } else { 2 };
                if offset < data.len() {
                    let rem_total =
                        MAX_PDF_TOTAL_DECOMPRESSED_BYTES.saturating_sub(total_decompressed);
                    let cap = MAX_PDF_STREAM_DECOMPRESSED_BYTES.min(rem_total);
                    let n = bounded_deflate_size(&data[offset..], cap)?;
                    total_decompressed = total_decompressed.saturating_add(n);
                    ensure!(
                        total_decompressed <= MAX_PDF_TOTAL_DECOMPRESSED_BYTES,
                        "PDF total decompressed stream size exceeds limit"
                    );
                }
            }
        }
        pos = start + end_rel + 9;
    }
    Ok(())
}

/// Pre-validate PDF `/Parent` chains and Form XObject `/Do` graphs so `pdf-extract`
/// cannot hit an uncatchable stack overflow on cyclic PDF structures.
fn validate_pdf_structure(doc: &lopdf::Document) -> Result<()> {
    let pages = doc.get_pages();
    let mut checked_forms = HashSet::new();
    for page_id in pages.into_values() {
        let mut visited = HashSet::new();
        visited.insert(page_id);
        let mut cur_id = page_id;
        for _ in 0..256 {
            let Ok(dict) = doc.get_dictionary(cur_id) else {
                break;
            };
            let Ok(parent) = dict.get(b"Parent") else {
                break;
            };
            let Ok(parent_id) = parent.as_reference() else {
                break;
            };
            ensure!(
                visited.insert(parent_id),
                "PDF page /Parent chain contains a cycle"
            );
            cur_id = parent_id;
        }
        if let Ok(dict) = doc.get_dictionary(cur_id)
            && dict.get(b"Parent").and_then(Object::as_reference).is_ok()
        {
            bail!("PDF page /Parent chain exceeds maximum depth");
        }

        if let Ok(page_dict) = doc.get_dictionary(page_id)
            && let Some(res_obj) = inherited(doc, page_dict, b"Resources")
            && let Some(res_dict) = resolve_dict(doc, res_obj)
            && let Some(xobjs) = res_dict
                .get(b"XObject")
                .ok()
                .and_then(|o| resolve_dict(doc, o))
        {
            let mut active = HashSet::new();
            validate_xobject_dict(doc, &xobjs, &mut active, &mut checked_forms, 0)?;
        }
    }
    Ok(())
}

fn validate_xobject_dict(
    doc: &lopdf::Document,
    xobjs: &Dictionary,
    active: &mut HashSet<ObjectId>,
    checked: &mut HashSet<ObjectId>,
    depth: usize,
) -> Result<()> {
    ensure!(
        depth <= 64,
        "PDF Form XObject nesting exceeds maximum depth"
    );
    for (_, val) in xobjs.iter() {
        let Ok(xid) = val.as_reference() else {
            continue;
        };
        let Ok(Object::Stream(st)) = doc.get_object(xid) else {
            continue;
        };
        let is_form = st.dict.get(b"Subtype").ok().and_then(|o| o.as_name().ok()) == Some(b"Form");
        if !is_form {
            continue;
        }
        ensure!(
            !active.contains(&xid),
            "PDF Form XObject contains a recursive reference cycle"
        );
        if checked.contains(&xid) {
            continue;
        }
        ensure!(
            checked.len() < 10_000,
            "PDF Form XObject count exceeds maximum limit"
        );
        active.insert(xid);

        let own_xobjs = st
            .dict
            .get(b"Resources")
            .ok()
            .and_then(|o| resolve_dict(doc, o))
            .and_then(|r| r.get(b"XObject").ok().and_then(|o| resolve_dict(doc, o)));

        // Inspect `Do` operators in the Form XObject stream against its active XObject map.
        let effective_xobjs = own_xobjs.as_ref().unwrap_or(xobjs);
        if let Ok(bytes) = st.decompressed_content()
            && let Ok(content) = lopdf::content::Content::decode(&bytes)
        {
            let mut do_refs = Dictionary::new();
            for op in &content.operations {
                if op.operator == "Do"
                    && let Some(Object::Name(name)) = op.operands.first()
                    && let Ok(target) = effective_xobjs.get(name)
                {
                    do_refs.set(name.clone(), target.clone());
                }
            }
            if !do_refs.is_empty() {
                validate_xobject_dict(doc, &do_refs, active, checked, depth + 1)?;
            }
        }

        if let Some(ref sub) = own_xobjs {
            validate_xobject_dict(doc, sub, active, checked, depth + 1)?;
        }

        active.remove(&xid);
        checked.insert(xid);
    }
    Ok(())
}

fn fill_rgb((r, g, b): (u8, u8, u8)) -> Fill {
    Fill {
        paint: rgb::Color::new(r, g, b).into(),
        ..Default::default()
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_line(
    s: &mut Surface<'_>,
    fonts: &text::Fonts,
    media: MediaBoxGeo,
    x: f64,
    y: f64,
    sz: f64,
    angle: f64,
    line: &text::Line,
    color: (u8, u8, u8),
) {
    let (kx, ky) = ((x - media.0) as f32, (media.3 - y) as f32);
    let (deg, sz_f32) = ((-angle.to_degrees()) as f32, sz as f32);
    if !kx.is_finite() || !ky.is_finite() || !deg.is_finite() || !sz_f32.is_finite() {
        return;
    }
    let tf = Transform::from_rotate_at(deg, kx, ky);
    if ![tf.sx(), tf.ky(), tf.kx(), tf.sy(), tf.tx(), tf.ty()]
        .into_iter()
        .all(f32::is_finite)
    {
        return;
    }
    s.push_transform(&tf);
    s.set_fill(Some(fill_rgb(color)));
    let mut adv = 0.0;
    for p in &line.pieces {
        let gx = kx + (adv * sz) as f32;
        if !p.glyphs.is_empty() && gx.is_finite() {
            s.draw_glyphs(
                Point::from_xy(gx, ky),
                &p.glyphs,
                fonts.fonts[p.font].krilla.clone(),
                &p.text,
                sz_f32,
                false,
            );
        }
        adv += p.width;
    }
    s.pop();
}

fn resolve_dict(doc: &lopdf::Document, obj: &Object) -> Option<Dictionary> {
    match obj {
        Object::Reference(id) => doc.get_dictionary(*id).ok().cloned(),
        Object::Dictionary(d) => Some(d.clone()),
        _ => None,
    }
}

fn inherited<'a>(
    doc: &'a lopdf::Document,
    mut dict: &'a Dictionary,
    key: &[u8],
) -> Option<&'a Object> {
    let mut visited = HashSet::new();
    for _ in 0..256 {
        if let Ok(v) = dict.get(key) {
            return Some(v);
        }
        let parent_id = dict.get(b"Parent").and_then(Object::as_reference).ok()?;
        if !visited.insert(parent_id) {
            return None;
        }
        dict = doc.get_dictionary(parent_id).ok()?;
    }
    None
}

fn splice_pages(
    doc: &mut lopdf::Document,
    node_id: ObjectId,
    after: &HashMap<ObjectId, ObjectId>,
    ancestors: &mut HashSet<ObjectId>,
    depth: usize,
    total_nodes: &mut usize,
) -> Result<usize> {
    ensure!(depth <= 256, "PDF page tree exceeds maximum depth");
    ensure!(ancestors.insert(node_id), "PDF page tree contains a cycle");
    *total_nodes += 1;
    ensure!(
        *total_nodes <= 200_000,
        "PDF page tree exceeds maximum node count"
    );
    let kids_obj = doc.get_dictionary(node_id)?.get(b"Kids")?;
    let kids = doc.dereference(kids_obj)?.1.as_array()?.clone();
    let (mut new_kids, mut count) = (Vec::with_capacity(kids.len()), 0usize);
    for kid in kids {
        let id = kid.as_reference()?;
        let is_pages = doc
            .get_dictionary(id)
            .ok()
            .and_then(|d| d.get(b"Type").ok())
            .and_then(|o| o.as_name().ok())
            == Some(b"Pages");
        new_kids.push(kid);
        if is_pages {
            count += splice_pages(doc, id, after, ancestors, depth + 1, total_nodes)?;
        } else {
            count += 1;
            if let Some(&new_id) = after.get(&id) {
                doc.get_object_mut(new_id)?
                    .as_dict_mut()?
                    .set("Parent", Object::Reference(node_id));
                new_kids.push(Object::Reference(new_id));
                count += 1;
            }
        }
    }
    ancestors.remove(&node_id);
    let node = doc.get_object_mut(node_id)?.as_dict_mut()?;
    node.set("Kids", Object::Array(new_kids));
    node.set("Count", count as i64);
    Ok(count)
}

fn prefix_font_keys(
    doc: &lopdf::Document,
    resources: Object,
    stream: &[u8],
) -> Result<(Object, Vec<u8>)> {
    let Some(mut res) = resolve_dict(doc, &resources) else {
        return Ok((resources, stream.to_vec()));
    };
    if let Some(fdict) = res.get(b"Font").ok().and_then(|o| resolve_dict(doc, o)) {
        let mut renamed = Dictionary::new();
        for (k, v) in fdict {
            renamed.set([b"Fer_".as_slice(), &k].concat(), v);
        }
        res.set("Font", Object::Dictionary(renamed));
    }
    let mut content = lopdf::content::Content::decode(stream)?;
    for op in &mut content.operations {
        if op.operator == "Tf"
            && let Some(Object::Name(name)) = op.operands.first_mut()
        {
            *name = [b"Fer_".as_slice(), name.as_slice()].concat();
        }
    }
    Ok((Object::Dictionary(res), content.encode()?))
}

fn ensure_dict_ref(
    doc: &mut lopdf::Document,
    owner: ObjectId,
    key: &[u8],
    fallback: Option<Dictionary>,
) -> Result<ObjectId> {
    match doc.get_dictionary(owner)?.get(key).ok().cloned() {
        Some(Object::Reference(r)) => Ok(r),
        other => {
            let base = other
                .and_then(|o| o.as_dict().ok().cloned())
                .or(fallback)
                .unwrap_or_default();
            let id = doc.add_object(Object::Dictionary(base));
            doc.get_object_mut(owner)?
                .as_dict_mut()?
                .set(key, Object::Reference(id));
            Ok(id)
        }
    }
}

fn attach_xobject(
    doc: &mut lopdf::Document,
    page_id: ObjectId,
    key: &str,
    xobj_id: ObjectId,
) -> Result<()> {
    let inh = inherited(doc, doc.get_dictionary(page_id)?, b"Resources")
        .and_then(|o| resolve_dict(doc, o));
    let res_id = ensure_dict_ref(doc, page_id, b"Resources", inh)?;
    let xdict_id = ensure_dict_ref(doc, res_id, b"XObject", None)?;
    doc.get_object_mut(xdict_id)?
        .as_dict_mut()?
        .set(key, Object::Reference(xobj_id));
    Ok(())
}

fn append_overlay_isolated(
    doc: &mut lopdf::Document,
    page_id: ObjectId,
    overlay: Vec<u8>,
) -> Result<()> {
    let q_push = doc.add_object(Stream::new(Dictionary::new(), b"q\n".to_vec()));
    let mut tail = b"\nQ\n".to_vec();
    tail.extend_from_slice(&overlay);
    let q_overlay = doc.add_object(Stream::new(Dictionary::new(), tail));
    let existing = doc.get_dictionary(page_id)?.get(b"Contents").ok().cloned();
    let mut list = vec![Object::Reference(q_push)];
    match existing {
        Some(Object::Reference(r)) => match doc.get_object(r) {
            Ok(Object::Array(arr)) => list.extend(arr.clone()),
            _ => list.push(Object::Reference(r)),
        },
        Some(Object::Array(arr)) => list.extend(arr),
        _ => {}
    }
    list.push(Object::Reference(q_overlay));
    doc.get_object_mut(page_id)?
        .as_dict_mut()?
        .set("Contents", Object::Array(list));
    Ok(())
}

fn split_page_translation<'a>(text: &'a str, weights: &[usize]) -> Vec<&'a str> {
    let total: usize = weights.iter().sum();
    let (mut cum, mut start, mut out) = (0, 0, Vec::with_capacity(weights.len()));
    for (i, &w) in weights.iter().enumerate() {
        cum += w;
        let end = if i + 1 == weights.len() {
            text.len()
        } else {
            let target = text.len().saturating_mul(cum) / total.max(1);
            unicode_linebreak::linebreaks(text)
                .map(|(e, _)| e)
                .filter(|&e| e >= start)
                .min_by_key(|&e| e.abs_diff(target))
                .unwrap_or(text.len())
        };
        out.push(text[start..end].trim());
        start = end;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    type TestLine<'a> = (f32, f32, f32, &'a str);
    type TestPage<'a> = (f32, f32, &'a [TestLine<'a>]);

    fn make_pdf(pages: &[TestPage<'_>]) -> Vec<u8> {
        let font = PdfFont::shared().unwrap().krilla.clone();
        let mut doc = krilla::Document::new();
        for &(w, h, lines) in pages {
            let mut page = doc.start_page_with(PageSettings::from_wh(w, h).unwrap());
            let mut s = page.surface();
            for &(x, y, sz, txt) in lines {
                s.draw_text(
                    Point::from_xy(x, y),
                    font.clone(),
                    sz,
                    txt,
                    false,
                    krilla::text::TextDirection::Auto,
                );
            }
            s.finish();
            page.finish();
        }
        doc.finish().unwrap()
    }

    #[test]
    fn normalize_wrap_and_paragraph_reconstruction() {
        assert_eq!(
            extract::normalize_line("ﬁghting\u{00A0}ﬂow . . . . . 12"),
            ("fighting flow 12".into(), true)
        );
        assert_eq!(
            extract::normalize_line("a   b\u{00AD}c"),
            ("a bc".into(), false)
        );
        assert_eq!(
            text::wrap("alpha beta gamma", 10.0, |s| Ok(s.chars().count() as f64)).unwrap(),
            vec!["alpha beta", "gamma"]
        );
        assert_eq!(extract::join_lines("hyphen-", "ated"), "hyphenated");
    }

    #[test]
    fn bilingual_replace_multipage_and_unicode_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("in.pdf");
        fs::write(
            &src,
            make_pdf(&[
                (
                    400.0,
                    500.0,
                    &[
                        (40.0, 60.0, 11.0, "First page continuation line here"),
                        (40.0, 110.0, 11.0, "Second paragraph."),
                    ],
                ),
                (400.0, 500.0, &[(40.0, 60.0, 11.0, "Second page text.")]),
            ]),
        )
        .unwrap();
        for mode in [OutputMode::Bilingual, OutputMode::Replace] {
            let out = dir.path().join(format!("{mode:?}.pdf"));
            let mut pdf = PdfDoc::open(&src).unwrap();
            assert_eq!(pdf.segments().len(), 3);
            pdf.write(
                &[
                    (0, "第一段中文译文。".into()),
                    (1, "مرحبا بالعالم".into()),
                    (2, "第二页译文。".into()),
                ],
                &out,
                mode,
            )
            .unwrap();
            let bytes = fs::read(&out).unwrap();
            assert_eq!(
                lopdf::Document::load_mem(&bytes).unwrap().get_pages().len(),
                if mode == OutputMode::Bilingual { 4 } else { 2 }
            );
            let extracted = pdf_extract::extract_text_from_mem(&bytes).unwrap();
            assert!(
                extracted.contains("第一段中文译文") && extracted.contains("第二页译文"),
                "{extracted:?}"
            );
        }
    }

    #[test]
    fn three_page_continuation_and_inherited_resources_replace() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("cont.pdf");
        fs::write(
            &src,
            make_pdf(&[
                (
                    600.0,
                    800.0,
                    &[(50.0, 60.0, 12.0, "First page continuation")],
                ),
                (
                    600.0,
                    800.0,
                    &[(50.0, 60.0, 12.0, "Second page continuation")],
                ),
                (
                    600.0,
                    800.0,
                    &[(50.0, 60.0, 12.0, "Third page continuation")],
                ),
            ]),
        )
        .unwrap();
        let mut pdf = PdfDoc::open(&src).unwrap();
        assert_eq!(pdf.segments().len(), 1);
        let out = dir.path().join("cont.out.pdf");
        pdf.write(
            &[(0, "第一页。第二页。第三页。".into())],
            &out,
            OutputMode::Replace,
        )
        .unwrap();
        let extracted = pdf_extract::extract_text_from_mem(&fs::read(&out).unwrap()).unwrap();
        assert!(
            extracted.contains("第一页") && extracted.contains("第三页"),
            "{extracted:?}"
        );
    }

    #[test]
    fn shared_resources_and_ctm_pages_keep_distinct_overlays_in_replace_mode() {
        use lopdf::{
            content::{Content, Operation},
            dictionary,
        };
        let mut doc = lopdf::Document::with_version("1.7");
        let pages_id = doc.new_object_id();
        let font = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type1",
            "BaseFont" => "Helvetica"
        });
        let shared_res = doc.add_object(dictionary! {
            "Font" => dictionary! { "F1" => font }
        });
        let mut kids = Vec::new();
        for lines in [
            vec![
                (50, 700, "First page long header line here"),
                (50, 660, "End."),
            ],
            vec![(50, 700, "Second page text.")],
        ] {
            let mut ops = vec![
                // Mutate page CTM without q/Q wrapper to verify overlay isolation
                Operation::new(
                    "cm",
                    vec![1.into(), 0.into(), 0.into(), 1.into(), 10.into(), 10.into()],
                ),
            ];
            for (x, y, text) in lines {
                ops.extend([
                    Operation::new("BT", vec![]),
                    Operation::new("Tf", vec!["F1".into(), 12.into()]),
                    Operation::new("Td", vec![x.into(), y.into()]),
                    Operation::new("Tj", vec![Object::string_literal(text)]),
                    Operation::new("ET", vec![]),
                ]);
            }
            let contents = Content { operations: ops }.encode().unwrap();
            let stream = doc.add_object(Stream::new(dictionary! {}, contents));
            let page = doc.add_object(dictionary! {
                "Type" => "Page",
                "Parent" => pages_id,
                "MediaBox" => vec![0.into(), 0.into(), 600.into(), 800.into()],
                "Resources" => Object::Reference(shared_res),
                "Contents" => stream
            });
            kids.push(Object::Reference(page));
        }
        doc.objects.insert(
            pages_id,
            dictionary! { "Type" => "Pages", "Kids" => kids, "Count" => 2 }.into(),
        );
        let catalog = doc.add_object(dictionary! { "Type" => "Catalog", "Pages" => pages_id });
        doc.trailer.set("Root", catalog);

        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("shared.pdf");
        doc.save(&src).unwrap();
        let out = dir.path().join("shared.out.pdf");

        let mut pdf = PdfDoc::open(&src).unwrap();
        assert_eq!(pdf.segments().len(), 3);
        pdf.write(
            &[
                (0, "第一页独立译文".into()),
                (1, "结束。".into()),
                (2, "第二页独立译文".into()),
            ],
            &out,
            OutputMode::Replace,
        )
        .unwrap();

        let bytes = fs::read(&out).unwrap();
        let out_doc = lopdf::Document::load_mem(&bytes).unwrap();
        let pages: Vec<ObjectId> = out_doc.get_pages().into_values().collect();
        let p0_content =
            String::from_utf8_lossy(&out_doc.get_page_content(pages[0]).unwrap()).into_owned();
        let p1_content =
            String::from_utf8_lossy(&out_doc.get_page_content(pages[1]).unwrap()).into_owned();
        assert!(p0_content.contains("q\n") && p0_content.contains("\nQ\n"));
        assert!(p0_content.contains("/FerOverlay_0_") && p1_content.contains("/FerOverlay_1_"));
        let extracted = pdf_extract::extract_text_from_mem(&bytes).unwrap();
        assert!(
            extracted.contains("第一页独立译文") && extracted.contains("第二页独立译文"),
            "{extracted:?}"
        );
    }

    #[test]
    fn normalize_cid_widths_bounds_extreme_ranges() {
        use lopdf::dictionary;
        let mut doc = lopdf::Document::with_version("1.7");
        let cid_font = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "CIDFontType2",
            "CIDSystemInfo" => dictionary! { "Registry" => Object::string_literal("Adobe") },
            "W" => vec![
                Object::Integer(0),
                Object::Integer(2_147_483_647),
                Object::Integer(500),
            ]
        });
        extract::normalize_cid_widths(&mut doc);
        let w = doc
            .get_dictionary(cid_font)
            .unwrap()
            .get(b"W")
            .unwrap()
            .as_array()
            .unwrap();
        assert!(!w.is_empty());
    }

    #[test]
    fn splice_pages_handles_over_256_pages_nodes_at_shallow_depth() {
        use lopdf::dictionary;
        let mut doc = lopdf::Document::with_version("1.7");
        let root = doc.new_object_id();
        let mut group_ids = Vec::new();
        for _ in 0..260 {
            let group = doc.new_object_id();
            let page = doc.add_object(dictionary! {
                "Type" => "Page",
                "Parent" => Object::Reference(group),
            });
            doc.objects.insert(
                group,
                Object::Dictionary(dictionary! {
                    "Type" => "Pages",
                    "Parent" => Object::Reference(root),
                    "Kids" => vec![Object::Reference(page)],
                    "Count" => 1,
                }),
            );
            group_ids.push(Object::Reference(group));
        }
        doc.objects.insert(
            root,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => group_ids,
                "Count" => 260,
            }),
        );
        let mut ancestors = HashSet::new();
        let mut total_nodes = 0usize;
        let count = splice_pages(
            &mut doc,
            root,
            &HashMap::new(),
            &mut ancestors,
            0,
            &mut total_nodes,
        )
        .unwrap();
        assert_eq!(count, 260);
    }

    #[test]
    fn bilingual_copies_crop_box_and_two_column_preserves_column_order() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("twocol.pdf");
        let raw = make_pdf(&[(
            600.0,
            800.0,
            &[
                (40.0, 100.0, 11.0, "Left column first line"),
                (40.0, 120.0, 11.0, "Left column second line"),
                (330.0, 100.0, 11.0, "Right column first line"),
                (330.0, 120.0, 11.0, "Right column second line"),
            ],
        )]);
        let mut doc = lopdf::Document::load_mem(&raw).unwrap();
        let p0 = *doc.get_pages().values().next().unwrap();
        doc.get_object_mut(p0).unwrap().as_dict_mut().unwrap().set(
            "CropBox",
            vec![10.into(), 10.into(), 590.into(), 790.into()],
        );
        doc.save(&src).unwrap();

        let mut pdf = PdfDoc::open(&src).unwrap();
        let segs: Vec<String> = pdf.segments().into_iter().map(|s| s.text).collect();
        let left_pos = segs
            .iter()
            .position(|s| s.contains("Left column second line"))
            .unwrap();
        let right_pos = segs
            .iter()
            .position(|s| s.contains("Right column first line"))
            .unwrap();
        assert!(left_pos < right_pos, "segs={segs:?}");

        let out = dir.path().join("twocol-bi.pdf");
        let trs: Vec<(SegmentId, String)> = (0..segs.len())
            .map(|i| (i, format!("译文段落 {i}")))
            .collect();
        pdf.write(&trs, &out, OutputMode::Bilingual).unwrap();
        let out_doc = lopdf::Document::load_mem(&fs::read(&out).unwrap()).unwrap();
        let pages: Vec<ObjectId> = out_doc.get_pages().into_values().collect();
        assert_eq!(pages.len(), 2);
        assert!(
            out_doc
                .get_dictionary(pages[1])
                .unwrap()
                .get(b"CropBox")
                .is_ok()
        );

        // CJK line joining omits spurious ASCII spaces; control chars do not emit .notdef glyphs.
        assert_eq!(extract::join_lines("人工", "智能"), "人工智能");
        assert_eq!(extract::join_lines("Hello", "world"), "Hello world");
        let fonts = text::Fonts::new(PdfFont::shared().unwrap().clone()).unwrap();
        let shaped = fonts.shape("Hello\tworld").unwrap();
        assert!(
            shaped
                .pieces
                .iter()
                .flat_map(|p| &p.glyphs)
                .all(|g| g.glyph_id.to_u32() != 0)
        );
        // Unicode line/paragraph separators and standalone CR normalize cleanly without font errors.
        let sep_layout = fonts
            .layout(
                "第一行\u{2028}第二行\u{2029}第三行\r第四行",
                400.0,
                200.0,
                12.0,
            )
            .unwrap();
        assert_eq!(sep_layout.lines.len(), 4);
        assert!(extract::angle_diff(std::f64::consts::PI, -std::f64::consts::PI) < 1e-9);

        // Empty/whitespace translations do not emit blank pages in Bilingual mode.
        let empty_out = dir.path().join("empty-bi.pdf");
        pdf.write(&[(0, "   ".into())], &empty_out, OutputMode::Bilingual)
            .unwrap();
        let empty_doc = lopdf::Document::load_mem(&fs::read(&empty_out).unwrap()).unwrap();
        assert_eq!(empty_doc.get_pages().len(), 1);

        // Standard Bidi format marks (LRM/RLM/ALM) are ignorable and never trigger missing-glyph errors.
        let bidi_shaped = fonts.shape("Hello \u{200E}\u{200F}\u{061C}World").unwrap();
        assert!(bidi_shaped.width > 0.0);

        // Cyclic /Parent chains and recursive Form XObject /Do loops are rejected before pdf-extract.
        let mut cyc_parent = lopdf::Document::with_version("1.5");
        let p_id = cyc_parent.new_object_id();
        let pages_id = cyc_parent.new_object_id();
        let cat_id = cyc_parent.new_object_id();
        let mut p_dict = Dictionary::new();
        p_dict.set("Type", "Page");
        p_dict.set("Parent", p_id);
        p_dict.set("MediaBox", vec![0.into(), 0.into(), 200.into(), 200.into()]);
        cyc_parent.objects.insert(p_id, Object::Dictionary(p_dict));
        let mut pages_dict = Dictionary::new();
        pages_dict.set("Type", "Pages");
        pages_dict.set("Kids", vec![p_id.into()]);
        pages_dict.set("Count", 1);
        cyc_parent
            .objects
            .insert(pages_id, Object::Dictionary(pages_dict));
        let mut cat_dict = Dictionary::new();
        cat_dict.set("Type", "Catalog");
        cat_dict.set("Pages", pages_id);
        cyc_parent
            .objects
            .insert(cat_id, Object::Dictionary(cat_dict));
        cyc_parent.trailer.set("Root", cat_id);
        assert!(validate_pdf_structure(&cyc_parent).is_err());

        let mut cyc_xobj = lopdf::Document::with_version("1.5");
        let x_id = cyc_xobj.new_object_id();
        let mut x_dict = Dictionary::new();
        x_dict.set("Type", "XObject");
        x_dict.set("Subtype", "Form");
        x_dict.set("BBox", vec![0.into(), 0.into(), 100.into(), 100.into()]);
        cyc_xobj.objects.insert(
            x_id,
            Object::Stream(Stream::new(x_dict, b"/F1 Do".to_vec())),
        );
        let p2_id = cyc_xobj.new_object_id();
        let pages2_id = cyc_xobj.new_object_id();
        let cat2_id = cyc_xobj.new_object_id();
        let mut xobj_map = Dictionary::new();
        xobj_map.set("F1", x_id);
        let mut res_dict = Dictionary::new();
        res_dict.set("XObject", Object::Dictionary(xobj_map));
        let mut p2_dict = Dictionary::new();
        p2_dict.set("Type", "Page");
        p2_dict.set("Parent", pages2_id);
        p2_dict.set("MediaBox", vec![0.into(), 0.into(), 200.into(), 200.into()]);
        p2_dict.set("Resources", Object::Dictionary(res_dict));
        cyc_xobj.objects.insert(p2_id, Object::Dictionary(p2_dict));
        let mut pages2_dict = Dictionary::new();
        pages2_dict.set("Type", "Pages");
        pages2_dict.set("Kids", vec![p2_id.into()]);
        pages2_dict.set("Count", 1);
        cyc_xobj
            .objects
            .insert(pages2_id, Object::Dictionary(pages2_dict));
        let mut cat2_dict = Dictionary::new();
        cat2_dict.set("Type", "Catalog");
        cat2_dict.set("Pages", pages2_id);
        cyc_xobj
            .objects
            .insert(cat2_id, Object::Dictionary(cat2_dict));
        cyc_xobj.trailer.set("Root", cat2_id);
        assert!(validate_pdf_structure(&cyc_xobj).is_err());

        // normalize_cid_widths resolves indirect references in /W instead of truncating.
        let mut cid_doc = lopdf::Document::with_version("1.5");
        let w_arr_id = cid_doc.add_object(Object::Array(vec![500.into(), 600.into()]));
        let mut cid_font = Dictionary::new();
        cid_font.set("CIDSystemInfo", Object::Dictionary(Dictionary::new()));
        cid_font.set(
            "W",
            vec![
                1.into(),
                Object::Array(vec![400.into()]),
                2.into(),
                w_arr_id.into(),
            ],
        );
        let font_id = cid_doc.add_object(Object::Dictionary(cid_font));
        normalize_cid_widths(&mut cid_doc);
        let new_w = cid_doc
            .get_dictionary(font_id)
            .unwrap()
            .get(b"W")
            .unwrap()
            .as_array()
            .unwrap();
        assert_eq!(new_w.len(), 2);
        assert_eq!(new_w[1].as_array().unwrap().len(), 3);
    }
}
