//! WAV fingerprinting streams PCM frames into the existing 64 amplitude buckets;
//! it does not allocate a decoded sample vector proportional to recording length.

use crate::SourceFileReader;
use std::io::{self, BufReader, Cursor, Read, SeekFrom};

struct PcmWaveform {
    frame_offset: u64,
    frame_bytes: u64,
    channels: usize,
    bits: u16,
    sample_width: usize,
}

pub(super) fn simhash(bytes: &[u8]) -> Option<u64> {
    simhash_reader(&mut Cursor::new(bytes), bytes.len() as u64)
        .ok()
        .flatten()
}

pub(super) fn simhash_reader(
    reader: &mut dyn SourceFileReader,
    byte_len: u64,
) -> io::Result<Option<u64>> {
    let Some(waveform) = parse(reader, byte_len)? else {
        return Ok(None);
    };
    reader.seek(SeekFrom::Start(waveform.frame_offset))?;
    let mut frames = BufReader::with_capacity(64 * 1024, reader);
    let frame_count = waveform.frame_bytes / (waveform.sample_width * waveform.channels) as u64;
    let mut buckets = [0.0; 64];
    let mut counts = [0usize; 64];
    for index in 0..frame_count {
        let bucket = (index * 64 / frame_count) as usize;
        buckets[bucket] += mixed_sample(&mut frames, &waveform)?.abs();
        counts[bucket] += 1;
    }
    Ok(Some(if frame_count == 0 {
        0
    } else {
        bucket_hash(buckets, counts)
    }))
}

fn bucket_hash(mut buckets: [f64; 64], counts: [usize; 64]) -> u64 {
    for (bucket, count) in buckets.iter_mut().zip(counts) {
        if count > 0 {
            *bucket /= count as f64;
        }
    }
    let mean = buckets.iter().sum::<f64>() / 64.0;
    buckets
        .iter()
        .enumerate()
        .filter(|(_, bucket)| **bucket >= mean)
        .fold(0, |hash, (index, _)| hash | (1u64 << index))
}

fn parse(reader: &mut dyn SourceFileReader, byte_len: u64) -> io::Result<Option<PcmWaveform>> {
    if byte_len < 44 {
        return Ok(None);
    }
    reader.rewind()?;
    let mut header = [0; 12];
    reader.read_exact(&mut header)?;
    if &header[..4] != b"RIFF" || &header[8..] != b"WAVE" {
        return Ok(None);
    }
    parse_chunks(reader, byte_len)
}

fn parse_chunks(
    reader: &mut dyn SourceFileReader,
    byte_len: u64,
) -> io::Result<Option<PcmWaveform>> {
    let mut cursor = 12;
    let mut format = None;
    let mut frames = None;
    let mut header = [0; 8];
    while cursor + 8 <= byte_len {
        reader.seek(SeekFrom::Start(cursor))?;
        reader.read_exact(&mut header)?;
        let size = u32::from_le_bytes([header[4], header[5], header[6], header[7]]) as u64;
        cursor += 8;
        let end = (cursor + size).min(byte_len);
        match &header[..4] {
            b"fmt " if size >= 16 => {
                let Some(parsed) = read_format(reader, end - cursor)? else {
                    return Ok(None);
                };
                format = Some(parsed);
            }
            b"data" => frames = Some((cursor, end - cursor)),
            _ => {}
        }
        cursor = end + size % 2;
    }
    Ok(waveform_layout(format, frames))
}

fn waveform_layout(
    format: Option<(usize, u16)>,
    frames: Option<(u64, u64)>,
) -> Option<PcmWaveform> {
    let (channels, bits) = format?;
    let (frame_offset, frame_bytes) = frames?;
    Some(PcmWaveform {
        frame_offset,
        frame_bytes,
        channels,
        bits,
        sample_width: usize::from(bits / 8),
    })
}

fn read_format(reader: &mut dyn SourceFileReader, size: u64) -> io::Result<Option<(usize, u16)>> {
    if size < 16 {
        return Ok(None);
    }
    let mut format = [0; 16];
    reader.read_exact(&mut format)?;
    Ok(parse_format(&format))
}

fn parse_format(format: &[u8]) -> Option<(usize, u16)> {
    if u16::from_le_bytes(format.get(..2)?.try_into().ok()?) != 1 {
        return None;
    }
    let channels = usize::from(u16::from_le_bytes(format.get(2..4)?.try_into().ok()?).max(1));
    let bits = u16::from_le_bytes(format.get(14..16)?.try_into().ok()?);
    matches!(bits, 8 | 16 | 24 | 32).then_some((channels, bits))
}

fn mixed_sample(reader: &mut dyn Read, waveform: &PcmWaveform) -> io::Result<f64> {
    let mut mixed = 0.0;
    let mut sample = [0; 4];
    for _ in 0..waveform.channels {
        reader.read_exact(&mut sample[..waveform.sample_width])?;
        mixed += pcm_sample(&sample[..waveform.sample_width], waveform.bits).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "sample {sample:?}, bits {}; expected complete 8/16/24/32-bit PCM sample",
                    waveform.bits
                ),
            )
        })?;
    }
    Ok(mixed / waveform.channels as f64)
}

fn pcm_sample(bytes: &[u8], bits: u16) -> Option<f64> {
    match bits {
        8 => Some((f64::from(*bytes.first()?) - 128.0) / 128.0),
        16 => Some(f64::from(i16::from_le_bytes(bytes.try_into().ok()?)) / 32768.0),
        24 => Some(
            f64::from(i32::from_le_bytes([
                bytes[0],
                bytes[1],
                bytes[2],
                if bytes[2] & 0x80 == 0 { 0 } else { 0xff },
            ])) / 8_388_608.0,
        ),
        32 => Some(f64::from(i32::from_le_bytes(bytes.try_into().ok()?)) / 2_147_483_648.0),
        _ => None,
    }
}
