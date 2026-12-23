//! What the browser reported, and the bounded list of what was kept. Validation
//! here is the only place that decides what Gunda will fetch.

use std::cmp::Reverse;
use std::collections::HashSet;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use gunda_core::download::{DownloadOrigin, HeaderSensitivity, RequestHeader, ResourceKind};
use serde::{Deserialize, Serialize};
use url::Url;

use crate::extractor::{
    ExtractedPresentation, MAX_VARIANTS, MediaVariant, SavedVariant, StreamFormat,
};
use crate::protocol::{CapturedHeader, Refusal, SiteHeaders};

pub const DEFAULT_CAPACITY: usize = 256;

/// How long a candidate stays after it was last reported.
pub const RETENTION: Duration = Duration::from_secs(24 * 60 * 60);

const MAX_SAVED_RECORD_BYTES: usize = 256 * 1024;

const MAX_MEDIA_KEY_BYTES: usize = 128;

// Query fields players use to fetch one piece of a file at a time.
const RANGE_FIELDS: [&str; 4] = ["bytestart", "byteend", "bytes", "range"];

const MAX_TITLE_CHARS: usize = 200;

const MAX_CONTENT_TYPE_BYTES: usize = 128;

const MAX_FILENAME_CHARS: usize = 200;

// Referer is a URL and can carry a token, so it counts as sensitive.
const KEPT_HEADERS: [(&str, HeaderSensitivity); 5] = [
    ("cookie", HeaderSensitivity::Sensitive),
    ("authorization", HeaderSensitivity::Sensitive),
    ("referer", HeaderSensitivity::Sensitive),
    ("origin", HeaderSensitivity::Public),
    ("user-agent", HeaderSensitivity::Public),
];

const MAX_HEADER_VALUE_BYTES: usize = 16 * 1024;

const MAX_HEADER_BYTES: usize = 32 * 1024;

/// Identifier of a captured candidate.
pub type CandidateId = u64;

/// A validated report from the browser.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Report {
    url: Url,
    kind: ResourceKind,
    content_type: Option<String>,
    size_bytes: Option<u64>,
    page_url: Url,
    page_title: Option<String>,
    filename: Option<String>,
    variants: Vec<MediaVariant>,
    formats: Vec<StreamFormat>,
    media_key: Option<String>,
    headers: Vec<RequestHeader>,
    piece: bool,
}

impl Report {
    /// Validates a raw report from the extension.
    pub fn new(
        url: &str,
        content_type: Option<&str>,
        page_url: &str,
        page_title: Option<&str>,
    ) -> Result<Self, Refusal> {
        let url = Url::parse(url).map_err(|_| Refusal::UnsupportedUrl)?;

        if !matches!(url.scheme(), "http" | "https") {
            return Err(Refusal::UnsupportedUrl);
        }
        let (url, piece) = match whole_resource(&url) {
            Some(whole) => (whole, true),
            None => (url, false),
        };

        let page_url = Url::parse(page_url).map_err(|_| Refusal::UnsupportedUrl)?;

        if page_url.cannot_be_a_base() {
            return Err(Refusal::UnsupportedUrl);
        }

        let content_type = content_type.map(|value| truncate(value, MAX_CONTENT_TYPE_BYTES));
        let kind = match classify(&url, content_type.as_deref()) {
            Classification::Downloadable(kind) => kind,
            Classification::Segment => return Err(Refusal::SegmentStream),
        };

        let page_title = page_title
            .map(clean_title)
            .filter(|title| !title.is_empty());

        Ok(Self {
            url,
            kind,
            content_type,
            size_bytes: None,
            page_url,
            page_title,
            filename: None,
            variants: Vec::new(),
            formats: Vec::new(),
            media_key: None,
            headers: Vec::new(),
            piece,
        })
    }

    /// Keeps the allowed request headers, dropping invalid or repeated ones.
    #[must_use]
    pub fn with_headers(mut self, headers: &[CapturedHeader]) -> Self {
        let mut total = 0_usize;
        self.headers.clear();
        for header in headers {
            let name = header.name.to_ascii_lowercase();
            let Some((_, sensitivity)) = KEPT_HEADERS.iter().find(|(kept, _)| *kept == name) else {
                continue;
            };
            let value = header.value.trim();
            if value.is_empty()
                || value.len() > MAX_HEADER_VALUE_BYTES
                || total + value.len() > MAX_HEADER_BYTES
                || value
                    .bytes()
                    .any(|byte| byte.is_ascii_control() && byte != b'\t')
                || self.headers.iter().any(|kept| kept.name() == name)
            {
                continue;
            }
            total += value.len();
            self.headers
                .push(RequestHeader::new(name, value, *sensitivity));
        }
        self
    }

    /// Keeps the browser's suggested filename as a hint for the destination.
    #[must_use]
    pub fn with_filename(mut self, filename: Option<&str>) -> Self {
        self.filename = filename.and_then(clean_filename);
        self
    }

    /// Keeps a whole file's declared length. A piece's length is dropped.
    #[must_use]
    pub fn with_size_bytes(mut self, size_bytes: Option<u64>) -> Self {
        self.size_bytes = size_bytes.filter(|bytes| *bytes > 0 && !self.piece);
        self
    }

    pub(crate) fn from_extracted(
        presentation: ExtractedPresentation,
        page_url: &Url,
        page_title: Option<&str>,
        sites: &[SiteHeaders],
    ) -> Result<Self, Refusal> {
        let origin = presentation.url.origin();
        let headers = sites
            .iter()
            .find(|site| Url::parse(&site.origin).is_ok_and(|url| url.origin() == origin))
            .map_or(&[][..], |site| site.headers.as_slice());
        let title = presentation
            .title
            .clone()
            .or_else(|| page_title.and_then(site_page_title))
            .or_else(|| presentation.media_key().and_then(media_title));
        let mut report = Self::new(
            presentation.url.as_str(),
            presentation.content_type.as_deref(),
            page_url.as_str(),
            title.as_deref(),
        )?;

        report.variants = presentation.variants;
        report.media_key = presentation.media_key;
        report.size_bytes = report.variants.iter().filter_map(MediaVariant::size).max();
        // Streamed formats are fetched in segments like a DASH presentation.
        if !presentation.formats.is_empty() {
            report.kind = ResourceKind::Dash;
            report.formats = presentation.formats;
            report.size_bytes = None;
        }

        Ok(report.with_headers(headers))
    }
}

/// One media resource the browser reported.
#[derive(Debug, Clone)]
pub struct Candidate {
    id: CandidateId,
    url: Url,
    kind: ResourceKind,
    content_type: Option<String>,
    size_bytes: Option<u64>,
    page_url: Url,
    page_title: Option<String>,
    filename: Option<String>,
    variants: Vec<MediaVariant>,
    formats: Vec<StreamFormat>,
    media_key: Option<String>,
    headers: Vec<RequestHeader>,
    first_seen: SystemTime,
    last_seen: SystemTime,
    seen: u32,
}

/// A candidate as written to disk, without its request headers.
#[derive(Serialize, Deserialize)]
struct SavedRecord {
    url: String,
    content_type: Option<String>,
    size_bytes: Option<u64>,
    page_url: String,
    page_title: Option<String>,
    filename: Option<String>,
    variants: Vec<SavedVariant>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    formats: Vec<StreamFormat>,
    media_key: Option<String>,
    first_seen: u64,
    last_seen: u64,
    seen: u32,
}

/// A candidate read back from disk, with headers its owner decrypted.
#[derive(Debug, Clone)]
pub struct SavedCandidate {
    pub id: CandidateId,
    pub record: String,
    pub headers: Vec<CapturedHeader>,
}

impl Candidate {
    #[must_use]
    pub const fn id(&self) -> CandidateId {
        self.id
    }

    #[must_use]
    pub const fn url(&self) -> &Url {
        &self.url
    }

    #[must_use]
    pub const fn kind(&self) -> ResourceKind {
        self.kind
    }

    #[must_use]
    pub fn content_type(&self) -> Option<&str> {
        self.content_type.as_deref()
    }

    /// The complete file size the browser declared, when it knew it.
    #[must_use]
    pub const fn size_bytes(&self) -> Option<u64> {
        self.size_bytes
    }

    #[must_use]
    pub const fn page_url(&self) -> &Url {
        &self.page_url
    }

    #[must_use]
    pub fn page_title(&self) -> Option<&str> {
        self.page_title.as_deref()
    }

    /// The filename the browser suggested, when it had one.
    #[must_use]
    pub fn filename(&self) -> Option<&str> {
        self.filename.as_deref()
    }

    /// Directly downloadable qualities discovered with this presentation.
    #[must_use]
    pub fn variants(&self) -> &[MediaVariant] {
        &self.variants
    }

    /// The site's identifier for the post this media belongs to.
    #[must_use]
    pub fn media_key(&self) -> Option<&str> {
        self.media_key.as_deref()
    }

    /// Formats the page's player streams over SABR.
    #[must_use]
    pub fn stream_formats(&self) -> &[StreamFormat] {
        &self.formats
    }

    #[must_use]
    pub fn request_headers(&self) -> &[RequestHeader] {
        &self.headers
    }

    /// The final path segment of the resource URL, still percent-encoded, for display.
    #[must_use]
    pub fn path_segment(&self) -> Option<&str> {
        self.url.path_segments()?.next_back()
    }

    /// The origin to attribute a download from this candidate to.
    #[must_use]
    pub fn origin(&self) -> DownloadOrigin {
        DownloadOrigin::Browser {
            page_url: self.page_url.clone(),
            page_title: self.page_title.clone(),
        }
    }

    #[must_use]
    pub const fn first_seen(&self) -> SystemTime {
        self.first_seen
    }

    #[must_use]
    pub const fn last_seen(&self) -> SystemTime {
        self.last_seen
    }

    #[must_use]
    pub const fn seen(&self) -> u32 {
        self.seen
    }

    /// The candidate without its request headers, for [`Catalog::restore`].
    #[must_use]
    pub fn saved_record(&self) -> String {
        let record = SavedRecord {
            url: self.url.to_string(),
            content_type: self.content_type.clone(),
            size_bytes: self.size_bytes,
            page_url: self.page_url.to_string(),
            page_title: self.page_title.clone(),
            filename: self.filename.clone(),
            variants: self.variants.iter().map(MediaVariant::saved).collect(),
            formats: self.formats.clone(),
            media_key: self.media_key.clone(),
            first_seen: unix_seconds(self.first_seen),
            last_seen: unix_seconds(self.last_seen),
            seen: self.seen,
        };
        serde_json::to_string(&record).unwrap_or_default()
    }

    // A saved record is read from disk, so it is validated like a new report.
    fn restore(saved: SavedCandidate) -> Option<Self> {
        if saved.record.len() > MAX_SAVED_RECORD_BYTES {
            return None;
        }
        let record: SavedRecord = serde_json::from_str(&saved.record).ok()?;
        let report = Report::new(
            &record.url,
            record.content_type.as_deref(),
            &record.page_url,
            record.page_title.as_deref(),
        )
        .ok()?
        .with_headers(&saved.headers)
        .with_filename(record.filename.as_deref())
        .with_size_bytes(record.size_bytes);
        let media_key = record.media_key.filter(|key| {
            !key.is_empty()
                && key.len() <= MAX_MEDIA_KEY_BYTES
                && !key.chars().any(char::is_control)
        });

        let formats = StreamFormat::restore(record.formats);

        Some(Self {
            id: saved.id,
            url: report.url,
            kind: if formats.is_empty() {
                report.kind
            } else {
                ResourceKind::Dash
            },
            content_type: report.content_type,
            size_bytes: report.size_bytes,
            page_url: report.page_url,
            page_title: report.page_title,
            filename: report.filename,
            variants: record
                .variants
                .into_iter()
                .take(MAX_VARIANTS)
                .filter_map(MediaVariant::restore)
                .collect(),
            formats,
            media_key,
            headers: report.headers,
            first_seen: UNIX_EPOCH + Duration::from_secs(record.first_seen),
            last_seen: UNIX_EPOCH + Duration::from_secs(record.last_seen),
            seen: record.seen.max(1),
        })
    }
}

/// The result of recording a report.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Recorded {
    pub id: CandidateId,
    pub duplicate: bool,
}

/// The candidates seen so far, newest first. When full, the oldest is evicted.
#[derive(Debug)]
pub struct Catalog {
    candidates: Vec<Candidate>,
    next_id: CandidateId,
    capacity: usize,
}

impl Catalog {
    #[must_use]
    pub fn new(capacity: usize) -> Self {
        Self {
            candidates: Vec::new(),
            next_id: 0,
            capacity: capacity.max(1),
        }
    }

    /// Records a validated report, updating the candidate when its URL is known.
    pub fn record(&mut self, report: Report) -> Recorded {
        let now = SystemTime::now();

        if let Some(existing) = self
            .candidates
            .iter_mut()
            .find(|candidate| candidate.url == report.url)
        {
            existing.last_seen = now;
            existing.seen = existing.seen.saturating_add(1);

            // A media request carries a type that a predicted URL may lack.
            if report.content_type.is_some() {
                existing.content_type = report.content_type;
            }
            if report.filename.is_some() {
                existing.filename = report.filename;
            }
            if report.size_bytes.is_some() {
                existing.size_bytes = report.size_bytes;
            }
            if !report.variants.is_empty() {
                existing.variants = report.variants;
            }
            if !report.formats.is_empty() {
                existing.formats = report.formats;
            }
            if !report.headers.is_empty() {
                existing.headers = report.headers;
            }
            // A player fetches the same URL on every page that shows the video.
            existing.page_url = report.page_url;
            // Only extraction names the post, and its title beats the tab's.
            if report.media_key.is_some() {
                existing.media_key = report.media_key;
                if report.page_title.is_some() {
                    existing.page_title = report.page_title;
                }
            } else if existing.media_key.is_none() && report.page_title.is_some() {
                existing.page_title = report.page_title;
            }

            return Recorded {
                id: existing.id,
                duplicate: true,
            };
        }

        let id = self.next_id;
        self.next_id = self.next_id.saturating_add(1);

        self.candidates.insert(
            0,
            Candidate {
                id,
                url: report.url,
                kind: report.kind,
                content_type: report.content_type,
                size_bytes: report.size_bytes,
                page_url: report.page_url,
                page_title: report.page_title,
                filename: report.filename,
                variants: report.variants,
                formats: report.formats,
                media_key: report.media_key,
                headers: report.headers,
                first_seen: now,
                last_seen: now,
                seen: 1,
            },
        );

        self.candidates.truncate(self.capacity);

        Recorded {
            id,
            duplicate: false,
        }
    }

    #[must_use]
    pub fn candidates(&self) -> &[Candidate] {
        &self.candidates
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.candidates.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.candidates.is_empty()
    }

    #[must_use]
    pub const fn capacity(&self) -> usize {
        self.capacity
    }

    /// Finds a candidate by identifier.
    #[must_use]
    pub fn get(&self, id: CandidateId) -> Option<&Candidate> {
        self.candidates.iter().find(|candidate| candidate.id == id)
    }

    pub fn remove(&mut self, id: CandidateId) -> bool {
        let before = self.candidates.len();
        self.candidates.retain(|candidate| candidate.id != id);

        self.candidates.len() != before
    }

    pub fn clear(&mut self) {
        self.candidates.clear();
    }

    /// Replaces the catalog with saved candidates, dropping invalid or expired ones.
    pub fn restore(&mut self, saved: Vec<SavedCandidate>, now: SystemTime) {
        let mut candidates: Vec<Candidate> = saved
            .into_iter()
            .filter_map(Candidate::restore)
            .filter(|candidate| !expired(candidate, now))
            // A time ahead of the clock would never expire.
            .map(|mut candidate| {
                candidate.last_seen = candidate.last_seen.min(now);
                candidate.first_seen = candidate.first_seen.min(candidate.last_seen);
                candidate
            })
            .collect();
        candidates.sort_by_key(|candidate| Reverse(candidate.last_seen));
        let mut urls = HashSet::new();
        candidates.retain(|candidate| urls.insert(candidate.url.clone()));
        candidates.truncate(self.capacity);

        self.next_id = candidates
            .iter()
            .map(|candidate| candidate.id.saturating_add(1))
            .max()
            .unwrap_or(0);
        self.candidates = candidates;
    }

    /// Removes candidates last reported more than [`RETENTION`] ago.
    ///
    /// Returns whether anything was removed.
    pub fn expire(&mut self, now: SystemTime) -> bool {
        let before = self.candidates.len();
        self.candidates.retain(|candidate| !expired(candidate, now));

        self.candidates.len() != before
    }
}

fn expired(candidate: &Candidate, now: SystemTime) -> bool {
    now.duration_since(candidate.last_seen)
        .is_ok_and(|age| age > RETENTION)
}

fn unix_seconds(time: SystemTime) -> u64 {
    time.duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs())
}

/// Removes notification counts and site suffixes from a social tab title.
///
/// Returns `None` when only the site name remains, since it names no video.
fn site_page_title(title: &str) -> Option<String> {
    let mut title = title.trim();
    if let Some(rest) = title.strip_prefix('(')
        && let Some((count, rest)) = rest.split_once(')')
        && !count.is_empty()
        && count
            .bytes()
            .all(|byte| byte.is_ascii_digit() || byte == b'+')
    {
        title = rest.trim_start();
    }
    for suffix in [" | Facebook", " • Instagram", " | Instagram"] {
        if let Some(rest) = title.strip_suffix(suffix) {
            title = rest.trim_end();
        }
    }

    (!title.is_empty()
        && !title.eq_ignore_ascii_case("facebook")
        && !title.eq_ignore_ascii_case("instagram"))
    .then(|| title.to_owned())
}

/// Names a social video by its site identifier when nothing better is known.
fn media_title(media_key: &str) -> Option<String> {
    let (site, id) = media_key.split_once(':')?;
    let site = match site {
        "facebook" => "Facebook",
        "instagram" => "Instagram",
        "reddit" => "Reddit",
        _ => return None,
    };
    Some(format!("{site} video {id}"))
}

/// What a reported resource turned out to be.
enum Classification {
    /// Something the download engine can fetch.
    Downloadable(ResourceKind),
    /// One piece of a segmented stream.
    Segment,
}

/// Classifies a reported resource by its content type, then by its path.
///
/// Anything that is not a manifest or a segment is a file, media type or not.
fn classify(url: &Url, content_type: Option<&str>) -> Classification {
    if reddit_rendition(url) || x_rendition(url) {
        return Classification::Segment;
    }

    if let Some(content_type) = content_type {
        let essence = content_type
            .split(';')
            .next()
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase();

        match essence.as_str() {
            "application/vnd.apple.mpegurl"
            | "application/x-mpegurl"
            | "audio/mpegurl"
            | "audio/x-mpegurl" => return Classification::Downloadable(ResourceKind::Hls),
            "application/dash+xml" => return Classification::Downloadable(ResourceKind::Dash),
            // HLS segments are served as transport streams.
            "video/mp2t" => return Classification::Segment,
            _ => {}
        }

        if essence.starts_with("video/") || essence.starts_with("audio/") {
            return Classification::Downloadable(ResourceKind::File);
        }
    }

    match extension(url).as_deref() {
        Some("m3u8") => Classification::Downloadable(ResourceKind::Hls),
        Some("mpd") => Classification::Downloadable(ResourceKind::Dash),
        Some("ts" | "m4s") => Classification::Segment,
        _ => Classification::Downloadable(ResourceKind::File),
    }
}

/// The whole file a piece was fetched from, when the URL names a piece.
fn whole_resource(url: &Url) -> Option<Url> {
    let query = url.query()?;
    let ranged = |field: &&str| {
        let name = field.split_once('=').map_or(*field, |(name, _)| name);
        RANGE_FIELDS
            .iter()
            .any(|range| name.eq_ignore_ascii_case(range))
    };
    if !query.split('&').any(|field| ranged(&field)) {
        return None;
    }

    // The other fields keep their exact bytes, since a signature covers them.
    let kept: Vec<&str> = query.split('&').filter(|field| !ranged(field)).collect();
    let mut whole = url.clone();
    whole.set_query((!kept.is_empty()).then(|| kept.join("&")).as_deref());

    Some(whole)
}

/// Reddit serves video and audio as separate files next to the playlists that
/// combine them, so only a playlist is a whole video.
fn reddit_rendition(url: &Url) -> bool {
    if url.host_str() != Some("v.redd.it") {
        return false;
    }
    let name = url
        .path_segments()
        .and_then(|mut segments| segments.next_back())
        .unwrap_or_default();

    !name.starts_with("HLSPlaylist") && !name.starts_with("DASHPlaylist")
}

/// X serves each track's playlist, init file and segments next to the master
/// playlist. Track pieces carry a time range, as in `vid/avc1/0/3000/640x360/a.m4s`.
fn x_rendition(url: &Url) -> bool {
    if url.host_str() != Some("video.twimg.com") {
        return false;
    }
    let Some(segments) = url.path_segments() else {
        return false;
    };
    let segments = segments.collect::<Vec<_>>();
    let digits =
        |segment: &&str| !segment.is_empty() && segment.bytes().all(|b| b.is_ascii_digit());

    segments.iter().enumerate().any(|(index, segment)| {
        let rest = &segments[index + 1..];
        match *segment {
            "pl" => rest.len() > 1,
            "vid" | "aud" => rest.windows(2).any(|pair| pair.iter().all(digits)),
            _ => false,
        }
    })
}

fn extension(url: &Url) -> Option<String> {
    let segment = url.path_segments()?.next_back()?;
    let (_, extension) = segment.rsplit_once('.')?;
    let extension = extension.to_ascii_lowercase();

    if extension.is_empty() || extension.len() > 5 {
        return None;
    }

    Some(extension)
}

/// Drops control characters and bounds the length of a page title.
fn clean_title(title: &str) -> String {
    title
        .chars()
        .filter(|character| !character.is_control())
        .take(MAX_TITLE_CHARS)
        .collect::<String>()
        .trim()
        .to_owned()
}

/// Keeps only the final component of a suggested filename and bounds it.
fn clean_filename(filename: &str) -> Option<String> {
    let filename = filename.rsplit(['/', '\\']).next().unwrap_or(filename);
    let filename = filename
        .chars()
        .filter(|character| !character.is_control())
        .take(MAX_FILENAME_CHARS)
        .collect::<String>();
    let filename = filename.trim();

    if filename.is_empty() {
        None
    } else {
        Some(filename.to_owned())
    }
}

/// Truncates a string to a byte budget, on a character boundary.
fn truncate(value: &str, bytes: usize) -> String {
    if value.len() <= bytes {
        return value.to_owned();
    }

    let mut end = bytes;

    while end > 0 && !value.is_char_boundary(end) {
        end -= 1;
    }

    value[..end].to_owned()
}

#[cfg(test)]
mod tests {
    use gunda_core::download::{DownloadOrigin, ResourceKind};
    use serde_json::json;
    use url::Url;

    use std::time::{Duration, SystemTime};

    use super::{Catalog, DEFAULT_CAPACITY, RETENTION, Report, SavedCandidate, site_page_title};
    use crate::extractor::extract;
    use crate::protocol::{CapturedHeader, Refusal};

    fn facebook_report(page_title: Option<&str>) -> Report {
        let page_url = Url::parse("https://www.facebook.com/reel/4211").expect("valid URL");
        let source_url = Url::parse("https://www.facebook.com/api/graphql/").expect("valid URL");
        let document = json!({
            "id": "4211",
            "browser_native_hd_url": "https://cdn.example/4211.mp4"
        });
        let presentation = extract(&page_url, &source_url, &document)
            .expect("the reel is extracted")
            .remove(0);

        Report::from_extracted(presentation, &page_url, page_title, &[])
            .expect("the report is valid")
    }

    #[test]
    fn social_tab_titles_lose_counts_and_site_names() {
        assert_eq!(
            site_page_title("(3) A cat video | Facebook").as_deref(),
            Some("A cat video")
        );
        assert_eq!(site_page_title("(12) Facebook"), None);
        assert_eq!(site_page_title("Instagram"), None);
        assert_eq!(
            site_page_title("Quarterly report").as_deref(),
            Some("Quarterly report")
        );
    }

    #[test]
    fn a_facebook_video_without_text_is_named_by_its_id() {
        let report = facebook_report(Some("(3) Facebook"));

        assert_eq!(report.page_title.as_deref(), Some("Facebook video 4211"));
    }

    #[test]
    fn a_facebook_video_uses_a_useful_tab_title() {
        let report = facebook_report(Some("(3) A cat video | Facebook"));

        assert_eq!(report.page_title.as_deref(), Some("A cat video"));
    }

    fn report(url: &str) -> Report {
        Report::new(url, None, "https://example.com/watch", None).expect("the report is valid")
    }

    #[test]
    fn classifies_a_manifest_from_its_content_type() {
        let report = Report::new(
            "https://cdn.example.com/play",
            Some("application/vnd.apple.mpegurl; charset=utf-8"),
            "https://example.com/watch",
            None,
        )
        .expect("the report is valid");

        assert_eq!(report.kind, ResourceKind::Hls);
    }

    #[test]
    fn classifies_a_manifest_from_its_path() {
        assert_eq!(
            report("https://cdn.example.com/stream.m3u8?token=x").kind,
            ResourceKind::Hls
        );
        assert_eq!(
            report("https://cdn.example.com/stream.mpd").kind,
            ResourceKind::Dash
        );
    }

    #[test]
    fn accepts_media_served_as_octet_stream() {
        let report = Report::new(
            "https://cdn.example.com/movie.mp4",
            Some("application/octet-stream"),
            "https://example.com/watch",
            None,
        )
        .expect("the report is valid");

        assert_eq!(report.kind, ResourceKind::File);
    }

    #[test]
    fn refuses_a_url_that_is_not_http() {
        assert_eq!(
            Report::new(
                "ftp://cdn.example.com/x.mp4",
                None,
                "https://example.com",
                None
            )
            .expect_err("only http is fetched"),
            Refusal::UnsupportedUrl
        );
        assert_eq!(
            Report::new("not a url", None, "https://example.com", None)
                .expect_err("a URL must parse"),
            Refusal::UnsupportedUrl
        );
        assert_eq!(
            Report::new("https://cdn.example.com/x.mp4", None, "about:blank", None)
                .expect_err("the page URL must be absolute"),
            Refusal::UnsupportedUrl
        );
    }

    #[test]
    fn refuses_a_stream_segment() {
        assert_eq!(
            Report::new(
                "https://cdn.example.com/segment-9.ts",
                Some("video/mp2t"),
                "https://example.com/watch",
                None
            )
            .expect_err("segments are not captured"),
            Refusal::SegmentStream
        );
    }

    #[test]
    fn a_piece_of_a_file_is_reported_as_the_whole_file() {
        let threads = Report::new(
            "https://cdn.example.com/o1/v/clip.mp4?_nc_cat=103&oh=sig&bytestart=890&byteend=282333",
            Some("video/mp4"),
            "https://www.threads.com/@someone/post/abc",
            None,
        )
        .expect("a piece is captured")
        .with_size_bytes(Some(281_444));
        assert_eq!(
            threads.url.as_str(),
            "https://cdn.example.com/o1/v/clip.mp4?_nc_cat=103&oh=sig"
        );
        assert_eq!(threads.kind, ResourceKind::File);
        assert_eq!(
            threads.size_bytes, None,
            "a piece's length is not the file's"
        );

        let ok = Report::new(
            "https://vd556.example.net/?expires=1&type=3&sig=abc&id=47&bytes=0-6073",
            Some("video/mp4"),
            "https://ok.ru/video/5841377561144",
            None,
        )
        .expect("a piece is captured");
        assert_eq!(
            ok.url.as_str(),
            "https://vd556.example.net/?expires=1&type=3&sig=abc&id=47"
        );

        let encoded = Report::new(
            "https://cdn.example.com/a.mp4?oe=6B1D&_nc_oc=Adk%2Bx%20y&bytes=0-9&efg=e+f",
            None,
            "https://example.com/watch",
            None,
        )
        .expect("a piece is captured");
        assert_eq!(
            encoded.url.as_str(),
            "https://cdn.example.com/a.mp4?oe=6B1D&_nc_oc=Adk%2Bx%20y&efg=e+f"
        );

        let bare = Report::new(
            "https://cdn.example.com/a.mp4?range=0-99",
            None,
            "https://example.com/watch",
            None,
        )
        .expect("a piece is captured");
        assert_eq!(bare.url.as_str(), "https://cdn.example.com/a.mp4");
    }

    #[test]
    fn pieces_of_one_file_are_one_candidate() {
        let mut catalog = Catalog::new(DEFAULT_CAPACITY);
        let piece = |start: u32| {
            Report::new(
                &format!(
                    "https://cdn.example.com/clip.mp4?sig=a&bytestart={start}&byteend={}",
                    start + 99
                ),
                Some("video/mp4"),
                "https://example.com/watch",
                None,
            )
            .expect("a piece is captured")
        };

        let first = catalog.record(piece(0));
        let second = catalog.record(piece(100));

        assert!(second.duplicate);
        assert_eq!(first.id, second.id);
        assert_eq!(catalog.len(), 1);
    }

    fn header(name: &str, value: &str) -> CapturedHeader {
        CapturedHeader {
            name: name.to_owned(),
            value: value.to_owned(),
        }
    }

    #[test]
    fn only_access_headers_are_kept_and_credentials_are_sensitive() {
        let report = Report::new(
            "https://cdn.example/video.mp4",
            None,
            "https://example.com/watch",
            None,
        )
        .expect("the report is valid")
        .with_headers(&[
            header("Cookie", "session=1"),
            header("cookie", "session=2"),
            header("Referer", "https://example.com/watch"),
            header("Accept-Language", "en"),
            header("Authorization", "Bearer a\r\nX-Injected: 1"),
            header("User-Agent", ""),
        ]);

        let kept = report
            .headers
            .iter()
            .map(|header| (header.name(), header.value(), header.is_sensitive()))
            .collect::<Vec<_>>();
        assert_eq!(
            kept,
            [
                ("cookie", "session=1", true),
                ("referer", "https://example.com/watch", true),
            ]
        );
    }

    #[test]
    fn a_later_report_refreshes_the_session_headers() {
        let report = |cookie: &str| {
            Report::new(
                "https://cdn.example/video.mp4",
                None,
                "https://example.com/",
                None,
            )
            .expect("the report is valid")
            .with_headers(&[header("Cookie", cookie)])
        };
        let mut catalog = Catalog::new(4);
        let id = catalog.record(report("old")).id;
        catalog.record(report("new"));
        catalog.record(
            Report::new(
                "https://cdn.example/video.mp4",
                None,
                "https://example.com/",
                None,
            )
            .expect("the report is valid"),
        );

        let candidate = catalog.get(id).expect("the candidate is kept");
        assert_eq!(candidate.request_headers()[0].value(), "new");
    }

    #[test]
    fn reddit_video_and_audio_files_are_refused_in_favor_of_their_playlist() {
        for url in [
            "https://v.redd.it/xyz/CMAF_720.mp4",
            "https://v.redd.it/xyz/DASH_AUDIO_128.mp4",
            "https://v.redd.it/xyz/HLS_720.m3u8",
        ] {
            assert_eq!(
                Report::new(url, None, "https://www.reddit.com/", None)
                    .expect_err("a single rendition is not a whole video"),
                Refusal::SegmentStream,
                "{url}"
            );
        }
        let playlist = Report::new(
            "https://v.redd.it/xyz/HLSPlaylist.m3u8?a=1",
            None,
            "https://www.reddit.com/",
            None,
        )
        .expect("the playlist is captured");
        assert_eq!(playlist.kind, ResourceKind::Hls);
    }

    #[test]
    fn x_track_playlists_and_pieces_are_refused_in_favor_of_the_master_playlist() {
        let video = "https://video.twimg.com/amplify_video/2135081887517249536";
        for path in [
            "pl/avc1/1920x814/fkDskUlRLIWg3OIA.m3u8",
            "pl/mp4a/128000/sVWXTnf6JO6FmexG.m3u8",
            "vid/avc1/0/0/1920x814/gYjhsnJtjw_cqjez.mp4",
            "aud/mp4a/0/0/128000/tjiatWdjuvepTREm.mp4",
        ] {
            assert_eq!(
                Report::new(&format!("{video}/{path}"), None, "https://x.com/home", None)
                    .expect_err("a single track is not a whole video"),
                Refusal::SegmentStream,
                "{path}"
            );
        }

        let master = Report::new(
            &format!("{video}/pl/sjkfnFlWzcv2oViW.m3u8?tag=29&v=cfc"),
            None,
            "https://x.com/home",
            None,
        )
        .expect("the master playlist is captured");
        assert_eq!(master.kind, ResourceKind::Hls);

        let file = Report::new(
            &format!("{video}/vid/avc1/1280x542/Gx5aVWvSMb9cAnGz.mp4"),
            None,
            "https://x.com/home",
            None,
        )
        .expect("a progressive file is captured");
        assert_eq!(file.kind, ResourceKind::File);
    }

    #[test]
    fn a_capture_moves_to_the_page_that_showed_it_last() {
        let mut catalog = Catalog::new(DEFAULT_CAPACITY);
        let url = "https://cdn.example.com/master.m3u8";
        catalog
            .record(Report::new(url, None, "https://x.com/home", Some("Home / X")).expect("valid"));
        let recorded = catalog.record(
            Report::new(url, None, "https://x.com/a/status/1", Some("A post / X")).expect("valid"),
        );

        let candidate = catalog.get(recorded.id).expect("the candidate is kept");
        assert!(recorded.duplicate);
        assert_eq!(candidate.page_url().as_str(), "https://x.com/a/status/1");
        assert_eq!(candidate.page_title(), Some("A post / X"));
    }

    #[test]
    fn accepts_a_generic_file() {
        let report = Report::new(
            "https://example.com/report",
            Some("application/pdf"),
            "https://example.com/files",
            None,
        )
        .expect("a browser download is a complete file");

        assert_eq!(report.kind, ResourceKind::File);
        assert_eq!(report.content_type.as_deref(), Some("application/pdf"));
    }

    #[test]
    fn keeps_a_bounded_suggested_filename() {
        let report = Report::new(
            "https://example.com/report",
            Some("application/pdf"),
            "https://example.com/files",
            None,
        )
        .expect("the report is valid")
        .with_filename(Some("C:\\Users\\owner\\Downloads\\report.pdf"));

        assert_eq!(report.filename.as_deref(), Some("report.pdf"));

        let long = format!("folder/report-{}.pdf", "x".repeat(400));
        let report = report.with_filename(Some(&long));
        let filename = report.filename.expect("a filename was kept");

        assert_eq!(filename.chars().count(), 200);
        assert!(filename.chars().all(|character| !character.is_control()));
        assert!(!filename.contains('/'));
    }

    #[test]
    fn bounds_the_page_title() {
        let title = format!("{}\n\tafter", "x".repeat(400));

        let report = Report::new(
            "https://cdn.example.com/movie.mp4",
            Some("video/mp4"),
            "https://example.com/watch",
            Some(&title),
        )
        .expect("the report is valid");

        let page_title = report.page_title.expect("a title was kept");

        assert_eq!(page_title.chars().count(), 200);
        assert!(page_title.chars().all(|character| !character.is_control()));
    }

    #[test]
    fn records_a_report_as_a_new_candidate() {
        let mut catalog = Catalog::new(DEFAULT_CAPACITY);

        let recorded = catalog.record(report("https://cdn.example.com/movie.mp4"));

        assert_eq!(recorded.id, 0);
        assert!(!recorded.duplicate);
        assert_eq!(catalog.len(), 1);
        assert_eq!(
            catalog.candidates()[0].url().as_str(),
            "https://cdn.example.com/movie.mp4"
        );
        assert_eq!(catalog.candidates()[0].path_segment(), Some("movie.mp4"));
    }

    #[test]
    fn a_repeated_report_updates_one_candidate() {
        let mut catalog = Catalog::new(DEFAULT_CAPACITY);

        let first = catalog.record(
            Report::new(
                "https://cdn.example.com/movie.mp4",
                None,
                "https://example.com/watch",
                None,
            )
            .expect("the report is valid"),
        );

        let second = catalog.record(
            Report::new(
                "https://cdn.example.com/movie.mp4",
                Some("video/mp4"),
                "https://example.com/watch",
                None,
            )
            .expect("the report is valid")
            .with_filename(Some("Chosen name.mp4"))
            .with_size_bytes(Some(9_000_000)),
        );

        assert_eq!(first.id, second.id);
        assert!(second.duplicate);
        assert_eq!(catalog.len(), 1);

        let candidate = &catalog.candidates()[0];

        assert_eq!(candidate.seen(), 2);
        assert!(candidate.last_seen() >= candidate.first_seen());
        assert_eq!(candidate.content_type(), Some("video/mp4"));
        assert_eq!(candidate.filename(), Some("Chosen name.mp4"));
        assert_eq!(candidate.size_bytes(), Some(9_000_000));
    }

    #[test]
    fn keeps_the_newest_candidates_within_capacity() {
        let mut catalog = Catalog::new(2);

        catalog.record(report("https://cdn.example.com/1.mp4"));
        catalog.record(report("https://cdn.example.com/2.mp4"));
        catalog.record(report("https://cdn.example.com/3.mp4"));

        assert_eq!(catalog.len(), 2);
        assert_eq!(catalog.capacity(), 2);

        let urls = catalog
            .candidates()
            .iter()
            .map(|candidate| candidate.url().path().to_owned())
            .collect::<Vec<_>>();

        assert_eq!(urls, vec!["/3.mp4", "/2.mp4"]);
    }

    #[test]
    fn forgets_candidates_by_identifier() {
        let mut catalog = Catalog::new(DEFAULT_CAPACITY);

        let recorded = catalog.record(report("https://cdn.example.com/movie.mp4"));

        assert!(catalog.remove(recorded.id));
        assert!(!catalog.remove(recorded.id));
        assert!(catalog.is_empty());
        assert!(catalog.get(recorded.id).is_none());
    }

    #[test]
    fn attributes_a_candidate_to_its_page() {
        let mut catalog = Catalog::new(DEFAULT_CAPACITY);

        catalog.record(
            Report::new(
                "https://cdn.example.com/movie.mp4",
                Some("video/mp4"),
                "https://example.com/watch",
                Some("A movie"),
            )
            .expect("the report is valid"),
        );

        let origin = catalog.candidates()[0].origin();

        let DownloadOrigin::Browser {
            page_url,
            page_title,
        } = origin
        else {
            panic!("a capture is attributed to the browser");
        };

        assert_eq!(page_url.as_str(), "https://example.com/watch");
        assert_eq!(page_title.as_deref(), Some("A movie"));
    }

    fn saved(catalog: &Catalog) -> Vec<SavedCandidate> {
        catalog
            .candidates()
            .iter()
            .map(|candidate| SavedCandidate {
                id: candidate.id(),
                record: candidate.saved_record(),
                headers: candidate
                    .request_headers()
                    .iter()
                    .map(|kept| header(kept.name(), kept.value()))
                    .collect(),
            })
            .collect()
    }

    #[test]
    fn a_saved_candidate_comes_back_with_its_qualities_and_session() {
        let mut catalog = Catalog::new(DEFAULT_CAPACITY);
        catalog.record(
            facebook_report(Some("A cat video | Facebook"))
                .with_headers(&[header("Cookie", "session=abc")]),
        );
        let original = catalog.candidates()[0].clone();

        let mut restarted = Catalog::new(DEFAULT_CAPACITY);
        restarted.restore(saved(&catalog), SystemTime::now());

        let restored = &restarted.candidates()[0];
        assert_eq!(restored.id(), original.id());
        assert_eq!(restored.url(), original.url());
        assert_eq!(restored.page_title(), original.page_title());
        assert_eq!(restored.media_key(), original.media_key());
        assert_eq!(restored.variants(), original.variants());
        assert_eq!(restored.request_headers(), original.request_headers());
    }

    #[test]
    fn a_streamed_youtube_video_is_restored_with_its_formats() {
        let page_url = Url::parse("https://www.youtube.com/shorts/mz4XhvHKaAE").expect("valid URL");
        let source_url =
            Url::parse("https://www.youtube.com/youtubei/v1/player").expect("valid URL");
        let document = json!({
            "videoDetails": {"videoId": "mz4XhvHKaAE"},
            "streamingData": {
                "serverAbrStreamingUrl": "https://rr1---sn-a.googlevideo.com/videoplayback",
                "adaptiveFormats": [{
                    "itag": 137,
                    "mimeType": "video/mp4; codecs=\"avc1.640028\"",
                    "lastModified": "1700000000000137"
                }]
            }
        });
        let presentation = extract(&page_url, &source_url, &document)
            .expect("the video is extracted")
            .remove(0);
        let mut catalog = Catalog::new(DEFAULT_CAPACITY);
        catalog.record(
            Report::from_extracted(presentation, &page_url, None, &[])
                .expect("the report is valid"),
        );

        let mut restarted = Catalog::new(DEFAULT_CAPACITY);
        restarted.restore(saved(&catalog), SystemTime::now());

        let restored = &restarted.candidates()[0];
        assert_eq!(restored.kind(), ResourceKind::Dash);
        assert_eq!(
            restored.stream_formats(),
            catalog.candidates()[0].stream_formats()
        );
        assert_eq!(restored.stream_formats()[0].itag(), 137);
    }

    #[test]
    fn a_new_report_after_a_restore_does_not_reuse_an_id() {
        let mut catalog = Catalog::new(DEFAULT_CAPACITY);
        let first = catalog.record(
            Report::new(
                "https://cdn.example/a.mp4",
                None,
                "https://example.com/a",
                None,
            )
            .expect("valid report"),
        );

        let mut restarted = Catalog::new(DEFAULT_CAPACITY);
        restarted.restore(saved(&catalog), SystemTime::now());
        let second = restarted.record(
            Report::new(
                "https://cdn.example/b.mp4",
                None,
                "https://example.com/b",
                None,
            )
            .expect("valid report"),
        );

        assert_ne!(first.id, second.id);
    }

    #[test]
    fn expired_or_tampered_saved_candidates_are_dropped() {
        let mut catalog = Catalog::new(DEFAULT_CAPACITY);
        catalog.record(
            Report::new(
                "https://cdn.example/a.mp4",
                None,
                "https://example.com/a",
                None,
            )
            .expect("valid report"),
        );
        let mut saved = saved(&catalog);
        let tampered = SavedCandidate {
            id: 7,
            record: saved[0]
                .record
                .replace("https://cdn.example/a.mp4", "file:///etc/passwd"),
            headers: Vec::new(),
        };
        saved.push(tampered);

        let mut restarted = Catalog::new(DEFAULT_CAPACITY);
        restarted.restore(saved.clone(), SystemTime::now());
        assert_eq!(restarted.len(), 1);

        restarted.restore(
            saved,
            SystemTime::now() + RETENTION + Duration::from_secs(1),
        );
        assert!(restarted.is_empty());
    }

    #[test]
    fn candidates_expire_a_day_after_their_last_report() {
        let mut catalog = Catalog::new(DEFAULT_CAPACITY);
        catalog.record(
            Report::new(
                "https://cdn.example/a.mp4",
                None,
                "https://example.com/a",
                None,
            )
            .expect("valid report"),
        );

        assert!(!catalog.expire(SystemTime::now()));
        assert!(catalog.expire(SystemTime::now() + RETENTION + Duration::from_secs(1)));
        assert!(catalog.is_empty());
    }
}
