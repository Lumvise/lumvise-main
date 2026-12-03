//! Preserves fp1 algorithms without retaining encoded binary/media bodies.
//! Re-seeks the same stable source handle; no filesystem access belongs here.

use super::*;
use crate::source::invalid;
use crate::{ScanError, SourceFileReader};
use std::io::{self, BufReader, SeekFrom};

impl SourceFingerprint {
    pub(crate) fn from_reader(
        path: &str,
        reader: &mut dyn SourceFileReader,
        byte_len: u64,
    ) -> Result<Self, ScanError> {
        fingerprint_reader(path, reader, byte_len).map_err(|error| {
            invalid(
                path,
                format!("{error}; expected complete stable fingerprint input"),
            )
        })
    }
}

fn fingerprint_reader(
    path: &str,
    reader: &mut dyn SourceFileReader,
    byte_len: u64,
) -> io::Result<SourceFingerprint> {
    reader.rewind()?;
    let kind = file_kind(path);
    if kind == "file" && byte_len <= MAX_TEXT_FINGERPRINT_BYTES as u64 {
        return small_file_fingerprint(path, reader, byte_len as usize);
    }
    let (exact, ordinary) = stream_byte_hashes(reader, byte_len, kind == "file")?;
    let (simhash, algorithm) = reader_kind_fingerprint(kind, reader, byte_len, ordinary)?;
    Ok(SourceFingerprint::encode_hash(simhash, exact, algorithm))
}

fn small_file_fingerprint(
    path: &str,
    reader: &mut dyn SourceFileReader,
    byte_len: usize,
) -> io::Result<SourceFingerprint> {
    let mut bytes = vec![0; byte_len];
    for chunk in bytes.chunks_mut(64 * 1024) {
        reader.read_exact(chunk)?;
    }
    Ok(SourceFingerprint::file(path, &bytes))
}

fn reader_kind_fingerprint(
    kind: &str,
    reader: &mut dyn SourceFileReader,
    byte_len: u64,
    ordinary: u64,
) -> io::Result<(u64, &'static str)> {
    match kind {
        "image" => image_fingerprint(reader, byte_len),
        "audio" => audio_fingerprint(reader, byte_len),
        "video" => Ok((
            stream_media_simhash(reader, byte_len)?,
            "video-byte-window-fp1-v1",
        )),
        _ => Ok((ordinary, "file-byte-window-fp1-v1")),
    }
}

fn stream_byte_hashes(
    reader: &mut dyn SourceFileReader,
    mut remaining: u64,
    ordinary: bool,
) -> io::Result<(u64, u64)> {
    let mut exact = 0xcbf29ce484222325;
    let mut weights = [0; 64];
    let mut chunk = [0; 64 * 1024];
    while remaining > 0 {
        let count = remaining.min(chunk.len() as u64) as usize;
        reader.read_exact(&mut chunk[..count])?;
        exact = hash_bytes(exact, chunk[..count].iter().copied());
        if ordinary {
            apply_byte_features(&mut weights, &chunk[..count]);
        }
        remaining -= count as u64;
    }
    Ok((exact, collapse_weights(weights)))
}

fn image_fingerprint(
    reader: &mut dyn SourceFileReader,
    byte_len: u64,
) -> io::Result<(u64, &'static str)> {
    match decoded_reader_image(reader)? {
        Some(hash) => Ok((hash, "image-dhash-fp1-v1")),
        None => Ok((
            stream_media_simhash(reader, byte_len)?,
            "image-byte-window-fp1-v1",
        )),
    }
}

fn decoded_reader_image(reader: &mut dyn SourceFileReader) -> io::Result<Option<u64>> {
    reader.rewind()?;
    match image::ImageReader::new(BufReader::new(reader))
        .with_guessed_format()?
        .decode()
    {
        Ok(image) => Ok(Some(decoded_image_dhash(image))),
        Err(image::ImageError::IoError(error))
            if !matches!(
                error.kind(),
                io::ErrorKind::UnexpectedEof | io::ErrorKind::InvalidData
            ) =>
        {
            Err(error)
        }
        Err(_) => Ok(None),
    }
}

fn audio_fingerprint(
    reader: &mut dyn SourceFileReader,
    byte_len: u64,
) -> io::Result<(u64, &'static str)> {
    match waveform::simhash_reader(reader, byte_len)? {
        Some(hash) => Ok((hash, "audio-waveform-fp1-v1")),
        None => Ok((
            stream_media_simhash(reader, byte_len)?,
            "audio-byte-window-fp1-v1",
        )),
    }
}

fn stream_media_simhash(reader: &mut dyn SourceFileReader, byte_len: u64) -> io::Result<u64> {
    media_simhash_with(byte_len, |offset, bytes| read_at(reader, offset, bytes))
}

fn read_at(reader: &mut dyn SourceFileReader, offset: u64, bytes: &mut [u8]) -> io::Result<()> {
    reader.seek(SeekFrom::Start(offset))?;
    reader.read_exact(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Cursor, Read, Seek};

    struct FailingImageProbe<'a> {
        bytes: Cursor<&'a [u8]>,
        rewinds: usize,
        fail_next_read: bool,
    }

    impl Read for FailingImageProbe<'_> {
        fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
            if std::mem::take(&mut self.fail_next_read) {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "image read denied",
                ));
            }
            self.bytes.read(bytes)
        }
    }

    impl Seek for FailingImageProbe<'_> {
        fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
            if position == SeekFrom::Start(0) {
                self.rewinds += 1;
                self.fail_next_read = self.rewinds == 2;
            }
            self.bytes.seek(position)
        }
    }

    #[test]
    fn image_probe_io_failure_cannot_publish_a_fallback_fingerprint() {
        let bytes = include_bytes!("../../tests/fixtures/gradient.png");
        let mut reader = FailingImageProbe {
            bytes: Cursor::new(bytes),
            rewinds: 0,
            fail_next_read: false,
        };
        let error = SourceFingerprint::from_reader("image.png", &mut reader, bytes.len() as u64)
            .unwrap_err();
        assert!(error.reason.contains("image read denied"));
    }

    #[test]
    fn reader_image_fingerprint_matches_the_existing_golden() {
        let bytes = include_bytes!("../../tests/fixtures/gradient.png");
        let fingerprint = SourceFingerprint::from_reader(
            "gradient.PNG",
            &mut Cursor::new(bytes),
            bytes.len() as u64,
        )
        .unwrap();
        assert_eq!(fingerprint.encoded, "fp1:0c08181818103030:e0012112efdcbc11");
        assert_eq!(fingerprint.algorithm, "image-dhash-fp1-v1");
    }

    #[test]
    fn reader_waveform_fingerprint_matches_the_existing_golden() {
        let bytes = include_bytes!("../../tests/fixtures/gradient.wav");
        let fingerprint = SourceFingerprint::from_reader(
            "gradient.wav",
            &mut Cursor::new(bytes),
            bytes.len() as u64,
        )
        .unwrap();
        assert_eq!(fingerprint.encoded, "fp1:ffffffff00000000:108c108fcb0f2c0a");
        assert_eq!(fingerprint.algorithm, "audio-waveform-fp1-v1");
    }

    #[test]
    fn media_sampling_and_byte_alignment_match_legacy_buffers_across_chunk_boundaries() {
        let bytes: Vec<u8> = (0..1_048_589).map(|offset| (offset % 251) as u8).collect();
        // Golden values from the pre-streaming algorithms, including an unaligned final byte window.
        for (path, expected, algorithm) in [
            (
                "binary.onnx",
                "fp1:891932ea0f53f4ed:fe22b8f75992c3cb",
                "file-byte-window-fp1-v1",
            ),
            (
                "video.mp4",
                "fp1:08ba7607b55ee2a7:fe22b8f75992c3cb",
                "video-byte-window-fp1-v1",
            ),
            (
                "image.png",
                "fp1:08ba7607b55ee2a7:fe22b8f75992c3cb",
                "image-byte-window-fp1-v1",
            ),
            (
                "audio.mp3",
                "fp1:08ba7607b55ee2a7:fe22b8f75992c3cb",
                "audio-byte-window-fp1-v1",
            ),
        ] {
            let fingerprint =
                SourceFingerprint::from_reader(path, &mut Cursor::new(&bytes), bytes.len() as u64)
                    .unwrap();
            assert_eq!(fingerprint.encoded, expected, "{path}");
            assert_eq!(fingerprint.algorithm, algorithm, "{path}");
        }
    }

    #[test]
    fn small_binary_and_empty_files_keep_the_existing_utf8_fingerprint_boundary() {
        for (bytes, expected, algorithm) in [
            (
                b"\0".as_slice(),
                "fp1:af63bd4c8601b7df:af63bd4c8601b7df",
                "text-token-simhash-fp1-v1",
            ),
            (
                b"\xff".as_slice(),
                "fp1:af64724c8602eb6e:af64724c8602eb6e",
                "file-byte-window-fp1-v1",
            ),
            (
                b"\xf0\x9f".as_slice(),
                "fp1:0a882907b6e6c450:0a882907b6e6c450",
                "file-byte-window-fp1-v1",
            ),
            (
                b"".as_slice(),
                "fp1:0000000000000000:cbf29ce484222325",
                "text-token-simhash-fp1-v1",
            ),
        ] {
            let fingerprint = SourceFingerprint::from_reader(
                "file.bin",
                &mut Cursor::new(bytes),
                bytes.len() as u64,
            )
            .unwrap();
            assert_eq!(fingerprint.encoded, expected);
            assert_eq!(fingerprint.algorithm, algorithm);
        }
    }

    #[test]
    fn truncated_wave_formats_keep_the_existing_media_fallback() {
        let mut bytes = vec![0; 44];
        bytes[..4].copy_from_slice(b"RIFF");
        bytes[8..12].copy_from_slice(b"WAVE");
        bytes[12..16].copy_from_slice(b"JUNK");
        bytes[16..20].copy_from_slice(&16u32.to_le_bytes());
        bytes[36..40].copy_from_slice(b"fmt ");
        bytes[40..44].copy_from_slice(&16u32.to_le_bytes());
        let fingerprint =
            SourceFingerprint::from_reader("truncated.wav", &mut Cursor::new(&bytes), 44).unwrap();
        assert_eq!(fingerprint.algorithm, "audio-byte-window-fp1-v1");
    }
}
