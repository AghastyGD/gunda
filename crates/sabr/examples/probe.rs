//! Replays a SABR request captured from a browser: URL on line 1, body as hex on line 2.
//!
//! cargo run -p sabr --example probe -- capture.txt [requests] [output-dir] [video=itag:lmt[:xtags]] [audio=itag:lmt[:xtags]]

use std::collections::BTreeMap;
use std::error::Error;
use std::path::PathBuf;

use prost::Message;
use sabr::proto::{
    BufferedRange, ClientAbrState, FormatId, FormatInitializationMetadata, MediaHeader,
    NextRequestPolicy, SabrContextUpdate, SabrError, SabrRedirect, StreamProtectionStatus,
    VideoPlaybackAbrRequest,
};
use sabr::ump::{PartType, UmpReader};
use url::Url;

#[derive(Default)]
struct Track {
    format: Option<FormatId>,
    mime: Option<String>,
    end_segment: Option<i64>,
    end_ms: Option<i64>,
    init: Vec<u8>,
    first_media: Vec<u8>,
    bytes: u64,
    segments: Vec<(i32, i64, i64)>,
}

impl Track {
    fn buffered_range(&self) -> Option<BufferedRange> {
        let format_id = self.format.clone()?;
        let first = self.segments.first()?;
        let last = self.segments.last()?;
        Some(BufferedRange {
            format_id,
            start_time_ms: first.1,
            duration_ms: last.1 + last.2 - first.1,
            start_segment_index: first.0,
            end_segment_index: last.0,
            time_range: None,
        })
    }

    fn end_ms(&self) -> i64 {
        self.segments.last().map_or(0, |last| last.1 + last.2)
    }

    fn finished(&self) -> bool {
        match (self.end_segment, self.segments.last()) {
            (Some(end), Some(last)) => i64::from(last.0) >= end,
            _ => false,
        }
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error>> {
    let mut args = std::env::args().skip(1);
    let capture = args
        .next()
        .ok_or("usage: probe <capture> [requests] [output-dir]")?;
    let requests: usize = args.next().map_or(Ok(5), |value| value.parse())?;
    let output = args.next().map(PathBuf::from);
    let overrides: Vec<String> = args.collect();

    let text = tokio::fs::read_to_string(&capture).await?;
    let mut lines = text.lines();
    let mut base = Url::parse(lines.next().ok_or("missing URL line")?.trim())?;
    let body = decode_hex(lines.next().ok_or("missing body line")?.trim())?;
    let mut captured = VideoPlaybackAbrRequest::decode(body.as_slice())?;

    let context = captured.streamer_context.clone().unwrap_or_default();
    let client = context.client_info.clone().unwrap_or_default();
    println!(
        "captured: client {:?} {:?}, po token {} bytes, ustreamer config {} bytes",
        client.client_name,
        client.client_version,
        context.po_token.as_ref().map_or(0, Vec::len),
        captured
            .video_playback_ustreamer_config
            .as_ref()
            .map_or(0, Vec::len),
    );
    println!(
        "captured formats: video {:?}, audio {:?}, {} buffered ranges",
        itags(&captured.selected_video_format_ids),
        itags(&captured.selected_audio_format_ids),
        captured.buffered_ranges.len(),
    );

    for choice in &overrides {
        let (kind, spec) = choice.split_once('=').ok_or("expected video= or audio=")?;
        let format = format_id(spec)?;
        match kind {
            "video" => captured.selected_video_format_ids = vec![format],
            "audio" => captured.selected_audio_format_ids = vec![format],
            _ => return Err("expected video= or audio=".into()),
        }
    }
    if !overrides.is_empty() {
        println!(
            "requesting: video {:?}, audio {:?}",
            itags(&captured.selected_video_format_ids),
            itags(&captured.selected_audio_format_ids),
        );
    }

    let http = reqwest::Client::new();
    let mut tracks: BTreeMap<i32, Track> = BTreeMap::new();
    let mut headers: BTreeMap<u32, MediaHeader> = BTreeMap::new();
    let mut cookie = context.playback_cookie.clone();
    let mut contexts: BTreeMap<i32, SabrContextUpdate> = BTreeMap::new();
    let mut player_time_ms = 0;

    for number in 0..requests {
        let mut request = captured.clone();
        request.buffered_ranges = tracks.values().filter_map(Track::buffered_range).collect();
        request.initialization_format_ids = tracks
            .values()
            .filter_map(|track| track.format.clone())
            .collect();
        request.client_abr_state = Some(ClientAbrState {
            player_time_ms: Some(player_time_ms),
            enabled_track_types_bitfield: Some(0),
            ..captured.client_abr_state.clone().unwrap_or_default()
        });
        if let Some(streamer) = request.streamer_context.as_mut() {
            streamer.playback_cookie = cookie.clone();
            streamer.sabr_contexts = contexts
                .values()
                .map(|update| sabr::proto::SabrContext {
                    kind: update.kind,
                    value: update.value.clone(),
                })
                .collect();
            streamer.unsent_sabr_contexts.clear();
        }

        let mut url = base.clone();
        let query: Vec<(String, String)> = base
            .query_pairs()
            .filter(|(key, _)| key != "rn")
            .map(|(key, value)| (key.into_owned(), value.into_owned()))
            .collect();
        url.query_pairs_mut()
            .clear()
            .extend_pairs(query)
            .append_pair("rn", &(number + 1).to_string());

        let mut response = http
            .post(url)
            .header("content-type", "application/x-protobuf")
            .header("accept", "application/vnd.yt-ump")
            .header("accept-encoding", "identity")
            .body(request.encode_to_vec())
            .send()
            .await?;
        let status = response.status();
        let content_type = response
            .headers()
            .get("content-type")
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
            .to_owned();
        println!(
            "\nrequest {}: HTTP {status}, {content_type}, player time {player_time_ms} ms",
            number + 1
        );
        if !status.is_success() {
            break;
        }

        let mut reader = UmpReader::new();
        let mut counts: BTreeMap<u32, usize> = BTreeMap::new();
        while let Some(chunk) = response.chunk().await? {
            reader.push(&chunk);
            while let Some(part) = reader.next_part()? {
                *counts.entry(part.kind().0).or_default() += 1;
                let payload = part.payload();
                match part.kind() {
                    PartType::FORMAT_INITIALIZATION_METADATA => {
                        let metadata = FormatInitializationMetadata::decode(payload)?;
                        let itag = metadata
                            .format_id
                            .as_ref()
                            .and_then(|id| id.itag)
                            .unwrap_or(0);
                        if !tracks.contains_key(&itag) {
                            println!(
                                "  format {itag} for video {}",
                                metadata.video_id.as_deref().unwrap_or("?")
                            );
                        }
                        let track = tracks.entry(itag).or_default();
                        track.format = metadata.format_id;
                        track.mime = metadata.mime_type;
                        track.end_segment = metadata.end_segment_num;
                        track.end_ms = metadata.end_time_ms;
                    }
                    PartType::MEDIA_HEADER => {
                        let header = MediaHeader::decode(payload)?;
                        headers.insert(header.header_id.unwrap_or(0), header);
                    }
                    PartType::MEDIA => {
                        let Some((&id, bytes)) = payload.split_first() else {
                            continue;
                        };
                        let Some(header) = headers.get(&u32::from(id)) else {
                            continue;
                        };
                        let track = tracks.entry(header.itag.unwrap_or(0)).or_default();
                        track.bytes += bytes.len() as u64;
                        if header.is_initialization_segment == Some(true) {
                            track.init.extend_from_slice(bytes);
                        } else if track.segments.is_empty() && track.first_media.len() < 1 << 20 {
                            track.first_media.extend_from_slice(bytes);
                        }
                    }
                    PartType::MEDIA_END => {
                        let Some(&id) = payload.first() else { continue };
                        let Some(header) = headers.remove(&u32::from(id)) else {
                            continue;
                        };
                        if header.is_initialization_segment == Some(true) {
                            continue;
                        }
                        let track = tracks.entry(header.itag.unwrap_or(0)).or_default();
                        if track.format.is_none() {
                            track.format = header.format_id.clone();
                        }
                        track.segments.push((
                            header.segment_num.unwrap_or(0),
                            header.start_ms.unwrap_or(0),
                            header.duration_ms.unwrap_or(0),
                        ));
                    }
                    PartType::NEXT_REQUEST_POLICY => {
                        let policy = NextRequestPolicy::decode(payload)?;
                        println!("  next request policy: {policy:?}");
                        if policy.playback_cookie.is_some() {
                            cookie = policy.playback_cookie;
                        }
                    }
                    PartType::STREAM_PROTECTION_STATUS => {
                        let status = StreamProtectionStatus::decode(payload)?;
                        println!("  stream protection: {status:?}");
                    }
                    PartType::SABR_ERROR => {
                        println!("  sabr error: {:?}", SabrError::decode(payload)?);
                    }
                    PartType::SABR_REDIRECT => {
                        let redirect = SabrRedirect::decode(payload)?;
                        if let Some(target) = redirect.url {
                            println!(
                                "  redirect to {}",
                                Url::parse(&target)?.host_str().unwrap_or("?")
                            );
                            base = Url::parse(&target)?;
                        }
                    }
                    PartType::SABR_CONTEXT_UPDATE => {
                        let update = SabrContextUpdate::decode(payload)?;
                        println!(
                            "  context update: kind {:?}, send by default {:?}",
                            update.kind, update.send_by_default
                        );
                        if let Some(kind) = update.kind {
                            contexts.insert(kind, update);
                        }
                    }
                    PartType::RELOAD_PLAYER_RESPONSE => {
                        println!("  server asks to reload the player response")
                    }
                    _ => {}
                }
            }
        }
        println!(
            "  parts: {counts:?}, {} bytes left over",
            reader.pending_len()
        );

        for (itag, track) in &tracks {
            println!(
                "  itag {itag} {}: {} bytes, {} segments (last {:?} of {:?}), up to {} ms of {:?}",
                track.mime.as_deref().unwrap_or("?"),
                track.bytes,
                track.segments.len(),
                track.segments.last().map(|segment| segment.0),
                track.end_segment,
                track.end_ms(),
                track.end_ms,
            );
        }

        if !tracks.is_empty() && tracks.values().all(Track::finished) {
            println!("\nall tracks finished");
            break;
        }
        player_time_ms = tracks.values().map(Track::end_ms).min().unwrap_or(0);
    }

    for (itag, track) in &tracks {
        println!(
            "itag {itag}: init {} bytes starts with {}, first media starts with {}",
            track.init.len(),
            container(&track.init),
            container(&track.first_media),
        );
        if let Some(directory) = &output {
            tokio::fs::create_dir_all(directory).await?;
            let mut sample = track.init.clone();
            sample.extend_from_slice(&track.first_media);
            tokio::fs::write(directory.join(format!("itag-{itag}.sample")), sample).await?;
        }
    }
    Ok(())
}

fn format_id(spec: &str) -> Result<FormatId, Box<dyn Error>> {
    let mut fields = spec.splitn(3, ':');
    let itag = fields.next().ok_or("missing itag")?.parse()?;
    let last_modified = fields.next().ok_or("missing lmt")?.parse()?;
    Ok(FormatId {
        itag: Some(itag),
        last_modified: Some(last_modified),
        xtags: fields.next().map(str::to_owned),
    })
}

fn itags(ids: &[FormatId]) -> Vec<Option<i32>> {
    ids.iter().map(|id| id.itag).collect()
}

fn container(bytes: &[u8]) -> &'static str {
    match bytes.get(4..8) {
        Some(b"ftyp") => "an MP4 ftyp box",
        Some(b"moof") | Some(b"styp") | Some(b"sidx") => "an MP4 fragment",
        _ if bytes.starts_with(&[0x1a, 0x45, 0xdf, 0xa3]) => "a WebM header",
        _ if bytes.is_empty() => "nothing",
        _ => "unknown bytes",
    }
}

fn decode_hex(text: &str) -> Result<Vec<u8>, Box<dyn Error>> {
    if !text.len().is_multiple_of(2) {
        return Err("hex body has an odd length".into());
    }
    (0..text.len())
        .step_by(2)
        .map(|index| u8::from_str_radix(&text[index..index + 2], 16).map_err(Into::into))
        .collect()
}
