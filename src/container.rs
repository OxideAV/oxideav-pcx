//! PCX container: one single-image file becomes one [`Packet`] on
//! stream `0`, declared in the file's native layout (`Pal8` / `Gray8`
//! / `Rgb24`). Matches how other single-image codecs in the workspace
//! (`oxideav-bmp`, `oxideav-tga`, static `oxideav-webp`) plug into the
//! container pipeline.

use crate::types::{PCX_HEADER_SIZE, PCX_VGA_PALETTE_BLOCK_BYTES};
use oxideav_core::SharedPacket;
use std::io::{Cursor, Read, SeekFrom, Write};

use oxideav_core::{
    CodecId, CodecParameters, CodecResolver, Error, MediaType, Packet, PixelFormat, Result,
    StreamInfo, TimeBase,
};
use oxideav_core::{
    ContainerRegistry, Demuxer, MAX_PROBE_SCORE, Muxer, ProbeData, ProbeScore, ReadSeek, WriteSeek,
};

use crate::types::{PCX_ENCODING_RLE, PCX_MANUFACTURER, read_header};

pub fn register(reg: &mut ContainerRegistry) {
    reg.register_demuxer("pcx", open_demuxer);
    reg.register_muxer("pcx", open_muxer);
    reg.register_extension("pcx", "pcx");
    reg.register_extension("pcc", "pcx");
    reg.register_probe("pcx", probe);
}

fn probe(data: &ProbeData) -> ProbeScore {
    if let Some(h) = read_header(data.buf) {
        // Manufacturer + RLE encoding + a known version is the
        // strongest signal PCX has — the format's first byte is fixed
        // and the version byte takes a known small set.
        let plausible_version = matches!(h.version, 0 | 2 | 3 | 4 | 5);
        let plausible_planes = matches!(h.n_planes, 1..=4);
        let plausible_depth = matches!(h.bits_per_pixel, 1 | 2 | 4 | 8);
        if h.manufacturer == PCX_MANUFACTURER
            && h.encoding == PCX_ENCODING_RLE
            && plausible_version
            && plausible_planes
            && plausible_depth
            && h.x_max >= h.x_min
            && h.y_max >= h.y_min
        {
            return MAX_PROBE_SCORE;
        }
    }
    if matches!(data.ext, Some("pcx") | Some("pcc")) {
        oxideav_core::PROBE_SCORE_EXTENSION
    } else {
        0
    }
}

/// Open a PCX image as a single seekable video packet.
pub fn open_demuxer(
    input: Box<dyn ReadSeek>,
    _codecs: &dyn CodecResolver,
) -> Result<Box<dyn Demuxer>> {
    open_pages(input, "pcx")
}

// PCX is a single page. DCX supplies the same bytes at indexed
// offsets. Read the first header and possible palette for the initial
// stream description, then read individual pages on demand.
pub(super) fn open_pages(
    mut input: Box<dyn ReadSeek>,
    format: &'static str,
) -> Result<Box<dyn Demuxer>> {
    let len = match input.seek(SeekFrom::End(0)) {
        Ok(n) => {
            usize::try_from(n).map_err(|_| Error::unsupported("PCX: file exceeds address space"))?
        }
        Err(_) => {
            // Some sources can rewind but do not advertise a length.
            input.seek(SeekFrom::Start(0))?;
            let mut bytes = Vec::new();
            input.read_to_end(&mut bytes)?;
            let len = bytes.len();
            input = Box::new(Cursor::new(bytes));
            len
        }
    };
    let mut offsets = if format == "dcx" {
        let mut table = [0u8; 4 * (crate::dcx::DCX_MAX_PAGES + 2)];
        let n = len.min(table.len());
        input.seek(SeekFrom::Start(0))?;
        input.read_exact(&mut table[..n])?;
        crate::dcx::checked_offsets(&table[..n], len)?
    } else {
        vec![0]
    };
    if offsets.is_empty() {
        return Err(Error::invalid("DCX: no pages"));
    }
    offsets.push(len);
    let start = offsets[0];
    let size = offsets[1] - start;
    if size < PCX_HEADER_SIZE {
        return Err(Error::invalid("PCX: truncated first page header"));
    }
    let mut bytes = [0; PCX_HEADER_SIZE + PCX_VGA_PALETTE_BLOCK_BYTES];
    input.seek(SeekFrom::Start(start as u64))?;
    input.read_exact(&mut bytes[..PCX_HEADER_SIZE])?;
    let h = crate::header(&bytes[..PCX_HEADER_SIZE])?;
    let info = if h.bits_per_pixel == 8 && h.n_planes == 1 && size >= bytes.len() {
        let tail = offsets[1] - PCX_VGA_PALETTE_BLOCK_BYTES;
        input.seek(SeekFrom::Start(tail as u64))?;
        input.read_exact(&mut bytes[PCX_HEADER_SIZE..])?;
        crate::info(&bytes)?
    } else {
        crate::info(&bytes[..PCX_HEADER_SIZE])?
    };
    let mut params = CodecParameters::video(CodecId::new(crate::CODEC_ID_STR));
    params.width = Some(info.width);
    params.height = Some(info.height);
    params.pixel_format = Some(PixelFormat::from(info.format));
    let streams = [StreamInfo {
        index: 0,
        params,
        time_base: TimeBase::new(1, 1),
        start_time: Some(0),
        duration: Some((offsets.len() - 1) as i64),
    }];
    Ok(Box::new(Pages {
        format,
        input,
        streams,
        offsets,
        cursor: 0,
    }))
}

struct Pages {
    format: &'static str,
    input: Box<dyn ReadSeek>,
    streams: [StreamInfo; 1],
    offsets: Vec<usize>,
    cursor: usize,
}

impl Demuxer for Pages {
    fn format_name(&self) -> &str {
        self.format
    }
    fn streams(&self) -> &[StreamInfo] {
        &self.streams
    }
    fn next_packet(&mut self) -> Result<Packet> {
        let end = *self.offsets.get(self.cursor + 1).ok_or(Error::Eof)?;
        let start = self.offsets[self.cursor];
        self.input.seek(SeekFrom::Start(start as u64))?;
        let mut data = Vec::new();
        self.input
            .by_ref()
            .take((end - start) as u64)
            .read_to_end(&mut data)?;
        if data.len() != end - start {
            return Err(Error::invalid("PCX: truncated page"));
        }
        crate::header(&data)?;
        let pts = self.cursor as i64;
        self.cursor += 1;
        let mut packet = Packet::new(0, self.streams[0].time_base, data).with_keyframe(true);
        packet.pts = Some(pts);
        packet.dts = Some(pts);
        packet.duration = Some(1);
        Ok(packet)
    }
    fn seek_to(&mut self, index: u32, pts: i64) -> Result<i64> {
        if index != 0 || pts < 0 || pts >= (self.offsets.len() - 1) as i64 {
            return Err(Error::invalid("PCX: stream or page out of range"));
        }
        self.cursor = pts as usize;
        Ok(pts)
    }
}

pub(super) fn page_stream(streams: &[StreamInfo]) -> Result<u32> {
    let [s] = streams else {
        return Err(Error::invalid("PCX: expected one stream"));
    };
    if s.params.media_type != MediaType::Video || s.params.codec_id.as_str() != crate::CODEC_ID_STR
    {
        return Err(Error::invalid("PCX: expected PCX video"));
    }
    Ok(s.index)
}

/// Open a writer for exactly one PCX image.
pub fn open_muxer(output: Box<dyn WriteSeek>, streams: &[StreamInfo]) -> Result<Box<dyn Muxer>> {
    Ok(Box::new(PcxMuxer {
        output,
        index: page_stream(streams)?,
        written: false,
    }))
}

struct PcxMuxer {
    output: Box<dyn WriteSeek>,
    index: u32,
    written: bool,
}

impl PcxMuxer {
    fn write_image(&mut self, index: u32, data: &[u8]) -> Result<()> {
        if self.written || index != self.index {
            return Err(Error::invalid(
                "PCX: expected a single image, use DCX for multiple pages",
            ));
        }
        crate::header(data)?;
        self.output.write_all(data)?;
        self.written = true;
        Ok(())
    }
}

impl Muxer for PcxMuxer {
    fn format_name(&self) -> &str {
        "pcx"
    }
    fn write_header(&mut self) -> Result<()> {
        Ok(())
    }
    fn write_packet(&mut self, p: &Packet) -> Result<()> {
        self.write_image(p.stream_index, &p.data)
    }
    fn write_shared_packet(&mut self, p: SharedPacket) -> Result<()> {
        self.write_image(p.stream_index, p.data.as_slice())
    }
    fn write_trailer(&mut self) -> Result<()> {
        if !self.written {
            return Err(Error::invalid("PCX: no image written"));
        }
        self.output.flush()?;
        Ok(())
    }
}
