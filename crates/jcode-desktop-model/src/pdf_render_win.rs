//! Pure-memory Windows PDF rendering backed by WinRT `Windows.Data.Pdf`.
//!
//! No external Poppler binaries (`pdfinfo` / `pdftoppm`) are spawned and no
//! temporary files are written to disk.

use anyhow::{Context, Result, anyhow, ensure};
use std::{fmt, sync::Arc};
use windows::{
    Data::Pdf::{PdfDocument as WinRtPdfDocument, PdfPageRenderOptions},
    Graphics::Imaging::BitmapEncoder,
    Storage::Streams::{DataReader, DataWriter, InMemoryRandomAccessStream},
    core::Error as WinError,
};

const PNG_SIGNATURE: &[u8; 8] = b"\x89PNG\r\n\x1a\n";

/// `ERROR_WRONG_PASSWORD` mapped to HRESULT (`HRESULT_FROM_WIN32(1323)`).
const HRESULT_WRONG_PASSWORD: i32 = 0x8007_052Bu32 as i32;
/// WinRT/COM unavailable codes where falling back to Poppler is appropriate.
const HRESULT_CLASS_NOT_REGISTERED: i32 = 0x8004_0154u32 as i32;
const HRESULT_CLASS_NOT_AVAILABLE: i32 = 0x8004_0111u32 as i32;
const HRESULT_NOT_IMPL: i32 = 0x8000_4001u32 as i32;

pub(super) enum LoadError {
    /// The PDF is encrypted, corrupt, empty, or unsupported. Do not fall back.
    Rejected(anyhow::Error),
    /// The Windows.Data.Pdf WinRT runtime is unavailable on this host.
    Unavailable(anyhow::Error),
}

/// Thread-safe immutable PDF bytes plus validated page count.
///
/// Each `render_page` call loads the document from memory on the caller's
/// thread so WinRT objects never cross COM apartments.
pub(super) struct WinPdfDocument {
    bytes: Arc<[u8]>,
    pages: usize,
}

impl fmt::Debug for WinPdfDocument {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WinPdfDocument")
            .field("bytes_len", &self.bytes.len())
            .field("pages", &self.pages)
            .finish()
    }
}

impl WinPdfDocument {
    pub(super) fn from_bytes(bytes: Vec<u8>) -> std::result::Result<Self, LoadError> {
        let doc = load_document(&bytes)?;
        let password_protected = doc
            .IsPasswordProtected()
            .map_err(|error| classify_winrt_error("inspect PDF encryption state", error))?;
        if password_protected {
            return Err(LoadError::Rejected(anyhow!(
                "Encrypted PDFs are not supported"
            )));
        }
        let pages = doc
            .PageCount()
            .map_err(|error| classify_winrt_error("read PDF page count", error))?
            as usize;
        if pages == 0 {
            return Err(LoadError::Rejected(anyhow!("PDF contains no pages")));
        }
        Ok(Self {
            bytes: Arc::from(bytes),
            pages,
        })
    }

    pub(super) fn page_count(&self) -> usize {
        self.pages
    }

    pub(super) fn render_page(
        &self,
        page: usize,
        longest_edge: u32,
        max_png_bytes: u64,
    ) -> Result<Vec<u8>> {
        let doc = load_document(&self.bytes).map_err(|err| match err {
            LoadError::Rejected(error) | LoadError::Unavailable(error) => error,
        })?;
        let pdf_page = doc
            .GetPage((page - 1) as u32)
            .context("Could not access PDF page")?;
        let size = pdf_page.Size().context("Could not read PDF page size")?;
        ensure!(
            size.Width.is_finite()
                && size.Height.is_finite()
                && size.Width > 0.0
                && size.Height > 0.0,
            "Invalid PDF page dimensions"
        );
        let (dst_width, dst_height) = scale_to_longest_edge(size.Width, size.Height, longest_edge);

        let options = PdfPageRenderOptions::new().context("Could not create PDF render options")?;
        options
            .SetDestinationWidth(dst_width)
            .context("Could not set PDF render width")?;
        options
            .SetDestinationHeight(dst_height)
            .context("Could not set PDF render height")?;
        let encoder_id =
            BitmapEncoder::PngEncoderId().context("Could not resolve PNG bitmap encoder")?;
        options
            .SetBitmapEncoderId(encoder_id)
            .context("Could not set PDF PNG encoder")?;

        let output =
            InMemoryRandomAccessStream::new().context("Could not allocate PDF output stream")?;
        pdf_page
            .RenderWithOptionsToStreamAsync(&output, &options)
            .context("Could not start PDF page rendering")?
            .join()
            .context("PDF page rendering failed")?;

        let output_size = output.Size().context("Could not read rendered PNG size")?;
        ensure!(
            output_size <= max_png_bytes,
            "PDF renderer output exceeds its size limit"
        );
        let byte_len =
            u32::try_from(output_size).context("PDF renderer output exceeds its size limit")?;
        ensure!(byte_len > 0, "PDF renderer did not produce a PNG");

        output.Seek(0).context("Could not rewind rendered PNG")?;
        let reader =
            DataReader::CreateDataReader(&output).context("Could not read rendered PNG stream")?;
        let loaded = reader
            .LoadAsync(byte_len)
            .context("Could not load rendered PNG bytes")?
            .join()
            .context("Could not finish reading rendered PNG bytes")?;
        let mut png = vec![0u8; loaded as usize];
        reader
            .ReadBytes(&mut png)
            .context("Could not copy rendered PNG bytes")?;
        let _ = reader.DetachStream();

        ensure!(
            png.starts_with(PNG_SIGNATURE),
            "PDF renderer did not produce a PNG"
        );
        Ok(png)
    }
}

fn load_document(bytes: &[u8]) -> std::result::Result<WinRtPdfDocument, LoadError> {
    let stream = InMemoryRandomAccessStream::new()
        .map_err(|error| classify_winrt_error("allocate PDF memory stream", error))?;
    let writer = DataWriter::CreateDataWriter(&stream)
        .map_err(|error| classify_winrt_error("create PDF stream writer", error))?;
    writer
        .WriteBytes(bytes)
        .map_err(|error| classify_winrt_error("write PDF bytes", error))?;
    writer
        .StoreAsync()
        .map_err(|error| classify_winrt_error("store PDF bytes", error))?
        .join()
        .map_err(|error| classify_winrt_error("finish storing PDF bytes", error))?;
    writer
        .FlushAsync()
        .map_err(|error| classify_winrt_error("flush PDF stream", error))?
        .join()
        .map_err(|error| classify_winrt_error("finish flushing PDF stream", error))?;
    let _ = writer.DetachStream();
    stream
        .Seek(0)
        .map_err(|error| classify_winrt_error("rewind PDF stream", error))?;

    match WinRtPdfDocument::LoadFromStreamAsync(&stream) {
        Ok(op) => op.join().map_err(classify_load_error),
        Err(error) => Err(classify_load_error(error)),
    }
}

fn classify_load_error(error: WinError) -> LoadError {
    let code = error.code().0;
    if code == HRESULT_WRONG_PASSWORD {
        LoadError::Rejected(anyhow!("Encrypted PDFs are not supported"))
    } else if is_winrt_unavailable(code) {
        LoadError::Unavailable(anyhow!(
            "Windows native PDF renderer is unavailable (HRESULT 0x{:08X})",
            code as u32
        ))
    } else {
        // Do not echo raw document text or private details.
        LoadError::Rejected(anyhow!(
            "Windows PDF renderer rejected the document (corrupt or unsupported PDF)"
        ))
    }
}

fn classify_winrt_error(context: &str, error: WinError) -> LoadError {
    let code = error.code().0;
    if is_winrt_unavailable(code) {
        LoadError::Unavailable(anyhow!(
            "Windows native PDF renderer unavailable while trying to {context} (HRESULT 0x{:08X})",
            code as u32
        ))
    } else {
        LoadError::Rejected(anyhow!("Failed to {context} (HRESULT 0x{:08X})", code as u32))
    }
}

fn is_winrt_unavailable(code: i32) -> bool {
    matches!(
        code,
        HRESULT_CLASS_NOT_REGISTERED | HRESULT_CLASS_NOT_AVAILABLE | HRESULT_NOT_IMPL
    )
}

fn scale_to_longest_edge(width: f32, height: f32, longest_edge: u32) -> (u32, u32) {
    let target = longest_edge.max(1);
    let edge = target as f64;
    let w = width as f64;
    let h = height as f64;
    if w >= h {
        // Match Poppler's ceiling behavior while keeping exact ratios unchanged.
        let scaled_h = ((h * edge) / w).ceil().clamp(1.0, edge) as u32;
        (target, scaled_h)
    } else {
        let scaled_w = ((w * edge) / h).ceil().clamp(1.0, edge) as u32;
        (scaled_w, target)
    }
}

#[allow(dead_code)]
fn _assert_send_sync() {
    fn check<T: Send + Sync>() {}
    check::<WinPdfDocument>();
}
