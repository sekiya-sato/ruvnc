use std::io::{self, Read, Write};

use des::Des;
use des::cipher::{Block, BlockEncrypt, KeyInit};
#[cfg(feature = "server")]
use subtle::ConstantTimeEq;

use crate::{Version, invalid, read_array, read_text, read_u32};

const VNC_AUTH: u8 = 2;

pub struct Password([u8; 8]);

impl Password {
    pub fn new(bytes: &[u8]) -> io::Result<Self> {
        if !(1..=8).contains(&bytes.len()) || !bytes.iter().all(|byte| (b' '..=b'~').contains(byte))
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "VNC password must contain 1–8 printable ASCII bytes",
            ));
        }
        let mut key = [0; 8];
        for (slot, byte) in key.iter_mut().zip(bytes) {
            *slot = byte.reverse_bits();
        }
        Ok(Self(key))
    }

    #[cfg(windows)]
    pub fn restart_value(&self) -> String {
        self.0
            .iter()
            .copied()
            .take_while(|byte| *byte != 0)
            .map(|byte| char::from(byte.reverse_bits()))
            .collect()
    }

    /// VNC 認証の応答。サーバーの 16 バイトの challenge を DES で暗号化する。
    pub fn response(&self, challenge: [u8; 16]) -> [u8; 16] {
        // RFB uses DES on each half of the challenge with a bit-reversed key.
        let cipher = Des::new(&self.0.into());
        let mut response = challenge;
        for chunk in response.as_chunks_mut::<8>().0 {
            let mut block = Block::<Des>::default();
            block.copy_from_slice(chunk);
            cipher.encrypt_block(&mut block);
            chunk.copy_from_slice(&block);
        }
        response
    }
}

#[cfg(feature = "server")]
pub fn server(
    stream: &mut (impl Read + Write),
    version: Version,
    password: &Password,
) -> io::Result<()> {
    if version == Version::V33 {
        stream.write_all(&u32::from(VNC_AUTH).to_be_bytes())?;
    } else {
        stream.write_all(&[1, VNC_AUTH])?;
        if read_array::<1>(stream)?[0] != VNC_AUTH {
            return Err(invalid("client selected an unoffered security type"));
        }
    }

    let mut challenge = [0; 16];
    getrandom::fill(&mut challenge).map_err(io::Error::other)?;
    stream.write_all(&challenge)?;
    let response = read_array::<16>(stream)?;
    if bool::from(password.response(challenge).ct_eq(&response)) {
        stream.write_all(&0_u32.to_be_bytes())?;
        return Ok(());
    }

    let reason = b"VNC authentication failed";
    let mut failure = 1_u32.to_be_bytes().to_vec();
    if version == Version::V38 {
        failure.extend_from_slice(&(reason.len() as u32).to_be_bytes());
        failure.extend_from_slice(reason);
    }
    stream.write_all(&failure)?;
    Err(io::Error::new(
        io::ErrorKind::PermissionDenied,
        "VNC authentication failed",
    ))
}

pub fn client(
    stream: &mut (impl Read + Write),
    version: Version,
    password: &Password,
) -> io::Result<()> {
    if version == Version::V33 {
        match read_u32(stream)? {
            0 => return Err(invalid(read_text(stream)?)),
            value if value == u32::from(VNC_AUTH) => (),
            _ => return Err(invalid("server does not offer VNC Authentication")),
        }
    } else {
        let count = usize::from(read_array::<1>(stream)?[0]);
        if count == 0 {
            return Err(invalid(read_text(stream)?));
        }
        let mut types = [0; 255];
        stream.read_exact(&mut types[..count])?;
        if !types[..count].contains(&VNC_AUTH) {
            return Err(invalid("server does not offer VNC Authentication"));
        }
        stream.write_all(&[VNC_AUTH])?;
    }

    let challenge = read_array::<16>(stream)?;
    stream.write_all(&password.response(challenge))?;
    if read_u32(stream)? == 0 {
        return Ok(());
    }
    let reason = if version == Version::V38 {
        read_text(stream)?
    } else {
        "VNC authentication failed".to_owned()
    };
    Err(io::Error::new(io::ErrorKind::PermissionDenied, reason))
}
