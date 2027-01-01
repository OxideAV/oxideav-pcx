//! Multipage DCX. The page index is both the presentation timestamp
//! and the seek position. Each packet is a standalone PCX file.

use crate::dcx::{DCX_MAGIC, DCX_MAX_PAGES};
use oxideav_core::{
    CodecResolver, ContainerRegistry, Demuxer, Error, MAX_PROBE_SCORE, Muxer, Packet, ProbeData,
    ProbeScore, ReadSeek, Result, SharedBytes, SharedPacket, StreamInfo, WriteSeek,
};
use std::io::{SeekFrom, Write};

/// Register the DCX container demuxer + muxer + extension + probe.
///
/// The registered format name is `"dcx"` so callers can request it
/// explicitly via the container registry. Probe + extension hits also
/// route to the DCX path automatically.
pub fn register(reg: &mut ContainerRegistry) {
    reg.register_demuxer("dcx", open_demuxer);
    reg.register_muxer("dcx", open_muxer);
    reg.register_extension("dcx", "dcx");
    reg.register_probe("dcx", probe);
}

/// Content probe: matches the 4-byte LE magic at offset 0 and falls
/// back to the file extension when the buffer is too short to carry the
/// magic. The magic is unambiguous (32 bits of fixed pattern), so a
/// magic match earns the maximum probe score.
fn probe(data: &ProbeData) -> ProbeScore {
    if data.buf.len() >= 4 {
        let magic = u32::from_le_bytes([data.buf[0], data.buf[1], data.buf[2], data.buf[3]]);
        if magic == DCX_MAGIC {
            return MAX_PROBE_SCORE;
        }
    }
    if matches!(data.ext, Some("dcx")) {
        oxideav_core::PROBE_SCORE_EXTENSION
    } else {
        0
    }
}

/// Open a DCX file as a multi-page packet stream.
pub fn open_demuxer(
    input: Box<dyn ReadSeek>,
    _codecs: &dyn CodecResolver,
) -> Result<Box<dyn Demuxer>> {
    crate::container::open_pages(input, "dcx")
}

/// Open a DCX writer. Seekable outputs receive page data immediately.
/// Forward-only outputs retain pages until the compact index is known.
pub fn open_muxer(output: Box<dyn WriteSeek>, streams: &[StreamInfo]) -> Result<Box<dyn Muxer>> {
    Ok(Box::new(DcxMuxer {
        output,
        index: crate::container::page_stream(streams)?,
        offsets: Vec::new(),
        pending: None,
        position: 0,
    }))
}

const TABLE_SIZE: usize = 4 * (DCX_MAX_PAGES + 2);

struct DcxMuxer {
    output: Box<dyn WriteSeek>,
    index: u32,
    offsets: Vec<u32>,
    pending: Option<Vec<SharedBytes>>,
    position: u64,
}

impl DcxMuxer {
    fn write_page(&mut self, index: u32, data: &[u8], shared: Option<&SharedBytes>) -> Result<()> {
        if self.offsets.len() >= DCX_MAX_PAGES {
            return Err(Error::unsupported("DCX: page limit exceeded"));
        }
        if index != self.index {
            return Err(Error::invalid("DCX: wrong stream"));
        }
        crate::header(data)?;
        let offset = u32::try_from(self.position)
            .map_err(|_| Error::invalid("DCX: page offset exceeds 4 GiB"))?;
        if let Some(pages) = &mut self.pending {
            pages.push(shared.cloned().unwrap_or_else(|| data.to_vec().into()));
        } else {
            self.output.write_all(data)?;
        }
        self.position += data.len() as u64;
        self.offsets.push(offset);
        Ok(())
    }
}

impl Muxer for DcxMuxer {
    fn format_name(&self) -> &str {
        "dcx"
    }
    fn write_header(&mut self) -> Result<()> {
        if self.output.seek(SeekFrom::Start(0)).is_ok() {
            self.output.write_all(&[0; TABLE_SIZE])?;
            self.position = TABLE_SIZE as u64;
        } else {
            self.pending = Some(Vec::new());
        }
        Ok(())
    }
    fn write_packet(&mut self, p: &Packet) -> Result<()> {
        self.write_page(p.stream_index, &p.data, None)
    }
    fn write_shared_packet(&mut self, p: SharedPacket) -> Result<()> {
        self.write_page(p.stream_index, p.data.as_slice(), Some(&p.data))
    }
    fn write_trailer(&mut self) -> Result<()> {
        if self.offsets.is_empty() {
            return Err(Error::invalid("DCX: no pages written"));
        }
        let base = if self.pending.is_some() {
            (4 * (self.offsets.len() + 2)) as u32
        } else {
            self.output.seek(SeekFrom::Start(0))?;
            0
        };
        self.output.write_all(&DCX_MAGIC.to_le_bytes())?;
        for &off in &self.offsets {
            let offset = off
                .checked_add(base)
                .ok_or_else(|| Error::invalid("DCX: page offset exceeds 4 GiB"))?;
            self.output.write_all(&offset.to_le_bytes())?;
        }
        self.output.write_all(&0u32.to_le_bytes())?;
        if let Some(pages) = &self.pending {
            for page in pages {
                self.output.write_all(page.as_slice())?;
            }
        } else {
            self.output.seek(SeekFrom::Start(self.position))?;
        }
        self.output.flush()?;
        Ok(())
    }
}
