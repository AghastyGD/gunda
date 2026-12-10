//! Downloads one video and one audio format through a SABR request captured
//! from a browser. The capture file holds the request URL on its first line
//! and the body, in hex, on its second.
//!
//! cargo run -p sabr --example download -- capture.txt video=ITAG:LMT[:XTAGS] audio=ITAG:LMT[:XTAGS] out

use std::error::Error;
use std::path::PathBuf;
use std::time::Duration;

use sabr::proto::FormatId;
use sabr::session::{Event, Position, Session, Track};
use sabr::ump::UmpReader;
use tokio::fs::File;
use tokio::io::AsyncWriteExt;
use url::Url;

const MAX_REQUESTS: u32 = 1000;
const MAX_STALLED: u32 = 3;

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [capture, video, audio, output] = args.as_slice() else {
        return Err("usage: download <capture> video=ITAG:LMT audio=ITAG:LMT <output-dir>".into());
    };
    let text = tokio::fs::read_to_string(capture).await?;
    let mut lines = text.lines();
    let mut url = Url::parse(lines.next().ok_or("missing URL line")?.trim())?;
    let body = decode_hex(lines.next().ok_or("missing body line")?.trim())?;

    let mut session = Session::new(
        &body,
        format_id(video, "video=")?,
        format_id(audio, "audio=")?,
        [Position::default(); 2],
    )?;
    let output = PathBuf::from(output);
    tokio::fs::create_dir_all(&output).await?;
    // Each file is a fragmented track: its initialization segment, then media segments.
    let mut files = [
        File::create(output.join("video")).await?,
        File::create(output.join("audio")).await?,
    ];

    let http = reqwest::Client::new();
    let mut stalled = 0;
    for number in 1..=MAX_REQUESTS {
        if session.is_finished() {
            println!("both tracks are complete");
            return Ok(());
        }
        let before = Track::ALL.map(|track| session.position(track));
        set_request_number(&mut url, number);

        let mut response = http
            .post(url.clone())
            .header("content-type", "application/x-protobuf")
            .header("accept", "application/vnd.yt-ump")
            .body(session.request_body())
            .send()
            .await?
            .error_for_status()?;

        // A segment is written only once it arrived whole.
        let mut pending = [Vec::new(), Vec::new()];
        let mut reader = UmpReader::new();
        while let Some(chunk) = response.chunk().await? {
            reader.push(&chunk);
            while let Some(part) = reader.next_part()? {
                match session.handle(&part)? {
                    Some(Event::Data { track, bytes }) => {
                        pending[track.index()].extend_from_slice(bytes);
                    }
                    Some(Event::SegmentEnd { track }) => {
                        files[track.index()]
                            .write_all(&pending[track.index()])
                            .await?;
                        pending[track.index()].clear();
                    }
                    Some(Event::Redirect(target)) => url = Url::parse(&target)?,
                    Some(Event::Reload | Event::Rejected) => {
                        return Err("the session ended; capture a new request".into());
                    }
                    Some(Event::Failed) => return Err("the server reported an error".into()),
                    _ => {}
                }
            }
        }
        session.abandon_arriving();

        let after = Track::ALL.map(|track| session.position(track));
        println!(
            "request {number}: video segment {}, audio segment {}",
            after[0].segment, after[1].segment
        );
        stalled = if after == before { stalled + 1 } else { 0 };
        if stalled == MAX_STALLED {
            return Err("the server stopped sending media".into());
        }
        tokio::time::sleep(Duration::from_millis(session.backoff_ms().into())).await;
    }

    Err("the download did not finish".into())
}

fn set_request_number(url: &mut Url, number: u32) {
    let query: Vec<(String, String)> = url
        .query_pairs()
        .filter(|(key, _)| key != "rn")
        .map(|(key, value)| (key.into_owned(), value.into_owned()))
        .collect();
    url.query_pairs_mut()
        .clear()
        .extend_pairs(query)
        .append_pair("rn", &number.to_string());
}

fn format_id(argument: &str, prefix: &str) -> Result<FormatId, Box<dyn Error>> {
    let spec = argument
        .strip_prefix(prefix)
        .ok_or_else(|| format!("expected {prefix}ITAG:LMT"))?;
    let mut fields = spec.splitn(3, ':');
    let itag = fields.next().ok_or("missing itag")?.parse()?;
    let last_modified = fields.next().ok_or("missing lmt")?.parse()?;

    Ok(FormatId {
        itag: Some(itag),
        last_modified: Some(last_modified),
        xtags: fields.next().map(str::to_owned),
    })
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
