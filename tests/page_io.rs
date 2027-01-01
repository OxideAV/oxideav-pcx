//! PCX and DCX through the same registry path as the command-line tools.
#![cfg(feature = "registry")]

use std::io::{self, Cursor, Read, Seek, SeekFrom, Write};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use oxideav_core::{
    CodecId, CodecParameters, Error, Packet, PixelFormat, RuntimeContext, StreamInfo, TimeBase,
};
use oxideav_pcx::{encode_dcx, encode_rgb8, parse_offset_table, register};

fn rgb() -> Vec<u8> {
    encode_rgb8(4, 2, &[70; 24], &Default::default()).unwrap()
}

#[allow(deprecated)]
fn indexed() -> Vec<u8> {
    oxideav_pcx::encode_pcx_8bpp_indexed(2, 2, &[0, 1, 0, 2], &[45; 768]).unwrap()
}

fn context() -> RuntimeContext {
    let mut ctx = RuntimeContext::new();
    register(&mut ctx);
    ctx
}

struct Counted {
    input: Cursor<Vec<u8>>,
    count: Arc<AtomicUsize>,
    unknown_len: bool,
}

impl Read for Counted {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.input.read(buf)?;
        self.count.fetch_add(n, Ordering::Relaxed);
        Ok(n)
    }
}
impl Seek for Counted {
    fn seek(&mut self, from: SeekFrom) -> io::Result<u64> {
        if self.unknown_len && matches!(from, SeekFrom::End(_)) {
            return Err(io::ErrorKind::Unsupported.into());
        }
        self.input.seek(from)
    }
}

#[test]
fn large_bundle_opens_without_reading_the_page_bodies() {
    let ctx = context();
    let pages = vec![indexed(); 100];
    let count = Arc::new(AtomicUsize::new(0));
    let input = Counted {
        input: Cursor::new(encode_dcx(&pages).unwrap()),
        count: count.clone(),
        unknown_len: false,
    };
    let mut d = ctx
        .containers
        .open_demuxer("dcx", Box::new(input), &ctx.codecs)
        .unwrap();
    assert_eq!(d.format_name(), "dcx");
    let s = &d.streams()[0];
    assert_eq!(
        (s.params.width, s.params.height, s.params.pixel_format),
        (Some(2), Some(2), Some(PixelFormat::Pal8))
    );
    assert_eq!(s.duration, Some(100));
    let header = count.load(Ordering::Relaxed);
    assert!(header <= 4100 + 128 + 769);
    assert_eq!(d.seek_to(0, 99).unwrap(), 99);
    let p = d.next_packet().unwrap();
    assert_eq!(p.data, pages[99]);
    assert_eq!(count.load(Ordering::Relaxed), header + pages[99].len());
    assert!(p.is_keyframe());
    assert_eq!((p.dts, p.pts, p.duration), (Some(99), Some(99), Some(1)));
    assert!(matches!(d.next_packet(), Err(Error::Eof)));
    for (stream, pts) in [(0, -1), (0, 100), (1, 0)] {
        assert!(d.seek_to(stream, pts).is_err());
    }
    assert_eq!(d.seek_to(0, 0).unwrap(), 0);
    assert_eq!(d.next_packet().unwrap().pts, Some(0));
}

#[test]
fn queued_pages_report_their_own_shape_and_reset_after_eof() {
    let ctx = context();
    let mut source = Cursor::new(encode_dcx(&[rgb(), rgb(), indexed()]).unwrap());
    let format = ctx.containers.probe_input(&mut source, None).unwrap();
    assert_eq!(format, "dcx");
    let mut d = ctx
        .containers
        .open_demuxer(&format, Box::new(source), &ctx.codecs)
        .unwrap();
    let mut dec = ctx.codecs.first_decoder(&d.streams()[0].params).unwrap();
    for _ in 0..3 {
        dec.send_packet(&d.next_packet().unwrap()).unwrap();
    }
    assert_eq!(dec.output_params_generation(), 0);
    dec.flush().unwrap();
    for (i, (w, pix, generation)) in [
        (4, PixelFormat::Rgb24, 1),
        (4, PixelFormat::Rgb24, 1),
        (2, PixelFormat::Pal8, 2),
    ]
    .into_iter()
    .enumerate()
    {
        let frame = dec.receive_frame().unwrap();
        assert_eq!(frame.pts(), Some(i as i64));
        assert_eq!(dec.output_params_generation(), generation);
        assert_eq!(dec.output_params().unwrap().width, Some(w));
        assert_eq!(dec.output_pixel_format(), Some(pix));
    }
    assert!(matches!(dec.receive_frame(), Err(Error::Eof)));
    d.seek_to(0, 1).unwrap();
    let p = d.next_packet().unwrap();
    assert!(matches!(dec.send_packet(&p), Err(Error::Eof)));
    dec.reset().unwrap();
    assert!(matches!(dec.receive_frame(), Err(Error::NeedMore)));
    dec.send_packet(&p).unwrap();
    assert_eq!(dec.receive_frame().unwrap().pts(), Some(1));
    assert_eq!(dec.output_params_generation(), 3);
}

#[test]
#[allow(deprecated)]
fn two_plane_pcx_probes_without_extension_and_rewinds() {
    let ctx = context();
    let bytes = oxideav_pcx::encode_pcx_1bpp_2planes_cga(2, 2, &[0, 1, 2, 3], 0, 0).unwrap();
    let mut input = Cursor::new(bytes.clone());
    assert_eq!(ctx.containers.probe_input(&mut input, None).unwrap(), "pcx");
    let input = Counted {
        input,
        count: Arc::new(AtomicUsize::new(0)),
        unknown_len: true,
    };
    let mut d = ctx
        .containers
        .open_demuxer("pcx", Box::new(input), &ctx.codecs)
        .unwrap();
    assert_eq!(d.format_name(), "pcx");
    assert_eq!(d.streams()[0].duration, Some(1));
    assert_eq!(d.next_packet().unwrap().data, bytes);
    assert!(matches!(d.next_packet(), Err(Error::Eof)));
    d.seek_to(0, 0).unwrap();
    assert_eq!(d.next_packet().unwrap().data, bytes);
}

#[derive(Clone, Default)]
struct Output {
    bytes: Arc<Mutex<Cursor<Vec<u8>>>>,
    forward: bool,
}
impl Write for Output {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.bytes.lock().unwrap().write(data)
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
impl Seek for Output {
    fn seek(&mut self, from: SeekFrom) -> io::Result<u64> {
        if self.forward {
            return Err(io::ErrorKind::Unsupported.into());
        }
        self.bytes.lock().unwrap().seek(from)
    }
}

fn stream() -> StreamInfo {
    StreamInfo {
        index: 3,
        time_base: TimeBase::new(1, 1),
        params: CodecParameters::video(CodecId::new("pcx")),
        start_time: Some(0),
        duration: None,
    }
}

#[test]
fn writers_preserve_pages_on_files_and_forward_only_outputs() {
    let ctx = context();
    let pages = [rgb(), indexed(), rgb()];
    let s = stream();
    for format in ["pcx", "dcx"] {
        for forward in [true, false] {
            let out = Output {
                forward,
                ..Output::default()
            };
            let mut mux = ctx
                .containers
                .open_muxer(format, Box::new(out.clone()), std::slice::from_ref(&s))
                .unwrap();
            assert_eq!(mux.format_name(), format);
            mux.write_header().unwrap();
            assert!(mux.write_trailer().is_err());
            assert!(
                mux.write_packet(&Packet::new(0, s.time_base, pages[0].clone()))
                    .is_err()
            );
            assert!(
                mux.write_packet(&Packet::new(3, s.time_base, vec![0; 128]))
                    .is_err()
            );
            mux.write_packet(&Packet::new(3, s.time_base, pages[0].clone()))
                .unwrap();
            if format == "dcx" {
                mux.write_shared_packet(Packet::new(3, s.time_base, pages[1].clone()).into())
                    .unwrap();
                mux.write_packet(&Packet::new(3, s.time_base, pages[2].clone()))
                    .unwrap();
                if !forward {
                    assert!(out.bytes.lock().unwrap().position() > 4100);
                }
            } else {
                assert!(
                    mux.write_shared_packet(Packet::new(3, s.time_base, pages[1].clone()).into())
                        .is_err()
                );
            }
            mux.write_trailer().unwrap();
            let bytes = out.bytes.lock().unwrap().get_ref().clone();
            if format == "pcx" {
                assert_eq!(bytes, pages[0]);
            } else {
                let offsets = parse_offset_table(&bytes).unwrap();
                assert_eq!(offsets.len(), 3);
                if forward {
                    assert_eq!(bytes, encode_dcx(&pages).unwrap());
                }
                let mut d = ctx
                    .containers
                    .open_demuxer("dcx", Box::new(Cursor::new(bytes)), &ctx.codecs)
                    .unwrap();
                for page in &pages {
                    assert_eq!(&d.next_packet().unwrap().data, page);
                }
            }
        }
    }
}

#[test]
fn reject_unusable_inputs_and_streams() {
    let ctx = context();
    for format in ["pcx", "dcx"] {
        assert!(
            ctx.containers
                .open_muxer(format, Box::new(Output::default()), &[])
                .is_err()
        );
        let mut s = stream();
        s.params.codec_id = CodecId::new("png");
        assert!(
            ctx.containers
                .open_muxer(format, Box::new(Output::default()), &[s])
                .is_err()
        );
        for bytes in [vec![], vec![0; 128]] {
            assert!(
                ctx.containers
                    .open_demuxer(format, Box::new(Cursor::new(bytes)), &ctx.codecs)
                    .is_err()
            );
        }
    }
    let mut bytes = encode_dcx(&[rgb()]).unwrap();
    bytes[4..8].copy_from_slice(&8u32.to_le_bytes());
    assert!(parse_offset_table(&bytes).is_err());
}

#[test]
fn queued_encoder_pages_keep_data_and_timestamps_through_flush() {
    let mut params = CodecParameters::video(CodecId::new("pcx"));
    params.width = Some(4);
    params.height = Some(2);
    params.pixel_format = Some(PixelFormat::Rgb24);
    let mut decoder = oxideav_pcx::make_decoder(&params).unwrap();
    let mut encoder = oxideav_pcx::make_encoder(&params).unwrap();
    assert!(matches!(encoder.receive_packet(), Err(Error::NeedMore)));
    let make_page = |v| {
        let pixels: Vec<_> = [v, 5, 12].repeat(8);
        encode_rgb8(4, 2, &pixels, &Default::default()).unwrap()
    };
    for value in [7, 23, 90] {
        let mut packet = Packet::new(0, TimeBase::new(1, 1), make_page(value));
        packet.pts = Some(i64::from(value));
        decoder.send_packet(&packet).unwrap();
        encoder
            .send_frame(&decoder.receive_frame().unwrap())
            .unwrap();
    }
    encoder.flush().unwrap();
    for value in [7, 23, 90] {
        let packet = encoder.receive_packet().unwrap();
        assert_eq!(packet.pts, Some(i64::from(value)));
        assert_eq!(packet.dts, packet.pts);
        assert_eq!(packet.duration, Some(1));
        assert!(packet.flags.keyframe);
        assert_eq!(
            oxideav_pcx::decode(&packet.data).unwrap().to_rgb8(),
            [value, 5, 12].repeat(8)
        );
    }
    assert!(matches!(encoder.receive_packet(), Err(Error::Eof)));
    decoder
        .send_packet(&Packet::new(0, TimeBase::new(1, 1), rgb()))
        .unwrap();
    assert!(matches!(
        encoder.send_frame(&decoder.receive_frame().unwrap()),
        Err(Error::Eof)
    ));
}
