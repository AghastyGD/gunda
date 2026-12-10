//! UMP framing: a stream of parts, each a varint type, a varint size, and a payload.

use std::error::Error;
use std::fmt;

pub const MAX_PART_BYTES: usize = 64 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct PartType(pub u32);

impl PartType {
    pub const MEDIA_HEADER: Self = Self(20);
    pub const MEDIA: Self = Self(21);
    pub const MEDIA_END: Self = Self(22);
    pub const NEXT_REQUEST_POLICY: Self = Self(35);
    pub const FORMAT_INITIALIZATION_METADATA: Self = Self(42);
    pub const SABR_REDIRECT: Self = Self(43);
    pub const SABR_ERROR: Self = Self(44);
    pub const SABR_SEEK: Self = Self(45);
    pub const RELOAD_PLAYER_RESPONSE: Self = Self(46);
    pub const SABR_CONTEXT_UPDATE: Self = Self(57);
    pub const STREAM_PROTECTION_STATUS: Self = Self(58);
    pub const SABR_CONTEXT_SENDING_POLICY: Self = Self(59);
    pub const END_OF_TRACK: Self = Self(62);
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Part {
    kind: PartType,
    payload: Vec<u8>,
}

impl Part {
    #[must_use]
    pub const fn kind(&self) -> PartType {
        self.kind
    }

    #[must_use]
    pub fn payload(&self) -> &[u8] {
        &self.payload
    }

    #[must_use]
    pub fn into_payload(self) -> Vec<u8> {
        self.payload
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum UmpError {
    PartTooLarge { size: u64 },
}

impl fmt::Display for UmpError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::PartTooLarge { size } => {
                write!(formatter, "UMP part of {size} bytes exceeds the limit")
            }
        }
    }
}

impl Error for UmpError {}

#[derive(Debug, Default)]
pub struct UmpReader {
    buffer: Vec<u8>,
    start: usize,
}

impl UmpReader {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push(&mut self, bytes: &[u8]) {
        if self.start > 0 && self.start >= self.buffer.len() / 2 {
            self.buffer.drain(..self.start);
            self.start = 0;
        }
        self.buffer.extend_from_slice(bytes);
    }

    /// # Errors
    ///
    /// Fails as soon as a part declares more than [`MAX_PART_BYTES`], before its payload arrives.
    pub fn next_part(&mut self) -> Result<Option<Part>, UmpError> {
        let pending = &self.buffer[self.start..];
        let Some((kind, kind_len)) = read_varint(pending) else {
            return Ok(None);
        };
        let Some((size, size_len)) = read_varint(&pending[kind_len..]) else {
            return Ok(None);
        };
        let size = usize::try_from(size)
            .ok()
            .filter(|size| *size <= MAX_PART_BYTES)
            .ok_or(UmpError::PartTooLarge {
                size: u64::from(size),
            })?;

        let header = kind_len + size_len;
        let Some(payload) = pending.get(header..header + size) else {
            return Ok(None);
        };
        let part = Part {
            kind: PartType(kind),
            payload: payload.to_vec(),
        };
        self.start += header + size;
        Ok(Some(part))
    }

    #[must_use]
    pub fn pending_len(&self) -> usize {
        self.buffer.len() - self.start
    }
}

pub fn write_part(kind: PartType, payload: &[u8], out: &mut Vec<u8>) -> Result<(), UmpError> {
    let size = u32::try_from(payload.len())
        .ok()
        .filter(|_| payload.len() <= MAX_PART_BYTES)
        .ok_or(UmpError::PartTooLarge {
            size: payload.len() as u64,
        })?;
    write_varint(kind.0, out);
    write_varint(size, out);
    out.extend_from_slice(payload);
    Ok(())
}

// The length is in the high bits of the first byte, unlike protobuf varints.
fn read_varint(bytes: &[u8]) -> Option<(u32, usize)> {
    let first = *bytes.first()?;
    let len = match first {
        0..=127 => 1,
        128..=191 => 2,
        192..=223 => 3,
        224..=239 => 4,
        _ => 5,
    };
    let bytes = bytes.get(..len)?;
    let byte = |index: usize| u32::from(bytes[index]);
    let value = match len {
        1 => byte(0),
        2 => (byte(0) & 0x3f) | (byte(1) << 6),
        3 => (byte(0) & 0x1f) | (byte(1) << 5) | (byte(2) << 13),
        4 => (byte(0) & 0x0f) | (byte(1) << 4) | (byte(2) << 12) | (byte(3) << 20),
        _ => u32::from_le_bytes([bytes[1], bytes[2], bytes[3], bytes[4]]),
    };
    Some((value, len))
}

fn write_varint(value: u32, out: &mut Vec<u8>) {
    // Each arm keeps the shifted bytes below 256, so the casts do not truncate.
    match value {
        0..0x80 => out.push(value as u8),
        0x80..0x4000 => out.extend([0x80 | (value & 0x3f) as u8, (value >> 6) as u8]),
        0x4000..0x20_0000 => out.extend([
            0xc0 | (value & 0x1f) as u8,
            (value >> 5) as u8,
            (value >> 13) as u8,
        ]),
        0x20_0000..0x1000_0000 => out.extend([
            0xe0 | (value & 0x0f) as u8,
            (value >> 4) as u8,
            (value >> 12) as u8,
            (value >> 20) as u8,
        ]),
        _ => {
            out.push(0xf0);
            out.extend(value.to_le_bytes());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn varints_of_every_width_round_trip() {
        for value in [
            0,
            127,
            128,
            0x3fff,
            0x4000,
            0x1f_ffff,
            0x20_0000,
            0x0fff_ffff,
            0x1000_0000,
            u32::MAX,
        ] {
            let mut bytes = Vec::new();
            write_varint(value, &mut bytes);
            assert_eq!(read_varint(&bytes), Some((value, bytes.len())), "{value}");
        }
    }

    #[test]
    fn parts_are_returned_once_complete_across_chunks() {
        let mut stream = Vec::new();
        write_part(PartType::MEDIA_HEADER, b"header", &mut stream).unwrap();
        write_part(PartType::MEDIA, &vec![7; 300], &mut stream).unwrap();
        write_part(PartType::MEDIA_END, &[1], &mut stream).unwrap();

        let mut reader = UmpReader::new();
        let mut parts = Vec::new();
        for chunk in stream.chunks(7) {
            reader.push(chunk);
            while let Some(part) = reader.next_part().unwrap() {
                parts.push(part);
            }
        }

        let kinds: Vec<_> = parts.iter().map(Part::kind).collect();
        assert_eq!(
            kinds,
            [PartType::MEDIA_HEADER, PartType::MEDIA, PartType::MEDIA_END]
        );
        assert_eq!(parts[1].payload(), vec![7; 300].as_slice());
        assert_eq!(reader.pending_len(), 0);
    }

    #[test]
    fn a_truncated_part_waits_for_more_bytes() {
        let mut stream = Vec::new();
        write_part(PartType::MEDIA, b"abcdef", &mut stream).unwrap();

        let mut reader = UmpReader::new();
        reader.push(&stream[..stream.len() - 1]);

        assert_eq!(reader.next_part(), Ok(None));
        assert_eq!(reader.pending_len(), stream.len() - 1);
    }

    #[test]
    fn an_oversized_part_is_refused() {
        let mut stream = Vec::new();
        write_varint(PartType::MEDIA.0, &mut stream);
        write_varint(u32::MAX, &mut stream);

        let mut reader = UmpReader::new();
        reader.push(&stream);

        assert_eq!(
            reader.next_part(),
            Err(UmpError::PartTooLarge {
                size: u64::from(u32::MAX)
            })
        );
    }
}
