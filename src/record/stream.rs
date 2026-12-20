//! A single uncompressed I420 track for FFmpeg's Matroska demuxer.
//! A rawvideo pipe alone loses the timestamps of skipped (unchanged) frames.
use crate::render::pixels::{H, W};
use std::io::{self, Write};

// All elements here are under 2^28 bytes. Use four-byte EBML sizes throughout.
fn size(bytes: usize) -> [u8; 4] {
    (0x1000_0000 | bytes as u32).to_be_bytes()
}

fn element(id: &[u8], data: &[u8]) -> Vec<u8> {
    [id, &size(data.len()), data].concat()
}

pub(super) fn header(pipe: &mut impl Write, fps: u32) -> io::Result<()> {
    sized_header(pipe, fps, W, H)
}

pub(super) fn sized_header(
    pipe: &mut impl Write,
    fps: u32,
    width: u32,
    height: u32,
) -> io::Result<()> {
    let ebml = [
        element(&[0x42, 0x82], b"matroska"),
        element(&[0x42, 0x87], &[4]),
        element(&[0x42, 0x85], &[2]),
    ]
    .concat();
    pipe.write_all(&element(&[0x1a, 0x45, 0xdf, 0xa3], &ebml))?;
    pipe.write_all(&[0x18, 0x53, 0x80, 0x67, 0xff])?; // Unknown segment length
    let info = [
        element(&[0x2a, 0xd7, 0xb1], &1_000_000u32.to_be_bytes()), // ms
        element(&[0x4d, 0x80], b"wayroom"),
        element(&[0x57, 0x41], b"wayroom"),
    ]
    .concat();
    pipe.write_all(&element(&[0x15, 0x49, 0xa9, 0x66], &info))?;
    // RFC 9559, Colour. Match the limited-range BT.601 conversion in Canvas.
    let colour = [
        element(&[0x55, 0xb1], &[6]), // MatrixCoefficients (SMPTE 170M)
        element(&[0x55, 0xb9], &[1]), // Range (broadcast)
    ]
    .concat();
    let video = [
        element(&[0xb0], &(width as u16).to_be_bytes()),
        element(&[0xba], &(height as u16).to_be_bytes()),
        element(&[0x2e, 0xb5, 0x24], b"I420"),
        element(&[0x55, 0xb0], &colour),
    ]
    .concat();
    let track = [
        element(&[0xd7], &[1]),       // Track number
        element(&[0x73, 0xc5], &[1]), // UID
        element(&[0x83], &[1]),       // Video
        element(&[0x86], b"V_UNCOMPRESSED"),
        element(&[0x23, 0xe3, 0x83], &(1_000_000_000 / fps).to_be_bytes()),
        element(&[0xe0], &video),
    ]
    .concat();
    pipe.write_all(&element(
        &[0x16, 0x54, 0xae, 0x6b],
        &element(&[0xae], &track),
    ))
}

pub(super) fn frame(
    pipe: &mut impl Write,
    tick: u64,
    fps: u32,
    planes: [&[u8]; 3],
) -> io::Result<()> {
    debug_assert_eq!(
        planes.map(<[u8]>::len),
        [planes[0].len(), planes[0].len() / 4, planes[0].len() / 4]
    );
    // Each cluster contains one keyframe at offset zero, with absolute time
    // calculated from the tick so fractional frame periods never accumulate.
    let ms = (tick * 1000 + u64::from(fps) / 2) / u64::from(fps);
    let time = element(&[0xe7], &ms.to_be_bytes());
    let block = [0x81, 0, 0, 0x80];
    let len = block.len() + planes[0].len() * 3 / 2;
    let prefix = [
        &[0x1f, 0x43, 0xb6, 0x75][..],
        &size(time.len() + 5 + len),
        &time,
        &[0xa3],
        &size(len),
        &block,
    ]
    .concat();
    pipe.write_all(&prefix)?;
    for plane in planes {
        pipe.write_all(plane)?;
    }
    Ok(())
}
