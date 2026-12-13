// whimslink/src/sources/track.rs
use base64::{engine::general_purpose::STANDARD, Engine};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

/// Lavalink reports live streams as having the maximum possible length.
pub const STREAM_LENGTH: i64 = i64::MAX;

/// What we know about one playable track. Matches the "info" object in the Lavalink v4 API.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Track {
    pub identifier: String,
    pub title: String,
    pub author: String,
    pub length: i64,
    pub is_stream: bool,
    pub uri: Option<String>,
    pub artwork_url: Option<String>,
    pub isrc: Option<String>,
    pub source_name: String,
}

impl Track {
    /// The JSON shape Lavalink v4 clients expect for a track.
    pub fn to_json(&self) -> Value {
        json!({
            "encoded": self.encode(),
            "info": {
                "identifier": self.identifier,
                "isSeekable": !self.is_stream,
                "author": self.author,
                "length": self.length,
                "isStream": self.is_stream,
                "position": 0,
                "title": self.title,
                "uri": self.uri,
                "artworkUrl": self.artwork_url,
                "isrc": self.isrc,
                "sourceName": self.source_name,
            },
            "pluginInfo": {},
            "userData": {},
        })
    }

    /// Lavalink's binary track format (version 3), base64 encoded.
    /// Clients treat this as an opaque string and hand it back to us when they want to play the track.
    pub fn encode(&self) -> String {
        self.encode_version(3)
    }

    pub fn encode_version(&self, version: u8) -> String {
        let mut body: Vec<u8> = Vec::new();
        body.push(version);
        write_utf(&mut body, &self.title);
        write_utf(&mut body, &self.author);
        body.extend_from_slice(&self.length.to_be_bytes());
        write_utf(&mut body, &self.identifier);
        body.push(self.is_stream as u8);
        if version >= 2 {
            write_nullable(&mut body, self.uri.as_deref());
        }
        if version >= 3 {
            write_nullable(&mut body, self.artwork_url.as_deref());
            write_nullable(&mut body, self.isrc.as_deref());
        }
        write_utf(&mut body, &self.source_name);
        body.extend_from_slice(&0i64.to_be_bytes()); // position

        // 4 byte header: the body size, with the "versioned" flag in the top two bits.
        let header = (body.len() as u32) | (1u32 << 30);
        let mut out = header.to_be_bytes().to_vec();
        out.extend_from_slice(&body);
        STANDARD.encode(out)
    }

    pub fn decode(encoded: &str) -> Result<Track, String> {
        let raw = STANDARD
            .decode(encoded.trim())
            .map_err(|e| format!("not valid base64: {e}"))?;
        let mut r = Reader { b: &raw, pos: 0 };
        let header = u32::from_be_bytes(r.take(4)?.try_into().unwrap());
        let flags = header >> 30;
        let size = (header & 0x3FFF_FFFF) as usize;
        if raw.len() < 4 + size {
            return Err("track data is shorter than its header says".into());
        }
        let version = if flags & 1 != 0 { r.u8()? } else { 1 };
        if !(1..=3).contains(&version) {
            return Err(format!("unsupported track version {version}"));
        }
        let title = r.utf()?;
        let author = r.utf()?;
        let length = r.i64()?;
        let identifier = r.utf()?;
        let is_stream = r.u8()? != 0;
        let uri = if version >= 2 { r.nullable()? } else { None };
        let (artwork_url, isrc) = if version >= 3 {
            (r.nullable()?, r.nullable()?)
        } else {
            (None, None)
        };
        let source_name = r.utf()?;
        Ok(Track {
            identifier,
            title,
            author,
            length,
            is_stream,
            uri,
            artwork_url,
            isrc,
            source_name,
        })
    }
}

/// Java's DataOutput.writeUTF: 2 byte length, then "modified UTF-8" (NUL becomes C0 80, and
/// characters outside the BMP are written as two 3 byte surrogates). Matters for emoji in titles.
fn write_utf(buf: &mut Vec<u8>, s: &str) {
    // 10k chars is at most 30k bytes, safely under the 65535 byte limit of the format.
    let s: String = s.chars().take(10_000).collect();
    let mut bytes: Vec<u8> = Vec::with_capacity(s.len());
    for unit in s.encode_utf16() {
        match unit {
            0x0001..=0x007F => bytes.push(unit as u8),
            0x0000 | 0x0080..=0x07FF => {
                bytes.push(0xC0 | (unit >> 6) as u8);
                bytes.push(0x80 | (unit & 0x3F) as u8);
            }
            _ => {
                bytes.push(0xE0 | (unit >> 12) as u8);
                bytes.push(0x80 | ((unit >> 6) & 0x3F) as u8);
                bytes.push(0x80 | (unit & 0x3F) as u8);
            }
        }
    }
    buf.extend_from_slice(&(bytes.len() as u16).to_be_bytes());
    buf.extend_from_slice(&bytes);
}

fn write_nullable(buf: &mut Vec<u8>, s: Option<&str>) {
    match s {
        Some(s) => {
            buf.push(1);
            write_utf(buf, s);
        }
        None => buf.push(0),
    }
}

struct Reader<'a> {
    b: &'a [u8],
    pos: usize,
}

impl Reader<'_> {
    fn take(&mut self, n: usize) -> Result<&[u8], String> {
        let end = self
            .pos
            .checked_add(n)
            .filter(|e| *e <= self.b.len())
            .ok_or("track data ended early")?;
        let out = &self.b[self.pos..end];
        self.pos = end;
        Ok(out)
    }
    fn u8(&mut self) -> Result<u8, String> {
        Ok(self.take(1)?[0])
    }
    fn i64(&mut self) -> Result<i64, String> {
        Ok(i64::from_be_bytes(self.take(8)?.try_into().unwrap()))
    }
    fn utf(&mut self) -> Result<String, String> {
        let len = u16::from_be_bytes(self.take(2)?.try_into().unwrap()) as usize;
        let bytes = self.take(len)?;
        let mut units: Vec<u16> = Vec::with_capacity(len);
        let mut i = 0;
        while i < bytes.len() {
            let b = bytes[i];
            if b < 0x80 {
                units.push(b as u16);
                i += 1;
            } else if b & 0xE0 == 0xC0 && i + 1 < bytes.len() {
                units.push((((b & 0x1F) as u16) << 6) | (bytes[i + 1] & 0x3F) as u16);
                i += 2;
            } else if b & 0xF0 == 0xE0 && i + 2 < bytes.len() {
                units.push(
                    (((b & 0x0F) as u16) << 12)
                        | (((bytes[i + 1] & 0x3F) as u16) << 6)
                        | (bytes[i + 2] & 0x3F) as u16,
                );
                i += 3;
            } else {
                return Err("invalid text in track data".into());
            }
        }
        Ok(String::from_utf16_lossy(&units))
    }
    fn nullable(&mut self) -> Result<Option<String>, String> {
        if self.u8()? != 0 {
            Ok(Some(self.utf()?))
        } else {
            Ok(None)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // A real track string from Lavalink's documentation (format version 2).
    const SAMPLE: &str = "QAAAjQIAJVJpY2sgQXN0bGV5IC0gTmV2ZXIgR29ubmEgR2l2ZSBZb3UgVXAADlJpY2tBc3RsZXlWRVZPAAAAAAADPCAAC2RRdzR3OVdnWGNRAAEAK2h0dHBzOi8vd3d3LnlvdXR1YmUuY29tL3dhdGNoP3Y9ZFF3NHc5V2dYY1EAB3lvdXR1YmUAAAAAAAAAAA==";

    fn sample_track() -> Track {
        Track {
            identifier: "dQw4w9WgXcQ".into(),
            title: "Rick Astley - Never Gonna Give You Up".into(),
            author: "RickAstleyVEVO".into(),
            length: 212000,
            is_stream: false,
            uri: Some("https://www.youtube.com/watch?v=dQw4w9WgXcQ".into()),
            artwork_url: None,
            isrc: None,
            source_name: "youtube".into(),
        }
    }

    #[test]
    fn decodes_a_real_lavalink_track() {
        let t = Track::decode(SAMPLE).unwrap();
        assert_eq!(t, sample_track());
    }

    #[test]
    fn encoder_is_byte_identical_to_lavalinks_for_the_same_track() {
        assert_eq!(sample_track().encode_version(2), SAMPLE);
    }

    #[test]
    fn v3_round_trips_with_artwork_and_isrc() {
        let mut t = sample_track();
        t.artwork_url = Some("https://i.ytimg.com/vi/dQw4w9WgXcQ/maxresdefault.jpg".into());
        t.isrc = Some("GBARL9300135".into());
        assert_eq!(Track::decode(&t.encode()).unwrap(), t);
    }

    #[test]
    fn non_ascii_emoji_and_nul_survive_the_java_text_format() {
        let mut t = sample_track();
        t.title = "日本語のタイトル 🎵 café \u{0} end".into();
        t.author = "Ünïcödé 🎧".into();
        assert_eq!(Track::decode(&t.encode()).unwrap(), t);
    }

    #[test]
    fn streams_use_the_max_length_and_are_not_seekable() {
        let mut t = sample_track();
        t.is_stream = true;
        t.length = STREAM_LENGTH;
        let back = Track::decode(&t.encode()).unwrap();
        assert_eq!(back.length, i64::MAX);
        let j = t.to_json();
        assert_eq!(j["info"]["isSeekable"], false);
        assert_eq!(j["info"]["length"], i64::MAX);
    }

    #[test]
    fn garbage_is_rejected_not_panicked_on() {
        assert!(Track::decode("!!!").is_err());
        assert!(Track::decode("AAAA").is_err());
        assert!(Track::decode(&STANDARD.encode([0x40, 0, 0, 0xFF, 3])).is_err());
    }
}
