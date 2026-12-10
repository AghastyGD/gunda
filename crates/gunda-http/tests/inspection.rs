mod common;

use common::{serve_once, serve_sequence};

use gunda_core::download::{HeaderSensitivity, RequestContext, RequestHeader};
use gunda_http::{HttpClient, HttpError};

use url::Url;

#[tokio::test]
async fn inspection_reads_metadata_without_requiring_a_body() {
    let (url, server) = serve_once(
        "HTTP/1.1 200 OK\r\n\
         Content-Length: 1024\r\n\
         Content-Type: application/octet-stream\r\n\
         Connection: close\r\n\
         \r\n",
    )
    .await;

    let request = RequestContext::new(
        url,
        vec![RequestHeader::new(
            "Authorization",
            "Bearer local-test-token",
            HeaderSensitivity::Sensitive,
        )],
    );

    let client = HttpClient::new().expect("client must build");
    let inspection = client
        .inspect(&request)
        .await
        .expect("inspection must succeed");

    assert_eq!(inspection.content_length(), Some(1024));
    assert_eq!(inspection.content_type(), Some("application/octet-stream"),);

    let received = server.await.expect("server task must succeed");
    let received = received.to_ascii_lowercase();

    assert!(received.starts_with("head /file.bin http/1.1\r\n"));
    assert!(received.contains("accept-encoding: identity\r\n"));
    assert!(received.contains("authorization: bearer local-test-token\r\n"));
}

#[tokio::test]
async fn missing_length_is_not_interpreted_as_an_empty_file() {
    let (url, server) = serve_once("HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n").await;

    let client = HttpClient::new().expect("client must build");
    let request = RequestContext::new(url, Vec::new());

    let inspection = client
        .inspect(&request)
        .await
        .expect("inspection must succeed");

    assert_eq!(inspection.content_length(), None);
    assert_eq!(inspection.content_type(), None);

    server.await.expect("server task must succeed");
}

#[tokio::test]
async fn zero_length_is_preserved() {
    let (url, server) =
        serve_once("HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;

    let client = HttpClient::new().expect("client must build");
    let request = RequestContext::new(url, Vec::new());

    let inspection = client
        .inspect(&request)
        .await
        .expect("inspection must succeed");

    assert_eq!(inspection.content_length(), Some(0));

    server.await.expect("server task must succeed");
}

#[tokio::test]
async fn redirects_follow_to_metadata_and_body_without_leaking_caller_headers() {
    for head in [true, false] {
        let (target, target_server) =
            serve_once("HTTP/1.1 200 OK\r\nContent-Length: 5\r\nConnection: close\r\n\r\nhello")
                .await;
        let (url, server) = serve_once(&format!(
            "HTTP/1.1 302 Found\r\nLocation: {target}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        )).await;
        let client = HttpClient::new().unwrap();
        let request = RequestContext::new(
            url,
            vec![
                RequestHeader::new(
                    "Authorization",
                    "Bearer secret",
                    HeaderSensitivity::Sensitive,
                ),
                RequestHeader::new("X-Api-Key", "secret", HeaderSensitivity::Sensitive),
            ],
        );
        if head {
            assert_eq!(
                client.inspect(&request).await.unwrap().content_length(),
                Some(5)
            );
        } else {
            let mut body = client.open(&request).await.unwrap();
            let mut bytes = Vec::new();
            while let Some(chunk) = body.next_chunk().await.unwrap() {
                bytes.extend_from_slice(&chunk);
            }
            assert_eq!(bytes, b"hello");
        }
        let initial = server.await.unwrap().to_ascii_lowercase();
        assert!(initial.contains("authorization: bearer secret"));
        let redirected = target_server.await.unwrap().to_ascii_lowercase();
        assert!(redirected.starts_with(if head { "head " } else { "get " }));
        assert!(!redirected.contains("secret"));
        assert!(redirected.contains("accept-encoding: identity"));
    }
}

#[tokio::test]
async fn redirects_to_another_origin_keep_the_agent_and_the_referring_origin() {
    let (target, target_server) =
        serve_once("HTTP/1.1 200 OK\r\nContent-Length: 5\r\nConnection: close\r\n\r\nhello").await;
    let (url, server) = serve_once(&format!(
        "HTTP/1.1 302 Found\r\nLocation: {target}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
    ))
    .await;
    let request = RequestContext::new(
        url,
        vec![
            RequestHeader::new("User-Agent", "Browser/1.0", HeaderSensitivity::Public),
            RequestHeader::new(
                "Referer",
                "https://videos.example/watch/1?token=secret",
                HeaderSensitivity::Sensitive,
            ),
            RequestHeader::new("Cookie", "session=secret", HeaderSensitivity::Sensitive),
        ],
    );

    let mut body = HttpClient::new().unwrap().open(&request).await.unwrap();
    while body.next_chunk().await.unwrap().is_some() {}

    let initial = server.await.unwrap().to_ascii_lowercase();
    assert!(initial.contains("referer: https://videos.example/watch/1?token=secret\r\n"));
    let redirected = target_server.await.unwrap().to_ascii_lowercase();
    assert!(redirected.contains("user-agent: browser/1.0\r\n"));
    assert!(redirected.contains("referer: https://videos.example/\r\n"));
    assert!(!redirected.contains("secret"));
}

#[tokio::test]
async fn same_origin_redirects_preserve_caller_headers() {
    let (url, server) = serve_sequence(&[
        "HTTP/1.1 307 Temporary Redirect\r\nLocation: /payload.bin\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        "HTTP/1.1 200 OK\r\nContent-Length: 5\r\nConnection: close\r\n\r\nhello",
    ])
    .await;
    let client = HttpClient::new().unwrap();
    let request = RequestContext::new(
        url,
        vec![RequestHeader::new(
            "X-Download-Token",
            "local-test-token",
            HeaderSensitivity::Sensitive,
        )],
    );

    let mut body = client.open(&request).await.unwrap();
    let mut bytes = Vec::new();
    while let Some(chunk) = body.next_chunk().await.unwrap() {
        bytes.extend_from_slice(&chunk);
    }

    assert_eq!(bytes, b"hello");
    let requests = server.await.unwrap();
    assert!(requests[0].starts_with("GET /file.bin HTTP/1.1\r\n"));
    assert!(requests[1].starts_with("GET /payload.bin HTTP/1.1\r\n"));
    for request in requests {
        assert!(request.contains("x-download-token: local-test-token\r\n"));
    }
}

#[tokio::test]
async fn encoded_responses_are_not_treated_as_identity_content() {
    let (url, server) = serve_once(
        "HTTP/1.1 200 OK\r\n\
         Content-Encoding: gzip\r\n\
         Content-Length: 20\r\n\
         Connection: close\r\n\
         \r\n",
    )
    .await;

    let client = HttpClient::new().expect("client must build");
    let request = RequestContext::new(url, Vec::new());

    assert!(matches!(
        client.inspect(&request).await,
        Err(HttpError::UnsupportedEncoding)
    ));

    server.await.expect("server task must succeed");
}

#[tokio::test]
async fn invalid_headers_are_rejected_without_exposing_their_values() {
    let request = RequestContext::new(
        Url::parse("http://127.0.0.1:1/private-url-marker").expect("URL must be valid"),
        vec![RequestHeader::new(
            "Authorization",
            "private-header-marker\r\nInjected: value",
            HeaderSensitivity::Sensitive,
        )],
    );

    let client = HttpClient::new().expect("client must build");

    let error = match client.inspect(&request).await {
        Ok(_) => panic!("invalid header must be rejected"),
        Err(error) => error,
    };

    assert_eq!(error, HttpError::InvalidRequest);

    let output = format!("{error} {error:?}");

    assert!(!output.contains("private-url-marker"));
    assert!(!output.contains("private-header-marker"));
}

#[tokio::test]
async fn get_reads_body_and_uses_its_own_metadata() {
    let (url, server) = serve_once(
        "HTTP/1.1 200 OK\r\n\
         Content-Length: 11\r\n\
         Content-Type: application/octet-stream\r\n\
         Connection: close\r\n\
         \r\n\
         hello world",
    )
    .await;

    let client = HttpClient::new().expect("client must build");
    let request = RequestContext::new(url, Vec::new());

    let mut body = client.open(&request).await.expect("GET must open");

    assert_eq!(body.metadata().content_length(), Some(11));
    assert_eq!(body.received_bytes(), 0);
    assert!(!body.is_finished());

    let mut received = Vec::new();

    while let Some(chunk) = body.next_chunk().await.expect("read must succeed") {
        received.extend_from_slice(&chunk);
    }

    assert_eq!(received.as_slice(), b"hello world");
    assert_eq!(body.received_bytes(), 11);
    assert!(body.is_finished());
    assert!(
        body.next_chunk()
            .await
            .expect("EOF must remain stable")
            .is_none()
    );

    let request = server.await.expect("server task must succeed");

    assert!(request.starts_with("GET /file.bin HTTP/1.1\r\n"));
}

#[tokio::test]
async fn empty_get_finishes_successfully() {
    let (url, server) =
        serve_once("HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;

    let client = HttpClient::new().expect("client must build");
    let request = RequestContext::new(url, Vec::new());

    let mut body = client.open(&request).await.expect("GET must open");

    assert_eq!(body.metadata().content_length(), Some(0));
    assert!(
        body.next_chunk()
            .await
            .expect("read must succeed")
            .is_none()
    );
    assert_eq!(body.received_bytes(), 0);
    assert!(body.is_finished());

    server.await.expect("server task must succeed");
}

#[tokio::test]
async fn chunked_body_finishes_without_a_known_total() {
    let (url, server) = serve_once(
        "HTTP/1.1 200 OK\r\n\
         Transfer-Encoding: chunked\r\n\
         Connection: close\r\n\
         \r\n\
         5\r\nhello\r\n\
         6\r\n world\r\n\
         0\r\n\r\n",
    )
    .await;

    let client = HttpClient::new().expect("client must build");
    let request = RequestContext::new(url, Vec::new());

    let mut body = client.open(&request).await.expect("GET must open");

    assert_eq!(body.metadata().content_length(), None);

    let mut received = Vec::new();

    while let Some(chunk) = body.next_chunk().await.expect("read must succeed") {
        received.extend_from_slice(&chunk);
    }

    assert_eq!(received.as_slice(), b"hello world");
    assert_eq!(body.received_bytes(), 11);
    assert!(body.is_finished());

    server.await.expect("server task must succeed");
}

#[tokio::test]
async fn truncated_body_never_becomes_successful_eof() {
    let (url, server) = serve_once(
        "HTTP/1.1 200 OK\r\n\
         Content-Length: 20\r\n\
         Connection: close\r\n\
         \r\n\
         short",
    )
    .await;

    let client = HttpClient::new().expect("client must build");
    let request = RequestContext::new(url, Vec::new());

    let mut body = client.open(&request).await.expect("GET must open");

    let error = loop {
        match body.next_chunk().await {
            Ok(Some(_)) => {}
            Ok(None) => panic!("truncated body must not finish successfully"),
            Err(error) => break error,
        }
    };

    assert!(matches!(
        error,
        HttpError::Transport | HttpError::BodyLengthMismatch
    ));

    assert!(!body.is_finished());
    assert_eq!(body.next_chunk().await, Err(error));

    server.await.expect("server task must succeed");
}

#[tokio::test]
async fn unsolicited_partial_response_is_rejected() {
    let (url, server) = serve_once(
        "HTTP/1.1 206 Partial Content\r\n\
         Content-Range: bytes 0-4/20\r\n\
         Content-Length: 5\r\n\
         Connection: close\r\n\
         \r\n\
         hello",
    )
    .await;

    let client = HttpClient::new().expect("client must build");
    let request = RequestContext::new(url, Vec::new());

    assert!(matches!(
        client.open(&request).await,
        Err(HttpError::UnexpectedStatus(206))
    ));

    server.await.expect("server task must succeed");
}

#[tokio::test]
async fn head_preserves_a_strong_entity_tag() {
    let (url, server) = serve_once(
        "HTTP/1.1 200 OK\r\n\
         Content-Length: 5\r\n\
         ETag: \"version-81\"\r\n\
         Connection: close\r\n\
         \r\n",
    )
    .await;

    let client = HttpClient::new().expect("client must build");
    let request = RequestContext::new(url, Vec::new());

    let inspection = client
        .inspect(&request)
        .await
        .expect("HEAD inspection must succeed");

    assert_eq!(
        inspection
            .strong_etag()
            .expect("strong tag must be present")
            .as_bytes(),
        b"\"version-81\"",
    );

    let received = server.await.expect("server task must succeed");
    assert!(received.starts_with("HEAD /file.bin HTTP/1.1\r\n"));
}

#[tokio::test]
async fn get_preserves_its_entity_tag_and_body() {
    let (url, server) = serve_once(
        "HTTP/1.1 200 OK\r\n\
         Content-Length: 5\r\n\
         ETag: \"version-81\"\r\n\
         Connection: close\r\n\
         \r\n\
         hello",
    )
    .await;

    let client = HttpClient::new().expect("client must build");
    let request = RequestContext::new(url, Vec::new());

    let mut body = client.open(&request).await.expect("GET must open");

    assert_eq!(
        body.metadata()
            .strong_etag()
            .expect("strong tag must be present")
            .as_bytes(),
        b"\"version-81\"",
    );

    let mut received = Vec::new();

    while let Some(chunk) = body.next_chunk().await.expect("body must be readable") {
        received.extend_from_slice(&chunk);
    }

    assert_eq!(received, b"hello");
    assert!(body.is_finished());

    server.await.expect("server task must succeed");
}

#[tokio::test]
async fn unusable_entity_tags_do_not_prevent_full_downloads() {
    for headers in [
        "",
        "ETag: W/\"version-81\"\r\n",
        "ETag: unquoted-value\r\n",
        "ETag: \"one\"\r\nETag: \"two\"\r\n",
        "ETag: \"one\", \"two\"\r\n",
    ] {
        let response = format!(
            "HTTP/1.1 200 OK\r\n\
             Content-Length: 5\r\n\
             {headers}\
             Connection: close\r\n\
             \r\n\
             hello"
        );

        let (url, server) = serve_once(&response).await;

        let client = HttpClient::new().expect("client must build");
        let request = RequestContext::new(url, Vec::new());

        let mut body = client.open(&request).await.expect("GET must open");

        assert!(body.metadata().strong_etag().is_none());

        let mut received = Vec::new();

        while let Some(chunk) = body.next_chunk().await.expect("body must be readable") {
            received.extend_from_slice(&chunk);
        }

        assert_eq!(received, b"hello");
        assert!(body.is_finished());

        server.await.expect("server task must succeed");
    }
}

#[tokio::test]
async fn redirect_chains_stop_after_ten_hops() {
    let mut next = Url::parse("http://127.0.0.1:1/unreached").unwrap();
    let mut servers = Vec::new();
    for _ in 0..11 {
        let (url, server) = serve_once(&format!(
            "HTTP/1.1 302 Found\r\nLocation: {next}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        )).await;
        next = url;
        servers.push(server);
    }
    let client = HttpClient::new().unwrap();
    assert!(matches!(
        client.open(&RequestContext::new(next, Vec::new())).await,
        Err(HttpError::Redirect)
    ));
    for server in servers {
        server.await.unwrap();
    }
}

#[tokio::test]
async fn redirects_reject_unsupported_schemes_and_embedded_credentials() {
    for location in [
        "file:///tmp/file.bin",
        "http://user:password@127.0.0.1/file.bin",
    ] {
        let (url, server) = serve_once(&format!(
            "HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        )).await;
        let client = HttpClient::new().unwrap();
        assert!(matches!(
            client.open(&RequestContext::new(url, Vec::new())).await,
            Err(HttpError::InvalidRequest)
        ));
        server.await.unwrap();
    }
}

#[tokio::test]
async fn a_post_sends_its_body_type_and_reads_the_response() {
    let (url, server) = serve_once(
        "HTTP/1.1 200 OK\r\n\
         Content-Length: 3\r\n\
         Content-Type: application/vnd.yt-ump\r\n\
         Connection: close\r\n\
         \r\n\
         ump",
    )
    .await;

    let client = HttpClient::new().expect("client must build");
    let mut body = client
        .post(
            &RequestContext::new(url, Vec::new()),
            "application/x-protobuf",
            b"request".to_vec(),
        )
        .await
        .expect("the post must succeed");
    let mut received_body = Vec::new();
    while let Some(chunk) = body.next_chunk().await.expect("the body must be readable") {
        received_body.extend_from_slice(&chunk);
    }

    assert_eq!(received_body, b"ump");
    let received = server.await.expect("server task must succeed");
    let received = received.to_ascii_lowercase();
    assert!(received.starts_with("post /file.bin http/1.1\r\n"));
    assert!(received.contains("content-type: application/x-protobuf\r\n"));
    assert!(received.contains("content-length: 7\r\n"));
}

#[tokio::test]
async fn a_redirected_post_is_not_followed() {
    let (url, server) = serve_once(
        "HTTP/1.1 307 Temporary Redirect\r\n\
         Location: http://127.0.0.1:1/elsewhere\r\n\
         Content-Length: 0\r\n\
         Connection: close\r\n\
         \r\n",
    )
    .await;

    let client = HttpClient::new().expect("client must build");
    let result = client
        .post(
            &RequestContext::new(url, Vec::new()),
            "application/x-protobuf",
            b"request".to_vec(),
        )
        .await;

    assert!(matches!(result, Err(HttpError::UnexpectedStatus(307))));
    server.await.expect("server task must succeed");
}
