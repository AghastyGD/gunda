//! The tracks a fragmented MP4 declares before its first fragment.
//!
//! Players that fetch picture and sound apart load two such files, so a file
//! that carries one kind of track is only half of what the user watched.

/// Leading bytes read to find the movie box and segment index.
pub const LAYOUT_BYTES: usize = 64 * 1024;

/// What a fragmented MP4's initialization says about its tracks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FragmentedTracks {
    video: Option<(u32, u32)>,
    has_video: bool,
    has_audio: bool,
    duration_millis: Option<u64>,
}

impl FragmentedTracks {
    #[must_use]
    pub const fn has_video(&self) -> bool {
        self.has_video
    }

    #[must_use]
    pub const fn has_audio(&self) -> bool {
        self.has_audio
    }

    /// Picture width and height, when the video track declares them.
    #[must_use]
    pub const fn video_size(&self) -> Option<(u32, u32)> {
        self.video
    }

    #[must_use]
    pub const fn duration_millis(&self) -> Option<u64> {
        self.duration_millis
    }

    /// Whether this file carries exactly one of picture and sound.
    #[must_use]
    pub const fn is_single_track(&self) -> bool {
        self.has_video != self.has_audio
    }
}

/// Reads the tracks of a fragmented MP4 from its leading bytes.
///
/// Returns `None` unless the bytes start with a file type box and hold a
/// complete movie box that declares fragments. A plain MP4 keeps its samples
/// in one file, so only a fragmented one can be half of a presentation.
#[must_use]
pub fn fragmented_tracks(head: &[u8]) -> Option<FragmentedTracks> {
    let mut top = Boxes::new(head);
    let (kind, _) = top.next()?;
    if &kind != b"ftyp" {
        return None;
    }

    let mut moov = None;
    let mut sidx = None;
    for (kind, body) in top {
        match &kind {
            b"moov" if moov.is_none() => moov = Some(body),
            b"sidx" if sidx.is_none() => sidx = Some(body),
            b"moof" | b"mdat" => break,
            _ => {}
        }
    }
    let moov = moov?;
    let mvex = child(moov, b"mvex")?;

    let mut tracks = FragmentedTracks {
        video: None,
        has_video: false,
        has_audio: false,
        duration_millis: None,
    };
    for (kind, trak) in Boxes::new(moov) {
        if &kind != b"trak" {
            continue;
        }
        let handler = child(trak, b"mdia")
            .and_then(|mdia| child(mdia, b"hdlr"))
            .and_then(|hdlr| hdlr.get(8..12));
        match handler {
            Some(b"vide") => {
                tracks.has_video = true;
                tracks.video = tracks
                    .video
                    .or_else(|| child(trak, b"tkhd").and_then(picture_size));
            }
            Some(b"soun") => tracks.has_audio = true,
            _ => {}
        }
    }
    if !tracks.has_video && !tracks.has_audio {
        return None;
    }

    tracks.duration_millis = movie_duration(moov, mvex).or_else(|| sidx.and_then(index_duration));

    Some(tracks)
}

/// Complete boxes in order, stopping at the first one the bytes cut short.
struct Boxes<'a> {
    rest: &'a [u8],
}

impl<'a> Boxes<'a> {
    const fn new(bytes: &'a [u8]) -> Self {
        Self { rest: bytes }
    }
}

impl<'a> Iterator for Boxes<'a> {
    type Item = ([u8; 4], &'a [u8]);

    fn next(&mut self) -> Option<Self::Item> {
        let size = u32::from_be_bytes(self.rest.get(0..4)?.try_into().ok()?);
        let kind: [u8; 4] = self.rest.get(4..8)?.try_into().ok()?;
        let (header, size) = match size {
            1 => (
                16,
                usize::try_from(u64::from_be_bytes(self.rest.get(8..16)?.try_into().ok()?)).ok()?,
            ),
            // A box that runs to the end of the file cannot be known complete.
            0 => return None,
            size => (8, usize::try_from(size).ok()?),
        };
        if size < header {
            return None;
        }
        let body = self.rest.get(header..size)?;
        self.rest = &self.rest[size..];

        Some((kind, body))
    }
}

fn child<'a>(body: &'a [u8], kind: &[u8; 4]) -> Option<&'a [u8]> {
    Boxes::new(body)
        .find(|(found, _)| found == kind)
        .map(|(_, body)| body)
}

// Width and height close every track header version, as 16.16 fixed point.
fn picture_size(tkhd: &[u8]) -> Option<(u32, u32)> {
    let end = tkhd.len();
    let width = u32::from_be_bytes(tkhd.get(end.checked_sub(8)?..end - 4)?.try_into().ok()?);
    let height = u32::from_be_bytes(tkhd.get(end - 4..end)?.try_into().ok()?);
    let size = (width >> 16, height >> 16);

    (size.0 > 0 && size.1 > 0).then_some(size)
}

fn movie_duration(moov: &[u8], mvex: &[u8]) -> Option<u64> {
    let mvhd = child(moov, b"mvhd")?;
    let (timescale, duration) = match *mvhd.first()? {
        0 => (read_u32(mvhd, 12)?, u64::from(read_u32(mvhd, 16)?)),
        1 => (read_u32(mvhd, 20)?, read_u64(mvhd, 24)?),
        _ => return None,
    };
    let fragments = child(mvex, b"mehd").and_then(|mehd| match *mehd.first()? {
        0 => read_u32(mehd, 4).map(u64::from),
        1 => read_u64(mehd, 4),
        _ => None,
    });

    millis(
        fragments.filter(|value| *value > 0).unwrap_or(duration),
        timescale,
    )
}

fn index_duration(sidx: &[u8]) -> Option<u64> {
    let version = *sidx.first()?;
    let timescale = read_u32(sidx, 8)?;
    let references_at = if version == 0 { 20 } else { 28 };
    let count = u16::from_be_bytes(
        sidx.get(references_at + 2..references_at + 4)?
            .try_into()
            .ok()?,
    );

    let mut total = 0_u64;
    for index in 0..usize::from(count) {
        let reference = references_at + 4 + index * 12;
        total = total.checked_add(u64::from(read_u32(sidx, reference + 4)?))?;
    }

    millis(total, timescale)
}

fn millis(duration: u64, timescale: u32) -> Option<u64> {
    if duration == 0 || timescale == 0 {
        return None;
    }

    Some(u64::try_from(u128::from(duration) * 1000 / u128::from(timescale)).unwrap_or(u64::MAX))
}

fn read_u32(body: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes(body.get(at..at + 4)?.try_into().ok()?))
}

fn read_u64(body: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_be_bytes(body.get(at..at + 8)?.try_into().ok()?))
}

#[cfg(test)]
mod tests {
    use super::fragmented_tracks;

    fn boxed(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut out = u32::try_from(body.len() + 8)
            .expect("test box fits")
            .to_be_bytes()
            .to_vec();
        out.extend_from_slice(kind);
        out.extend_from_slice(body);
        out
    }

    fn concat(parts: &[Vec<u8>]) -> Vec<u8> {
        parts.concat()
    }

    fn track(handler: &[u8; 4], width: u32, height: u32) -> Vec<u8> {
        let mut tkhd = vec![0; 76];
        tkhd.extend_from_slice(&(width << 16).to_be_bytes());
        tkhd.extend_from_slice(&(height << 16).to_be_bytes());
        let mut hdlr = vec![0; 8];
        hdlr.extend_from_slice(handler);
        hdlr.extend_from_slice(&[0; 13]);

        boxed(
            b"trak",
            &concat(&[
                boxed(b"tkhd", &tkhd),
                boxed(b"mdia", &boxed(b"hdlr", &hdlr)),
            ]),
        )
    }

    fn mvhd(timescale: u32, duration: u32) -> Vec<u8> {
        let mut body = vec![0; 12];
        body.extend_from_slice(&timescale.to_be_bytes());
        body.extend_from_slice(&duration.to_be_bytes());
        body.extend_from_slice(&[0; 80]);
        boxed(b"mvhd", &body)
    }

    fn sidx(timescale: u32, durations: &[u32]) -> Vec<u8> {
        let mut body = vec![0; 8];
        body.extend_from_slice(&timescale.to_be_bytes());
        body.extend_from_slice(&[0; 8]);
        body.extend_from_slice(&[0, 0]);
        body.extend_from_slice(&u16::try_from(durations.len()).expect("few").to_be_bytes());
        for duration in durations {
            body.extend_from_slice(&[0; 4]);
            body.extend_from_slice(&duration.to_be_bytes());
            body.extend_from_slice(&[0; 4]);
        }
        boxed(b"sidx", &body)
    }

    fn file(tracks: &[Vec<u8>], fragmented: bool, tail: &[Vec<u8>]) -> Vec<u8> {
        let mut moov = vec![mvhd(1000, 0)];
        moov.extend_from_slice(tracks);
        if fragmented {
            moov.push(boxed(b"mvex", &boxed(b"trex", &[0; 24])));
        }
        let mut parts = vec![
            boxed(b"ftyp", b"dash\0\0\0\0iso6"),
            boxed(b"moov", &moov.concat()),
        ];
        parts.extend_from_slice(tail);
        parts.concat()
    }

    #[test]
    fn a_video_only_fragment_names_its_picture_and_index_duration() {
        let head = file(
            &[track(b"vide", 720, 1280)],
            true,
            &[sidx(90_000, &[450_000, 450_000]), boxed(b"moof", &[0; 16])],
        );
        let tracks = fragmented_tracks(&head).expect("fragmented video is read");

        assert!(tracks.is_single_track());
        assert!(tracks.has_video() && !tracks.has_audio());
        assert_eq!(tracks.video_size(), Some((720, 1280)));
        assert_eq!(tracks.duration_millis(), Some(10_000));
    }

    #[test]
    fn an_audio_only_fragment_is_one_track() {
        let head = file(&[track(b"soun", 0, 0)], true, &[sidx(44_100, &[441_000])]);
        let tracks = fragmented_tracks(&head).expect("fragmented audio is read");

        assert!(tracks.is_single_track());
        assert!(tracks.has_audio() && !tracks.has_video());
        assert_eq!(tracks.duration_millis(), Some(10_000));
    }

    #[test]
    fn a_muxed_fragment_is_not_single_track() {
        let head = file(&[track(b"vide", 640, 360), track(b"soun", 0, 0)], true, &[]);

        assert!(!fragmented_tracks(&head).expect("read").is_single_track());
    }

    #[test]
    fn plain_or_truncated_files_are_not_fragments() {
        let plain = file(&[track(b"vide", 640, 360)], false, &[]);
        assert_eq!(fragmented_tracks(&plain), None);

        let whole = file(&[track(b"vide", 640, 360)], true, &[]);
        assert_eq!(fragmented_tracks(&whole[..whole.len() - 1]), None);
        assert_eq!(fragmented_tracks(b"not an mp4 at all"), None);
    }
}
