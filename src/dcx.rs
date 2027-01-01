//! DCX multi-page PCX bundle (Microsoft FAX format).
//!
//! DCX is a thin wrapper that concatenates multiple PCX files into one
//! container. It was originally used for fax pages and document scans
//! where a single logical document spans multiple bitmap pages.
//!
//! On-disk layout:
//!
//! ```text
//!   [4-byte LE magic]                — 0x3ADE_68B1
//!   [u32 LE × up to 1024 entries]    — byte offsets of each PCX page
//!     - Entries are non-zero offsets into the file.
//!     - The list is terminated by a 0x00000000 sentinel entry, OR by
//!       the natural cap of 1024 entries (1023 pages + sentinel).
//!     - Empty slots after the sentinel may be padded with zeros so the
//!       offset table always occupies a fixed 4 KiB region in the
//!       writer's view; readers MUST stop at the first zero.
//!   [PCX file 1]                     — at offset[0]
//!   [PCX file 2]                     — at offset[1]
//!   ...
//! ```
//!
//! Each embedded PCX file is a stand-alone, valid PCX 5.0 stream
//! (header + RLE pixel data + optional VGA tail palette). The container
//! does not interpret PCX page contents — it only locates them.

use crate::error::{PcxError as Error, Result};
use crate::image::{Frame, PcxImage};
use crate::options::DecodeOptions;

/// 4-byte little-endian magic that prefixes every DCX file.
pub const DCX_MAGIC: u32 = 0x3ADE_68B1;

/// Maximum number of PCX pages in a single DCX bundle. The on-disk
/// offset table holds 1024 u32 LEs and one of those slots is reserved
/// for the terminating zero, so up to 1023 pages can be carried.
pub const DCX_MAX_PAGES: usize = 1023;

/// `true` when `input` starts with the DCX magic.
pub(crate) fn is_dcx(input: &[u8]) -> bool {
    input.len() >= 4 && u32::from_le_bytes([input[0], input[1], input[2], input[3]]) == DCX_MAGIC
}

/// Slice a DCX bundle into its stand-alone PCX pages (magic check,
/// offset table, per-page byte ranges). The end of a page is the start
/// of the next, or EOF for the last — PCX has no length field of its
/// own.
pub(crate) fn page_slices(input: &[u8]) -> Result<Vec<&[u8]>> {
    let offsets = parse_offset_table(input)?;
    let mut pages = Vec::with_capacity(offsets.len());
    for (i, &start) in offsets.iter().enumerate() {
        let end = offsets.get(i + 1).copied().unwrap_or(input.len());
        if end > input.len() || end < start {
            return Err(Error::invalid(format!(
                "DCX: page {i} offset range [{start}..{end}] out of file bounds (len {})",
                input.len()
            )));
        }
        pages.push(&input[start..end]);
    }
    Ok(pages)
}

/// [`crate::decode_all`]: every page of a DCX bundle as a [`Frame`]
/// (native layout, `delay` `None`, `index` = page number), or the one
/// image of a plain PCX file.
pub(crate) fn decode_all_with(input: &[u8], opts: &DecodeOptions) -> Result<Vec<Frame>> {
    if !is_dcx(input) {
        return Ok(vec![Frame::new(
            crate::decoder::decode_image(input, opts)?,
            0,
        )]);
    }
    let pages = page_slices(input)?;
    let mut out = Vec::with_capacity(pages.len());
    for (i, page) in pages.iter().enumerate() {
        let img = crate::decoder::decode_page(page, opts)
            .map_err(|e| Error::invalid(format!("DCX: page {i} parse failed: {e}")))?;
        out.push(Frame::new(img, i as u32));
    }
    Ok(out)
}

/// One decoded DCX bundle — the pre-contract shape; [`crate::decode_all`]
/// returns `Vec<Frame>` instead.
#[deprecated(note = "use oxideav_pcx::decode_all (IMAGE_CRATE_API)")]
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct DcxImage {
    /// One [`PcxImage`] per page in the bundle (packed `Rgba`, the
    /// pre-contract flatten). `pages.len() ≤ DCX_MAX_PAGES`.
    pub pages: Vec<PcxImage>,
}

/// Parse a DCX file into packed-`Rgba` pages — the pre-contract shape.
/// [`crate::decode_all`] returns the native layouts.
#[deprecated(note = "use oxideav_pcx::decode_all (IMAGE_CRATE_API)")]
#[allow(deprecated)]
pub fn parse_dcx(input: &[u8]) -> Result<DcxImage> {
    if !is_dcx(input) {
        // Keep the historical error shape for a non-DCX input.
        parse_offset_table(input)?;
    }
    let pages = decode_all_with(input, &DecodeOptions::default())?
        .into_iter()
        .map(|f| f.image.into_legacy_layout())
        .collect();
    Ok(DcxImage { pages })
}

/// Parse the DCX offset table and return the in-bundle byte offsets of
/// each PCX page. Used internally by [`crate::decode_all`] but also
/// exposed for callers that want to demux pages lazily.
pub fn parse_offset_table(input: &[u8]) -> Result<Vec<usize>> {
    checked_offsets(input, input.len())
}

// Container readers only need the prefix and the total file length.
pub(crate) fn checked_offsets(input: &[u8], file_len: usize) -> Result<Vec<usize>> {
    if input.len() < 4 {
        return Err(Error::invalid("DCX: file shorter than magic (4 bytes)"));
    }
    let magic = u32::from_le_bytes([input[0], input[1], input[2], input[3]]);
    if magic != DCX_MAGIC {
        return Err(Error::invalid(format!(
            "DCX: bad magic 0x{:08X} (expected 0x{:08X})",
            magic, DCX_MAGIC
        )));
    }
    // Walk the offset table: every 4-byte LE u32 starting at offset 4.
    // Stop at the first zero (sentinel) OR the cap of 1024 slots.
    let mut offsets = Vec::new();
    let mut cursor = 4usize;
    for _ in 0..1024 {
        if cursor + 4 > input.len() {
            return Err(Error::invalid(
                "DCX: offset table truncated (no terminating zero)",
            ));
        }
        let off = u32::from_le_bytes([
            input[cursor],
            input[cursor + 1],
            input[cursor + 2],
            input[cursor + 3],
        ]) as usize;
        cursor += 4;
        if off == 0 {
            if offsets.first().is_some_and(|&first| first < cursor) {
                return Err(Error::invalid("DCX: first page overlaps offset table"));
            }
            return Ok(offsets);
        }
        if off >= file_len {
            return Err(Error::invalid(format!(
                "DCX: page offset {off} out of file bounds (len {file_len})"
            )));
        }
        if offsets.len() >= DCX_MAX_PAGES {
            return Err(Error::invalid(format!(
                "DCX: too many pages (cap is {DCX_MAX_PAGES})"
            )));
        }
        // Offsets MUST be monotonically increasing per the spec — pages
        // appear in file order, and the reader needs increasing offsets
        // to compute per-page byte ranges.
        if let Some(&prev) = offsets.last()
            && off <= prev
        {
            return Err(Error::invalid(format!(
                "DCX: non-monotonic offsets ({prev} then {off})"
            )));
        }
        offsets.push(off);
    }
    // Cap reached without seeing a sentinel — accept it; some writers
    // pack the table to the brim with no sentinel.
    Ok(offsets)
}

/// Build a DCX bundle from a list of stand-alone PCX byte streams.
///
/// The bundle layout matches what [`crate::decode_all`] consumes: 4-byte magic,
/// `pages.len() + 1` u32 LE offsets (with a trailing zero sentinel),
/// then the concatenated pages. Returns an error if more than
/// `DCX_MAX_PAGES` pages are supplied.
pub fn encode_dcx(pages: &[Vec<u8>]) -> Result<Vec<u8>> {
    if pages.is_empty() {
        return Err(Error::invalid("DCX: no pages supplied"));
    }
    if pages.len() > DCX_MAX_PAGES {
        return Err(Error::invalid(format!(
            "DCX: {} pages exceeds cap {DCX_MAX_PAGES}",
            pages.len()
        )));
    }
    // Header = 4-byte magic + (pages.len() + 1) × 4 bytes (one slot per
    // page plus the sentinel zero). We use the minimum required size so
    // the file is compact; readers handle both the minimum and the
    // 4 KiB-padded layout.
    let header_bytes = 4 + (pages.len() + 1) * 4;
    let total: usize = header_bytes + pages.iter().map(|p| p.len()).sum::<usize>();
    let mut out = Vec::with_capacity(total);
    // Magic.
    out.extend_from_slice(&DCX_MAGIC.to_le_bytes());
    // Offsets — compute as we go.
    let mut cursor = header_bytes;
    for page in pages {
        let off: u32 = cursor
            .try_into()
            .map_err(|_| Error::invalid("DCX: page offset exceeds u32"))?;
        out.extend_from_slice(&off.to_le_bytes());
        cursor += page.len();
    }
    // Sentinel.
    out.extend_from_slice(&0u32.to_le_bytes());
    debug_assert_eq!(out.len(), header_bytes);
    // Concatenated PCX pages.
    for page in pages {
        out.extend_from_slice(page);
    }
    Ok(out)
}
