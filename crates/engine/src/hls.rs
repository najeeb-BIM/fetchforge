//! HLS playlist parsing (std only, no network). URIs are returned exactly
//! as written in the playlist; media.rs resolves them against the
//! playlist URL and allows only http/https.
//!
//! Adapted from Zing's parser (MIT, github.com/dxniyvl/Zing,
//! crates/zing-core/src/media/hls.rs): variants with bandwidth and
//! resolution, alternate audio renditions, `#EXT-X-KEY` (clear AES-128
//! only), `#EXT-X-MAP` init segments and `#EXT-X-BYTERANGE`.
//! DRM is detected and refused, never bypassed: SAMPLE-AES, FairPlay
//! (`skd://`, `com.apple.streamingkeydelivery`), Widevine, PlayReady and
//! any non-identity KEYFORMAT.

use std::collections::HashMap;

#[derive(Debug, Clone, PartialEq)]
pub struct Variant {
    pub uri: String,
    pub bandwidth: u64,
    pub width: u32,
    pub height: u32,
    pub audio_group: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct AudioRendition {
    pub group_id: String,
    pub uri: Option<String>,
    pub is_default: bool,
    pub name: String,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Master {
    pub variants: Vec<Variant>,
    pub audio: Vec<AudioRendition>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Key {
    /// Key URI (AES-128 only).
    pub uri: String,
    pub iv: Option<[u8; 16]>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct InitMap {
    pub uri: String,
    pub byte_range: Option<(u64, u64)>,
    pub key: Option<Key>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Segment {
    pub uri: String,
    pub sequence: u64,
    /// (offset, length)
    pub byte_range: Option<(u64, u64)>,
    pub key: Option<Key>,
    pub map: Option<InitMap>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct MediaPlaylist {
    pub segments: Vec<Segment>,
    /// `#EXT-X-ENDLIST` seen: a finished (VOD) playlist, not live.
    pub ended: bool,
    pub aes128: bool,
}

/// Parse `KEY=VALUE,KEY2="VALUE, 2"` into a map (keys upper-cased).
pub fn parse_attr_list(raw: &str) -> HashMap<String, String> {
    let mut out = HashMap::new();
    let mut key = String::new();
    let mut val = String::new();
    let mut in_key = true;
    let mut quoted = false;
    for c in raw.chars() {
        if in_key {
            if c == '=' {
                in_key = false;
            } else if c != ',' {
                key.push(c);
            }
            continue;
        }
        if c == '"' {
            quoted = !quoted;
            continue;
        }
        if c == ',' && !quoted {
            out.insert(key.trim().to_ascii_uppercase(), val.trim().to_string());
            key.clear();
            val.clear();
            in_key = true;
            continue;
        }
        val.push(c);
    }
    if !key.trim().is_empty() {
        out.insert(key.trim().to_ascii_uppercase(), val.trim().to_string());
    }
    out
}

pub fn is_master(text: &str) -> bool {
    text.lines()
        .any(|l| l.trim_start().starts_with("#EXT-X-STREAM-INF"))
}

pub fn parse_master(text: &str) -> Master {
    let mut m = Master::default();
    let mut pending: Option<HashMap<String, String>> = None;
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        if let Some(rest) = line.strip_prefix("#EXT-X-MEDIA:") {
            let a = parse_attr_list(rest);
            if a.get("TYPE").map(|t| t.eq_ignore_ascii_case("AUDIO")) == Some(true) {
                m.audio.push(AudioRendition {
                    group_id: a.get("GROUP-ID").cloned().unwrap_or_default(),
                    uri: a.get("URI").cloned().filter(|u| !u.is_empty()),
                    is_default: a
                        .get("DEFAULT")
                        .map(|d| d.eq_ignore_ascii_case("YES"))
                        .unwrap_or(false),
                    name: a.get("NAME").cloned().unwrap_or_default(),
                });
            }
            continue;
        }
        if let Some(rest) = line.strip_prefix("#EXT-X-STREAM-INF:") {
            pending = Some(parse_attr_list(rest));
            continue;
        }
        if line.starts_with('#') {
            continue;
        }
        if let Some(a) = pending.take() {
            let (width, height) = a
                .get("RESOLUTION")
                .and_then(|r| r.split_once(['x', 'X']))
                .map(|(w, h)| (w.parse().unwrap_or(0), h.parse().unwrap_or(0)))
                .unwrap_or((0, 0));
            m.variants.push(Variant {
                uri: line.to_string(),
                bandwidth: a
                    .get("AVERAGE-BANDWIDTH")
                    .or_else(|| a.get("BANDWIDTH"))
                    .and_then(|b| b.parse().ok())
                    .unwrap_or(0),
                width,
                height,
                audio_group: a.get("AUDIO").cloned(),
            });
        }
    }
    m
}

/// Best variant: highest resolution (then bandwidth) not above
/// `max_height`; if every variant is above it, the smallest one.
pub fn pick_variant(variants: &[Variant], max_height: Option<u32>) -> Option<usize> {
    let rank = |v: &Variant| (v.height, v.bandwidth);
    let allowed: Vec<usize> = (0..variants.len())
        .filter(|&i| match max_height {
            Some(h) => variants[i].height == 0 || variants[i].height <= h,
            None => true,
        })
        .collect();
    if allowed.is_empty() {
        return (0..variants.len()).min_by_key(|&i| rank(&variants[i]));
    }
    allowed.into_iter().max_by_key(|&i| rank(&variants[i]))
}

/// The audio rendition to pair with a variant, if it is a separate playlist.
pub fn pick_audio<'a>(master: &'a Master, variant: &Variant) -> Option<&'a AudioRendition> {
    let group = variant.audio_group.as_deref()?;
    let in_group: Vec<&AudioRendition> = master
        .audio
        .iter()
        .filter(|a| a.group_id == group && a.uri.is_some())
        .collect();
    in_group
        .iter()
        .find(|a| a.is_default)
        .or_else(|| in_group.first())
        .copied()
}

/// Why a key cannot be used, if it is DRM or an unsupported method.
fn drm_reason(a: &HashMap<String, String>) -> Option<String> {
    let method = a.get("METHOD").map(|s| s.to_ascii_uppercase()).unwrap_or_default();
    let format = a.get("KEYFORMAT").map(|s| s.to_ascii_lowercase()).unwrap_or_default();
    let uri = a.get("URI").map(|s| s.to_ascii_lowercase()).unwrap_or_default();
    if format.contains("edef8ba9") || format.contains("widevine") {
        return Some("Widevine DRM".to_string());
    }
    if format.contains("9a04f079") || format.contains("playready") {
        return Some("PlayReady DRM".to_string());
    }
    if format.contains("fairplay")
        || format.contains("com.apple.streamingkeydelivery")
        || uri.starts_with("skd://")
    {
        return Some("FairPlay DRM".to_string());
    }
    if method.starts_with("SAMPLE-AES") {
        return Some(format!("{method} encryption"));
    }
    if !format.is_empty() && format != "identity" {
        return Some(format!("key format {format}"));
    }
    if method != "AES-128" {
        return Some(format!("{method} encryption"));
    }
    None
}

fn parse_iv(raw: &str) -> Result<[u8; 16], String> {
    let t = raw.trim();
    let h = t.strip_prefix("0x").or_else(|| t.strip_prefix("0X")).unwrap_or(t);
    if h.is_empty() || h.len() > 32 || !h.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(format!("invalid HLS IV '{t}'"));
    }
    let padded = format!("{h:0>32}");
    let mut iv = [0u8; 16];
    for (i, b) in iv.iter_mut().enumerate() {
        *b = u8::from_str_radix(&padded[i * 2..i * 2 + 2], 16).map_err(|e| e.to_string())?;
    }
    Ok(iv)
}

fn parse_byte_range(raw: &str, prev_end: u64) -> Option<(u64, u64)> {
    let mut parts = raw.trim().trim_matches('"').split('@');
    let len: u64 = parts.next()?.trim().parse().ok()?;
    let off: u64 = match parts.next() {
        Some(o) => o.trim().parse().ok()?,
        None => prev_end,
    };
    off.checked_add(len)?;
    Some((off, len))
}

/// Parse a media playlist. Returns Err with a plain explanation for DRM.
pub fn parse_media(text: &str) -> Result<MediaPlaylist, String> {
    let mut segments = Vec::new();
    let mut seq: u64 = 0;
    let mut ended = false;
    let mut aes128 = false;
    let mut key: Option<Key> = None;
    let mut map: Option<InitMap> = None;
    let mut pending_range: Option<(u64, u64)> = None;
    let mut last_end: u64 = 0;
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        if line == "#EXT-X-ENDLIST" {
            ended = true;
            continue;
        }
        if let Some(rest) = line.strip_prefix("#EXT-X-MEDIA-SEQUENCE:") {
            seq = rest.trim().parse().unwrap_or(0);
            continue;
        }
        if let Some(rest) = line.strip_prefix("#EXT-X-KEY:") {
            let a = parse_attr_list(rest);
            let method = a.get("METHOD").map(|s| s.to_ascii_uppercase()).unwrap_or_default();
            if method == "NONE" {
                key = None;
                continue;
            }
            if let Some(why) = drm_reason(&a) {
                return Err(format!(
                    "This stream is protected ({why}). FetchForge does not bypass DRM."
                ));
            }
            let uri = a
                .get("URI")
                .cloned()
                .filter(|u| !u.is_empty())
                .ok_or("HLS AES-128 key has no URI")?;
            let iv = match a.get("IV") {
                Some(v) => Some(parse_iv(v)?),
                None => None,
            };
            aes128 = true;
            key = Some(Key { uri, iv });
            continue;
        }
        if let Some(rest) = line.strip_prefix("#EXT-X-MAP:") {
            let a = parse_attr_list(rest);
            if let Some(uri) = a.get("URI").cloned() {
                map = Some(InitMap {
                    uri,
                    byte_range: a.get("BYTERANGE").and_then(|r| parse_byte_range(r, 0)),
                    key: key.clone(),
                });
            }
            continue;
        }
        if let Some(rest) = line.strip_prefix("#EXT-X-BYTERANGE:") {
            let (off, len) = parse_byte_range(rest, last_end)
                .ok_or_else(|| format!("invalid HLS #EXT-X-BYTERANGE '{rest}'"))?;
            pending_range = Some((off, len));
            last_end = off + len;
            continue;
        }
        if line.starts_with('#') {
            continue;
        }
        segments.push(Segment {
            uri: line.to_string(),
            sequence: seq.saturating_add(segments.len() as u64),
            byte_range: pending_range.take(),
            key: key.clone(),
            map: map.clone(),
        });
    }
    Ok(MediaPlaylist {
        segments,
        ended,
        aes128,
    })
}

/// AES-128 IV for a segment: the explicit IV, or the big-endian media
/// sequence number (RFC 8216 section 5.2).
pub fn segment_iv(key: &Key, sequence: u64) -> [u8; 16] {
    if let Some(iv) = key.iv {
        return iv;
    }
    let mut iv = [0u8; 16];
    iv[8..].copy_from_slice(&sequence.to_be_bytes());
    iv
}

#[cfg(test)]
mod tests {
    use super::*;

    const MASTER: &str = "#EXTM3U
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"aud\",NAME=\"English, main\",DEFAULT=YES,URI=\"audio/en.m3u8\"
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"aud\",NAME=\"Commentary\",DEFAULT=NO,URI=\"audio/c.m3u8\"
#EXT-X-STREAM-INF:BANDWIDTH=800000,RESOLUTION=640x360,CODECS=\"avc1.4d401e,mp4a.40.2\",AUDIO=\"aud\"
low/index.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=5000000,RESOLUTION=1920x1080,AUDIO=\"aud\"
hd/index.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=2500000,RESOLUTION=1280x720,AUDIO=\"aud\"
mid/index.m3u8
";

    #[test]
    fn master_variants_and_audio() {
        assert!(is_master(MASTER));
        let m = parse_master(MASTER);
        assert_eq!(m.variants.len(), 3);
        assert_eq!(m.audio.len(), 2);
        assert_eq!(m.audio[0].name, "English, main");
        let best = pick_variant(&m.variants, None).unwrap();
        assert_eq!(m.variants[best].uri, "hd/index.m3u8");
        let capped = pick_variant(&m.variants, Some(720)).unwrap();
        assert_eq!(m.variants[capped].uri, "mid/index.m3u8");
        let tiny = pick_variant(&m.variants, Some(144)).unwrap();
        assert_eq!(m.variants[tiny].uri, "low/index.m3u8");
        let a = pick_audio(&m, &m.variants[best]).unwrap();
        assert_eq!(a.uri.as_deref(), Some("audio/en.m3u8"));
    }

    #[test]
    fn media_with_aes_key_map_and_ranges() {
        let text = "#EXTM3U
#EXT-X-MEDIA-SEQUENCE:7
#EXT-X-KEY:METHOD=AES-128,URI=\"k.bin\",IV=0x1
#EXT-X-MAP:URI=\"init.mp4\",BYTERANGE=\"100@0\"
#EXTINF:4,
#EXT-X-BYTERANGE:500@100
all.mp4
#EXTINF:4,
#EXT-X-BYTERANGE:300
all.mp4
#EXT-X-KEY:METHOD=NONE
#EXTINF:4,
clear.ts
#EXT-X-ENDLIST
";
        let p = parse_media(text).unwrap();
        assert!(p.ended && p.aes128);
        assert_eq!(p.segments.len(), 3);
        assert_eq!(p.segments[0].sequence, 7);
        assert_eq!(p.segments[0].byte_range, Some((100, 500)));
        assert_eq!(p.segments[1].byte_range, Some((600, 300)));
        let k = p.segments[0].key.as_ref().unwrap();
        assert_eq!(k.iv.unwrap()[15], 1);
        assert_eq!(p.segments[0].map.as_ref().unwrap().byte_range, Some((0, 100)));
        assert!(p.segments[2].key.is_none());
    }

    #[test]
    fn drm_is_refused() {
        for key in [
            "#EXT-X-KEY:METHOD=SAMPLE-AES,URI=\"skd://x\"",
            "#EXT-X-KEY:METHOD=AES-128,URI=\"https://k\",KEYFORMAT=\"com.apple.streamingkeydelivery\"",
            "#EXT-X-KEY:METHOD=SAMPLE-AES-CTR,URI=\"data:x\",KEYFORMAT=\"urn:uuid:edef8ba9-79d6-4ace-a3c8-27dcd51d21ed\"",
            "#EXT-X-KEY:METHOD=AES-256,URI=\"k\"",
        ] {
            let text = format!("#EXTM3U\n{key}\n#EXTINF:1,\na.ts\n");
            let e = parse_media(&text).unwrap_err();
            assert!(e.contains("does not bypass DRM"), "{e}");
        }
    }

    #[test]
    fn sequence_iv_is_big_endian() {
        let k = Key {
            uri: "k".into(),
            iv: None,
        };
        let iv = segment_iv(&k, 0x0102);
        assert_eq!(&iv[..14], &[0u8; 14]);
        assert_eq!(&iv[14..], &[1, 2]);
    }

    #[test]
    fn plain_playlist_like_the_test_server() {
        let p = parse_media("#EXTM3U\n#EXT-X-VERSION:3\n#EXTINF:1.0,\nseg1.ts\n#EXTINF:1.0,\nseg2.ts\n#EXT-X-ENDLIST\n").unwrap();
        assert_eq!(p.segments.len(), 2);
        assert!(!p.aes128);
    }
}
