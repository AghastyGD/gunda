# Browser Session Capture

Status: Implemented

Some media only downloads with the browser's session: signed URLs, cookie
checks, or CDNs that require a `Referer`. Gunda repeats the request headers the
browser sent for the captured resource, and only to that resource's origin.

## Headers

The extension reads them with `webRequest.onSendHeaders` and `extraHeaders`
(Chromium hides `Cookie` and `Authorization` without it). The daemon applies the
same allowlist again.

| Header | Sensitivity |
| --- | --- |
| `Cookie` | Sensitive |
| `Authorization` | Sensitive |
| `Referer` | Sensitive (can carry a token) |
| `Origin` | Public |
| `User-Agent` | Public |

Other headers are dropped, as are empty values, control characters other than
tab, values over 16 KiB, anything past 32 KiB in total, and repeated names.

## Extension

- Headers stay in service worker memory: 256 requests for two minutes, plus up
  to 15 minutes for a browser download whose start window is open.
- They are attached only to messages sent on the open socket. Queued messages
  have none, so headers never reach `chrome.storage`.
- They are sent only when the daemon's `ready` lists `browser_session`.
- The option "Use the browser session for protected downloads" turns this off.

`headers` is an optional list of `{ "name", "value" }` on `candidate` and
`download_browser`. The protocol version is unchanged.

## Daemon

- A candidate keeps the headers of its latest report that had any.
- Format and capture inspection send them with the manifest request.
- `download_capture` uses them only when the download URL has the captured
  resource's origin. Public headers are saved with the request; sensitive ones
  go to the credential vault.
- `WithCredentials` adds the vault's headers to each attempt.
- Credentials are dropped when the download completes or is cancelled, and at
  startup for downloads that are finished or gone.

## Credential vault

`apps/gundad/src/credentials.rs` keeps sensitive headers so an unfinished
download can resume after a restart.

- A random 256-bit key is stored in the OS keyring (Secret Service, Windows
  Credential Manager) as `io.github.aghastygd.gunda` / `download-credentials`.
  Storing only the key keeps under the Windows limit of 2,560 bytes per secret.
- Headers are sealed with ChaCha20-Poly1305 (`ring`) using a random nonce and
  the download id as AAD. `download_credentials` holds the nonce and sealed
  bytes and is deleted with its download.
- The keyring is opened on first use, with a 15 second timeout.
- Without a keyring, credentials stay in memory. Records that no longer open
  are deleted.
- `run_with(directory, CredentialKeyring::Disabled)` skips the keyring; tests
  use it.

## Security

- Sensitive values stay out of `Debug` output, logs, errors, browser storage,
  and the job record.
- `Cookie`, `Authorization`, and `Referer` never cross origins. `HttpClient`
  drops them on cross-origin redirects, and stream segments get the manifest's
  headers only on its origin.
- The loopback channel is still protected by the pairing token and the
  extension-origin check.
- Gunda does not weaken TLS, bypass DRM, or retry failed authentication.

## Limits

- An expired session cannot be renewed. Start the download again from the
  browser.
- Media on a different origin from the captured request gets no credentials.
- Inline MSE playback with no fetchable resource is not helped.
