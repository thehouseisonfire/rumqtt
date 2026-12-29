//! Checked, allocator-free MQTT byte cursors.

use crate::primitives::{
    Error as PrimitiveError, MAX_REMAINING_LENGTH, length, validate_mqtt_string,
};

/// Error while reading, sizing, or writing with the checked cursors.
#[derive(thiserror::Error, Debug, Clone, PartialEq, Eq)]
pub enum Error {
    #[error(transparent)]
    Primitive(#[from] PrimitiveError),
    #[error("insufficient output capacity: required {required}, available {available}")]
    InsufficientCapacity { required: usize, available: usize },
    #[error("packet length arithmetic overflow")]
    LengthOverflow,
}

#[derive(Debug, Clone, Copy)]
pub struct ReadCursor<'a> {
    input: &'a [u8],
    position: usize,
}

impl<'a> ReadCursor<'a> {
    #[must_use]
    #[inline]
    pub const fn new(input: &'a [u8]) -> Self {
        Self { input, position: 0 }
    }

    #[must_use]
    #[inline]
    pub const fn position(&self) -> usize {
        self.position
    }

    #[must_use]
    #[inline]
    pub const fn remaining(&self) -> usize {
        self.input.len() - self.position
    }

    #[must_use]
    #[inline]
    pub fn rest(&self) -> &'a [u8] {
        &self.input[self.position..]
    }

    /// Reads an unsigned byte.
    ///
    /// # Errors
    ///
    /// Returns an error if the input is exhausted.
    #[inline]
    pub fn read_u8(&mut self) -> Result<u8, Error> {
        let value = *self
            .input
            .get(self.position)
            .ok_or(PrimitiveError::MalformedPacket)?;
        self.position += 1;
        Ok(value)
    }

    /// Reads a big-endian two-byte integer.
    ///
    /// # Errors
    ///
    /// Returns an error if fewer than two bytes remain.
    #[inline]
    pub fn read_u16(&mut self) -> Result<u16, Error> {
        let bytes = self.read_slice(2)?;
        Ok(u16::from_be_bytes([bytes[0], bytes[1]]))
    }

    /// Reads a big-endian four-byte integer.
    ///
    /// # Errors
    ///
    /// Returns an error if fewer than four bytes remain.
    #[inline]
    pub fn read_u32(&mut self) -> Result<u32, Error> {
        let bytes = self.read_slice(4)?;
        Ok(u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
    }

    /// Borrows the next bytes and advances the cursor.
    ///
    /// # Errors
    ///
    /// Returns an error if the range is outside the input.
    #[inline]
    pub fn read_slice(&mut self, len: usize) -> Result<&'a [u8], Error> {
        let end = self
            .position
            .checked_add(len)
            .ok_or(Error::LengthOverflow)?;
        let value = self
            .input
            .get(self.position..end)
            .ok_or(PrimitiveError::BoundaryCrossed(len))?;
        self.position = end;
        Ok(value)
    }

    /// Borrows a two-byte length-prefixed binary field.
    ///
    /// # Errors
    ///
    /// Returns an error if the length or field is truncated.
    #[inline]
    pub fn read_mqtt_bytes(&mut self) -> Result<&'a [u8], Error> {
        let len = usize::from(self.read_u16()?);
        self.read_slice(len)
    }

    /// Borrows a validated MQTT UTF-8 string.
    ///
    /// # Errors
    ///
    /// Returns an error if the field is truncated or violates MQTT UTF-8 rules.
    #[inline]
    pub fn read_mqtt_str(&mut self) -> Result<&'a str, Error> {
        validate_mqtt_string(self.read_mqtt_bytes()?).map_err(Error::from)
    }

    /// Reads a minimally encoded MQTT variable-byte integer.
    ///
    /// # Errors
    ///
    /// Returns an error if the integer is truncated or malformed.
    #[inline]
    pub fn read_variable_integer(&mut self) -> Result<usize, Error> {
        let input = self.rest();
        if let Some(&first) = input.first()
            && first < 128
        {
            self.position += 1;
            return Ok(usize::from(first));
        }
        let (width, value) = length(input.iter()).map_err(|error| match error {
            PrimitiveError::InsufficientBytes(_) => PrimitiveError::MalformedPacket,
            error => error,
        })?;
        self.position += width;
        Ok(value)
    }
}

#[derive(Debug)]
pub struct WriteCursor<'a> {
    output: &'a mut [u8],
    position: usize,
}

impl<'a> WriteCursor<'a> {
    #[must_use]
    #[inline]
    pub const fn new(output: &'a mut [u8]) -> Self {
        Self {
            output,
            position: 0,
        }
    }

    #[must_use]
    #[inline]
    pub const fn position(&self) -> usize {
        self.position
    }

    /// Appends one byte.
    ///
    /// # Errors
    ///
    /// Returns an error if the output is full.
    #[inline]
    pub fn write_u8(&mut self, value: u8) -> Result<(), Error> {
        self.write_slice(&[value])
    }
    /// Appends a big-endian two-byte integer.
    ///
    /// # Errors
    ///
    /// Returns an error if the integer does not fit.
    #[inline]
    pub fn write_u16(&mut self, value: u16) -> Result<(), Error> {
        self.write_slice(&value.to_be_bytes())
    }
    /// Appends a big-endian four-byte integer.
    ///
    /// # Errors
    ///
    /// Returns an error if the integer does not fit.
    #[inline]
    pub fn write_u32(&mut self, value: u32) -> Result<(), Error> {
        self.write_slice(&value.to_be_bytes())
    }

    /// Appends the given bytes.
    ///
    /// # Errors
    ///
    /// Returns an error if the slice does not fit.
    #[inline]
    pub fn write_slice(&mut self, value: &[u8]) -> Result<(), Error> {
        self.take_output(value.len())?.copy_from_slice(value);
        Ok(())
    }

    #[inline]
    fn take_output(&mut self, len: usize) -> Result<&mut [u8], Error> {
        let end = self
            .position
            .checked_add(len)
            .ok_or(Error::LengthOverflow)?;
        let available = self.output.len();
        let destination =
            self.output
                .get_mut(self.position..end)
                .ok_or(Error::InsufficientCapacity {
                    required: end,
                    available,
                })?;
        self.position = end;
        Ok(destination)
    }

    /// Appends a two-byte length-prefixed field.
    ///
    /// # Errors
    ///
    /// Returns an error if the field exceeds the MQTT length limit or the output capacity.
    /// On error, the output and cursor position are unchanged.
    #[inline]
    pub fn write_mqtt_bytes(&mut self, value: &[u8]) -> Result<(), Error> {
        let len = u16::try_from(value.len()).map_err(|_| PrimitiveError::PayloadTooLong {
            actual: value.len(),
            max: usize::from(u16::MAX),
        })?;
        let field = self.take_output(checked_add(2, value.len())?)?;
        let (prefix, body) = field.split_at_mut(2);
        prefix.copy_from_slice(&len.to_be_bytes());
        body.copy_from_slice(value);
        Ok(())
    }

    /// Validates and appends a two-byte length-prefixed string.
    ///
    /// # Errors
    ///
    /// Returns an error if the string violates MQTT UTF-8 rules or cannot fit.
    /// On error, the output and cursor position are unchanged.
    #[inline]
    pub fn write_mqtt_str(&mut self, value: &str) -> Result<(), Error> {
        validate_mqtt_string(value.as_bytes())?;
        self.write_mqtt_bytes(value.as_bytes())
    }
}

/// Byte output used by the bounded and allocation-backed packet encoders.
pub trait WireWrite {
    /// # Errors
    ///
    /// Returns an error if the sink cannot accept the field or its encoded length.
    fn write_slice(&mut self, value: &[u8]) -> Result<(), Error>;

    #[inline]
    /// # Errors
    ///
    /// Returns an error if the sink cannot accept the field or its encoded length.
    fn write_u8(&mut self, value: u8) -> Result<(), Error> {
        self.write_slice(&[value])
    }

    #[inline]
    /// # Errors
    ///
    /// Returns an error if the sink cannot accept the field or its encoded length.
    fn write_u16(&mut self, value: u16) -> Result<(), Error> {
        self.write_slice(&value.to_be_bytes())
    }

    #[inline]
    /// # Errors
    ///
    /// Returns an error if the sink cannot accept the field or its encoded length.
    fn write_u32(&mut self, value: u32) -> Result<(), Error> {
        self.write_slice(&value.to_be_bytes())
    }

    #[inline]
    /// # Errors
    ///
    /// Returns an error if the sink cannot accept the field or its encoded length.
    fn write_mqtt_bytes(&mut self, value: &[u8]) -> Result<(), Error> {
        let len = u16::try_from(value.len()).map_err(|_| PrimitiveError::PayloadTooLong {
            actual: value.len(),
            max: usize::from(u16::MAX),
        })?;
        self.write_u16(len)?;
        self.write_slice(value)
    }

    #[inline]
    /// # Errors
    ///
    /// Returns an error if the sink cannot accept the field or its encoded length.
    fn write_validated_str(&mut self, value: &str) -> Result<(), Error> {
        self.write_mqtt_bytes(value.as_bytes())
    }
}

impl WireWrite for WriteCursor<'_> {
    #[inline]
    fn write_slice(&mut self, value: &[u8]) -> Result<(), Error> {
        Self::write_slice(self, value)
    }

    #[inline]
    fn write_mqtt_bytes(&mut self, value: &[u8]) -> Result<(), Error> {
        Self::write_mqtt_bytes(self, value)
    }
}

#[cfg(feature = "alloc")]
impl WireWrite for bytes::BytesMut {
    #[inline]
    fn write_slice(&mut self, value: &[u8]) -> Result<(), Error> {
        self.extend_from_slice(value);
        Ok(())
    }

    #[inline]
    fn write_u8(&mut self, value: u8) -> Result<(), Error> {
        bytes::BufMut::put_u8(self, value);
        Ok(())
    }

    #[inline]
    fn write_u16(&mut self, value: u16) -> Result<(), Error> {
        bytes::BufMut::put_u16(self, value);
        Ok(())
    }

    #[inline]
    fn write_u32(&mut self, value: u32) -> Result<(), Error> {
        bytes::BufMut::put_u32(self, value);
        Ok(())
    }
}

/// Adds two lengths.
///
/// # Errors
///
/// Returns an error if the sum cannot be represented as a `usize`.
#[inline]
pub const fn checked_add(left: usize, right: usize) -> Result<usize, Error> {
    match left.checked_add(right) {
        Some(value) => Ok(value),
        None => Err(Error::LengthOverflow),
    }
}

/// Writes the first byte and Remaining Length of an MQTT frame.
///
/// # Errors
///
/// Returns an error if the Remaining Length exceeds the MQTT limit or the
/// writer has insufficient capacity. A bounded cursor is unchanged on error.
#[inline]
pub fn write_fixed_header(
    output: &mut impl WireWrite,
    first: u8,
    remaining: usize,
) -> Result<(), Error> {
    if remaining < 128 {
        return output.write_slice(&[first, remaining.to_le_bytes()[0]]);
    }
    if remaining > MAX_REMAINING_LENGTH {
        return Err(PrimitiveError::PayloadTooLong {
            actual: remaining,
            max: MAX_REMAINING_LENGTH,
        }
        .into());
    }
    let mut bytes = [0; 5];
    let [header, encoded @ ..] = &mut bytes;
    *header = first;
    let width = encode_remaining_length(encoded, remaining);
    output.write_slice(&bytes[..=width])
}

/// Writes an MQTT Remaining Length or property variable-byte integer.
///
/// # Errors
///
/// Returns an error if the value exceeds the MQTT maximum or the output is full.
#[inline]
pub fn write_remaining_length(cursor: &mut impl WireWrite, value: usize) -> Result<usize, Error> {
    if value > MAX_REMAINING_LENGTH {
        return Err(PrimitiveError::PayloadTooLong {
            actual: value,
            max: MAX_REMAINING_LENGTH,
        }
        .into());
    }
    if value < 128 {
        cursor.write_u8(value.to_le_bytes()[0])?;
        return Ok(1);
    }

    let mut bytes = [0; 4];
    let width = encode_remaining_length(&mut bytes, value);
    cursor.write_slice(&bytes[..width])?;
    Ok(width)
}

#[inline]
fn encode_remaining_length(bytes: &mut [u8; 4], mut value: usize) -> usize {
    let mut width = 0;
    for slot in bytes {
        let low = value.to_le_bytes()[0] & 0x7f;
        value >>= 7;
        *slot = if value == 0 { low } else { low | 0x80 };
        width += 1;
        if value == 0 {
            break;
        }
    }
    width
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::primitives::len_len;

    #[test]
    fn cursor_boundaries_are_checked() {
        let mut read = ReadCursor::new(&[0, 1, b'a']);
        assert_eq!(read.read_mqtt_str().unwrap(), "a");
        assert!(read.read_u8().is_err());

        let mut output = [0xA5; 2];
        let mut write = WriteCursor::new(&mut output);
        assert!(write.write_mqtt_str("a").is_err());
    }

    #[test]
    fn length_overflow_leaves_the_read_cursor_unchanged() {
        assert_eq!(checked_add(usize::MAX, 1), Err(Error::LengthOverflow));

        let mut cursor = ReadCursor::new(&[1, 2]);
        assert_eq!(cursor.read_u8(), Ok(1));
        assert_eq!(cursor.read_slice(usize::MAX), Err(Error::LengthOverflow));
        assert_eq!(cursor.position(), 1);
        assert_eq!(cursor.rest(), &[2]);
    }

    #[test]
    fn length_prefixed_fields_leave_the_cursor_unchanged_on_capacity_error() {
        type WriteField = fn(&mut WriteCursor<'_>) -> Result<(), Error>;
        let writes: [WriteField; 4] = [
            |cursor| cursor.write_mqtt_bytes(b"abc"),
            |cursor| cursor.write_mqtt_str("abc"),
            |cursor| WireWrite::write_mqtt_bytes(cursor, b"abc"),
            |cursor| WireWrite::write_validated_str(cursor, "abc"),
        ];
        for write in writes {
            let mut output = [0xa5; 4];
            let mut cursor = WriteCursor::new(&mut output);
            cursor.write_u8(7).unwrap();

            assert_eq!(
                write(&mut cursor),
                Err(Error::InsufficientCapacity {
                    required: 6,
                    available: 4,
                })
            );
            assert_eq!(cursor.position(), 1);
            assert_eq!(cursor.output, [7, 0xa5, 0xa5, 0xa5]);

            cursor.write_mqtt_str("x").unwrap();
            assert_eq!(cursor.position(), 4);
            assert_eq!(output, [7, 0, 1, b'x']);
        }
    }

    #[test]
    fn fixed_headers_are_atomic_at_every_remaining_length_width() {
        for remaining in [0, 127, 128, 16_384, 2_097_152, MAX_REMAINING_LENGTH] {
            let required = 2 + len_len(remaining);
            let mut output = [0xa5; 6];
            for available in 1..required {
                let mut cursor = WriteCursor::new(&mut output[..available]);
                cursor.write_u8(7).unwrap();
                assert_eq!(
                    write_fixed_header(&mut cursor, 0x30, remaining),
                    Err(Error::InsufficientCapacity {
                        required,
                        available
                    })
                );
                assert_eq!(cursor.position(), 1);
                assert_eq!(output, [7, 0xa5, 0xa5, 0xa5, 0xa5, 0xa5]);
            }
            let mut cursor = WriteCursor::new(&mut output[..required]);
            cursor.write_u8(7).unwrap();
            write_fixed_header(&mut cursor, 0x30, remaining).unwrap();
            assert_eq!(cursor.position(), required);
            assert_eq!(output[..2], [7, 0x30]);
            assert_eq!(
                ReadCursor::new(&output[2..required]).read_variable_integer(),
                Ok(remaining)
            );
        }
    }

    #[test]
    fn variable_integer_rejects_non_minimal_and_overlong_values() {
        assert!(matches!(
            ReadCursor::new(&[0x80, 0]).read_variable_integer(),
            Err(Error::Primitive(PrimitiveError::MalformedRemainingLength))
        ));
        assert!(matches!(
            ReadCursor::new(&[0x80; 4]).read_variable_integer(),
            Err(Error::Primitive(PrimitiveError::MalformedRemainingLength))
        ));
    }

    #[test]
    fn remaining_length_boundaries_roundtrip() {
        for value in [
            0,
            127,
            128,
            16_383,
            16_384,
            2_097_151,
            2_097_152,
            MAX_REMAINING_LENGTH,
        ] {
            let mut bytes = [0u8; 4];
            let mut writer = WriteCursor::new(&mut bytes);
            let count = write_remaining_length(&mut writer, value).unwrap();
            let mut reader = ReadCursor::new(&bytes[..count]);
            assert_eq!(reader.read_variable_integer().unwrap(), value);
        }
    }
}
