//! クリップボードのテキスト共有。
//!
//! 相手が Extended Clipboard 疑似エンコーディング (0xC0A1E5CE) に対応していれば UTF-8 で、
//! 対応していなければ従来の Latin-1 の cut text で送る。扱う形式はテキストだけ。
//! 上限を超えるテキストは接続を切らずに読み捨てる。

use std::io::{self, Read};
use std::sync::Arc;
use std::time::Duration;

use flate2::{Compress, Compression, Decompress, FlushCompress, FlushDecompress, Status};

use crate::{read_array, read_u32};

pub const EXTENDED_CLIPBOARD: i32 = 0xC0A1_E5CE_u32 as i32;
pub const SERVER_CUT_TEXT: u8 = 3;
pub const CLIENT_CUT_TEXT: u8 = 6;

/// 送受信するテキストの上限 (UTF-8 のバイト数)。
pub const MAX_CLIPBOARD: usize = 1 << 20;

const TEXT: u32 = 0x0000_0001;
const FORMATS: u32 = 0x0000_ffff;
const CAPS: u32 = 0x0100_0000;
const REQUEST: u32 = 0x0200_0000;
const PEEK: u32 = 0x0400_0000;
const NOTIFY: u32 = 0x0800_0000;
const PROVIDE: u32 = 0x1000_0000;
const ACTIONS: u32 = 0xff00_0000;
/// メモリに読み込む拡張メッセージの上限。圧縮できないテキストでは zlib がわずかに膨らむ。
const MAX_MESSAGE: usize = MAX_CLIPBOARD + MAX_CLIPBOARD / 8 + 1024;
/// 自分の能力。通知 (clipNotify) は受け取らない: 上限を超えるテキストを要求しないため。
const OUR_CAPS: u32 = CAPS | REQUEST | PEEK | PROVIDE | TEXT;

/// サーバーまたはビューアーが動く PC のクリップボード。
pub trait LocalClipboard: Send + Sync {
    /// ローカルのテキストが変わるたびに `changed` を呼ぶ。返した ID を `detach` するまで続く。
    fn attach(&self, changed: Box<dyn Fn() + Send + Sync>) -> u64;
    fn detach(&self, id: u64);
    /// 現在のテキスト。テキストがない、または上限を超えるときは None。
    fn text(&self) -> Option<String>;
    /// ローカルのテキストを置き換える。`from` 以外の接続には変更として知らせる。
    fn set_text(&self, from: u64, text: String);
    /// 先に頼んだ `set_text` の反映を、`timeout` まで待つ。すぐ反映する実装なら何もしなくてよい。
    fn wait_applied(&self, _timeout: Duration) {}
}

/// デスクトップが共有するクリップボード。`writable` が偽 (閲覧専用) なら受信したテキストは捨てる。
#[derive(Clone)]
pub struct ClipboardAccess {
    pub local: Arc<dyn LocalClipboard>,
    pub writable: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub enum CutText {
    Caps {
        flags: u32,
        text_limit: u32,
    },
    Request(u32),
    Peek,
    Notify(u32),
    /// テキストを含まない、上限を超える、または壊れているときは None。
    Provide(Option<String>),
    /// 従来の Latin-1 のテキスト。
    Legacy(String),
    Ignored,
}

/// メッセージ種別の 1 バイトを読んだ後の cut text を読む。
pub fn read(stream: &mut impl Read) -> io::Result<CutText> {
    read_array::<3>(stream)?;
    let length = read_u32(stream)?;
    if (length as i32) >= 0 {
        let length = length as usize;
        if length > MAX_CLIPBOARD {
            skip(stream, length)?;
            return Ok(CutText::Ignored);
        }
        let mut bytes = vec![0; length];
        stream.read_exact(&mut bytes)?;
        return Ok(CutText::Legacy(from_latin1(&bytes)));
    }
    let length = (length as i32).unsigned_abs() as usize;
    if !(4..=MAX_MESSAGE).contains(&length) {
        skip(stream, length)?;
        return Ok(CutText::Ignored);
    }
    let mut payload = vec![0; length];
    stream.read_exact(&mut payload)?;
    Ok(parse_extended(&payload))
}

fn skip(stream: &mut impl Read, length: usize) -> io::Result<()> {
    let copied = io::copy(&mut stream.take(length as u64), &mut io::sink())?;
    if copied != length as u64 {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    Ok(())
}

fn parse_extended(payload: &[u8]) -> CutText {
    let flags = u32::from_be_bytes(payload[..4].try_into().unwrap());
    let data = &payload[4..];
    if flags & CAPS != 0 {
        if data.len() != 4 * (flags & FORMATS).count_ones() as usize {
            return CutText::Ignored;
        }
        let text_limit = if flags & TEXT != 0 {
            u32::from_be_bytes(data[..4].try_into().unwrap())
        } else {
            0
        };
        return CutText::Caps { flags, text_limit };
    }
    let formats = flags & FORMATS;
    match flags & ACTIONS {
        REQUEST if data.is_empty() => CutText::Request(formats),
        PEEK if data.is_empty() => CutText::Peek,
        NOTIFY if data.is_empty() => CutText::Notify(formats),
        PROVIDE => CutText::Provide(decode_provide(formats, data)),
        _ => CutText::Ignored,
    }
}

fn decode_provide(formats: u32, data: &[u8]) -> Option<String> {
    if formats & TEXT == 0 {
        return None;
    }
    // テキストは先頭の形式なので、長さ 4 バイトと終端の NUL まで展開すれば足りる。
    let limit = 4 + MAX_CLIPBOARD + 1;
    let mut inflater = Decompress::new(true);
    let mut plain = Vec::with_capacity(limit);
    loop {
        let consumed = inflater.total_in() as usize;
        let before = (consumed, plain.len());
        let status = inflater
            .decompress_vec(&data[consumed..], &mut plain, FlushDecompress::Sync)
            .ok()?;
        if status == Status::StreamEnd
            || plain.len() == limit
            || (inflater.total_in() as usize, plain.len()) == before
        {
            break;
        }
    }
    let size = u32::from_be_bytes(plain.get(..4)?.try_into().unwrap()) as usize;
    let bytes = plain.get(4..4 + size)?;
    let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    if end > MAX_CLIPBOARD {
        return None;
    }
    String::from_utf8(bytes[..end].to_vec())
        .ok()
        .map(|text| crlf(&text))
}

/// 改行を CRLF にそろえる (Windows のクリップボードと Extended Clipboard の形式)。
pub fn crlf(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut previous = '\0';
    for c in text.chars() {
        if c == '\n' && previous != '\r' {
            out.push('\r');
        }
        out.push(c);
        previous = c;
    }
    out
}

fn from_latin1(bytes: &[u8]) -> String {
    let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    crlf(
        &bytes[..end]
            .iter()
            .map(|&b| char::from(b))
            .collect::<String>(),
    )
}

fn extended(kind: u8, flags: u32, data: &[u8]) -> Vec<u8> {
    let length = -((4 + data.len()) as i32);
    let mut message = Vec::with_capacity(12 + data.len());
    message.extend([kind, 0, 0, 0]);
    message.extend(length.to_be_bytes());
    message.extend(flags.to_be_bytes());
    message.extend_from_slice(data);
    message
}

pub fn caps(kind: u8) -> Vec<u8> {
    extended(kind, OUR_CAPS, &(MAX_CLIPBOARD as u32).to_be_bytes())
}

fn provide(kind: u8, text: &str) -> Option<Vec<u8>> {
    let mut wire = crlf(text).into_bytes();
    if wire.len() > MAX_CLIPBOARD {
        return None;
    }
    wire.push(0);
    let mut plain = Vec::with_capacity(4 + wire.len());
    plain.extend((wire.len() as u32).to_be_bytes());
    plain.extend_from_slice(&wire);
    let mut deflater = Compress::new(Compression::default(), true);
    let mut compressed = Vec::with_capacity(plain.len() + plain.len() / 8 + 64);
    loop {
        let consumed = deflater.total_in() as usize;
        compressed.reserve(1024);
        if deflater
            .compress_vec(&plain[consumed..], &mut compressed, FlushCompress::Finish)
            .ok()?
            == Status::StreamEnd
        {
            break;
        }
    }
    Some(extended(kind, PROVIDE | TEXT, &compressed))
}

fn legacy(kind: u8, text: &str) -> Option<Vec<u8>> {
    let bytes: Vec<u8> = text
        .replace("\r\n", "\n")
        .chars()
        .map(|c| u8::try_from(u32::from(c)).unwrap_or(b'?'))
        .collect();
    if bytes.len() > MAX_CLIPBOARD {
        return None;
    }
    let mut message = Vec::with_capacity(8 + bytes.len());
    message.extend([kind, 0, 0, 0]);
    message.extend((bytes.len() as u32).to_be_bytes());
    message.extend(bytes);
    Some(message)
}

/// 受信したメッセージへの対応。
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Response {
    /// ローカルのクリップボードに設定するテキスト。
    pub set: Option<String>,
    /// 相手へ返すメッセージ。
    pub reply: Option<Vec<u8>>,
}

/// 相手のクリップボード機能。
#[derive(Debug)]
pub struct Peer {
    /// 自分が送るメッセージの種別 (ServerCutText または ClientCutText)。
    kind: u8,
    pub extended: bool,
    provide: bool,
    text_limit: usize,
}

impl Peer {
    pub fn new(kind: u8) -> Self {
        Self {
            kind,
            extended: false,
            // 相手が能力を送ってくるまでは仕様の既定値 (テキストの自動送信あり) を使う。
            provide: true,
            text_limit: MAX_CLIPBOARD,
        }
    }

    /// サーバー側: SetEncodings で相手の対応が変わった。新たに対応したら能力を送る。
    pub fn set_extended(&mut self, extended: bool) -> Option<Vec<u8>> {
        let started = extended && !self.extended;
        self.extended = extended;
        started.then(|| caps(self.kind))
    }

    /// ローカルのテキストが変わったときに送るメッセージ。送れないときは None。
    pub fn announce(&self, text: &str) -> Option<Vec<u8>> {
        if !self.extended {
            return legacy(self.kind, text);
        }
        if !self.provide || crlf(text).len() + 1 > self.text_limit {
            return None;
        }
        provide(self.kind, text)
    }

    /// `local` は相手の要求に応えるテキスト、`accept` は受信したテキストを受け入れるか。
    pub fn receive(&mut self, message: CutText, local: Option<&str>, accept: bool) -> Response {
        let mut response = Response::default();
        match message {
            CutText::Caps { flags, text_limit } => {
                self.extended = true;
                self.provide = flags & PROVIDE != 0 && flags & TEXT != 0;
                self.text_limit = text_limit as usize;
                if self.kind == CLIENT_CUT_TEXT {
                    response.reply = Some(caps(self.kind));
                }
            }
            CutText::Request(formats) if formats & TEXT != 0 => {
                response.reply = local.and_then(|text| provide(self.kind, text));
            }
            CutText::Peek => {
                let available = if local.is_some() { TEXT } else { 0 };
                response.reply = Some(extended(self.kind, NOTIFY | available, &[]));
            }
            CutText::Notify(formats) if accept && formats & TEXT != 0 => {
                response.reply = Some(extended(self.kind, REQUEST | TEXT, &[]));
            }
            CutText::Provide(Some(text)) | CutText::Legacy(text) if accept => {
                response.set = Some(text);
            }
            _ => (),
        }
        response
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(message: &[u8]) -> CutText {
        let mut input = &message[1..];
        let parsed = read(&mut input).unwrap();
        assert!(input.is_empty(), "unread bytes");
        parsed
    }

    #[test]
    fn utf8_text_round_trips_through_provide() {
        let text = "日本語のテキスト\nline 2\r\nend";
        let message = provide(SERVER_CUT_TEXT, text).unwrap();
        assert_eq!(message[0], SERVER_CUT_TEXT);
        assert_eq!(
            parse(&message),
            CutText::Provide(Some("日本語のテキスト\r\nline 2\r\nend".into()))
        );
    }

    #[test]
    fn caps_advertise_text_and_its_limit() {
        let message = caps(CLIENT_CUT_TEXT);
        assert_eq!(
            message,
            [
                6, 0, 0, 0, 0xff, 0xff, 0xff, 0xf8, 0x17, 0, 0, 1, 0, 0x10, 0, 0
            ]
        );
        assert_eq!(
            parse(&message),
            CutText::Caps {
                flags: OUR_CAPS,
                text_limit: MAX_CLIPBOARD as u32
            }
        );
    }

    #[test]
    fn legacy_text_uses_latin1_and_lf() {
        let message = legacy(CLIENT_CUT_TEXT, "café\r\n日本").unwrap();
        assert_eq!(&message[..8], [6, 0, 0, 0, 0, 0, 0, 7]);
        assert_eq!(&message[8..], b"caf\xe9\n??");
        assert_eq!(parse(&message), CutText::Legacy("café\r\n??".into()));
    }

    #[test]
    fn oversized_text_is_skipped_without_losing_sync() {
        let mut message = vec![6, 0, 0, 0];
        message.extend(((MAX_CLIPBOARD + 1) as u32).to_be_bytes());
        message.resize(message.len() + MAX_CLIPBOARD + 1, b'a');
        message.push(0xaa);
        let mut input = &message[1..];
        assert_eq!(read(&mut input).unwrap(), CutText::Ignored);
        assert_eq!(input, [0xaa]);

        // 展開すると上限を超える Provide も捨てる。
        let big = "あ".repeat(MAX_CLIPBOARD / 3 + 1);
        assert!(provide(SERVER_CUT_TEXT, &big).is_none());
        let mut plain = ((big.len() + 1) as u32).to_be_bytes().to_vec();
        plain.extend(big.as_bytes());
        plain.push(0);
        let mut deflater = Compress::new(Compression::default(), true);
        let mut compressed = Vec::with_capacity(plain.len());
        deflater
            .compress_vec(&plain, &mut compressed, FlushCompress::Finish)
            .unwrap();
        let message = extended(SERVER_CUT_TEXT, PROVIDE | TEXT, &compressed);
        assert_eq!(parse(&message), CutText::Provide(None));
    }

    #[test]
    fn peer_falls_back_to_legacy_and_respects_the_peer_limit() {
        let mut server = Peer::new(SERVER_CUT_TEXT);
        assert_eq!(server.announce("abc").unwrap()[4..8], [0, 0, 0, 3]);
        assert!(server.set_extended(true).is_some());
        assert!(server.set_extended(true).is_none());
        let response = server.receive(
            CutText::Caps {
                flags: CAPS | PROVIDE | TEXT,
                text_limit: 4,
            },
            None,
            true,
        );
        assert_eq!(response, Response::default());
        assert!(server.announce("abc").is_some()); // 3 バイトと NUL
        assert!(server.announce("abcd").is_none());

        let mut client = Peer::new(CLIENT_CUT_TEXT);
        let response = client.receive(
            CutText::Caps {
                flags: OUR_CAPS,
                text_limit: 100,
            },
            None,
            true,
        );
        assert_eq!(response.reply, Some(caps(CLIENT_CUT_TEXT)));
        assert!(client.extended);
    }

    #[test]
    fn requests_peeks_and_view_only_are_handled() {
        let mut peer = Peer::new(SERVER_CUT_TEXT);
        peer.set_extended(true);
        let reply = peer
            .receive(CutText::Request(TEXT), Some("こんにちは"), false)
            .reply
            .unwrap();
        assert_eq!(parse(&reply), CutText::Provide(Some("こんにちは".into())));
        let reply = peer.receive(CutText::Peek, None, true).reply.unwrap();
        assert_eq!(parse(&reply), CutText::Notify(0));
        let reply = peer
            .receive(CutText::Notify(TEXT), None, true)
            .reply
            .unwrap();
        assert_eq!(parse(&reply), CutText::Request(TEXT));
        assert_eq!(
            peer.receive(CutText::Notify(TEXT), None, false),
            Response::default()
        );
        assert_eq!(
            peer.receive(CutText::Provide(Some("x".into())), None, false),
            Response::default()
        );
        assert_eq!(
            peer.receive(CutText::Legacy("x".into()), None, true).set,
            Some("x".into())
        );
    }
}
