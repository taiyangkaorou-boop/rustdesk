//! Bounds-checked big-endian reader for wire-format decoding.

use bytes::Bytes;

use crate::ProtocolError;

/// Sequential big-endian slice reader that validates bounds before every read or copy.
pub(crate) struct ByteReader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> ByteReader<'a> {
    /// Creates a reader positioned at byte offset 0.
    pub(crate) const fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    /// Returns the number of unread bytes remaining.
    pub(crate) const fn remaining(&self) -> usize {
        self.buf.len().saturating_sub(self.pos)
    }

    /// Reads an exact slice of `len` bytes without allocating.
    pub(crate) fn read_slice(&mut self, len: usize) -> Result<&'a [u8], ProtocolError> {
        let remaining = self.remaining();
        if remaining < len {
            return Err(ProtocolError::UnexpectedEof {
                needed: len,
                remaining,
            });
        }
        let start = self.pos;
        let end = start + len;
        self.pos = end;
        Ok(&self.buf[start..end])
    }

    /// Reads a fixed-size byte array.
    pub(crate) fn read_array<const N: usize>(&mut self) -> Result<[u8; N], ProtocolError> {
        let slice = self.read_slice(N)?;
        let mut out = [0u8; N];
        out.copy_from_slice(slice);
        Ok(out)
    }

    /// Reads a single unsigned byte.
    pub(crate) fn read_u8(&mut self) -> Result<u8, ProtocolError> {
        Ok(self.read_array::<1>()?[0])
    }

    /// Reads a big-endian `u16`.
    pub(crate) fn read_u16(&mut self) -> Result<u16, ProtocolError> {
        Ok(u16::from_be_bytes(self.read_array::<2>()?))
    }

    /// Reads a big-endian `i16`.
    pub(crate) fn read_i16(&mut self) -> Result<i16, ProtocolError> {
        Ok(i16::from_be_bytes(self.read_array::<2>()?))
    }

    /// Reads a big-endian `u32`.
    pub(crate) fn read_u32(&mut self) -> Result<u32, ProtocolError> {
        Ok(u32::from_be_bytes(self.read_array::<4>()?))
    }

    /// Reads a big-endian `i32`.
    pub(crate) fn read_i32(&mut self) -> Result<i32, ProtocolError> {
        Ok(i32::from_be_bytes(self.read_array::<4>()?))
    }

    /// Reads a big-endian `u64`.
    pub(crate) fn read_u64(&mut self) -> Result<u64, ProtocolError> {
        Ok(u64::from_be_bytes(self.read_array::<8>()?))
    }

    /// Reads a strictly encoded boolean (`0` = `false`, `1` = `true`).
    pub(crate) fn read_bool(&mut self, field: &'static str) -> Result<bool, ProtocolError> {
        match self.read_u8()? {
            0 => Ok(false),
            1 => Ok(true),
            tag => Err(ProtocolError::UnknownEnumTag { field, tag }),
        }
    }

    /// Reads a `u32`-length-prefixed byte blob bounded by `max_len`.
    pub(crate) fn read_bytes_prefixed_u32(
        &mut self,
        max_len: usize,
    ) -> Result<Bytes, ProtocolError> {
        let raw_len = self.read_u32()?;
        let len = usize::try_from(raw_len).map_err(|_| ProtocolError::PayloadTooLarge {
            size: usize::MAX,
            max: max_len,
        })?;
        if len > max_len {
            return Err(ProtocolError::PayloadTooLarge {
                size: len,
                max: max_len,
            });
        }
        Ok(Bytes::copy_from_slice(self.read_slice(len)?))
    }

    /// Reads a `u16`-length-prefixed UTF-8 string bounded by `max_len`.
    pub(crate) fn read_string_prefixed_u16(
        &mut self,
        field: &'static str,
        max_len: usize,
    ) -> Result<String, ProtocolError> {
        let len = usize::from(self.read_u16()?);
        if len > max_len {
            return Err(ProtocolError::PayloadTooLarge {
                size: len,
                max: max_len,
            });
        }
        let slice = self.read_slice(len)?;
        let s = std::str::from_utf8(slice).map_err(|_| ProtocolError::InvalidUtf8 { field })?;
        Ok(s.to_owned())
    }

    /// Ensures no unconsumed trailing bytes remain.
    pub(crate) const fn ensure_empty(&self) -> Result<(), ProtocolError> {
        let remaining = self.remaining();
        if remaining == 0 {
            Ok(())
        } else {
            Err(ProtocolError::TrailingBytes { remaining })
        }
    }
}
