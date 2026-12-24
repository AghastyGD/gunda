use std::time::Duration;

use gunda_capture::test_client::TestClient;
use gunda_capture::{endpoint_path, load_token, token_path};
use gunda_ipc::{
    CaptureTrackChoice, ClientMessage, Command, Connection, NativePath, QueueMove, ServerMessage,
    Snapshot, connect, read_endpoint,
};
use tempfile::tempdir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::time::timeout;

#[tokio::test(flavor = "multi_thread")]
async fn capture_continues_while_no_client_is_connected() {
    let directory = tempdir().unwrap();
    let (address, server) = file_server(b"hello").await;
    let daemon = tokio::spawn(gundad::run(directory.path().to_path_buf()));
    let endpoint = wait_for_endpoint(directory.path()).await;
    let token = load_token(&directory.path().join("gundad-token"))
        .unwrap()
        .unwrap();
    let (client, initial) = connect(&endpoint, token.as_str()).await.unwrap();
    let capture = initial.capture.expect("capture starts with the daemon");
    let published_endpoint = std::fs::read_to_string(endpoint_path(directory.path())).unwrap();
    let published_token = load_token(&token_path(directory.path())).unwrap().unwrap();
    assert_eq!(published_endpoint.trim(), capture.endpoint);
    assert_eq!(published_token.as_str(), capture.token);
    drop(client);

    let mut extension = TestClient::connect(capture_address(&capture.endpoint), "/capture", None)
        .await
        .0;
    extension
        .send(&format!(
            r#"{{"kind":"hello","version":3,"token":"{}","agent":"gundad-test"}}"#,
            capture.token
        ))
        .await;
    assert!(
        extension
            .receive()
            .await
            .unwrap()
            .contains(r#""kind":"ready""#)
    );
    extension
        .send(&format!(
            r#"{{"kind":"candidate","url":"http://{address}/file.bin","content_type":"video/mp4","page_url":"https://example.test/watch","page_title":"A movie"}}"#
        ))
        .await;
    assert!(
        extension
            .receive()
            .await
            .unwrap()
            .contains(r#""kind":"accepted""#)
    );

    let (mut client, _initial) = connect(&endpoint, token.as_str()).await.unwrap();
    let captured = wait_for_capture(&mut client).await;
    let capture = &captured.captures[0];

    assert_eq!(capture.kind, "File");
    assert_eq!(capture.page_title.as_deref(), Some("A movie"));

    client
        .send(&ClientMessage::Command {
            command: Command::DownloadCapture {
                id: capture.id,
                directory: NativePath::from_path(directory.path()).unwrap(),
                track: None,
            },
        })
        .await
        .unwrap();

    let completed = wait_for_completed(&mut client).await;
    let job = completed
        .jobs
        .iter()
        .find(|job| job.state == "completed")
        .unwrap();
    let output = job.output.as_ref().unwrap().to_path().unwrap();

    assert_eq!(job.origin, "Browser");
    assert_eq!(
        output.file_name().and_then(|name| name.to_str()),
        Some("A movie.mp4")
    );
    server.await.unwrap();
    daemon.abort();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_capture_is_still_listed_after_the_daemon_restarts() {
    let directory = tempdir().unwrap();
    let daemon = tokio::spawn(gundad::run_with(
        directory.path().to_path_buf(),
        gundad::CredentialKeyring::Disabled,
    ));
    let endpoint = wait_for_endpoint(directory.path()).await;
    let token = load_token(&directory.path().join("gundad-token"))
        .unwrap()
        .unwrap();
    let (mut client, initial) = connect(&endpoint, token.as_str()).await.unwrap();
    let capture = initial.capture.expect("capture starts with the daemon");
    let mut extension = TestClient::connect(capture_address(&capture.endpoint), "/capture", None)
        .await
        .0;
    extension
        .send(&format!(
            r#"{{"kind":"hello","version":3,"token":"{}","agent":"gundad-test"}}"#,
            capture.token
        ))
        .await;
    assert!(
        extension
            .receive()
            .await
            .unwrap()
            .contains(r#""kind":"ready""#)
    );
    extension
        .send(
            r#"{"kind":"candidate","url":"https://cdn.example.test/movie.mp4","content_type":"video/mp4","page_url":"https://example.test/watch","page_title":"A movie"}"#,
        )
        .await;
    let before = wait_for_capture(&mut client).await.captures[0].clone();
    drop(client);
    daemon.abort();
    let _ = daemon.await;
    std::fs::remove_file(directory.path().join("gundad.endpoint")).unwrap();

    let daemon = tokio::spawn(gundad::run_with(
        directory.path().to_path_buf(),
        gundad::CredentialKeyring::Disabled,
    ));
    let endpoint = wait_for_endpoint(directory.path()).await;
    let (_client, initial) = connect(&endpoint, token.as_str()).await.unwrap();
    let after = &initial.captures[0];

    assert_eq!(after.id, before.id);
    assert_eq!(after.url, "https://cdn.example.test/movie.mp4");
    assert_eq!(after.page_title.as_deref(), Some("A movie"));
    daemon.abort();
}

#[tokio::test(flavor = "multi_thread")]
async fn daemon_downloads_a_generic_file_with_its_suggested_name() {
    let directory = tempdir().unwrap();
    let (address, server) = typed_file_server(b"%PDF-1.7\nreport", "application/pdf").await;
    let daemon = tokio::spawn(gundad::run(directory.path().to_path_buf()));
    let endpoint = wait_for_endpoint(directory.path()).await;
    let token = load_token(&directory.path().join("gundad-token"))
        .unwrap()
        .unwrap();
    let (mut client, initial) = connect(&endpoint, token.as_str()).await.unwrap();
    let capture = initial.capture.expect("capture starts with the daemon");
    let mut extension = TestClient::connect(capture_address(&capture.endpoint), "/capture", None)
        .await
        .0;
    extension
        .send(&format!(
            r#"{{"kind":"hello","version":3,"token":"{}","agent":"gundad-test"}}"#,
            capture.token
        ))
        .await;
    assert!(
        extension
            .receive()
            .await
            .unwrap()
            .contains(r#""kind":"ready""#)
    );
    extension
        .send(&format!(
            r#"{{"kind":"candidate","url":"http://{address}/download","content_type":"application/pdf","page_url":"https://example.test/files","page_title":"Files","filename":"Quarterly report.pdf"}}"#
        ))
        .await;
    assert!(
        extension
            .receive()
            .await
            .unwrap()
            .contains(r#""kind":"accepted""#)
    );

    let captured = wait_for_capture(&mut client).await;
    let capture = &captured.captures[0];

    assert_eq!(capture.kind, "File");
    assert_eq!(capture.filename.as_deref(), Some("Quarterly report.pdf"));
    assert_eq!(capture.page_title.as_deref(), Some("Files"));

    client
        .send(&ClientMessage::Command {
            command: Command::DownloadCapture {
                id: capture.id,
                directory: NativePath::from_path(directory.path()).unwrap(),
                track: None,
            },
        })
        .await
        .unwrap();

    let completed = wait_for_completed(&mut client).await;
    let job = completed
        .jobs
        .iter()
        .find(|job| job.state == "completed")
        .unwrap();
    let output = job.output.as_ref().unwrap().to_path().unwrap();

    assert_eq!(job.origin, "Browser");
    assert_eq!(
        output.file_name().and_then(|name| name.to_str()),
        Some("Quarterly report.pdf")
    );
    assert_eq!(std::fs::read(&output).unwrap(), b"%PDF-1.7\nreport");
    server.await.unwrap();
    daemon.abort();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_browser_download_is_queued_and_named_by_the_browser() {
    let directory = tempdir().unwrap();
    let (address, server) = typed_file_server(b"%PDF-1.7\nbrowser", "application/pdf").await;
    let daemon = tokio::spawn(gundad::run(directory.path().to_path_buf()));
    let endpoint = wait_for_endpoint(directory.path()).await;
    let token = load_token(&directory.path().join("gundad-token"))
        .unwrap()
        .unwrap();
    let (mut client, initial) = connect(&endpoint, token.as_str()).await.unwrap();
    let capture = initial.capture.expect("capture starts with the daemon");
    let mut extension = TestClient::connect(capture_address(&capture.endpoint), "/capture", None)
        .await
        .0;
    extension
        .send(&format!(
            r#"{{"kind":"hello","version":3,"token":"{}","agent":"gundad-test"}}"#,
            capture.token
        ))
        .await;
    assert!(
        extension
            .receive()
            .await
            .unwrap()
            .contains(r#""kind":"ready""#)
    );
    extension
        .send(
            &serde_json::json!({
                "kind": "download_browser",
                "url": format!("http://{address}/download"),
                "content_type": "application/pdf",
                "page_url": "https://example.test/files",
                "page_title": "Files",
                "filename": "Browser report.pdf",
                "directory": directory.path().display().to_string(),
            })
            .to_string(),
        )
        .await;
    assert!(
        extension
            .receive()
            .await
            .unwrap()
            .contains(r#""kind":"download_queued""#)
    );

    let completed = wait_for_completed(&mut client).await;
    let job = completed
        .jobs
        .iter()
        .find(|job| job.state == "completed")
        .unwrap();
    let output = job.output.as_ref().unwrap().to_path().unwrap();

    assert_eq!(job.origin, "Browser");
    assert_eq!(
        output.file_name().and_then(|name| name.to_str()),
        Some("Browser report.pdf")
    );
    assert_eq!(std::fs::read(&output).unwrap(), b"%PDF-1.7\nbrowser");
    server.await.unwrap();
    daemon.abort();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_browser_download_repeats_the_session_the_browser_sent() {
    let directory = tempdir().unwrap();
    let (address, server) = session_file_server(b"members only", "session=abc").await;
    let daemon = tokio::spawn(gundad::run_with(
        directory.path().to_path_buf(),
        gundad::CredentialKeyring::Disabled,
    ));
    let endpoint = wait_for_endpoint(directory.path()).await;
    let token = load_token(&directory.path().join("gundad-token"))
        .unwrap()
        .unwrap();
    let (mut client, initial) = connect(&endpoint, token.as_str()).await.unwrap();
    let capture = initial.capture.expect("capture starts with the daemon");
    let mut extension = TestClient::connect(capture_address(&capture.endpoint), "/capture", None)
        .await
        .0;
    extension
        .send(&format!(
            r#"{{"kind":"hello","version":3,"token":"{}","agent":"gundad-test"}}"#,
            capture.token
        ))
        .await;
    assert!(
        extension
            .receive()
            .await
            .unwrap()
            .contains(r#""kind":"ready""#)
    );
    extension
        .send(
            &serde_json::json!({
                "kind": "download_browser",
                "url": format!("http://{address}/private"),
                "page_url": format!("http://{address}/files"),
                "filename": "private.txt",
                "directory": directory.path().display().to_string(),
                "headers": [
                    { "name": "Cookie", "value": "session=abc" },
                    { "name": "Referer", "value": format!("http://{address}/files") },
                    { "name": "Accept-Language", "value": "en" }
                ],
            })
            .to_string(),
        )
        .await;
    assert!(
        extension
            .receive()
            .await
            .unwrap()
            .contains(r#""kind":"download_queued""#)
    );

    let completed = wait_for_completed(&mut client).await;
    let job = completed
        .jobs
        .iter()
        .find(|job| job.state == "completed")
        .unwrap();
    let output = job.output.as_ref().unwrap().to_path().unwrap();
    assert_eq!(std::fs::read(&output).unwrap(), b"members only");

    let request = server.await.unwrap().to_ascii_lowercase();
    assert!(request.contains("referer: http://"));
    assert!(!request.contains("accept-language"));
    daemon.abort();
}

#[tokio::test(flavor = "multi_thread")]
async fn daemon_inspects_the_qualities_of_a_capture() {
    const MASTER: &str = "#EXTM3U\n\
#EXT-X-STREAM-INF:BANDWIDTH=1000000,RESOLUTION=640x360\n\
low.m3u8\n";
    let directory = tempdir().unwrap();
    let (base, server) = playlist_server(MASTER).await;
    let daemon = tokio::spawn(gundad::run(directory.path().to_path_buf()));
    let endpoint = wait_for_endpoint(directory.path()).await;
    let token = load_token(&directory.path().join("gundad-token"))
        .unwrap()
        .unwrap();
    let (mut client, initial) = connect(&endpoint, token.as_str()).await.unwrap();
    let capture = initial.capture.expect("capture starts with the daemon");
    let mut extension = TestClient::connect(capture_address(&capture.endpoint), "/capture", None)
        .await
        .0;
    extension
        .send(&format!(
            r#"{{"kind":"hello","version":3,"token":"{}","agent":"gundad-test"}}"#,
            capture.token
        ))
        .await;
    assert!(
        extension
            .receive()
            .await
            .unwrap()
            .contains(r#""kind":"ready""#)
    );
    extension
        .send(&format!(
            r#"{{"kind":"candidate","url":"{}","content_type":"application/vnd.apple.mpegurl","page_url":"https://example.test/watch","page_title":"A presentation"}}"#,
            base.join("master.m3u8").unwrap()
        ))
        .await;
    assert!(
        extension
            .receive()
            .await
            .unwrap()
            .contains(r#""kind":"accepted""#)
    );

    let captured = wait_for_capture(&mut client).await;
    client
        .send(&ClientMessage::Command {
            command: Command::InspectCapture {
                id: captured.captures[0].id,
            },
        })
        .await
        .unwrap();

    let inspected = wait_for_tracks(&mut client).await;
    let tracks = inspected.capture_tracks.unwrap();

    assert_eq!(tracks.problem, None);
    assert_eq!(tracks.tracks.len(), 1);
    assert!(tracks.tracks[0].label.contains("640x360"));
    assert!(tracks.tracks[0].details.starts_with("Video · "));

    server.await.unwrap();
    daemon.abort();
}

#[tokio::test(flavor = "multi_thread")]
async fn every_quality_a_player_switched_through_stays_selectable() {
    let directory = tempdir().unwrap();
    let low = media_server(vec![(
        "/master.m3u8",
        b"#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=800000,RESOLUTION=640x360\nindex.m3u8\n".to_vec(),
    )])
    .await;
    let high = media_server(vec![(
        "/master.m3u8",
        b"#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=4000000,RESOLUTION=1920x1080\nindex.m3u8\n".to_vec(),
    )])
    .await;
    let daemon = tokio::spawn(gundad::run(directory.path().to_path_buf()));
    let endpoint = wait_for_endpoint(directory.path()).await;
    let token = load_token(&directory.path().join("gundad-token"))
        .unwrap()
        .unwrap();
    let (mut client, initial) = connect(&endpoint, token.as_str()).await.unwrap();
    let capture = initial.capture.expect("capture starts with the daemon");
    let mut extension = TestClient::connect(capture_address(&capture.endpoint), "/capture", None)
        .await
        .0;
    extension
        .send(&format!(
            r#"{{"kind":"hello","version":3,"token":"{}","agent":"gundad-test"}}"#,
            capture.token
        ))
        .await;
    extension.receive().await.unwrap();
    // The player switches to 1080p and back to 360p.
    for address in [low, high, low] {
        extension
            .send(&format!(
                r#"{{"kind":"candidate","url":"http://{address}/master.m3u8","content_type":"application/vnd.apple.mpegurl","page_url":"https://example.test/watch","page_title":"A player video"}}"#
            ))
            .await;
        let reply = extension.receive().await.unwrap();
        assert!(reply.contains(r#""kind":"accepted""#) || reply.contains(r#""kind":"duplicate""#));
    }
    wait_for_capture(&mut client).await;

    extension
        .send(r#"{"kind":"list_formats","page_url":"https://example.test/watch"}"#)
        .await;
    let listed: serde_json::Value =
        serde_json::from_str(&extension.receive().await.unwrap()).unwrap();
    let formats = listed["formats"].as_array().expect("formats are listed");
    let labels: Vec<&str> = formats
        .iter()
        .filter_map(|format| format["label"].as_str())
        .collect();

    assert_eq!(formats.len(), 2);
    assert!(labels[0].contains("1920x1080"));
    assert!(labels[1].contains("640x360"));

    let other = formats
        .iter()
        .filter_map(|format| format["format"].as_str())
        .find(|format| format.starts_with("capture:"))
        .expect("the other playlist is offered through its capture");
    let download = serde_json::json!({
        "kind": "download_page",
        "page_url": "https://example.test/watch",
        "capture_id": listed["capture_id"],
        "format": other,
        "directory": directory.path().to_string_lossy(),
    });
    extension.send(&download.to_string()).await;
    assert!(
        extension
            .receive()
            .await
            .unwrap()
            .contains(r#""kind":"download_queued""#)
    );
    let queued = wait_for(&mut client, |snapshot| !snapshot.jobs.is_empty()).await;

    assert_eq!(queued.jobs[0].source, format!("http://{low}"));
    daemon.abort();
}

#[tokio::test(flavor = "multi_thread")]
async fn daemon_downloads_a_selected_progressive_source_variant() {
    let directory = tempdir().unwrap();
    let (address, server) = file_server(b"high quality video").await;
    let daemon = tokio::spawn(gundad::run(directory.path().to_path_buf()));
    let endpoint = wait_for_endpoint(directory.path()).await;
    let token = load_token(&directory.path().join("gundad-token"))
        .unwrap()
        .unwrap();
    let (mut client, initial) = connect(&endpoint, token.as_str()).await.unwrap();
    let capture = initial.capture.expect("capture starts with the daemon");
    let mut extension = TestClient::connect(capture_address(&capture.endpoint), "/capture", None)
        .await
        .0;
    extension
        .send(&format!(
            r#"{{"kind":"hello","version":3,"token":"{}","agent":"gundad-test"}}"#,
            capture.token
        ))
        .await;
    extension.receive().await.unwrap();

    let source = format!(
        r#"{{"kind":"source","source_url":"https://www.instagram.com/api/graphql","page_url":"https://www.instagram.com/reels/example/","page_title":"A reel","document":{{"media":{{"pk":"7","video_versions":[{{"url":"https://cdn.example/low.mp4","width":640,"height":360}},{{"url":"http://{address}/high.mp4","width":1080,"height":1920}}]}}}}}}"#
    );
    extension.send(&source).await;
    assert!(
        extension
            .receive()
            .await
            .unwrap()
            .contains(r#""kind":"recorded""#)
    );

    let captured = wait_for_capture(&mut client).await;
    let capture = &captured.captures[0];
    assert!(capture.selectable);

    extension
        .send(r#"{"kind":"list_formats","page_url":"https://www.instagram.com/reels/example/"}"#)
        .await;
    let formats = extension.receive().await.unwrap();
    assert!(formats.contains(r#""kind":"page_formats""#));
    assert!(formats.contains(r#"variant:1"#));
    assert!(formats.contains(r#"1080x1920"#));

    client
        .send(&ClientMessage::Command {
            command: Command::InspectCapture { id: capture.id },
        })
        .await
        .unwrap();
    let inspected = wait_for_tracks(&mut client).await;
    let tracks = inspected.capture_tracks.unwrap().tracks;
    assert_eq!(tracks.len(), 2);
    assert_eq!(tracks[0].label, "1080x1920");
    let selected = tracks[0].clone();

    client
        .send(&ClientMessage::Command {
            command: Command::DownloadCapture {
                id: capture.id,
                directory: NativePath::from_path(directory.path()).unwrap(),
                track: Some(CaptureTrackChoice {
                    url: selected.url,
                    filename: selected.filename,
                    selection: selected.selection,
                }),
            },
        })
        .await
        .unwrap();

    let completed = wait_for_completed(&mut client).await;
    let job = completed
        .jobs
        .iter()
        .find(|job| job.state == "completed")
        .unwrap();
    let output = job.output.as_ref().unwrap().to_path().unwrap();
    assert_eq!(
        output.file_name().and_then(|name| name.to_str()),
        Some("A reel.mp4")
    );

    server.await.unwrap();
    daemon.abort();
}

#[tokio::test(flavor = "multi_thread")]
async fn player_button_starts_a_named_download_and_reports_its_status() {
    let directory = tempdir().unwrap();
    let (address, server) = file_server(b"from the player button").await;
    let daemon = tokio::spawn(gundad::run(directory.path().to_path_buf()));
    let endpoint = wait_for_endpoint(directory.path()).await;
    let token = load_token(&directory.path().join("gundad-token"))
        .unwrap()
        .unwrap();
    let (mut client, initial) = connect(&endpoint, token.as_str()).await.unwrap();
    let capture = initial.capture.expect("capture starts with the daemon");
    let mut extension = TestClient::connect(capture_address(&capture.endpoint), "/capture", None)
        .await
        .0;
    extension
        .send(&format!(
            r#"{{"kind":"hello","version":3,"token":"{}","agent":"gundad-test"}}"#,
            capture.token
        ))
        .await;
    extension.receive().await.unwrap();
    extension
        .send(&format!(
            r#"{{"kind":"candidate","url":"http://{address}/player.mp4","content_type":"video/mp4","page_url":"https://example.test/watch","page_title":"A player video"}}"#
        ))
        .await;
    assert!(
        extension
            .receive()
            .await
            .unwrap()
            .contains(r#""kind":"accepted""#)
    );

    wait_for_capture(&mut client).await;
    extension
        .send(r#"{"kind":"list_formats","page_url":"https://example.test/watch"}"#)
        .await;
    let formats = extension.receive().await.unwrap();
    let capture_id = formats
        .split(r#""capture_id":"#)
        .nth(1)
        .and_then(|value| value.split([',', '}']).next())
        .and_then(|value| value.parse::<u64>().ok())
        .expect("the formats response names the capture");
    let download = serde_json::json!({
        "kind": "download_page",
        "page_url": "https://example.test/watch",
        "capture_id": capture_id,
        "directory": directory.path().to_string_lossy(),
        "filename": "Chosen name.mp4",
    });
    extension.send(&download.to_string()).await;
    let queued = extension.receive().await.unwrap();
    assert!(queued.contains(r#""kind":"download_queued""#));
    let download_id = queued
        .split(r#""id":"#)
        .nth(1)
        .and_then(|value| value.trim_end_matches('}').parse::<u64>().ok())
        .expect("the queued response names the download");
    extension
        .send(&format!(
            r#"{{"kind":"download_status","id":{download_id}}}"#
        ))
        .await;
    let status = extension.receive().await.unwrap();
    assert!(status.contains(r#""kind":"download_status""#));
    assert!(status.contains(r#""name":"Chosen name.mp4""#));

    let completed = wait_for_completed(&mut client).await;
    let output = completed
        .jobs
        .iter()
        .find(|job| job.state == "completed")
        .and_then(|job| job.output.as_ref())
        .expect("the player download is published")
        .to_path()
        .unwrap();

    assert_eq!(std::fs::read(output).unwrap(), b"from the player button");
    server.await.unwrap();
    daemon.abort();
}

#[tokio::test(flavor = "multi_thread")]
async fn pieces_of_a_picture_file_and_a_sound_file_download_as_one_video() {
    let directory = tempdir().unwrap();
    let video = [fragmented_track(b"vide"), fragment(&[0xa1; 6])].concat();
    let audio = [fragmented_track(b"soun"), fragment(&[0xb1; 6])].concat();
    let address = media_server(vec![("/clip/v.mp4", video), ("/clip/a.mp4", audio)]).await;
    let daemon = tokio::spawn(gundad::run(directory.path().to_path_buf()));
    let endpoint = wait_for_endpoint(directory.path()).await;
    let token = load_token(&directory.path().join("gundad-token"))
        .unwrap()
        .unwrap();
    let (mut client, initial) = connect(&endpoint, token.as_str()).await.unwrap();
    let capture = initial.capture.expect("capture starts with the daemon");
    let mut extension = TestClient::connect(capture_address(&capture.endpoint), "/capture", None)
        .await
        .0;
    extension
        .send(&format!(
            r#"{{"kind":"hello","version":3,"token":"{}","agent":"gundad-test"}}"#,
            capture.token
        ))
        .await;
    extension.receive().await.unwrap();
    // A player that fetches each track in byte pieces, both typed as video.
    for path in ["/clip/v.mp4", "/clip/a.mp4"] {
        extension
            .send(&format!(
                r#"{{"kind":"candidate","url":"http://{address}{path}?bytestart=0&byteend=99","content_type":"video/mp4","page_url":"https://example.test/post","page_title":"A split video"}}"#
            ))
            .await;
        assert!(
            extension
                .receive()
                .await
                .unwrap()
                .contains(r#""kind":"accepted""#)
        );
    }

    wait_for_capture(&mut client).await;
    extension
        .send(r#"{"kind":"list_formats","page_url":"https://example.test/post"}"#)
        .await;
    let formats: serde_json::Value =
        serde_json::from_str(&extension.receive().await.unwrap()).unwrap();
    let offered = formats["formats"].as_array().expect("formats are listed");
    assert_eq!(offered.len(), 1);
    assert_eq!(offered[0]["label"], "720p");
    let format = offered[0]["format"].as_str().unwrap();
    assert!(format.starts_with("tracks:"));

    let download = serde_json::json!({
        "kind": "download_page",
        "page_url": "https://example.test/post",
        "capture_id": formats["capture_id"],
        "format": format,
        "directory": directory.path().to_string_lossy(),
    });
    extension.send(&download.to_string()).await;
    assert!(
        extension
            .receive()
            .await
            .unwrap()
            .contains(r#""kind":"download_queued""#)
    );

    let completed = wait_for_completed(&mut client).await;
    let output = completed
        .jobs
        .iter()
        .find(|job| job.state == "completed")
        .and_then(|job| job.output.as_ref())
        .expect("the video is published")
        .to_path()
        .unwrap();
    let bytes = std::fs::read(output).unwrap();
    let contains = |needle: &[u8]| bytes.windows(needle.len()).any(|window| window == needle);
    assert!(contains(&[0xa1; 6]));
    assert!(contains(&[0xb1; 6]));
    assert!(contains(b"soun"));
    daemon.abort();
}

#[tokio::test(flavor = "multi_thread")]
async fn connected_clients_share_a_job_and_disconnect_does_not_cancel_it() {
    let directory = tempdir().unwrap();
    let (address, server) = slow_server().await;
    let daemon = tokio::spawn(gundad::run(directory.path().to_path_buf()));
    let endpoint = wait_for_endpoint(directory.path()).await;
    let token = load_token(&directory.path().join("gundad-token"))
        .unwrap()
        .unwrap();
    let (mut first, _initial) = connect(&endpoint, token.as_str()).await.unwrap();
    let (mut second, _initial) = connect(&endpoint, token.as_str()).await.unwrap();

    first
        .send(&ClientMessage::Command {
            command: Command::Create {
                url: format!("http://{address}/slow.bin"),
                directory: NativePath::from_path(directory.path()).unwrap(),
                preferred_filename: Some("slow.bin".into()),
                selection: None,
                page_url: None,
                page_title: None,
                engine: Some("http".into()),
            },
        })
        .await
        .unwrap();

    let first_snapshot = wait_for_state(&mut first, "downloading").await;
    let second_snapshot = wait_for_state(&mut second, "downloading").await;
    let first_job = first_snapshot
        .jobs
        .iter()
        .find(|job| job.state == "downloading")
        .unwrap();
    let second_job = second_snapshot
        .jobs
        .iter()
        .find(|job| job.id == first_job.id)
        .unwrap();

    assert_eq!(second_job.state, "downloading");
    assert!(first_snapshot.active.contains(&first_job.id));
    assert!(second_snapshot.active.contains(&first_job.id));

    drop(first);

    let completed = wait_for_completed(&mut second).await;
    assert!(completed.jobs.iter().any(|job| job.id == first_job.id));

    server.await.unwrap();
    daemon.abort();
}

#[tokio::test(flavor = "multi_thread")]
async fn daemon_accepts_a_job_and_reports_completion() {
    let directory = tempdir().unwrap();
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut head = Vec::new();
        let mut byte = [0_u8; 1];
        while !head.ends_with(b"\r\n\r\n") {
            socket.read_exact(&mut byte).await.unwrap();
            head.push(byte[0]);
        }
        socket
            .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 5\r\nconnection: close\r\n\r\nhello")
            .await
            .unwrap();
    });

    let daemon = tokio::spawn(gundad::run(directory.path().to_path_buf()));
    let endpoint = wait_for_endpoint(directory.path()).await;
    let token = load_token(&directory.path().join("gundad-token"))
        .unwrap()
        .unwrap();
    let (mut connection, _initial) = connect(&endpoint, token.as_str()).await.unwrap();
    connection
        .send(&ClientMessage::Command {
            command: Command::Create {
                url: format!("http://{address}/file.bin"),
                directory: NativePath::from_path(directory.path()).unwrap(),
                preferred_filename: Some("file.bin".into()),
                selection: None,
                page_url: None,
                page_title: None,
                engine: Some("http".into()),
            },
        })
        .await
        .unwrap();

    let completed = wait_for_completed(&mut connection).await;
    assert!(completed.jobs.iter().any(|job| job.state == "completed"));

    server.await.unwrap();
    daemon.abort();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_download_moved_to_the_top_starts_next_and_the_limit_is_kept() {
    let directory = tempdir().unwrap();
    let (address, mut requests) = recording_server().await;
    let daemon = tokio::spawn(gundad::run(directory.path().to_path_buf()));
    let endpoint = wait_for_endpoint(directory.path()).await;
    let token = load_token(&directory.path().join("gundad-token"))
        .unwrap()
        .unwrap();
    let (mut connection, initial) = connect(&endpoint, token.as_str()).await.unwrap();
    assert_eq!(initial.download_limit, 3);
    let command = |command| ClientMessage::Command { command };
    connection
        .send(&command(Command::SetDownloadLimit { limit: 1 }))
        .await
        .unwrap();
    for name in ["hold", "second", "third"] {
        connection
            .send(&command(Command::Create {
                url: format!("http://{address}/{name}"),
                directory: NativePath::from_path(directory.path()).unwrap(),
                preferred_filename: Some(format!("{name}.bin")),
                selection: None,
                page_url: None,
                page_title: None,
                engine: Some("http".into()),
            }))
            .await
            .unwrap();
    }
    let place = |snapshot: &Snapshot, name: &str| {
        snapshot
            .jobs
            .iter()
            .find(|job| job.name == format!("{name}.bin"))
            .and_then(|job| job.queue_position)
    };
    let queued = wait_for(&mut connection, |snapshot| {
        place(snapshot, "third").is_some()
    })
    .await;
    assert_eq!(place(&queued, "second"), Some(1));
    assert_eq!(place(&queued, "third"), Some(2));
    assert_eq!(requests.recv().await.as_deref(), Some("/hold"));

    let id = |snapshot: &Snapshot, name: &str| {
        snapshot
            .jobs
            .iter()
            .find(|job| job.name == format!("{name}.bin"))
            .unwrap()
            .id
    };
    connection
        .send(&command(Command::MoveInQueue {
            id: id(&queued, "third"),
            to: QueueMove::Top,
        }))
        .await
        .unwrap();
    let moved = wait_for(&mut connection, |snapshot| {
        place(snapshot, "third") == Some(1)
    })
    .await;
    assert_eq!(place(&moved, "second"), Some(2));
    connection
        .send(&command(Command::Cancel {
            id: id(&moved, "hold"),
        }))
        .await
        .unwrap();

    let mut order = Vec::new();
    while order.len() < 2 {
        let path = timeout(Duration::from_secs(5), requests.recv())
            .await
            .expect("both waiting downloads must start")
            .unwrap();
        if path != "/hold" && !order.contains(&path) {
            order.push(path);
        }
    }
    assert_eq!(order, ["/third", "/second"]);
    drop(connection);
    daemon.abort();
    let _ = daemon.await;
    std::fs::remove_file(directory.path().join("gundad.endpoint")).unwrap();

    let daemon = tokio::spawn(gundad::run(directory.path().to_path_buf()));
    let endpoint = wait_for_endpoint(directory.path()).await;
    let (_connection, initial) = connect(&endpoint, token.as_str()).await.unwrap();
    assert_eq!(initial.download_limit, 1);
    daemon.abort();
}

#[tokio::test(flavor = "multi_thread")]
async fn daemon_rejects_a_client_with_the_wrong_token() {
    let directory = tempdir().unwrap();
    let daemon = tokio::spawn(gundad::run(directory.path().to_path_buf()));
    let endpoint = wait_for_endpoint(directory.path()).await;

    let error = match connect(&endpoint, &"0".repeat(64)).await {
        Ok(_) => panic!("the daemon must reject the wrong token"),
        Err(error) => error,
    };

    assert_eq!(error, gunda_ipc::IpcError::Unauthorized);
    daemon.abort();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_window_opened_twice_raises_the_first_and_is_freed_on_disconnect() {
    let directory = tempdir().unwrap();
    let daemon = tokio::spawn(gundad::run(directory.path().to_path_buf()));
    let endpoint = wait_for_endpoint(directory.path()).await;
    let token = load_token(&directory.path().join("gundad-token"))
        .unwrap()
        .unwrap();
    let claim = ClientMessage::Command {
        command: Command::HostWindow { download: Some(7) },
    };
    let (mut first, _initial) = connect(&endpoint, token.as_str()).await.unwrap();
    let (mut second, _initial) = connect(&endpoint, token.as_str()).await.unwrap();

    first.send(&claim).await.unwrap();
    assert!(wait_for_claim(&mut first).await);
    second.send(&claim).await.unwrap();
    assert!(!wait_for_claim(&mut second).await);
    assert_eq!(wait_for_raise(&mut first).await, Some(7));

    drop(first);
    let accepted = timeout(Duration::from_secs(5), async {
        loop {
            second.send(&claim).await.unwrap();
            if wait_for_claim(&mut second).await {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the window must be freed when its host disconnects");
    assert!(accepted);

    daemon.abort();
}

async fn wait_for_claim(connection: &mut Connection) -> bool {
    timeout(Duration::from_secs(5), async {
        loop {
            match connection.receive::<ServerMessage>().await.unwrap() {
                ServerMessage::WindowHosted { accepted } => return accepted,
                ServerMessage::Error { message } => panic!("daemon error: {message}"),
                ServerMessage::Snapshot { .. } | ServerMessage::ShowWindow { .. } => {}
            }
        }
    })
    .await
    .expect("daemon must answer the window claim")
}

async fn wait_for_raise(connection: &mut Connection) -> Option<i64> {
    timeout(Duration::from_secs(5), async {
        loop {
            match connection.receive::<ServerMessage>().await.unwrap() {
                ServerMessage::ShowWindow { download } => return download,
                ServerMessage::Error { message } => panic!("daemon error: {message}"),
                ServerMessage::Snapshot { .. } | ServerMessage::WindowHosted { .. } => {}
            }
        }
    })
    .await
    .expect("daemon must ask the first window to come forward")
}

async fn wait_for_endpoint(directory: &std::path::Path) -> String {
    timeout(Duration::from_secs(15), async {
        loop {
            if let Ok(endpoint) = read_endpoint(directory)
                && !endpoint.is_empty()
            {
                return endpoint;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("daemon endpoint must appear")
}

async fn wait_for_completed(connection: &mut Connection) -> Snapshot {
    timeout(Duration::from_secs(5), async {
        loop {
            match connection.receive::<ServerMessage>().await.unwrap() {
                ServerMessage::Snapshot { snapshot }
                    if snapshot.jobs.iter().any(|job| job.state == "completed") =>
                {
                    return *snapshot;
                }
                ServerMessage::Snapshot { .. }
                | ServerMessage::WindowHosted { .. }
                | ServerMessage::ShowWindow { .. } => {}
                ServerMessage::Error { message } => panic!("daemon error: {message}"),
            }
        }
    })
    .await
    .expect("daemon must finish the job")
}

async fn wait_for_capture(connection: &mut Connection) -> Snapshot {
    timeout(Duration::from_secs(5), async {
        loop {
            match connection.receive::<ServerMessage>().await.unwrap() {
                ServerMessage::Snapshot { snapshot } if !snapshot.captures.is_empty() => {
                    return *snapshot;
                }
                ServerMessage::Snapshot { .. }
                | ServerMessage::WindowHosted { .. }
                | ServerMessage::ShowWindow { .. } => {}
                ServerMessage::Error { message } => panic!("daemon error: {message}"),
            }
        }
    })
    .await
    .expect("daemon must report the capture")
}

async fn wait_for_tracks(connection: &mut Connection) -> Snapshot {
    timeout(Duration::from_secs(5), async {
        loop {
            match connection.receive::<ServerMessage>().await.unwrap() {
                ServerMessage::Snapshot { snapshot } if snapshot.capture_tracks.is_some() => {
                    return *snapshot;
                }
                ServerMessage::Snapshot { .. }
                | ServerMessage::WindowHosted { .. }
                | ServerMessage::ShowWindow { .. } => {}
                ServerMessage::Error { message } => panic!("daemon error: {message}"),
            }
        }
    })
    .await
    .expect("daemon must report the inspected tracks")
}

async fn wait_for_state(connection: &mut Connection, state: &str) -> Snapshot {
    timeout(Duration::from_secs(5), async {
        loop {
            match connection.receive::<ServerMessage>().await.unwrap() {
                ServerMessage::Snapshot { snapshot }
                    if snapshot.jobs.iter().any(|job| job.state == state) =>
                {
                    return *snapshot;
                }
                ServerMessage::Snapshot { .. }
                | ServerMessage::WindowHosted { .. }
                | ServerMessage::ShowWindow { .. } => {}
                ServerMessage::Error { message } => panic!("daemon error: {message}"),
            }
        }
    })
    .await
    .expect("daemon must report the expected job state")
}

async fn wait_for(connection: &mut Connection, ready: impl Fn(&Snapshot) -> bool) -> Snapshot {
    timeout(Duration::from_secs(5), async {
        loop {
            match connection.receive::<ServerMessage>().await.unwrap() {
                ServerMessage::Snapshot { snapshot } if ready(&snapshot) => return *snapshot,
                ServerMessage::Snapshot { .. }
                | ServerMessage::WindowHosted { .. }
                | ServerMessage::ShowWindow { .. } => {}
                ServerMessage::Error { message } => panic!("daemon error: {message}"),
            }
        }
    })
    .await
    .expect("daemon must reach the expected state")
}

fn capture_address(endpoint: &str) -> std::net::SocketAddr {
    endpoint
        .strip_prefix("ws://")
        .and_then(|endpoint| endpoint.split('/').next())
        .unwrap()
        .parse()
        .unwrap()
}

async fn file_server(body: &'static [u8]) -> (std::net::SocketAddr, tokio::task::JoinHandle<()>) {
    typed_file_server(body, "video/mp4").await
}

async fn typed_file_server(
    body: &'static [u8],
    content_type: &'static str,
) -> (std::net::SocketAddr, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        read_request(&mut socket).await;
        socket
            .write_all(
                format!(
                    "HTTP/1.1 200 OK\r\ncontent-length: {}\r\ncontent-type: {content_type}\r\nconnection: close\r\n\r\n",
                    body.len()
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        socket.write_all(body).await.unwrap();
    });
    (address, server)
}

async fn session_file_server(
    body: &'static [u8],
    cookie: &'static str,
) -> (std::net::SocketAddr, tokio::task::JoinHandle<String>) {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let request = read_request(&mut socket).await;
        let signed_in = request
            .lines()
            .any(|line| line.eq_ignore_ascii_case(&format!("cookie: {cookie}")));
        let response = if signed_in {
            format!(
                "HTTP/1.1 200 OK\r\ncontent-length: {}\r\ncontent-type: text/plain\r\nconnection: close\r\n\r\n",
                body.len()
            )
        } else {
            "HTTP/1.1 403 Forbidden\r\ncontent-length: 0\r\nconnection: close\r\n\r\n".to_owned()
        };
        socket.write_all(response.as_bytes()).await.unwrap();
        if signed_in {
            socket.write_all(body).await.unwrap();
        }
        request
    });
    (address, server)
}

async fn playlist_server(master: &'static str) -> (url::Url, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let address = listener.local_addr().unwrap();
    let base = url::Url::parse(&format!("http://{address}/")).unwrap();
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        read_request(&mut socket).await;
        socket
            .write_all(
                format!(
                    "HTTP/1.1 200 OK\r\ncontent-length: {}\r\ncontent-type: application/vnd.apple.mpegurl\r\nconnection: close\r\n\r\n{master}",
                    master.len()
                )
                .as_bytes(),
            )
            .await
            .unwrap();
    });
    (base, server)
}

/// Serves each body whole, to any number of requests.
async fn media_server(routes: Vec<(&'static str, Vec<u8>)>) -> std::net::SocketAddr {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let routes = routes.clone();
            tokio::spawn(async move {
                let request = read_request(&mut socket).await;
                let path = request
                    .split_whitespace()
                    .nth(1)
                    .and_then(|target| target.split('?').next())
                    .unwrap_or("/");
                let Some((_, body)) = routes.iter().find(|(route, _)| *route == path) else {
                    let _ = socket
                        .write_all(b"HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n")
                        .await;
                    return;
                };
                let head = format!(
                    "HTTP/1.1 200 OK\r\ncontent-length: {}\r\ncontent-type: video/mp4\r\nconnection: close\r\n\r\n",
                    body.len()
                );
                let _ = socket.write_all(head.as_bytes()).await;
                if !request.starts_with("HEAD ") {
                    let _ = socket.write_all(body).await;
                }
            });
        }
    });
    address
}

fn mp4_box(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
    let mut out = u32::try_from(body.len() + 8)
        .unwrap()
        .to_be_bytes()
        .to_vec();
    out.extend_from_slice(kind);
    out.extend_from_slice(body);
    out
}

fn mp4_full_box(kind: &[u8; 4], flags: u32, body: &[u8]) -> Vec<u8> {
    let mut payload = flags.to_be_bytes().to_vec();
    payload[0] = 0;
    payload.extend_from_slice(body);
    mp4_box(kind, &payload)
}

/// The head of a fragmented file that carries one 1280x720 picture or sound track.
fn fragmented_track(handler: &[u8; 4]) -> Vec<u8> {
    let (media_header, entry) = if handler == b"vide" {
        (
            mp4_full_box(b"vmhd", 1, &[0; 8]),
            mp4_box(b"avc1", &[0; 78]),
        )
    } else {
        (
            mp4_full_box(b"smhd", 0, &[0; 4]),
            mp4_box(b"mp4a", &[0; 28]),
        )
    };
    let mut stsd = 1_u32.to_be_bytes().to_vec();
    stsd.splice(0..0, [0; 4]);
    stsd.extend_from_slice(&entry);
    let stbl = [
        mp4_box(b"stsd", &stsd),
        mp4_full_box(b"stts", 0, &[0; 4]),
        mp4_full_box(b"stsc", 0, &[0; 4]),
    ]
    .concat();
    let minf = [
        media_header,
        mp4_box(
            b"dinf",
            &mp4_full_box(b"dref", 0, &[0, 0, 0, 1, 0, 0, 0, 1]),
        ),
        mp4_box(b"stbl", &stbl),
    ]
    .concat();

    let mut tkhd = vec![0_u8; 80];
    tkhd[8..12].copy_from_slice(&1_u32.to_be_bytes());
    if handler == b"vide" {
        tkhd[72..76].copy_from_slice(&(1280_u32 << 16).to_be_bytes());
        tkhd[76..80].copy_from_slice(&(720_u32 << 16).to_be_bytes());
    }
    let mut mdhd = vec![0_u8; 20];
    mdhd[8..12].copy_from_slice(&1000_u32.to_be_bytes());
    let mut hdlr = vec![0_u8; 4];
    hdlr.extend_from_slice(handler);
    hdlr.extend_from_slice(&[0; 13]);
    let mdia = [
        mp4_full_box(b"mdhd", 0, &mdhd),
        mp4_full_box(b"hdlr", 0, &hdlr),
        mp4_box(b"minf", &minf),
    ]
    .concat();
    let trak = [mp4_full_box(b"tkhd", 7, &tkhd), mp4_box(b"mdia", &mdia)].concat();
    let trex = [1_u32, 1, 0, 0, 0]
        .iter()
        .flat_map(|value| value.to_be_bytes())
        .collect::<Vec<_>>();
    let moov = [
        mp4_box(b"trak", &trak),
        mp4_box(b"mvex", &mp4_full_box(b"trex", 0, &trex)),
    ]
    .concat();

    [
        mp4_box(b"ftyp", b"iso5\x00\x00\x02\x00iso5iso6mp41"),
        mp4_box(b"moov", &moov),
    ]
    .concat()
}

/// One fragment holding a single sample.
fn fragment(sample: &[u8]) -> Vec<u8> {
    let describe = |data_offset: i32| {
        let mut run = 1_u32.to_be_bytes().to_vec();
        run.extend_from_slice(&data_offset.to_be_bytes());
        run.extend_from_slice(&1000_u32.to_be_bytes());
        run.extend_from_slice(&u32::try_from(sample.len()).unwrap().to_be_bytes());
        run.extend_from_slice(&0x0200_0000_u32.to_be_bytes());
        let traf = [
            mp4_full_box(b"tfhd", 0x02_0000, &1_u32.to_be_bytes()),
            mp4_full_box(b"tfdt", 0, &0_u32.to_be_bytes()),
            mp4_full_box(b"trun", 0x0001 | 0x0100 | 0x0200 | 0x0400, &run),
        ]
        .concat();
        mp4_box(b"moof", &mp4_box(b"traf", &traf))
    };
    let offset = i32::try_from(describe(0).len() + 8).unwrap();
    [describe(offset), mp4_box(b"mdat", sample)].concat()
}

async fn read_request(socket: &mut tokio::net::TcpStream) -> String {
    let mut head = Vec::new();
    let mut byte = [0_u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        socket.read_exact(&mut byte).await.unwrap();
        head.push(byte[0]);
    }
    String::from_utf8(head).unwrap()
}

/// Reports each request path; `/hold` never answers, other paths get a short file.
async fn recording_server() -> (
    std::net::SocketAddr,
    tokio::sync::mpsc::UnboundedReceiver<String>,
) {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let address = listener.local_addr().unwrap();
    let (paths, received) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(async move {
        loop {
            let (mut socket, _) = listener.accept().await.unwrap();
            let paths = paths.clone();
            tokio::spawn(async move {
                let request = read_request(&mut socket).await;
                let path = request.split(' ').nth(1).unwrap_or_default().to_owned();
                let _ = paths.send(path.clone());
                if path == "/hold" {
                    tokio::time::sleep(Duration::from_secs(60)).await;
                    return;
                }
                let _ = socket
                    .write_all(
                        b"HTTP/1.1 200 OK\r\ncontent-length: 4\r\nconnection: close\r\n\r\ndata",
                    )
                    .await;
            });
        }
    });
    (address, received)
}

async fn slow_server() -> (std::net::SocketAddr, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut head = Vec::new();
        let mut byte = [0_u8; 1];
        while !head.ends_with(b"\r\n\r\n") {
            socket.read_exact(&mut byte).await.unwrap();
            head.push(byte[0]);
        }
        socket
            .write_all(
                b"HTTP/1.1 200 OK\r\ncontent-length: 16\r\nconnection: close\r\n\r\nfirst ha",
            )
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(500)).await;
        socket.write_all(b"lf half!").await.unwrap();
    });
    (address, server)
}
