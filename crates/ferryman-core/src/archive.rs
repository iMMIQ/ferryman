//! Bounded ZIP archive read/write shared by EPUB and DOCX.

use anyhow::{Context, Result, anyhow, ensure};
use std::fs::File;
use std::io::{Read, Seek, Write};
use std::path::Path;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipArchive, ZipWriter};

pub struct Entry {
    pub name: String,
    pub data: Vec<u8>,
    pub method: CompressionMethod,
    pub is_dir: bool,
}

#[derive(Clone, Copy)]
pub(crate) struct ArchiveLimits {
    pub entries: usize,
    pub entry_bytes: u64,
    pub total_bytes: u64,
}

impl Default for ArchiveLimits {
    fn default() -> Self {
        Self {
            entries: 10_000,
            entry_bytes: 128 * 1024 * 1024,
            total_bytes: 512 * 1024 * 1024,
        }
    }
}

pub struct ZipDoc {
    pub entries: Vec<Entry>,
}

impl ZipDoc {
    pub fn load(path: &Path) -> Result<Self> {
        let file = File::open(path).with_context(|| format!("open {}", path.display()))?;
        let mut za = ZipArchive::new(file).context("read zip")?;
        Ok(Self {
            entries: read_entries(&mut za, ArchiveLimits::default())?,
        })
    }

    pub fn find(&self, name: &str) -> Option<usize> {
        self.entries.iter().position(|e| e.name == name)
    }

    pub fn read_text(&self, name: &str) -> Result<String> {
        let idx = self
            .find(name)
            .ok_or_else(|| anyhow!("entry not found: {name}"))?;
        Ok(String::from_utf8_lossy(&self.entries[idx].data).into_owned())
    }

    pub fn write(&self, path: &Path, mimetype_first: bool) -> Result<()> {
        self.write_with_overrides(path, mimetype_first, &std::collections::HashMap::new())
    }

    pub fn write_with_overrides(
        &self,
        path: &Path,
        mimetype_first: bool,
        overrides: &std::collections::HashMap<usize, Vec<u8>>,
    ) -> Result<()> {
        let file = File::create(path).with_context(|| format!("create {}", path.display()))?;
        let mut zw = ZipWriter::new(file);
        if mimetype_first
            && let Some((idx, m)) = self
                .entries
                .iter()
                .enumerate()
                .find(|(_, e)| e.name == "mimetype")
        {
            let stored = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
            zw.start_file("mimetype", stored)?;
            zw.write_all(overrides.get(&idx).map_or(&m.data[..], Vec::as_slice))?;
        }
        for (idx, e) in self
            .entries
            .iter()
            .enumerate()
            .filter(|(_, e)| !(mimetype_first && e.name == "mimetype"))
        {
            if e.is_dir {
                zw.add_directory(&e.name, SimpleFileOptions::default())?;
            } else {
                zw.start_file(
                    &e.name,
                    SimpleFileOptions::default().compression_method(e.method),
                )?;
                zw.write_all(overrides.get(&idx).map_or(&e.data[..], Vec::as_slice))?;
            }
        }
        zw.finish().context("finish zip")?;
        Ok(())
    }
}

pub(crate) fn read_entries<R: Read + Seek>(
    za: &mut ZipArchive<R>,
    limits: ArchiveLimits,
) -> Result<Vec<Entry>> {
    ensure!(
        za.len() <= limits.entries,
        "archive exceeds entry count limit ({})",
        limits.entries
    );
    let mut advertised = 0u64;
    for i in 0..za.len() {
        let e = za.by_index(i)?;
        ensure!(
            e.size() <= limits.entry_bytes,
            "archive entry exceeds size limit: {}",
            e.name().context("decode archive entry name")?
        );
        advertised = advertised
            .checked_add(e.size())
            .context("archive size overflow")?;
        ensure!(
            advertised <= limits.total_bytes,
            "archive exceeds total decompressed size limit"
        );
    }
    let mut remaining = limits.total_bytes;
    let mut entries = Vec::with_capacity(za.len());
    let mut seen = std::collections::HashSet::with_capacity(za.len());
    for i in 0..za.len() {
        let e = za.by_index(i)?;
        let raw_name = e.name().context("decode archive entry name")?.into_owned();
        ensure!(
            is_safe_raw_entry_name(&raw_name),
            "archive contains unsafe entry path"
        );
        let Some(enclosed) = e.enclosed_name() else {
            anyhow::bail!("archive contains unsafe entry path");
        };
        let canonical = enclosed
            .components()
            .filter_map(|c| match c {
                std::path::Component::Normal(s) => Some(s.to_string_lossy().into_owned()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("/");
        ensure!(!canonical.is_empty(), "archive contains unsafe entry path");
        ensure!(
            seen.insert(canonical.clone()),
            "archive contains duplicate entry: {raw_name}"
        );
        let (is_dir, method) = (e.is_dir(), e.compression());
        let cap = limits.entry_bytes.min(remaining);
        let mut data = Vec::new();
        e.take(cap.saturating_add(1))
            .read_to_end(&mut data)
            .with_context(|| format!("decompress archive entry {raw_name}"))?;
        ensure!(
            data.len() as u64 <= cap,
            "archive decompressed byte limit exceeded"
        );
        remaining -= data.len() as u64;
        entries.push(Entry {
            name: canonical,
            data,
            method,
            is_dir,
        });
    }
    Ok(entries)
}

fn is_safe_raw_entry_name(name: &str) -> bool {
    if name.is_empty() || name.starts_with(['/', '\\']) || name.contains('\0') {
        return false;
    }
    let bytes = name.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return false;
    }
    for seg in name.split(['/', '\\']) {
        if seg == ".." {
            return false;
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn archive_limits_reject_count_entry_and_total_sizes() {
        let mut buf = Cursor::new(Vec::new());
        {
            let mut zw = ZipWriter::new(&mut buf);
            for (name, bytes) in [("a.txt", b"12345"), ("b.txt", b"67890")] {
                zw.start_file(name, SimpleFileOptions::default()).unwrap();
                zw.write_all(bytes).unwrap();
            }
            zw.finish().unwrap();
        }
        buf.set_position(0);
        let mut za = ZipArchive::new(buf).unwrap();
        for limits in [
            ArchiveLimits {
                entries: 1,
                entry_bytes: 100,
                total_bytes: 100,
            },
            ArchiveLimits {
                entries: 10,
                entry_bytes: 4,
                total_bytes: 100,
            },
            ArchiveLimits {
                entries: 10,
                entry_bytes: 10,
                total_bytes: 9,
            },
        ] {
            assert!(read_entries(&mut za, limits).is_err());
        }
        assert_eq!(
            read_entries(
                &mut za,
                ArchiveLimits {
                    entries: 2,
                    entry_bytes: 5,
                    total_bytes: 10
                }
            )
            .unwrap()
            .len(),
            2
        );

        // Unsafe entry paths (../, absolute, Windows drive prefix, internal ..) are rejected.
        for bad_name in [
            "../evil.txt",
            "/etc/passwd",
            "C:\\evil.txt",
            "a/../evil.txt",
        ] {
            let mut unsafe_buf = Cursor::new(Vec::new());
            {
                let mut zw = ZipWriter::new(&mut unsafe_buf);
                zw.start_file(bad_name, SimpleFileOptions::default())
                    .unwrap();
                zw.write_all(b"x").unwrap();
                zw.finish().unwrap();
            }
            unsafe_buf.set_position(0);
            let mut unsafe_za = ZipArchive::new(unsafe_buf).unwrap();
            assert!(
                read_entries(&mut unsafe_za, ArchiveLimits::default()).is_err(),
                "expected rejection for {bad_name}"
            );
        }

        // Valid non-canonical relative names are normalized to canonical forward-slash names.
        let mut norm_buf = Cursor::new(Vec::new());
        {
            let mut zw = ZipWriter::new(&mut norm_buf);
            zw.start_file("./word\\document.xml", SimpleFileOptions::default())
                .unwrap();
            zw.write_all(b"<doc/>").unwrap();
            zw.finish().unwrap();
        }
        norm_buf.set_position(0);
        let mut norm_za = ZipArchive::new(norm_buf).unwrap();
        let norm_entries = read_entries(&mut norm_za, ArchiveLimits::default()).unwrap();
        assert_eq!(norm_entries[0].name, "word/document.xml");

        // Canonical duplicate paths (word/document.xml vs ./word/document.xml) are rejected.
        let mut dup_buf = Cursor::new(Vec::new());
        {
            let mut zw = ZipWriter::new(&mut dup_buf);
            zw.start_file("word/document.xml", SimpleFileOptions::default())
                .unwrap();
            zw.write_all(b"a").unwrap();
            zw.start_file("./word/document.xml", SimpleFileOptions::default())
                .unwrap();
            zw.write_all(b"b").unwrap();
            zw.finish().unwrap();
        }
        dup_buf.set_position(0);
        let mut dup_za = ZipArchive::new(dup_buf).unwrap();
        assert!(read_entries(&mut dup_za, ArchiveLimits::default()).is_err());
    }
}
