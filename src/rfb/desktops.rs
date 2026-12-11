//! ruVNC extension: the server's list of virtual desktops.
//!
//! A viewer that advertises the [`VIRTUAL_DESKTOPS`] pseudo-encoding receives a
//! [`MESSAGE`] whenever the list or the current desktop changes, and once at the start.
//! Switching itself needs no extension: the viewer sends Ctrl+Win+Left/Right as keys,
//! which every server version injects.

use std::io::{self, Read, Write};

use super::{invalid, read_array};

/// Pseudo-encoding a viewer sends to receive the list ("rVD").
pub(super) const VIRTUAL_DESKTOPS: i32 = 0xC072_5644_u32 as i32;
/// Server message type of the list. Only sent to viewers that asked for it.
pub(super) const MESSAGE: u8 = 0xC1;
pub const MAX_DESKTOPS: usize = 64;
const MAX_NAME: usize = 256;
const UNKNOWN: u16 = u16::MAX;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct VirtualDesktops {
    pub names: Vec<String>,
    /// Index of the desktop shown now, if known.
    pub current: Option<usize>,
}

impl VirtualDesktops {
    pub(super) fn write(&self, out: &mut impl Write) -> io::Result<()> {
        let names = &self.names[..self.names.len().min(MAX_DESKTOPS)];
        let current = self
            .current
            .filter(|&index| index < names.len())
            .map_or(UNKNOWN, |index| index as u16);
        let mut message = vec![MESSAGE, 0];
        message.extend_from_slice(&current.to_be_bytes());
        message.extend_from_slice(&(names.len() as u16).to_be_bytes());
        for name in names {
            let mut end = name.len().min(MAX_NAME);
            while !name.is_char_boundary(end) {
                end -= 1;
            }
            message.extend_from_slice(&(end as u16).to_be_bytes());
            message.extend_from_slice(&name.as_bytes()[..end]);
        }
        out.write_all(&message)
    }

    /// Reads the message after its type byte.
    pub(super) fn read(stream: &mut impl Read) -> io::Result<Self> {
        let [_, current_hi, current_lo, count_hi, count_lo] = read_array(stream)?;
        let count = usize::from(u16::from_be_bytes([count_hi, count_lo]));
        if count > MAX_DESKTOPS {
            return Err(invalid("too many virtual desktops"));
        }
        let mut names = Vec::with_capacity(count);
        for _ in 0..count {
            let length = usize::from(u16::from_be_bytes(read_array(stream)?));
            if length > MAX_NAME {
                return Err(invalid("virtual desktop name too long"));
            }
            let mut bytes = vec![0; length];
            stream.read_exact(&mut bytes)?;
            names.push(String::from_utf8_lossy(&bytes).into_owned());
        }
        let current = usize::from(u16::from_be_bytes([current_hi, current_lo]));
        Ok(Self {
            current: (current < count).then_some(current),
            names,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip() {
        let list = VirtualDesktops {
            names: vec!["デスクトップ 1".into(), "Office".into()],
            current: Some(1),
        };
        let mut bytes = Vec::new();
        list.write(&mut bytes).unwrap();
        assert_eq!(bytes[0], MESSAGE);
        assert_eq!(VirtualDesktops::read(&mut &bytes[1..]).unwrap(), list);
    }

    #[test]
    fn unknown_current_and_long_names() {
        let list = VirtualDesktops {
            names: vec!["あ".repeat(100)],
            current: Some(5),
        };
        let mut bytes = Vec::new();
        list.write(&mut bytes).unwrap();
        let read = VirtualDesktops::read(&mut &bytes[1..]).unwrap();
        assert_eq!(read.current, None);
        assert_eq!(read.names[0], "あ".repeat(85));
    }

    #[test]
    fn rejects_too_many() {
        let mut bytes = vec![0, 0, 0];
        bytes.extend_from_slice(&(MAX_DESKTOPS as u16 + 1).to_be_bytes());
        assert!(VirtualDesktops::read(&mut bytes.as_slice()).is_err());
    }
}
