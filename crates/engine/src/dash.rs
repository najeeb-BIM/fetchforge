//! DASH (.mpd) manifest parsing (std only, no network, no XML crate).
//!
//! Covers the common on-demand shapes, following Zing's DASH support
//! (MIT, github.com/dxniyvl/Zing, crates/zing-core/src/media/dash.rs):
//! `SegmentTemplate` with `$Number$` / `$Time$` (with or without a
//! `SegmentTimeline`), `SegmentList`, and single-file representations
//! (`BaseURL` / `SegmentBase`). The best video and best audio
//! representation are chosen; media.rs downloads each track and muxes
//! them with ffmpeg.
//!
//! Refused with a plain message, never bypassed: any `ContentProtection`
//! (DRM), live (`type="dynamic"`) manifests and multi-period manifests.

/// A tiny XML element tree: enough for MPD files.
#[derive(Debug, Clone, Default)]
pub struct Node {
    /// Local name, namespace prefix removed.
    pub name: String,
    pub attrs: Vec<(String, String)>,
    pub children: Vec<Node>,
    pub text: String,
}

impl Node {
    pub fn attr(&self, name: &str) -> Option<&str> {
        self.attrs
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }
    fn child(&self, name: &str) -> Option<&Node> {
        self.children.iter().find(|c| c.name == name)
    }
    fn children_named<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a Node> + 'a {
        self.children.iter().filter(move |c| c.name == name)
    }
    fn any_descendant(&self, name: &str) -> bool {
        self.children
            .iter()
            .any(|c| c.name == name || c.any_descendant(name))
    }
}

fn local(name: &str) -> String {
    name.rsplit(':').next().unwrap_or(name).to_string()
}

fn decode_entities(s: &str) -> String {
    if !s.contains('&') {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find('&') {
        out.push_str(&rest[..i]);
        rest = &rest[i..];
        let Some(end) = rest.find(';') else {
            out.push_str(rest);
            return out;
        };
        let ent = &rest[1..end];
        let rep = match ent {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            _ if ent.starts_with("#x") || ent.starts_with("#X") => {
                u32::from_str_radix(&ent[2..], 16).ok().and_then(char::from_u32)
            }
            _ if ent.starts_with('#') => ent[1..].parse().ok().and_then(char::from_u32),
            _ => None,
        };
        match rep {
            Some(c) => {
                out.push(c);
                rest = &rest[end + 1..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

fn parse_attrs(s: &str) -> Result<Vec<(String, String)>, String> {
    let mut attrs = Vec::new();
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() {
        while i < b.len() && (b[i] as char).is_ascii_whitespace() {
            i += 1;
        }
        if i >= b.len() {
            break;
        }
        let k0 = i;
        while i < b.len() && b[i] != b'=' && !(b[i] as char).is_ascii_whitespace() {
            i += 1;
        }
        let key = &s[k0..i];
        while i < b.len() && (b[i] as char).is_ascii_whitespace() {
            i += 1;
        }
        if i >= b.len() || b[i] != b'=' {
            return Err(format!("malformed XML attribute '{key}'"));
        }
        i += 1;
        while i < b.len() && (b[i] as char).is_ascii_whitespace() {
            i += 1;
        }
        if i >= b.len() || (b[i] != b'"' && b[i] != b'\'') {
            return Err(format!("unquoted XML attribute '{key}'"));
        }
        let q = b[i];
        i += 1;
        let v0 = i;
        while i < b.len() && b[i] != q {
            i += 1;
        }
        if i >= b.len() {
            return Err("unterminated XML attribute".to_string());
        }
        attrs.push((local(key), decode_entities(&s[v0..i])));
        i += 1;
    }
    Ok(attrs)
}

/// Parse an XML document into its root element.
pub fn parse_xml(xml: &str) -> Result<Node, String> {
    let mut stack: Vec<Node> = vec![Node::default()];
    let mut rest = xml;
    while !rest.is_empty() {
        let Some(lt) = rest.find('<') else {
            if let Some(top) = stack.last_mut() {
                top.text.push_str(&decode_entities(rest));
            }
            break;
        };
        if lt > 0 {
            if let Some(top) = stack.last_mut() {
                top.text.push_str(&decode_entities(&rest[..lt]));
            }
        }
        rest = &rest[lt..];
        if let Some(r) = rest.strip_prefix("<!--") {
            let end = r.find("-->").ok_or("unterminated XML comment")?;
            rest = &r[end + 3..];
            continue;
        }
        if let Some(r) = rest.strip_prefix("<![CDATA[") {
            let end = r.find("]]>").ok_or("unterminated CDATA")?;
            if let Some(top) = stack.last_mut() {
                top.text.push_str(&r[..end]);
            }
            rest = &r[end + 3..];
            continue;
        }
        if rest.starts_with("<?") || rest.starts_with("<!") {
            let end = rest.find('>').ok_or("unterminated XML declaration")?;
            rest = &rest[end + 1..];
            continue;
        }
        let end = rest.find('>').ok_or("unterminated XML tag")?;
        let tag = &rest[1..end];
        rest = &rest[end + 1..];
        if let Some(name) = tag.strip_prefix('/') {
            let name = local(name.trim());
            let node = stack.pop().ok_or("unbalanced XML")?;
            if node.name != name || stack.is_empty() {
                return Err(format!("mismatched XML end tag </{name}>"));
            }
            stack.last_mut().unwrap().children.push(node);
            continue;
        }
        let self_closing = tag.ends_with('/');
        let tag = tag.trim_end_matches('/');
        let (name, attrs) = match tag.find(|c: char| c.is_ascii_whitespace()) {
            Some(i) => (&tag[..i], parse_attrs(&tag[i..])?),
            None => (tag, Vec::new()),
        };
        let node = Node {
            name: local(name.trim()),
            attrs,
            children: Vec::new(),
            text: String::new(),
        };
        if self_closing {
            stack.last_mut().unwrap().children.push(node);
        } else {
            stack.push(node);
        }
    }
    if stack.len() != 1 {
        return Err("XML ended before all elements were closed".to_string());
    }
    let mut doc = stack.pop().unwrap();
    doc.children
        .pop()
        .filter(|_| doc.children.is_empty())
        .ok_or_else(|| "XML must have exactly one root element".to_string())
}

/// ISO 8601 duration such as `PT1H2M3.5S` or `P1DT2S`, in seconds.
pub fn parse_duration(raw: &str) -> Option<f64> {
    let s = raw.trim().strip_prefix('P')?;
    let (date, time) = match s.split_once('T') {
        Some((d, t)) => (d, t),
        None => (s, ""),
    };
    let mut total = 0.0;
    let mut num = String::new();
    for c in date.chars() {
        if c.is_ascii_digit() || c == '.' {
            num.push(c);
            continue;
        }
        let v: f64 = num.parse().ok()?;
        num.clear();
        total += match c {
            'Y' => v * 365.0 * 86400.0,
            'M' => v * 30.0 * 86400.0,
            'W' => v * 7.0 * 86400.0,
            'D' => v * 86400.0,
            _ => return None,
        };
    }
    for c in time.chars() {
        if c.is_ascii_digit() || c == '.' {
            num.push(c);
            continue;
        }
        let v: f64 = num.parse().ok()?;
        num.clear();
        total += match c {
            'H' => v * 3600.0,
            'M' => v * 60.0,
            'S' => v,
            _ => return None,
        };
    }
    if !num.is_empty() {
        return None;
    }
    Some(total)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrackKind {
    Video,
    Audio,
}

/// One downloadable track. URLs are relative: resolve `bases` in order
/// against the manifest URL, then resolve `init` / `media` against that.
#[derive(Debug, Clone, PartialEq)]
pub struct Track {
    pub kind: TrackKind,
    pub id: String,
    pub bandwidth: u64,
    pub height: u32,
    pub bases: Vec<String>,
    pub init: Option<String>,
    pub media: Vec<String>,
}

/// Merged SegmentTemplate attributes (Representation overrides AdaptationSet).
#[derive(Debug, Clone, Default)]
struct Template {
    media: Option<String>,
    init: Option<String>,
    start_number: Option<u64>,
    timescale: Option<u64>,
    duration: Option<u64>,
    /// (t, d, r) entries.
    timeline: Option<Vec<(Option<u64>, u64, i64)>>,
}

fn template_from(node: &Node, base: &Template) -> Template {
    let mut t = base.clone();
    if let Some(v) = node.attr("media") {
        t.media = Some(v.to_string());
    }
    if let Some(v) = node.attr("initialization") {
        t.init = Some(v.to_string());
    }
    if let Some(v) = node.attr("startNumber").and_then(|v| v.parse().ok()) {
        t.start_number = Some(v);
    }
    if let Some(v) = node.attr("timescale").and_then(|v| v.parse().ok()) {
        t.timescale = Some(v);
    }
    if let Some(v) = node.attr("duration").and_then(|v| v.parse().ok()) {
        t.duration = Some(v);
    }
    if let Some(tl) = node.child("SegmentTimeline") {
        t.timeline = Some(
            tl.children_named("S")
                .map(|s| {
                    (
                        s.attr("t").and_then(|v| v.parse().ok()),
                        s.attr("d").and_then(|v| v.parse().ok()).unwrap_or(0),
                        s.attr("r").and_then(|v| v.parse().ok()).unwrap_or(0),
                    )
                })
                .collect(),
        );
    }
    t
}

/// Expand `$RepresentationID$`, `$Bandwidth$`, `$Number$`, `$Time$`
/// (each with an optional `%0Nd` width) and `$$`.
pub fn expand_template(tpl: &str, rep_id: &str, bandwidth: u64, number: u64, time: u64) -> String {
    let mut out = String::new();
    let mut rest = tpl;
    while let Some(i) = rest.find('$') {
        out.push_str(&rest[..i]);
        rest = &rest[i + 1..];
        let Some(j) = rest.find('$') else {
            out.push('$');
            break;
        };
        let token = &rest[..j];
        rest = &rest[j + 1..];
        if token.is_empty() {
            out.push('$');
            continue;
        }
        let (name, fmt) = match token.split_once('%') {
            Some((n, f)) => (n, Some(f)),
            None => (token, None),
        };
        let value = match name {
            "RepresentationID" => {
                out.push_str(rep_id);
                continue;
            }
            "Bandwidth" => bandwidth,
            "Number" => number,
            "Time" => time,
            _ => {
                out.push('$');
                out.push_str(token);
                out.push('$');
                continue;
            }
        };
        let width = fmt
            .and_then(|f| f.strip_suffix('d'))
            .and_then(|w| w.trim_start_matches('0').parse::<usize>().ok())
            .unwrap_or(0)
            .min(32);
        out.push_str(&format!("{value:0width$}"));
    }
    out.push_str(rest);
    out
}

const MAX_SEGMENTS: u64 = 200_000;

fn expand_segments(
    t: &Template,
    rep_id: &str,
    bandwidth: u64,
    period_secs: Option<f64>,
) -> Result<(Option<String>, Vec<String>), String> {
    let media = t
        .media
        .as_deref()
        .ok_or("DASH SegmentTemplate has no media attribute")?;
    let init = t
        .init
        .as_deref()
        .map(|i| expand_template(i, rep_id, bandwidth, 0, 0));
    let start = t.start_number.unwrap_or(1);
    let timescale = t.timescale.unwrap_or(1).max(1);
    let mut out = Vec::new();
    if let Some(tl) = &t.timeline {
        let end_time = period_secs.map(|p| (p * timescale as f64).round() as u64);
        let mut time = 0u64;
        let mut number = start;
        for (i, (st, d, r)) in tl.iter().enumerate() {
            if let Some(st) = st {
                time = *st;
            }
            if *d == 0 {
                return Err("DASH SegmentTimeline entry has no duration".to_string());
            }
            let repeats: u64 = if *r >= 0 {
                *r as u64 + 1
            } else {
                // r = -1: repeat until the next S@t or the period end.
                let until = tl
                    .get(i + 1)
                    .and_then(|n| n.0)
                    .or(end_time)
                    .ok_or("DASH SegmentTimeline r=-1 without a known end")?;
                until.saturating_sub(time).div_ceil(*d)
            };
            for _ in 0..repeats {
                out.push(expand_template(media, rep_id, bandwidth, number, time));
                time += d;
                number += 1;
                if out.len() as u64 > MAX_SEGMENTS {
                    return Err("DASH manifest lists too many segments".to_string());
                }
            }
        }
    } else {
        let d = t
            .duration
            .ok_or("DASH SegmentTemplate has neither duration nor SegmentTimeline")?;
        let secs = period_secs.ok_or("DASH manifest has no mediaPresentationDuration")?;
        let count = ((secs * timescale as f64) / d as f64).ceil() as u64;
        if count > MAX_SEGMENTS {
            return Err("DASH manifest lists too many segments".to_string());
        }
        for k in 0..count {
            out.push(expand_template(
                media,
                rep_id,
                bandwidth,
                start + k,
                k * d,
            ));
        }
    }
    Ok((init, out))
}

fn kind_of(adaptation: &Node, rep: &Node) -> Option<TrackKind> {
    let probe = |n: &Node| {
        let mime = n.attr("mimeType").unwrap_or("");
        let ct = n.attr("contentType").unwrap_or("");
        if mime.starts_with("video") || ct == "video" {
            Some(TrackKind::Video)
        } else if mime.starts_with("audio") || ct == "audio" {
            Some(TrackKind::Audio)
        } else {
            None
        }
    };
    probe(rep).or_else(|| probe(adaptation))
}

fn base_of(n: &Node) -> Option<String> {
    n.child("BaseURL").map(|b| b.text.trim().to_string()).filter(|s| !s.is_empty())
}

/// Parse an MPD and return every usable track, or a plain refusal.
pub fn parse_mpd(xml: &str) -> Result<Vec<Track>, String> {
    let mpd = parse_xml(xml)?;
    if mpd.name != "MPD" {
        return Err("This is not a DASH manifest (no <MPD> root).".to_string());
    }
    if mpd.any_descendant("ContentProtection") {
        return Err(
            "This DASH stream is DRM-protected (ContentProtection). FetchForge does not bypass DRM."
                .to_string(),
        );
    }
    if mpd.attr("type") == Some("dynamic") {
        return Err("This DASH stream is live. Live DASH recording is not supported.".to_string());
    }
    let periods: Vec<&Node> = mpd.children_named("Period").collect();
    if periods.len() != 1 {
        return Err(format!(
            "DASH manifests with {} periods are not supported (only single-period).",
            periods.len()
        ));
    }
    let period = periods[0];
    let period_secs = period
        .attr("duration")
        .or_else(|| mpd.attr("mediaPresentationDuration"))
        .and_then(parse_duration);
    let mut bases_outer = Vec::new();
    if let Some(b) = base_of(&mpd) {
        bases_outer.push(b);
    }
    if let Some(b) = base_of(period) {
        bases_outer.push(b);
    }
    let period_tpl = period
        .child("SegmentTemplate")
        .map(|n| template_from(n, &Template::default()))
        .unwrap_or_default();
    let mut tracks = Vec::new();
    for aset in period.children_named("AdaptationSet") {
        let aset_tpl = aset
            .child("SegmentTemplate")
            .map(|n| template_from(n, &period_tpl))
            .unwrap_or_else(|| period_tpl.clone());
        for rep in aset.children_named("Representation") {
            let Some(kind) = kind_of(aset, rep) else {
                continue;
            };
            let id = rep.attr("id").unwrap_or("").to_string();
            let bandwidth = rep.attr("bandwidth").and_then(|v| v.parse().ok()).unwrap_or(0);
            let height = rep
                .attr("height")
                .or_else(|| aset.attr("height"))
                .and_then(|v| v.parse().ok())
                .unwrap_or(0);
            let mut bases = bases_outer.clone();
            if let Some(b) = base_of(aset) {
                bases.push(b);
            }
            let rep_base = base_of(rep);
            if let Some(b) = &rep_base {
                bases.push(b.clone());
            }
            let (init, media) = if let Some(list) = rep.child("SegmentList").or(aset.child("SegmentList")) {
                let init = list
                    .child("Initialization")
                    .and_then(|i| i.attr("sourceURL"))
                    .map(str::to_string);
                let media: Vec<String> = list
                    .children_named("SegmentURL")
                    .filter_map(|s| s.attr("media").map(str::to_string))
                    .collect();
                if media.is_empty() {
                    return Err("DASH SegmentList has no SegmentURL media entries".to_string());
                }
                (init, media)
            } else if rep.child("SegmentTemplate").is_some() || aset_tpl.media.is_some() {
                let tpl = rep
                    .child("SegmentTemplate")
                    .map(|n| template_from(n, &aset_tpl))
                    .unwrap_or_else(|| aset_tpl.clone());
                expand_segments(&tpl, &id, bandwidth, period_secs)?
            } else if rep_base.is_some() {
                // Single-file representation: the BaseURL is the media.
                bases.pop();
                (None, vec![rep_base.clone().unwrap()])
            } else {
                continue;
            };
            tracks.push(Track {
                kind,
                id,
                bandwidth,
                height,
                bases,
                init,
                media,
            });
        }
    }
    if tracks.is_empty() {
        return Err("No downloadable audio or video representation found in this DASH manifest.".to_string());
    }
    Ok(tracks)
}

/// Best video (highest height, then bandwidth, not above `max_height`)
/// and best audio (highest bandwidth).
pub fn pick_tracks(tracks: &[Track], max_height: Option<u32>) -> (Option<&Track>, Option<&Track>) {
    let videos: Vec<&Track> = tracks.iter().filter(|t| t.kind == TrackKind::Video).collect();
    let fitting: Vec<&Track> = videos
        .iter()
        .copied()
        .filter(|t| max_height.is_none_or(|h| t.height == 0 || t.height <= h))
        .collect();
    let video = if fitting.is_empty() {
        videos.iter().copied().min_by_key(|t| (t.height, t.bandwidth))
    } else {
        fitting.into_iter().max_by_key(|t| (t.height, t.bandwidth))
    };
    let audio = tracks
        .iter()
        .filter(|t| t.kind == TrackKind::Audio)
        .max_by_key(|t| t.bandwidth);
    (video, audio)
}

#[cfg(test)]
mod tests {
    use super::*;

    const MPD: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<!-- sample -->
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT0M10.0S">
  <BaseURL>https://cdn.example.com/v/</BaseURL>
  <Period>
    <AdaptationSet mimeType="video/mp4">
      <SegmentTemplate timescale="1000" duration="4000" startNumber="1"
        initialization="$RepresentationID$/init.mp4" media="$RepresentationID$/seg-$Number%05d$.m4s"/>
      <Representation id="v720" bandwidth="2500000" width="1280" height="720"/>
      <Representation id="v1080" bandwidth="5000000" width="1920" height="1080"/>
    </AdaptationSet>
    <AdaptationSet contentType="audio" mimeType="audio/mp4">
      <Representation id="a1" bandwidth="128000">
        <SegmentTemplate timescale="48000" initialization="a/init.mp4" media="a/t$Time$.m4s">
          <SegmentTimeline>
            <S t="0" d="96000" r="1"/>
            <S d="48000"/>
          </SegmentTimeline>
        </SegmentTemplate>
      </Representation>
    </AdaptationSet>
    <AdaptationSet mimeType="text/vtt"><Representation id="sub"/></AdaptationSet>
  </Period>
</MPD>"#;

    #[test]
    fn parses_templates_and_timeline() {
        let tracks = parse_mpd(MPD).unwrap();
        assert_eq!(tracks.len(), 3);
        let (v, a) = pick_tracks(&tracks, None);
        let v = v.unwrap();
        assert_eq!(v.id, "v1080");
        assert_eq!(v.init.as_deref(), Some("v1080/init.mp4"));
        assert_eq!(v.media.len(), 3);
        assert_eq!(v.media[0], "v1080/seg-00001.m4s");
        assert_eq!(v.bases, vec!["https://cdn.example.com/v/".to_string()]);
        let a = a.unwrap();
        assert_eq!(a.media, vec!["a/t0.m4s", "a/t96000.m4s", "a/t192000.m4s"]);
        let (v, _) = pick_tracks(&tracks, Some(720));
        assert_eq!(v.unwrap().id, "v720");
    }

    #[test]
    fn segment_list_and_single_file() {
        let xml = r#"<MPD mediaPresentationDuration="PT5S"><Period>
<AdaptationSet mimeType="video/mp4"><Representation id="1" bandwidth="1" height="360">
<SegmentList><Initialization sourceURL="i.mp4"/><SegmentURL media="s1.m4s"/><SegmentURL media="s2.m4s"/></SegmentList>
</Representation></AdaptationSet>
<AdaptationSet mimeType="audio/mp4"><Representation id="2" bandwidth="2"><BaseURL>audio&amp;x.mp4</BaseURL><SegmentBase indexRange="0-10"/></Representation></AdaptationSet>
</Period></MPD>"#;
        let tracks = parse_mpd(xml).unwrap();
        assert_eq!(tracks[0].init.as_deref(), Some("i.mp4"));
        assert_eq!(tracks[0].media, vec!["s1.m4s", "s2.m4s"]);
        assert_eq!(tracks[1].media, vec!["audio&x.mp4"]);
        assert!(tracks[1].bases.is_empty());
    }

    #[test]
    fn refuses_drm_live_and_multi_period() {
        let drm = r#"<MPD><Period><AdaptationSet><ContentProtection schemeIdUri="urn:uuid:edef8ba9"/></AdaptationSet></Period></MPD>"#;
        assert!(parse_mpd(drm).unwrap_err().contains("DRM"));
        let live = r#"<MPD type="dynamic"><Period/></MPD>"#;
        assert!(parse_mpd(live).unwrap_err().contains("live"));
        let two = r#"<MPD><Period/><Period/></MPD>"#;
        assert!(parse_mpd(two).unwrap_err().contains("2 periods"));
        assert!(parse_mpd("<MPD><Period>").is_err());
        assert!(parse_mpd("<html></html>").is_err());
    }

    #[test]
    fn durations_and_templates() {
        assert_eq!(parse_duration("PT1H2M3.5S"), Some(3723.5));
        assert_eq!(parse_duration("P1DT1S"), Some(86401.0));
        assert_eq!(parse_duration("PT"), Some(0.0));
        assert_eq!(parse_duration("garbage"), None);
        assert_eq!(expand_template("$$a$Number%03d$-$Time$-$Bandwidth$-$X$", "r", 9, 7, 5), "$a007-5-9-$X$");
        assert_eq!(expand_template("$Number%099d$", "r", 0, 1, 0).len(), 32);
    }

    #[test]
    fn timeline_negative_repeat_runs_to_period_end() {
        let xml = r#"<MPD mediaPresentationDuration="PT10S"><Period><AdaptationSet mimeType="audio/mp4">
<SegmentTemplate timescale="1" media="$Number$.m4s"><SegmentTimeline><S t="0" d="3" r="-1"/></SegmentTimeline></SegmentTemplate>
<Representation id="a" bandwidth="1"/></AdaptationSet></Period></MPD>"#;
        let t = parse_mpd(xml).unwrap();
        assert_eq!(t[0].media, vec!["1.m4s", "2.m4s", "3.m4s", "4.m4s"]);
    }
}
