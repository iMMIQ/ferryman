//! Multi-format golden corpus regression tests.
//!
//! Exercises realistic, complex documents across all 9 supported formats (`epub`, `docx`, `md`,
//! `pdf`, `srt`, `vtt`, `ass`, `lrc`, `txt`) in both `Bilingual` and `Replace` modes, verifying:
//! - Structural validity of every generated output (strict XML / PDF / text parsers)
//! - Preservation of non-translatable markup, metadata, styles, code, and controls
//! - Complete translation coverage and idempotent re-opening via `ferryman::format::open`

use ferryman::archive::ZipDoc;
use ferryman::format::{OutputMode, open};
use lopdf::{Dictionary, Object, Stream};
use std::fs;
use std::io::Write;
use std::path::Path;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipWriter};

fn fake_translations(segs: &[ferryman::format::Segment]) -> Vec<(usize, String)> {
    segs.iter()
        .map(|s| (s.id, format!("译文#{} [A&B <ok>]", s.id)))
        .collect()
}

fn write_zip_entries(path: &Path, entries: &[(&str, &[u8], CompressionMethod)]) {
    let mut zw = ZipWriter::new(fs::File::create(path).unwrap());
    for &(name, data, method) in entries {
        zw.start_file(
            name,
            SimpleFileOptions::default().compression_method(method),
        )
        .unwrap();
        zw.write_all(data).unwrap();
    }
    zw.finish().unwrap();
}

#[test]
fn golden_epub_multichapter_roundtrip() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("corpus.epub");

    let container = br#"<?xml version="1.0" encoding="UTF-8"?>
<container version="1.0" xmlns="urn:oasis:names:tc:opendocument:xmlns:container">
  <rootfiles>
    <rootfile full-path="OEBPS/content.opf" media-type="application/oebps-package+xml"/>
  </rootfiles>
</container>"#;

    let opf = br#"<?xml version="1.0" encoding="UTF-8"?>
<package xmlns="http://www.idpf.org/2007/opf" version="3.0">
  <manifest>
    <item id="nav" href="nav.xhtml" media-type="application/xhtml+xml" properties="nav"/>
    <item id="css" href="styles/main.css" media-type="text/css"/>
    <item id="ch1" href="text/ch1.xhtml" media-type="application/xhtml+xml"/>
    <item id="ch2" href="text/ch2.xhtml" media-type="application/xhtml+xml"/>
  </manifest>
  <spine>
    <itemref idref="nav"/>
    <itemref idref="ch1"/>
    <itemref idref="ch2"/>
  </spine>
</package>"#;

    let nav = br#"<?xml version="1.0" encoding="UTF-8"?>
<html xmlns="http://www.w3.org/1999/xhtml"><head><title>TOC</title></head><body><nav><ol><li>Navigation Entry</li></ol></nav></body></html>"#;

    let ch1 = br#"<?xml version="1.0" encoding="UTF-8"?>
<html xmlns="http://www.w3.org/1999/xhtml" xmlns:m="http://www.w3.org/1998/Math/MathML">
<head>
  <title>Chapter One</title>
  <link rel="stylesheet" href="../styles/main.css"/>
</head>
<body>
  <h1>Chapter 1 &mdash; Foundations</h1>
  <p>Design is <em>really</em> about <strong>human</strong> understanding &amp; clarity.</p>
  <pre>fn untouched() { println!("keep"); }</pre>
  <p>Inline formula <m:math><m:mi>E</m:mi><m:mo>=</m:mo><m:mi>m</m:mi></m:math> stays intact.</p>
  <svg width="20" height="20"><text>SVG_LABEL</text></svg>
  <hr/>
  <dl><dt>Affordance</dt><dd>A relationship between object and agent.</dd></dl>
</body>
</html>"#;

    let ch2 = br#"<?xml version="1.0" encoding="UTF-8"?>
<html xmlns="http://www.w3.org/1999/xhtml">
<head><title/></head>
<body>
  <table><tr><th>Metric</th><td>Latency under load</td></tr></table>
  <ol><li><a href="ch1.xhtml">Summary link</a><ol><li>Nested child item</li></ol></li></ol>
  <p><![CDATA[Raw A & B]]> <code>code_id</code></p>
</body>
</html>"#;

    write_zip_entries(
        &src,
        &[
            (
                "mimetype",
                b"application/epub+zip",
                CompressionMethod::Stored,
            ),
            (
                "META-INF/container.xml",
                container,
                CompressionMethod::Deflated,
            ),
            ("OEBPS/content.opf", opf, CompressionMethod::Deflated),
            ("OEBPS/nav.xhtml", nav, CompressionMethod::Deflated),
            (
                "OEBPS/styles/main.css",
                b"body{margin:1em;}",
                CompressionMethod::Deflated,
            ),
            ("OEBPS/text/ch1.xhtml", ch1, CompressionMethod::Deflated),
            ("OEBPS/text/ch2.xhtml", ch2, CompressionMethod::Deflated),
        ],
    );

    let mut doc = open(&src, None).unwrap();
    let segs = doc.segments();
    assert_eq!(segs.len(), 10, "segments={segs:?}");
    assert!(!segs.iter().any(|s| s.text.contains("Navigation Entry")));
    assert!(!segs.iter().any(|s| s.text.contains("untouched")));
    assert!(!segs.iter().any(|s| s.text.contains("SVG_LABEL")));

    let trs = fake_translations(&segs);
    for mode in [OutputMode::Bilingual, OutputMode::Replace] {
        let out = dir.path().join(format!("epub-{mode:?}.epub"));
        doc.write(&trs, &out, mode).unwrap();

        let z = ZipDoc::load(&out).unwrap();
        assert_eq!(z.entries[0].name, "mimetype");
        assert_eq!(z.entries[0].method, CompressionMethod::Stored);
        assert_eq!(
            z.read_text("OEBPS/styles/main.css").unwrap(),
            "body{margin:1em;}"
        );

        for chapter in ["OEBPS/text/ch1.xhtml", "OEBPS/text/ch2.xhtml"] {
            let xml = z.read_text(chapter).unwrap();
            // Verify strict well-formed XML tag nesting (including HTML named entities like &mdash;).
            let mut reader = quick_xml::Reader::from_str(&xml);
            reader.config_mut().check_end_names = true;
            loop {
                match reader.read_event() {
                    Ok(quick_xml::events::Event::Eof) => break,
                    Ok(_) => {}
                    Err(err) => panic!("{mode:?} {chapter} invalid XML ({err}):\n{xml}"),
                }
            }
        }

        let out_ch1 = z.read_text("OEBPS/text/ch1.xhtml").unwrap();
        let out_ch2 = z.read_text("OEBPS/text/ch2.xhtml").unwrap();
        assert!(out_ch1.contains(r#"<pre>fn untouched() { println!("keep"); }</pre>"#));
        assert!(out_ch1.contains("<svg width=\"20\" height=\"20\"><text>SVG_LABEL</text></svg>"));
        assert!(out_ch1.contains("译文#0"));
        assert!(out_ch2.contains("译文#9"));
        if mode == OutputMode::Bilingual {
            assert!(out_ch1.contains("class=\"hy-zh\""));
            assert!(out_ch1.contains("Affordance"));
        } else {
            assert!(!out_ch1.contains("Affordance"));
            assert!(out_ch1.contains("<em>") && out_ch1.contains("<strong>"));
        }

        // Re-opening generated EPUB succeeds cleanly.
        let reopened = open(&out, None).unwrap();
        assert!(!reopened.segments().is_empty());
    }
}

#[test]
fn golden_docx_multipart_roundtrip() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("corpus.docx");
    const W: &str = "http://schemas.openxmlformats.org/wordprocessingml/2006/main";

    let root_rels = br#"<?xml version="1.0" encoding="UTF-8"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="word/document.xml"/>
</Relationships>"#;

    let doc_rels = br#"<?xml version="1.0" encoding="UTF-8"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rIdH" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/header" Target="header1.xml"/>
  <Relationship Id="rIdF" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/footer" Target="footer1.xml"/>
  <Relationship Id="rIdN" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/footnotes" Target="footnotes.xml"/>
  <Relationship Id="rIdE" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/endnotes" Target="endnotes.xml"/>
</Relationships>"#;

    let document_xml = format!(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<w:document xmlns:w="{W}" xmlns:v="urn:schemas-microsoft-com:vml">
  <w:body>
    <w:p>
      <w:r><w:rPr><w:b/></w:rPr><w:t>Quarterly</w:t></w:r>
      <w:r><w:t xml:space="preserve"> Report &amp; Outlook</w:t></w:r>
      <w:del><w:r><w:delText>Removed Draft</w:delText></w:r></w:del>
    </w:p>
    <w:p>
      <w:r><w:t>Before page break</w:t><w:br w:type="page"/><w:t>After page break</w:t></w:r>
    </w:p>
    <w:tbl><w:tr><w:tc><w:p><w:r><w:t>Table Cell</w:t></w:r></w:p></w:tc></w:tr></w:tbl>
    <w:p>
      <w:pPr><w:sectPr/></w:pPr>
      <w:r><w:t>Final section</w:t><w:pict><v:shape><v:textbox><w:txbxContent><w:p><w:r><w:t>Callout box</w:t></w:r></w:p></w:txbxContent></v:textbox></v:shape></w:pict></w:r>
    </w:p>
  </w:body>
</w:document>"#
    );
    let header_xml = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?><w:hdr xmlns:w="{W}"><w:p><w:r><w:t>Confidential Header</w:t></w:r></w:p></w:hdr>"#
    );
    let footer_xml = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?><w:ftr xmlns:w="{W}"><w:p><w:r><w:t>Page Footer</w:t></w:r></w:p></w:ftr>"#
    );
    let footnotes_xml = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?><w:footnotes xmlns:w="{W}"><w:footnote w:id="1"><w:p><w:r><w:t>Footnote detail</w:t></w:r></w:p></w:footnote></w:footnotes>"#
    );
    let endnotes_xml = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?><w:endnotes xmlns:w="{W}"><w:endnote w:id="1"><w:p><w:r><w:t>Endnote reference</w:t></w:r></w:p></w:endnote></w:endnotes>"#
    );

    write_zip_entries(
        &src,
        &[
            ("_rels/.rels", root_rels, CompressionMethod::Deflated),
            (
                "word/_rels/document.xml.rels",
                doc_rels,
                CompressionMethod::Deflated,
            ),
            (
                "word/document.xml",
                document_xml.as_bytes(),
                CompressionMethod::Deflated,
            ),
            (
                "word/header1.xml",
                header_xml.as_bytes(),
                CompressionMethod::Deflated,
            ),
            (
                "word/footer1.xml",
                footer_xml.as_bytes(),
                CompressionMethod::Deflated,
            ),
            (
                "word/footnotes.xml",
                footnotes_xml.as_bytes(),
                CompressionMethod::Deflated,
            ),
            (
                "word/endnotes.xml",
                endnotes_xml.as_bytes(),
                CompressionMethod::Deflated,
            ),
        ],
    );

    let mut doc = open(&src, None).unwrap();
    let segs = doc.segments();
    assert_eq!(segs.len(), 10, "segments={segs:?}");
    assert!(!segs.iter().any(|s| s.text.contains("Removed Draft")));

    let trs = fake_translations(&segs);
    for mode in [OutputMode::Bilingual, OutputMode::Replace] {
        let out = dir.path().join(format!("docx-{mode:?}.docx"));
        doc.write(&trs, &out, mode).unwrap();
        let z = ZipDoc::load(&out).unwrap();
        for part in [
            "word/document.xml",
            "word/header1.xml",
            "word/footer1.xml",
            "word/footnotes.xml",
            "word/endnotes.xml",
        ] {
            let xml = z.read_text(part).unwrap();
            assert!(
                roxmltree::Document::parse(&xml).is_ok(),
                "{mode:?} {part} invalid XML:\n{xml}"
            );
            assert!(xml.contains("译文#"), "{mode:?} {part} missing translation");
        }
        let body = z.read_text("word/document.xml").unwrap();
        assert!(body.contains("<w:del><w:r><w:delText>Removed Draft</w:delText></w:r></w:del>"));
        assert!(body.contains(r#"<w:br w:type="page"/>"#));
        assert!(body.contains("<w:sectPr/>"));

        let reopened = open(&out, None).unwrap();
        assert!(!reopened.segments().is_empty());
    }
}

#[test]
fn golden_markdown_roundtrip() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("guide.md");
    let md = concat!(
        "---\n",
        "title: \"Ferryman: Guide\"\n",
        "tags: [rust, docs]\n",
        "---\n\n",
        "# Architecture Overview\n\n",
        "Use `ferryman-core` with [the docs](https://example.com/docs) and <https://example.org>.\n\n",
        "```rust\n",
        "fn keep_code() { assert_eq!(1 + 1, 2); }\n",
        "```\n\n",
        "| Component | Role |\n",
        "| --- | --- |\n",
        "| Parser | Extracts segments |\n\n",
        "> Quoted insight[^1].\n\n",
        "[^1]: Footnote explanation.\n"
    );
    fs::write(&src, md).unwrap();

    let mut doc = open(&src, None).unwrap();
    let segs = doc.segments();
    assert!(segs.len() >= 6, "segments={segs:?}");
    assert!(!segs.iter().any(|s| s.text.contains("keep_code")));
    assert!(!segs.iter().any(|s| s.text.contains("example.org")));

    let trs = fake_translations(&segs);
    for mode in [OutputMode::Bilingual, OutputMode::Replace] {
        let out = dir.path().join(format!("guide-{mode:?}.md"));
        doc.write(&trs, &out, mode).unwrap();
        let written = fs::read_to_string(&out).unwrap();
        assert!(written.starts_with("---\ntitle: \"Ferryman: Guide\"\n"));
        assert!(written.contains("fn keep_code() { assert_eq!(1 + 1, 2); }"));
        assert!(written.contains("(https://example.com/docs)"));
        assert!(written.contains("<https://example.org>"));
        assert!(written.contains("译文\\#0"));
        let reopened = open(&out, None).unwrap();
        assert!(!reopened.segments().is_empty());
    }
}

#[test]
fn golden_pdf_multipage_roundtrip() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("paper.pdf");

    let mut pdf = lopdf::Document::with_version("1.5");
    let pages_id = pdf.new_object_id();
    let font_id = pdf.add_object(Dictionary::from_iter([
        ("Type", Object::Name(b"Font".to_vec())),
        ("Subtype", Object::Name(b"Type1".to_vec())),
        ("BaseFont", Object::Name(b"Helvetica".to_vec())),
    ]));
    let resources_id = pdf.add_object(Dictionary::from_iter([(
        "Font",
        Object::Dictionary(Dictionary::from_iter([("F1", Object::Reference(font_id))])),
    )]));

    let mut kids = Vec::new();
    for (heading, body) in [
        (
            "Introduction to Layout Preservation",
            "This first paragraph tests geometric extraction and replacement.",
        ),
        (
            "Experimental Evaluation",
            "The second page verifies multi-page splicing and overlay isolation.",
        ),
    ] {
        let stream_bytes =
            format!("BT /F1 16 Tf 72 740 Td ({heading}) Tj /F1 11 Tf 0 -32 Td ({body}) Tj ET\n")
                .into_bytes();
        let content_id = pdf.add_object(Stream::new(Dictionary::new(), stream_bytes));
        let page_id = pdf.add_object(Dictionary::from_iter([
            ("Type", Object::Name(b"Page".to_vec())),
            ("Parent", Object::Reference(pages_id)),
            (
                "MediaBox",
                Object::Array(vec![0.into(), 0.into(), 595.into(), 842.into()]),
            ),
            ("Resources", Object::Reference(resources_id)),
            ("Contents", Object::Reference(content_id)),
        ]));
        kids.push(Object::Reference(page_id));
    }
    pdf.objects.insert(
        pages_id,
        Object::Dictionary(Dictionary::from_iter([
            ("Type", Object::Name(b"Pages".to_vec())),
            ("Count", Object::Integer(kids.len() as i64)),
            ("Kids", Object::Array(kids)),
        ])),
    );
    let catalog_id = pdf.add_object(Dictionary::from_iter([
        ("Type", Object::Name(b"Catalog".to_vec())),
        ("Pages", Object::Reference(pages_id)),
    ]));
    pdf.trailer.set("Root", catalog_id);
    pdf.save(&src).unwrap();

    let mut doc = open(&src, None).unwrap();
    let segs = doc.segments();
    assert!(segs.len() >= 2, "segments={segs:?}");
    let trs = fake_translations(&segs);

    for (mode, expected_pages) in [(OutputMode::Bilingual, 4), (OutputMode::Replace, 2)] {
        let out = dir.path().join(format!("paper-{mode:?}.pdf"));
        doc.write(&trs, &out, mode).unwrap();
        let loaded = lopdf::Document::load(&out).unwrap();
        assert_eq!(loaded.get_pages().len(), expected_pages);
        let reopened = open(&out, None).unwrap();
        assert!(!reopened.segments().is_empty());
    }
}

#[test]
fn golden_subtitles_and_plain_text_roundtrip() {
    let dir = tempfile::tempdir().unwrap();
    let cases: &[(&str, &str, &[&str])] = &[
        (
            "episode.srt",
            "1\n00:00:01,000 --> 00:00:03,500\nWelcome aboard.\n\n2\n00:00:04,000 --> 00:00:06,000\nLine one\nLine two\n",
            &[
                "00:00:01,000 --> 00:00:03,500",
                "00:00:04,000 --> 00:00:06,000",
            ],
        ),
        (
            "talk.vtt",
            "WEBVTT\n\nNOTE translator comment\n\n00:00:01.000 --> 00:00:03.000\nHello WebVTT!\n",
            &[
                "WEBVTT",
                "NOTE translator comment",
                "00:00:01.000 --> 00:00:03.000",
            ],
        ),
        (
            "anime.ass",
            "[Script Info]\nTitle: Demo\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:01.00,0:00:04.00,Default,,0,0,0,,Hello, world!\n",
            &[
                "[Script Info]",
                "Title: Demo",
                "Dialogue: 0,0:00:01.00,0:00:04.00,Default,,0,0,0,,",
            ],
        ),
        (
            "song.lrc",
            "[ti:Demo Song]\n[00:12.00]First lyric line\n[00:18.50]Second lyric line\n",
            &["[ti:Demo Song]", "[00:12.00]", "[00:18.50]"],
        ),
        (
            "notes.txt",
            "\u{FEFF}[Overview]\nFirst paragraph line.\n\nSecond paragraph line.\n",
            &["\u{FEFF}[Overview]"],
        ),
    ];

    for &(filename, content, must_keep) in cases {
        let src = dir.path().join(filename);
        fs::write(&src, content).unwrap();
        let mut doc = open(&src, None).unwrap();
        let segs = doc.segments();
        assert!(!segs.is_empty(), "{filename} yielded no segments");
        let trs = fake_translations(&segs);

        for mode in [OutputMode::Bilingual, OutputMode::Replace] {
            let out = dir.path().join(format!("{mode:?}-{filename}"));
            doc.write(&trs, &out, mode).unwrap();
            let written = fs::read_to_string(&out).unwrap();
            for marker in must_keep {
                assert!(
                    written.contains(marker),
                    "{filename} ({mode:?}) lost marker {marker:?}:\n{written}"
                );
            }
            assert!(
                written.contains("译文#"),
                "{filename} ({mode:?}) missing translation"
            );
            let reopened = open(&out, None).unwrap();
            assert!(!reopened.segments().is_empty());
        }
    }
}
