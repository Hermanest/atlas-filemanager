//! Document previews, split by backend: in-process readers (office formats, and PDF
//! on Windows), ImageMagick for PSD/PSB, and pdftoppm for PDF.
mod magick;
mod native;
mod pdftoppm;

pub(crate) use magick::image_file_to_preview;

use std::path::Path;

use atlas_model::preview_cache::PreviewResult;
use atlas_model::previewer::{PreviewFuture, Previewer};

const CSV_MAX_BYTES: usize = 2 * 1024 * 1024;

pub(super) struct DocumentPreviewer;

impl Previewer for DocumentPreviewer {
    fn id(&self) -> &'static str {
        "document"
    }

    fn extensions(&self) -> &'static [&'static str] {
        &[
            "docx", "csv", "tsv", "xls", "xlsx", "ods", "pptx", "psd", "psb",
        ]
    }

    fn preview<'a>(&'a self, path: &'a Path) -> PreviewFuture<'a> {
        Box::pin(super::decode_blocking(path, document_preview))
    }

    fn preview_bytes(&self, bytes: &[u8], ext: &str) -> Option<PreviewResult> {
        match ext {
            "docx" => Some(native::preview_docx_reader(std::io::Cursor::new(bytes), "")),
            "csv" | "tsv" => Some(native::delimited_bytes(
                bytes,
                if ext == "tsv" { b'\t' } else { b',' },
                bytes.len() >= CSV_MAX_BYTES,
            )),
            _ => None,
        }
    }

    fn preview_max_bytes(&self, ext: &str) -> Option<usize> {
        match ext {
            "docx" => Some(32 * 1024 * 1024),
            "csv" | "tsv" => Some(CSV_MAX_BYTES),
            _ => None,
        }
    }
}

fn document_preview(path: &Path) -> PreviewResult {
    if magick::is_layered_image(path) {
        return magick::layered_image_preview(path);
    }

    native::native_preview(path)
}

pub(super) struct PdfPreviewer;

impl Previewer for PdfPreviewer {
    fn id(&self) -> &'static str {
        "pdf"
    }

    fn extensions(&self) -> &'static [&'static str] {
        &["pdf"]
    }

    fn preview<'a>(&'a self, path: &'a Path) -> PreviewFuture<'a> {
        Box::pin(super::decode_blocking(path, preview_pdf))
    }

    fn preview_bytes(&self, bytes: &[u8], _ext: &str) -> Option<PreviewResult> {
        Some(PreviewResult::Binary {
            size: bytes.len() as u64,
        })
    }

    fn renders_via_temp_files(&self) -> bool {
        true
    }
}

fn preview_pdf(path: &Path) -> PreviewResult {
    if super::is_cloud_placeholder(path) {
        return super::offline_preview();
    }
    // Windows ships a PDF renderer; pdftoppm on PATH is only the fallback.
    native::pdf_preview(path).unwrap_or_else(|| pdftoppm::pdftoppm_preview(path))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Cursor, Write};

    fn docx(xml: &[u8]) -> Vec<u8> {
        let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
        zip.start_file(
            "word/document.xml",
            zip::write::SimpleFileOptions::default(),
        )
        .unwrap();
        zip.write_all(xml).unwrap();
        zip.finish().unwrap().into_inner()
    }

    #[tokio::test]
    async fn docx_loads_without_extension_registry() {
        let file = tempfile::Builder::new().suffix(".DOCX").tempfile().unwrap();
        let xml = br#"<w:document xmlns:w="urn:word"><w:body><w:p><w:r><w:t>Hello </w:t></w:r><w:r><w:t>world &amp; &#xE9;</w:t><w:tab/><w:t>next</w:t></w:r></w:p></w:body></w:document>"#;
        std::fs::write(file.path(), docx(xml)).unwrap();
        let (tx, rx) = flume::unbounded();
        super::super::load_preview(
            atlas_model::layout_tree::TileId(1),
            file.path().to_path_buf(),
            tx,
        )
        .await;
        let atlas_model::app_state::BgResult::PreviewReady { result, .. } = rx.recv().unwrap()
        else {
            panic!("missing preview")
        };
        assert!(
            matches!(result, PreviewResult::Document { blocks, .. } if blocks == ["Hello world & é\tnext"])
        );
    }

    #[tokio::test]
    async fn docx_inside_zip_uses_document_preview() {
        let inner = docx(br#"<document><p><t>Inside ZIP</t></p></document>"#);
        let file = tempfile::Builder::new().suffix(".zip").tempfile().unwrap();
        let mut writer = zip::ZipWriter::new(std::fs::File::create(file.path()).unwrap());
        writer
            .start_file("docs/sample.docx", zip::write::SimpleFileOptions::default())
            .unwrap();
        writer.write_all(&inner).unwrap();
        writer.finish().unwrap();
        let (tx, rx) = flume::unbounded();
        super::super::load_archive_preview(
            atlas_model::layout_tree::TileId(2),
            file.path().to_path_buf(),
            "docs/sample.docx".into(),
            tx,
        )
        .await;
        let atlas_model::app_state::BgResult::PreviewReady { result, .. } = rx.recv().unwrap()
        else {
            panic!("missing preview")
        };
        assert!(
            matches!(result, PreviewResult::Document { blocks, .. } if blocks == ["Inside ZIP"])
        );
    }
}
