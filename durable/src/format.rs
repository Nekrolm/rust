//! What a snapshot looks like.
//!
//! A snapshot is [CBOR](https://www.rfc-editor.org/rfc/rfc8949), so any tool for it can show what is
//! inside. In the notation of the RFC:
//!
//! ```text
//! [1, ["shop::order", h'…', "price", {_ "customer": "Ann", "items": [{"name": "tea", "price": 3}]}]]
//!  │   │              │     │        └ values by the name of the variable
//!  │   │              │     └ state: the awaited function, or "<start>" or "<done>"
//!  │   │              └ hash of the source of the function
//!  │   └ function
//!  └ version of this format
//! ```
//!
//! A variable that only some paths through the function have moved is `undefined` if it was moved.
//! A reference is not saved, but the map contains a description of where it pointed to. That is a text
//! with a tag, for instance `"item": 1919247987("order.items")`.
//! Serializable values are written by serde, with the names of their fields. The future of another
//! durable function has the same form as the outer one.

use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::Error;

const VERSION: u64 = 1;

// Major types of CBOR.
const UNSIGNED: u8 = 0;
const BYTES: u8 = 2;
const TEXT: u8 = 3;
const ARRAY: u8 = 4;
const MAP: u8 = 5;
const TAG: u8 = 6;

const INDEFINITE_MAP: u8 = MAP << 5 | 31;
const BREAK: u8 = 0xff;
/// Takes the place of a value that has been moved. Serde never writes this.
const UNDEFINED: u8 = 0xf7;
/// The tag for references: `refs` in ASCII. This is not a registered tag.
const REFERENCE: u64 = 0x7265_6673;

/// Where the state of a future is written to.
pub struct Writer {
    bytes: Vec<u8>,
}

impl Writer {
    pub(crate) fn new() -> Self {
        let mut writer = Writer { bytes: Vec::new() };
        writer.write_array(2);
        writer.write_head(UNSIGNED, VERSION);
        writer
    }

    pub(crate) fn finish(self) -> Vec<u8> {
        self.bytes
    }

    fn write_head(&mut self, major: u8, value: u64) {
        let major = major << 5;
        match value {
            0..24 => self.bytes.push(major | value as u8),
            24..0x100 => self.bytes.extend([major | 24, value as u8]),
            0x100..0x1_0000 => {
                self.bytes.push(major | 25);
                self.bytes.extend((value as u16).to_be_bytes());
            }
            0x1_0000..0x1_0000_0000 => {
                self.bytes.push(major | 26);
                self.bytes.extend((value as u32).to_be_bytes());
            }
            _ => {
                self.bytes.push(major | 27);
                self.bytes.extend(value.to_be_bytes());
            }
        }
    }

    fn write_text(&mut self, text: &str) {
        self.write_head(TEXT, text.len() as u64);
        self.bytes.extend(text.as_bytes());
    }

    /// Starts an array of `len` values, which have to be written next.
    pub fn write_array(&mut self, len: usize) {
        self.write_head(ARRAY, len as u64);
    }

    /// Writes a serializable value.
    pub fn write<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<(), Error> {
        ciborium::into_writer(value, &mut self.bytes).map_err(|error| Error::Value {
            name: None,
            message: match error {
                ciborium::ser::Error::Io(error) => error.to_string(),
                ciborium::ser::Error::Value(message) => message,
            },
        })
    }
}

/// Where the state of a future is read from.
pub struct Reader<'a> {
    /// What is left of the current value.
    rest: &'a [u8],
    /// The durable functions that contain the current value.
    frames: Vec<Frame<'a>>,
    allow_changes: bool,
}

struct Frame<'a> {
    function: &'a str,
    state: &'a str,
    /// Whether the source of the function is different now.
    is_changed: bool,
    values: Vec<(&'a str, &'a [u8])>,
    /// The value that is being read.
    current: Option<&'a str>,
    /// What comes after this.
    rest: &'a [u8],
}

/// Returns where a reference pointed to, if `value` is one.
fn read_reference(value: &[u8]) -> Result<Option<&str>, Error> {
    let mut reader = Reader { rest: value, frames: Vec::new(), allow_changes: false };
    if reader.read_any_head()? == (TAG, Some(REFERENCE)) {
        reader.read_text().map(Some)
    } else {
        Ok(None)
    }
}

impl Frame<'_> {
    fn missing_value(&self, name: &str) -> Error {
        Error::MissingValue {
            function: self.function.to_owned(),
            state: self.state.to_owned(),
            name: name.to_owned(),
        }
    }
}

/// Whether a name stands for something else if the source of the function is changed. This is a
/// convention of the compiler: names that are not unique get a number or a position.
fn is_ambiguous(name: &str) -> bool {
    name.contains(['#', '@'])
}

/// Whether this is, or refers to, one of several async blocks without a name in the same function,
/// like `f::{async block}#1`.
fn is_numbered_function(function: &str) -> bool {
    function.contains("}#")
}

impl<'a> Reader<'a> {
    pub(crate) fn new(snapshot: &'a [u8], allow_changes: bool) -> Result<Self, Error> {
        let mut reader = Reader { rest: snapshot, frames: Vec::new(), allow_changes };
        if reader.read_array()? != 2 {
            return Err(Error::Malformed);
        }
        match reader.read_head(UNSIGNED)? {
            VERSION => Ok(reader),
            version => Err(Error::UnsupportedVersion(version)),
        }
    }

    pub(crate) fn finish(self) -> Result<(), Error> {
        self.expect_end()
    }

    fn expect_end(&self) -> Result<(), Error> {
        match self.rest.len() {
            0 => Ok(()),
            len => Err(Error::TrailingBytes(len)),
        }
    }

    fn take(&mut self, len: u64) -> Result<&'a [u8], Error> {
        let len = usize::try_from(len).map_err(|_| Error::UnexpectedEnd)?;
        self.rest.split_off(..len).ok_or(Error::UnexpectedEnd)
    }

    /// Returns the major type and the value, which is `None` for an indefinite length.
    fn read_any_head(&mut self) -> Result<(u8, Option<u64>), Error> {
        let initial = self.take(1)?[0];
        let value = match initial & 31 {
            value @ 0..24 => value.into(),
            size @ 24..28 => {
                let bytes = self.take(1 << (size - 24))?;
                bytes.iter().fold(0, |value, &byte| value << 8 | u64::from(byte))
            }
            31 => return Ok((initial >> 5, None)),
            _ => return Err(Error::Malformed),
        };
        Ok((initial >> 5, Some(value)))
    }

    fn read_head(&mut self, expected: u8) -> Result<u64, Error> {
        match self.read_any_head()? {
            (major, Some(value)) if major == expected => Ok(value),
            _ => Err(Error::Malformed),
        }
    }

    fn read_text(&mut self) -> Result<&'a str, Error> {
        let len = self.read_head(TEXT)?;
        str::from_utf8(self.take(len)?).map_err(|_| Error::Malformed)
    }

    /// Returns the encoding of the next value and continues after it.
    fn skip_value(&mut self) -> Result<&'a [u8], Error> {
        let start = self.rest;
        // The number of values that are left in each array or map.
        let mut left = vec![Some(1_u64)];
        while let Some(len) = left.last_mut() {
            match len {
                Some(0) => {
                    left.pop();
                    continue;
                }
                Some(len) => *len -= 1,
                None if self.rest.first() == Some(&BREAK) => {
                    self.take(1)?;
                    left.pop();
                    continue;
                }
                None => {}
            }
            match self.read_any_head()? {
                (BYTES | TEXT, Some(len)) => drop(self.take(len)?),
                // The chunks of a string, or the values of an array or map, until there is a break.
                (BYTES | TEXT | ARRAY | MAP, None) => left.push(None),
                (ARRAY, len) => left.push(len),
                (MAP, Some(len)) => left.push(Some(len.checked_mul(2).ok_or(Error::Malformed)?)),
                (TAG, Some(_)) => left.push(Some(1)),
                (_, None) => return Err(Error::Malformed),
                (_, Some(_)) => {}
            }
        }
        Ok(&start[..start.len() - self.rest.len()])
    }

    /// Returns the number of values that come next.
    pub fn read_array(&mut self) -> Result<usize, Error> {
        let len = self.read_head(ARRAY)?;
        usize::try_from(len).map_err(|_| Error::UnexpectedEnd)
    }

    /// Reads a serializable value.
    pub fn read<T: DeserializeOwned>(&mut self) -> Result<T, Error> {
        let bytes = self.skip_value()?;
        ciborium::from_reader(bytes).map_err(|error| Error::Value {
            name: self.frames.last().and_then(|frame| frame.current).map(str::to_owned),
            message: match error {
                ciborium::de::Error::Semantic(_, message) => message,
                error => error.to_string(),
            },
        })
    }

    fn frame(&self) -> &Frame<'a> {
        self.frames.last().expect("there is no durable function")
    }
}

// The following functions are called by the implementations that the compiler generates.

#[lang = "durable_save_header"]
fn save_header(
    out: &mut Writer,
    function: &'static str,
    source: u128,
    state: &'static str,
) -> Result<(), Error> {
    out.write_array(4);
    out.write_text(function);
    out.write_head(BYTES, 16);
    out.bytes.extend(source.to_be_bytes());
    out.write_text(state);
    out.bytes.push(INDEFINITE_MAP);
    Ok(())
}

#[lang = "durable_save_field"]
fn save_field(out: &mut Writer, name: &'static str) -> Result<(), Error> {
    out.write_text(name);
    Ok(())
}

#[lang = "durable_save_moved"]
fn save_moved(out: &mut Writer, name: &'static str) -> Result<(), Error> {
    out.write_text(name);
    out.bytes.push(UNDEFINED);
    Ok(())
}

#[lang = "durable_save_reference"]
fn save_reference(out: &mut Writer, name: &'static str, target: &'static str) -> Result<(), Error> {
    out.write_text(name);
    out.write_head(TAG, REFERENCE);
    out.write_text(target);
    Ok(())
}

#[lang = "durable_save_end"]
fn save_end(out: &mut Writer) -> Result<(), Error> {
    out.bytes.push(BREAK);
    Ok(())
}

#[lang = "durable_panicked"]
fn panicked() -> Error {
    Error::Panicked
}

#[lang = "durable_restore_header"]
fn restore_header(src: &mut Reader<'_>, function: &'static str, source: u128) -> Result<(), Error> {
    if src.read_array()? != 4 {
        return Err(Error::Malformed);
    }
    let saved_function = src.read_text()?;
    if saved_function != function {
        return Err(Error::FunctionMismatch {
            expected: function.to_owned(),
            found: saved_function.to_owned(),
        });
    }

    let len = src.read_head(BYTES)?;
    let is_changed = src.take(len)? != source.to_be_bytes();
    if is_changed && !src.allow_changes {
        return Err(Error::SourceChanged { function: function.to_owned() });
    }
    if is_changed && is_numbered_function(function) {
        return Err(Error::AmbiguousName {
            function: function.to_owned(),
            name: function.to_owned(),
        });
    }
    let state = src.read_text()?;
    if is_changed && is_ambiguous(state) {
        return Err(Error::AmbiguousName { function: function.to_owned(), name: state.to_owned() });
    }

    if src.read_any_head()? != (MAP, None) {
        return Err(Error::Malformed);
    }
    let mut values = Vec::new();
    while *src.rest.first().ok_or(Error::UnexpectedEnd)? != BREAK {
        values.push((src.read_text()?, src.skip_value()?));
    }
    src.take(1)?;
    let rest = std::mem::take(&mut src.rest);
    src.frames.push(Frame {
        function: saved_function,
        state,
        is_changed,
        values,
        current: None,
        rest,
    });
    Ok(())
}

#[lang = "durable_restore_state"]
fn restore_state(src: &mut Reader<'_>, state: &'static str) -> Result<bool, Error> {
    Ok(src.frame().state == state)
}

#[lang = "durable_restore_optional_field"]
fn restore_optional_field(src: &mut Reader<'_>, name: &'static str) -> Result<bool, Error> {
    // There must be nothing left of the previous value.
    src.expect_end()?;
    let frame = src.frames.last_mut().expect("there is no durable function");
    if frame.is_changed && is_ambiguous(name) {
        return Err(Error::AmbiguousName {
            function: frame.function.to_owned(),
            name: name.to_owned(),
        });
    }
    let Some(&(name, value)) = frame.values.iter().find(|(other, _)| *other == name) else {
        return Err(frame.missing_value(name));
    };
    if value == [UNDEFINED] {
        return Ok(false);
    }
    if read_reference(value)?.is_some() {
        return Err(frame.missing_value(name));
    }
    frame.current = Some(name);
    src.rest = value;
    Ok(true)
}

#[lang = "durable_restore_field"]
fn restore_field(src: &mut Reader<'_>, name: &'static str) -> Result<(), Error> {
    if restore_optional_field(src, name)? {
        return Ok(());
    }
    Err(src.frame().missing_value(name))
}

/// The reference itself is restored later. This makes sure that it still refers to the same place.
#[lang = "durable_restore_reference"]
fn restore_reference(
    src: &mut Reader<'_>,
    name: &'static str,
    target: &'static str,
) -> Result<(), Error> {
    src.expect_end()?;
    let frame = src.frame();
    if frame.is_changed && is_ambiguous(name) {
        return Err(Error::AmbiguousName {
            function: frame.function.to_owned(),
            name: name.to_owned(),
        });
    }
    // The variable may be a new one.
    let Some((_, value)) = frame.values.iter().find(|(other, _)| *other == name) else {
        return Ok(());
    };
    let found = read_reference(value)?;
    if found == Some(target) {
        return Ok(());
    }
    Err(Error::ReferenceChanged {
        function: frame.function.to_owned(),
        name: name.to_owned(),
        expected: target.to_owned(),
        found: found.map(str::to_owned),
    })
}

#[lang = "durable_reference_changed"]
fn reference_changed(target: &'static str) -> Error {
    Error::VariantChanged { target: target.to_owned() }
}

#[lang = "durable_restore_end"]
fn restore_end(src: &mut Reader<'_>) -> Result<(), Error> {
    src.expect_end()?;
    src.rest = src.frames.pop().expect("there is no durable function").rest;
    Ok(())
}

#[lang = "durable_unknown_state"]
fn unknown_state(src: &mut Reader<'_>) -> Error {
    let frame = src.frame();
    Error::UnknownState { function: frame.function.to_owned(), state: frame.state.to_owned() }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn skip_all_kinds_of_values() {
        let value = (
            (0u8, 23u8, 24u8, 255u8, 256u32, u32::MAX, u64::MAX, -1i64, i64::MIN),
            (1.5f32, 0.1f64, true, (), None::<u8>, Some('x'), u128::MAX),
            (String::from("text"), vec![1u8; 300], [("a", 1), ("b", 2)]),
        );
        let mut writer = Writer { bytes: Vec::new() };
        writer.write(&value).unwrap();
        // Strings and arrays of indefinite length, and a tag.
        writer.bytes.extend(b"\x7f\x61a\x61b\xff\x9f\x01\x9f\xff\xff\xc1\x01");
        let bytes = writer.bytes;

        let mut reader = Reader { rest: &bytes, frames: Vec::new(), allow_changes: false };
        for left in [13, 7, 2, 0] {
            reader.skip_value().unwrap();
            assert_eq!(reader.rest.len(), left);
        }
        for len in 0..bytes.len() - 13 {
            let mut reader =
                Reader { rest: &bytes[..len], frames: Vec::new(), allow_changes: false };
            assert!(matches!(reader.skip_value(), Err(Error::UnexpectedEnd)));
        }
    }
}
