//! Track information shown on the viewer: title, artist and cover art of the server's
//! current media session. Sent only when it changes, as `u32 length` + body:
//! `u16 + title`, `u16 + artist` (UTF-8) and `u32 + thumbnail` (image file bytes).

use std::io;

const MAX_TEXT: usize = 1024;
/// Large enough for typical cover art; a bigger image would hold up audio on a slow link.
pub(crate) const MAX_THUMBNAIL: usize = 256 * 1024;
const MAX_BODY: usize = 2 + MAX_TEXT + 2 + MAX_TEXT + 4 + MAX_THUMBNAIL;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Metadata {
    pub(crate) title: String,
    pub(crate) artist: String,
    pub(crate) thumbnail: Vec<u8>,
}

/// Cuts `text` to at most `MAX_TEXT` bytes on a character boundary.
fn clip(text: &str) -> &str {
    let mut end = text.len().min(MAX_TEXT);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

impl Metadata {
    pub(crate) fn new(title: &str, artist: &str, thumbnail: Vec<u8>) -> Self {
        Self {
            title: clip(title).to_owned(),
            artist: clip(artist).to_owned(),
            thumbnail: if thumbnail.len() <= MAX_THUMBNAIL {
                thumbnail
            } else {
                Vec::new()
            },
        }
    }

    /// The length-prefixed frame.
    pub(crate) fn encode(&self) -> Vec<u8> {
        let title = clip(&self.title).as_bytes();
        let artist = clip(&self.artist).as_bytes();
        let thumbnail: &[u8] = if self.thumbnail.len() <= MAX_THUMBNAIL {
            &self.thumbnail
        } else {
            &[]
        };
        let body = 2 + title.len() + 2 + artist.len() + 4 + thumbnail.len();
        let mut out = Vec::with_capacity(4 + body);
        out.extend_from_slice(&(body as u32).to_be_bytes());
        out.extend_from_slice(&(title.len() as u16).to_be_bytes());
        out.extend_from_slice(title);
        out.extend_from_slice(&(artist.len() as u16).to_be_bytes());
        out.extend_from_slice(artist);
        out.extend_from_slice(&(thumbnail.len() as u32).to_be_bytes());
        out.extend_from_slice(thumbnail);
        out
    }

    /// Checks the length prefix before the body is read.
    pub(crate) fn body_len(prefix: [u8; 4]) -> io::Result<usize> {
        let len = u32::from_be_bytes(prefix) as usize;
        if len > MAX_BODY {
            return Err(invalid());
        }
        Ok(len)
    }

    pub(crate) fn decode(body: &[u8]) -> io::Result<Self> {
        let mut rest = body;
        let mut take = |len: usize| -> io::Result<&[u8]> {
            if rest.len() < len {
                return Err(invalid());
            }
            let (head, tail) = rest.split_at(len);
            rest = tail;
            Ok(head)
        };
        let title_len = usize::from(u16::from_be_bytes(take(2)?.try_into().unwrap()));
        if title_len > MAX_TEXT {
            return Err(invalid());
        }
        let title = std::str::from_utf8(take(title_len)?)
            .map_err(|_| invalid())?
            .to_owned();
        let artist_len = usize::from(u16::from_be_bytes(take(2)?.try_into().unwrap()));
        if artist_len > MAX_TEXT {
            return Err(invalid());
        }
        let artist = std::str::from_utf8(take(artist_len)?)
            .map_err(|_| invalid())?
            .to_owned();
        let thumbnail_len = u32::from_be_bytes(take(4)?.try_into().unwrap()) as usize;
        if thumbnail_len > MAX_THUMBNAIL {
            return Err(invalid());
        }
        let thumbnail = take(thumbnail_len)?.to_vec();
        if !rest.is_empty() {
            return Err(invalid());
        }
        Ok(Self {
            title,
            artist,
            thumbnail,
        })
    }
}

fn invalid() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "invalid media information")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn roundtrip(metadata: &Metadata) -> Metadata {
        let frame = metadata.encode();
        let len = Metadata::body_len(frame[..4].try_into().unwrap()).unwrap();
        assert_eq!(len, frame.len() - 4);
        Metadata::decode(&frame[4..]).unwrap()
    }

    #[test]
    fn metadata_roundtrips() {
        let metadata = Metadata::new("曲名", "アーティスト", vec![0xff, 0xd8, 1, 2]);
        assert_eq!(roundtrip(&metadata), metadata);
        assert_eq!(roundtrip(&Metadata::default()), Metadata::default());
    }

    #[test]
    fn long_text_is_clipped_on_a_character_boundary() {
        let metadata = Metadata::new(&"あ".repeat(MAX_TEXT), "", Vec::new());
        assert!(metadata.title.len() <= MAX_TEXT);
        assert!(metadata.title.chars().all(|c| c == 'あ'));
        assert_eq!(roundtrip(&metadata), metadata);
    }

    #[test]
    fn oversized_cover_art_is_dropped() {
        let metadata = Metadata::new("t", "a", vec![0; MAX_THUMBNAIL + 1]);
        assert!(metadata.thumbnail.is_empty());
    }

    #[test]
    fn malformed_frames_are_rejected() {
        assert!(Metadata::body_len((MAX_BODY as u32 + 1).to_be_bytes()).is_err());
        let frame = Metadata::new("t", "a", vec![1]).encode();
        assert!(Metadata::decode(&frame[4..frame.len() - 1]).is_err());
        let mut extra = frame[4..].to_vec();
        extra.push(0);
        assert!(Metadata::decode(&extra).is_err());
        assert!(Metadata::decode(&[0, 2, 0xff, 0xfe, 0, 0, 0, 0, 0, 0]).is_err());
    }
}
