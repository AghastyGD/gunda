const PROTOCOL_VERSION = 3;
const AGENT = 'gunda-capture/0.1.0';
const NATIVE_HOST_NAME = 'com.gunda.capture';
const NATIVE_HOST_PROTOCOL_VERSION = 1;
const MAX_PENDING = 32;
const PENDING_KEY = 'pending';
const MAX_SOURCE_MESSAGE_BYTES = 1792 * 1024;
const DEDUP_WINDOW_MS = 10 * 60 * 1000;
const DEDUP_LIMIT = 2048;
const BROWSER_DOWNLOAD_FEATURE = 'browser_download';
const BROWSER_SESSION_FEATURE = 'browser_session';
const PLAYBACK_SESSION_FEATURE = 'playback_session';
const USE_BROWSER_SESSION_KEY = 'use_browser_session';
const BROWSER_DOWNLOAD_TIMEOUT_MS = 6000;
const HANDLED_DOWNLOAD_TTL_MS = 60 * 1000;

const MEDIA_TYPES = /^(video|audio)\//i;
const PLAYLIST_TYPES =
  /^(application\/(vnd\.apple\.mpegurl|x-mpegurl|dash\+xml)|audio\/(x-)?mpegurl)$/i;
const SEGMENT_TYPES = /^video\/(mp2t|iso\.segment)$/i;
const MEDIA_EXTENSIONS =
  /\.(m3u8|mpd|mp4|m4v|webm|mkv|mov|flv|avi|wmv|mpeg|mpg|3gp|ogv|mp3|m4a|aac|ogg|oga|opus|flac|wav)$/i;
const SEGMENT_EXTENSIONS = /\.(ts|m4s)$/i;
// Query fields a player adds to fetch one piece of a file.
const RANGE_FIELD = /^(?:bytestart|byteend|bytes|range)(?:=|$)/i;
const SESSION_HEADERS = new Set(['cookie', 'authorization', 'referer', 'origin', 'user-agent']);
const SENT_HEADERS_TTL_MS = 2 * 60 * 1000;
const SENT_HEADERS_LIMIT = 256;
const PINNED_HEADERS_TTL_MS = 15 * 60 * 1000;
const PINNED_HEADERS_LIMIT = 32;
const SITE_HEADERS = new Set(['cookie', 'user-agent']);
const SITE_HEADERS_LIMIT = 256;
const MAX_SOURCE_SITES = 8;
// A player sends a request every few seconds; one now and then keeps the daemon current.
const PLAYBACK_SESSION_INTERVAL_MS = 15 * 1000;
const PLAYBACK_SESSION_LIMIT = 64;
const MAX_PLAYBACK_SESSION_BYTES = 64 * 1024;
const PLAYBACK_HOST = /^[a-z0-9-]+(\.[a-z0-9-]+)*\.googlevideo\.com$/i;

let connection: WebSocket | null = null;
// Pairing is read asynchronously, so a second connect() during the read would
// open a socket nothing tracks.
let connecting: number | null = null;
let connectionEpoch = 0;
let greeted = false;
let reconnectTimer: ReturnType<typeof setTimeout> | null = null;
let attempt = 0;
let automaticPairing: PairingSettings | null = null;
let pendingLoad: Promise<void> | null = null;
let pendingWrite: Promise<void> = Promise.resolve();
let pendingEpoch = 0;
let flushing: Promise<void> | null = null;
let serverFeatures = new Set<string>();

const pending: string[] = [];
const seen = new Map<string, number>();
const handledDownloads = new Map<number, number>();
const reportedDownloads = new Map<number, number>();
const restoredDownloads = new Map<string, number>();
const downloadRequests: {
  resolve: (response: DownloadResponse) => void;
  timer: ReturnType<typeof setTimeout>;
}[] = [];
const formatRequests: {
  resolve: (response: FormatResponse) => void;
  timer: ReturnType<typeof setTimeout>;
}[] = [];
const statusRequests: {
  resolve: (response: DownloadStatusResponse) => void;
  timer: ReturnType<typeof setTimeout>;
}[] = [];

async function nativePairing(): Promise<PairingSettings | null> {
  return new Promise((resolve) => {
    let settled = false;
    let port: chrome.runtime.Port;
    const finish = (pairing: PairingSettings | null): void => {
      if (settled) {
        return;
      }
      settled = true;
      clearTimeout(timer);
      try {
        port.disconnect();
      } catch {
        return;
      }
      resolve(pairing);
    };
    const timer = setTimeout(() => finish(null), 5000);

    try {
      port = chrome.runtime.connectNative(NATIVE_HOST_NAME);
    } catch {
      clearTimeout(timer);
      resolve(null);
      return;
    }

    port.onMessage.addListener((message: unknown) => {
      if (!message || typeof message !== 'object' || !('kind' in message)) {
        return;
      }
      const response = message as {
        kind: string;
        version?: number;
        endpoint?: string;
        token?: string;
      };
      if (
        response.kind === 'pairing' &&
        response.version === NATIVE_HOST_PROTOCOL_VERSION &&
        typeof response.endpoint === 'string' &&
        typeof response.token === 'string'
      ) {
        finish({ endpoint: response.endpoint, token: response.token });
      }
    });
    port.onDisconnect.addListener(() => {
      // Consume the disconnect error. Without this, Chrome logs an
      // "Unchecked runtime.lastError" when the native host is not installed.
      void chrome.runtime.lastError;
      finish(null);
    });
    try {
      port.postMessage({
        kind: 'pairing',
        version: NATIVE_HOST_PROTOCOL_VERSION,
        agent: AGENT,
      });
    } catch {
      finish(null);
    }
  });
}

async function settings(): Promise<PairingSettings> {
  automaticPairing ??= await nativePairing();
  if (automaticPairing) {
    return automaticPairing;
  }

  const stored = await chrome.storage.local.get(['endpoint', 'token']);

  return {
    endpoint: String(stored.endpoint ?? '').trim(),
    token: String(stored.token ?? '').trim(),
  };
}

async function setStatus(status: Omit<ChannelStatus, 'at'>): Promise<void> {
  await chrome.storage.session.set({ status: { ...status, at: Date.now() } });
}

async function count(kind: string, amount = 1): Promise<void> {
  const stored = await chrome.storage.session.get('stats');
  const stats: ChannelStats =
    stored.stats && typeof stored.stats === 'object' ? { ...stored.stats } : {};

  stats[kind] = (stats[kind] ?? 0) + amount;
  await chrome.storage.session.set({ stats });
}

function loadPending(): Promise<void> {
  const epoch = pendingEpoch;
  pendingLoad ??= chrome.storage.session
    .get(PENDING_KEY)
    .then((stored) => {
      if (epoch !== pendingEpoch) {
        return;
      }
      const value = stored[PENDING_KEY];
      if (!Array.isArray(value)) {
        return;
      }
      for (const entry of value) {
        if (typeof entry === 'string' && pending.length < MAX_PENDING) {
          pending.push(entry);
        }
      }
    })
    .catch(() => {});
  return pendingLoad;
}

function savePending(): void {
  const snapshot = [...pending];
  pendingWrite = pendingWrite
    .then(() => chrome.storage.session.set({ [PENDING_KEY]: snapshot }))
    .catch(() => {});
}

function enqueue(message: string): void {
  void loadPending().then(() => {
    if (pending.length >= MAX_PENDING) {
      pending.shift();
    }
    pending.push(message);
    savePending();
    connect();
    flush();
    setTimeout(() => flush(), 0);
  });
}

function connect(): void {
  if (
    connecting === connectionEpoch ||
    (connection &&
      (connection.readyState === WebSocket.CONNECTING ||
        connection.readyState === WebSocket.OPEN))
  ) {
    return;
  }

  const epoch = connectionEpoch;
  connecting = epoch;
  const pairing = settings().catch(() => null);
  void pairing.then((found) => {
    if (connecting === epoch) {
      connecting = null;
    }
    if (epoch !== connectionEpoch) {
      return;
    }
    if (!found) {
      scheduleReconnect();
      return;
    }
    const { endpoint, token } = found;
    if (!endpoint || !token) {
      void setStatus({ state: 'unpaired' });
      return;
    }

    let socket: WebSocket;

    try {
      socket = new WebSocket(endpoint);
    } catch (error) {
      void setStatus({ state: 'unreachable', detail: String(error) });
      scheduleReconnect();
      return;
    }

    connection = socket;
    greeted = false;

    socket.addEventListener('open', () => {
      if (connection !== socket) {
        socket.close();
        return;
      }
      attempt = 0;
      socket.send(
        JSON.stringify({ kind: 'hello', version: PROTOCOL_VERSION, token, agent: AGENT }),
      );
    });

    socket.addEventListener('message', (event) => {
      if (connection !== socket) {
        return;
      }
      try {
        handle(JSON.parse(String(event.data)) as unknown);
      } catch {
        void setStatus({ state: 'malformed', detail: 'the desktop sent something unreadable' });
      }
    });

    socket.addEventListener('close', () => {
      if (connection !== socket) {
        return;
      }
      connection = null;
      automaticPairing = null;
      greeted = false;
      serverFeatures = new Set<string>();
      failRequests();
      void setStatus({ state: 'closed' });
      scheduleReconnect();
    });

    socket.addEventListener('error', () => {});
  });
}

function failRequests(): void {
  for (const request of downloadRequests.splice(0)) {
    clearTimeout(request.timer);
    request.resolve({ kind: 'unavailable', reason: 'connection_closed' });
  }
  for (const request of formatRequests.splice(0)) {
    clearTimeout(request.timer);
    request.resolve({ kind: 'unavailable', reason: 'connection_closed' });
  }
  for (const request of statusRequests.splice(0)) {
    clearTimeout(request.timer);
    request.resolve({ kind: 'unavailable', reason: 'connection_closed' });
  }
}

function scheduleReconnect(): void {
  if (reconnectTimer) {
    return;
  }

  const delay = Math.min(30000, 1000 * 2 ** Math.min(attempt, 5));
  attempt += 1;
  reconnectTimer = setTimeout(() => {
    reconnectTimer = null;
    connect();
  }, delay);
}

function disconnect(): void {
  if (reconnectTimer) {
    clearTimeout(reconnectTimer);
    reconnectTimer = null;
  }

  const socket = connection;
  connection = null;
  connecting = null;
  connectionEpoch += 1;
  automaticPairing = null;
  greeted = false;
  serverFeatures = new Set<string>();
  failRequests();

  if (socket) {
    socket.close();
  }
}

function handle(message: unknown): void {
  if (!message || typeof message !== 'object' || !('kind' in message)) {
    return;
  }

  const server = message as ServerMessage;
  switch (server.kind) {
    case 'ready':
      greeted = true;
      serverFeatures = new Set(server.features ?? []);
      void setStatus({ state: 'connected', protocol: server.version });
      flush();
      break;
    case 'accepted':
      void count('accepted');
      break;
    case 'duplicate':
      void count('duplicate');
      break;
    case 'recorded':
      void count('accepted', server.accepted.length);
      void count('duplicate', server.duplicates.length);
      break;
    case 'download_queued':
      finishDownloadRequest({ kind: 'queued', id: server.id });
      break;
    case 'download_unavailable':
      finishDownloadRequest({ kind: 'unavailable', reason: server.reason });
      break;
    case 'page_formats':
      finishFormatRequest({
        kind: 'formats',
        capture_id: server.capture_id,
        formats: server.formats,
        directory: server.directory,
        filename: server.filename,
      });
      break;
    case 'formats_unavailable':
      finishFormatRequest({ kind: 'unavailable', reason: server.reason });
      break;
    case 'download_status':
      finishStatusRequest({ kind: 'status', status: server.status });
      break;
    case 'download_status_unavailable':
      finishStatusRequest({ kind: 'unavailable', reason: server.reason });
      break;
    case 'refused':
      void count('refused');
      void setStatus({ state: 'connected', refused: server.reason });
      break;
    case 'malformed':
      void count('malformed');
      void setStatus({ state: 'malformed', detail: server.reason });
      break;
  }
}

function flush(): void {
  if (flushing) {
    return;
  }

  flushing = loadPending()
    .then(() => {
      while (pending.length > 0 && greeted && connection?.readyState === WebSocket.OPEN) {
        const message = pending.shift();
        if (message) {
          connection.send(message);
        }
      }
    })
    .finally(() => {
      savePending();
      flushing = null;
    });
}

// Memory only: headers must never reach chrome.storage.
const sentHeaders = new Map<string, { headers: CapturedHeader[]; at: number }>();
const pinnedHeaders = new Map<string, { headers: CapturedHeader[]; at: number }>();
// What each tab last sent to an origin, for media it has not requested yet.
const siteHeaders = new Map<string, { headers: CapturedHeader[]; at: number }>();
let useBrowserSession = true;

function applySessionSetting(value: unknown): void {
  useBrowserSession = value !== false;
  if (!useBrowserSession) {
    sentHeaders.clear();
    pinnedHeaders.clear();
    siteHeaders.clear();
  }
}

void chrome.storage.local
  .get(USE_BROWSER_SESSION_KEY)
  .then((stored) => applySessionSetting(stored[USE_BROWSER_SESSION_KEY]))
  .catch(() => {});
chrome.storage.onChanged?.addListener((changes, area) => {
  if (area === 'local' && USE_BROWSER_SESSION_KEY in changes) {
    applySessionSetting(changes[USE_BROWSER_SESSION_KEY]?.newValue);
  }
});

function rememberHeaders(
  map: Map<string, { headers: CapturedHeader[]; at: number }>,
  url: string,
  headers: CapturedHeader[],
  limit: number,
): void {
  map.delete(url);
  map.set(url, { headers, at: Date.now() });
  while (map.size > limit) {
    const oldest = map.keys().next().value;
    if (oldest === undefined) {
      break;
    }
    map.delete(oldest);
  }
}

function recentHeaders(
  map: Map<string, { headers: CapturedHeader[]; at: number }>,
  url: string,
  ttl: number,
): CapturedHeader[] {
  const entry = map.get(url);
  if (!entry) {
    return [];
  }
  if (Date.now() - entry.at > ttl) {
    map.delete(url);
    return [];
  }
  return entry.headers;
}

// Older daemons don't know to keep these out of logs and storage.
function headersFor(url: string): CapturedHeader[] {
  if (!useBrowserSession || !serverFeatures.has(BROWSER_SESSION_FEATURE)) {
    return [];
  }
  const pinned = recentHeaders(pinnedHeaders, url, PINNED_HEADERS_TTL_MS);
  return pinned.length > 0 ? pinned : recentHeaders(sentHeaders, url, SENT_HEADERS_TTL_MS);
}

// The headers a page in this frame would send for media it has not loaded yet.
// Like the browser default, another origin gets only the frame's origin as Referer.
function frameHeaders(tabId: number, frameUrl: string, url: string): CapturedHeader[] {
  if (!useBrowserSession || !serverFeatures.has(BROWSER_SESSION_FEATURE)) {
    return [];
  }
  let target: URL;
  let frame: URL;
  try {
    target = new URL(url);
    frame = new URL(frameUrl);
  } catch {
    return [];
  }
  if (!/^https?:$/.test(target.protocol) || !/^https?:$/.test(frame.protocol)) {
    return [];
  }
  frame.hash = '';
  const headers = recentHeaders(
    siteHeaders,
    `${tabId} ${target.origin}`,
    PINNED_HEADERS_TTL_MS,
  ).slice();
  const agent = globalThis.navigator?.userAgent;
  if (agent && !headers.some((header) => header.name === 'user-agent')) {
    headers.push({ name: 'user-agent', value: agent });
  }
  const downgrade = frame.protocol === 'https:' && target.protocol === 'http:';
  if (!downgrade) {
    headers.push({
      name: 'referer',
      value: frame.origin === target.origin ? frame.href : `${frame.origin}/`,
    });
  }
  return headers;
}

function sourceSites(
  tabId: number,
  frameUrl: string,
  document: unknown,
): { origin: string; headers: CapturedHeader[] }[] {
  const text = JSON.stringify(document) ?? '';
  const origins = new Set<string>();
  for (const match of text.matchAll(/https?:\/\/[^/"\\\s?#]+(?=\/)/gi)) {
    try {
      origins.add(new URL(match[0]).origin);
    } catch {
      continue;
    }
    if (origins.size >= MAX_SOURCE_SITES) {
      break;
    }
  }
  return [...origins]
    .map((origin) => ({ origin, headers: frameHeaders(tabId, frameUrl, `${origin}/`) }))
    .filter((site) => site.headers.length > 0);
}

function pinHeaders(url: string, ...earlier: string[]): void {
  for (const sent of [url, ...earlier]) {
    const headers = recentHeaders(sentHeaders, sent, SENT_HEADERS_TTL_MS);
    if (headers.length > 0) {
      rememberHeaders(pinnedHeaders, url, headers, PINNED_HEADERS_LIMIT);
      return;
    }
  }
}

function sessionHeaders(headers: chrome.webRequest.HttpHeader[] | undefined): CapturedHeader[] {
  const kept: CapturedHeader[] = [];
  for (const header of headers ?? []) {
    const name = header.name.toLowerCase();
    if (SESSION_HEADERS.has(name) && typeof header.value === 'string' && header.value) {
      kept.push({ name, value: header.value });
    }
  }
  return kept;
}

function reportCandidate(
  candidate: CandidateReport,
  frame?: { tabId: number; url: string },
): void {
  if (!candidate.url) {
    return;
  }

  const now = Date.now();
  // A page that shows known media again reports it, so the capture follows the user.
  const key = [
    wholeFile(candidate.url),
    candidate.filename ?? '',
    candidate.size_bytes ?? '',
    candidate.page_url,
  ].join('\u0000');
  const last = seen.get(key);
  if (last !== undefined && now - last < DEDUP_WINDOW_MS) {
    return;
  }

  seen.set(key, now);
  if (seen.size > DEDUP_LIMIT) {
    for (const [seenKey, at] of seen) {
      if (now - at >= DEDUP_WINDOW_MS) {
        seen.delete(seenKey);
      }
    }
  }

  if (greeted && connection?.readyState === WebSocket.OPEN) {
    const sent = headersFor(candidate.url);
    const headers =
      sent.length > 0 || !frame ? sent : frameHeaders(frame.tabId, frame.url, candidate.url);
    connection.send(
      JSON.stringify({
        kind: 'candidate',
        ...candidate,
        ...(headers.length > 0 ? { headers } : {}),
      }),
    );
    return;
  }

  enqueue(JSON.stringify({ kind: 'candidate', ...candidate }));
}

function reportSource(
  source: {
    source_url: string;
    page_url: string;
    page_title: string | null;
    document: unknown;
  },
  frame?: { tabId: number; url: string },
): void {
  const ready = greeted && connection?.readyState === WebSocket.OPEN;
  const headers = ready && frame ? sourceSites(frame.tabId, frame.url, source.document) : [];
  const message = JSON.stringify({
    kind: 'source',
    ...source,
    ...(headers.length > 0 ? { headers } : {}),
  });
  if (new TextEncoder().encode(message).byteLength > MAX_SOURCE_MESSAGE_BYTES) {
    void count('source_too_large');
    return;
  }

  if (ready) {
    connection?.send(message);
    return;
  }

  enqueue(message);
}

// Memory only: the body carries the player's attestation, so it is never queued.
const sentPlaybackSessions = new Map<string, number>();

function reportPlaybackSession(details: chrome.webRequest.OnBeforeRequestDetails): void {
  if (
    details.method !== 'POST' ||
    details.tabId < 0 ||
    !useBrowserSession ||
    !serverFeatures.has(PLAYBACK_SESSION_FEATURE) ||
    !greeted ||
    connection?.readyState !== WebSocket.OPEN
  ) {
    return;
  }
  let url: URL;
  try {
    url = new URL(details.url);
  } catch {
    return;
  }
  if (
    url.protocol !== 'https:' ||
    !PLAYBACK_HOST.test(url.hostname) ||
    url.pathname !== '/videoplayback' ||
    url.searchParams.get('sabr') !== '1'
  ) {
    return;
  }
  const chunks = (details.requestBody?.raw ?? []).flatMap((part) =>
    part.bytes ? [new Uint8Array(part.bytes)] : [],
  );
  const length = chunks.reduce((total, chunk) => total + chunk.byteLength, 0);
  if (length === 0 || length > MAX_PLAYBACK_SESSION_BYTES) {
    return;
  }

  // Each video has its own id, so a feed that moves on is reported at once.
  const key = `${details.tabId} ${url.searchParams.get('id') ?? ''}`;
  const now = Date.now();
  if (now - (sentPlaybackSessions.get(key) ?? 0) < PLAYBACK_SESSION_INTERVAL_MS) {
    return;
  }
  sentPlaybackSessions.delete(key);
  sentPlaybackSessions.set(key, now);
  while (sentPlaybackSessions.size > PLAYBACK_SESSION_LIMIT) {
    const oldest = sentPlaybackSessions.keys().next().value;
    if (oldest === undefined) {
      break;
    }
    sentPlaybackSessions.delete(oldest);
  }

  let binary = '';
  for (const chunk of chunks) {
    for (const byte of chunk) {
      binary += String.fromCharCode(byte);
    }
  }
  connection.send(
    JSON.stringify({ kind: 'playback_session', url: details.url, body: btoa(binary) }),
  );
}

function finishDownloadRequest(response: DownloadResponse): void {
  const request = downloadRequests.shift();
  if (request) {
    clearTimeout(request.timer);
    request.resolve(response);
  }
}

function finishFormatRequest(response: FormatResponse): void {
  const request = formatRequests.shift();
  if (request) {
    clearTimeout(request.timer);
    request.resolve(response);
  }
}

function finishStatusRequest(response: DownloadStatusResponse): void {
  const request = statusRequests.shift();
  if (request) {
    clearTimeout(request.timer);
    request.resolve(response);
  }
}

async function waitForCaptureConnection(): Promise<boolean> {
  connect();
  const deadline = Date.now() + 6000;
  while (
    !connection ||
    connection.readyState !== WebSocket.OPEN ||
    !greeted
  ) {
    if (Date.now() >= deadline) {
      return false;
    }
    await new Promise((resolve) => setTimeout(resolve, 100));
  }
  return true;
}

// A content script may name the post a video belongs to, but only on the
// tab's own origin, so a page cannot steer lookups to another site.
function formatPage(tabUrl: string, hint: unknown): string {
  if (typeof hint !== 'string') {
    return tabUrl;
  }
  try {
    const page = new URL(hint);
    return page.origin === new URL(tabUrl).origin ? page.href : tabUrl;
  } catch {
    return tabUrl;
  }
}

async function requestPageFormats(pageUrl: string): Promise<FormatResponse> {
  if (!(await waitForCaptureConnection())) {
    return { kind: 'unavailable', reason: 'connection_unavailable' };
  }

  return new Promise((resolve) => {
    const timer = setTimeout(() => {
      const index = formatRequests.findIndex((request) => request.resolve === resolve);
      if (index >= 0) {
        formatRequests.splice(index, 1);
      }
      resolve({ kind: 'unavailable', reason: 'timeout' });
    }, 15000);
    formatRequests.push({ resolve, timer });
    connection?.send(JSON.stringify({ kind: 'list_formats', page_url: pageUrl }));
  });
}

async function requestPageDownload(
  pageUrl: string,
  captureId: number,
  format?: string,
  directory?: string,
  filename?: string,
): Promise<DownloadResponse> {
  if (!(await waitForCaptureConnection())) {
    return { kind: 'unavailable', reason: 'connection_unavailable' };
  }

  return new Promise((resolve) => {
    const timer = setTimeout(() => {
      const index = downloadRequests.findIndex((request) => request.resolve === resolve);
      if (index >= 0) {
        downloadRequests.splice(index, 1);
      }
      resolve({ kind: 'unavailable', reason: 'timeout' });
    }, 6000);
    downloadRequests.push({ resolve, timer });
    connection?.send(
      JSON.stringify({
        kind: 'download_page',
        page_url: pageUrl,
        capture_id: captureId,
        format,
        directory,
        filename,
      }),
    );
  });
}

// Gunda shows a started download in its own window, as a desktop download
// manager does, so the browser dialog can close.
async function showDownloadWindow(id: unknown): Promise<{ shown: boolean }> {
  if (typeof id !== 'number' || !Number.isSafeInteger(id) || id <= 0) {
    return { shown: false };
  }
  try {
    const response = (await chrome.runtime.sendNativeMessage(NATIVE_HOST_NAME, {
      kind: 'show_download',
      version: NATIVE_HOST_PROTOCOL_VERSION,
      id,
    })) as { kind?: string } | undefined;
    return { shown: response?.kind === 'shown' };
  } catch {
    return { shown: false };
  }
}

async function chooseDownloadFolder(): Promise<{ path?: string; error?: string }> {
  try {
    const response = (await chrome.runtime.sendNativeMessage(NATIVE_HOST_NAME, {
      kind: 'choose_directory',
      version: NATIVE_HOST_PROTOCOL_VERSION,
    })) as { kind?: string; path?: string; message?: string };
    if (response.kind === 'directory' && typeof response.path === 'string') {
      return { path: response.path };
    }
    return {
      error: response.message || 'The folder picker did not return a folder.',
    };
  } catch {
    return { error: 'Gunda could not open the folder picker.' };
  }
}

function openDownloadWindow(
  pageUrl: string,
  pageTitle: string | undefined,
  message: Extract<RuntimeMessage, { kind: 'open-download' }>,
): void {
  const url = new URL(chrome.runtime.getURL('download.html'));
  url.searchParams.set('page_url', pageUrl);
  url.searchParams.set('capture_id', String(message.capture_id));
  url.searchParams.set('format', message.format);
  url.searchParams.set('label', message.label);
  url.searchParams.set('details', message.details);
  if (message.directory) {
    url.searchParams.set('directory', message.directory);
  }
  url.searchParams.set(
    'filename',
    message.filename ?? titleFilename(pageTitle ?? '', 'mp4'),
  );
  void chrome.windows.create({
    url: url.href,
    type: 'popup',
    width: 560,
    height: 560,
  });
}

function titleFilename(title: string, extension: string): string {
  const cleaned = title
    .replace(/\s*-\s*YouTube\s*$/i, '')
    .replace(/\s*-\s*Google Drive\s*$/i, '')
    .replace(/\s*\|\s*(Instagram|Facebook|Google Drive)\s*$/i, '')
    .replace(/[~/\\?%*:|"<>\u0000-\u001f]/g, ' ')
    .replace(/\s+/g, ' ')
    .trim()
    .slice(0, 180);
  const name = cleaned || 'download';
  return /\.[a-z0-9]{2,5}$/i.test(name) ? name : `${name}.${extension}`;
}

async function requestDownloadStatus(id: number): Promise<DownloadStatusResponse> {
  if (!(await waitForCaptureConnection())) {
    return { kind: 'unavailable', reason: 'connection_unavailable' };
  }

  return new Promise((resolve) => {
    const timer = setTimeout(() => {
      const index = statusRequests.findIndex((request) => request.resolve === resolve);
      if (index >= 0) {
        statusRequests.splice(index, 1);
      }
      resolve({ kind: 'unavailable', reason: 'timeout' });
    }, 5000);
    statusRequests.push({ resolve, timer });
    connection?.send(JSON.stringify({ kind: 'download_status', id }));
  });
}

function headerValue(headers: chrome.webRequest.HttpHeader[] | undefined, name: string): string | null {
  const found = headers?.find((header) => header.name.toLowerCase() === name);
  return found?.value ?? null;
}

function dispositionFilename(header: string | null): string | null {
  if (!header) {
    return null;
  }
  const extended = /filename\*\s*=\s*(?:UTF-8|utf-8)''([^;]+)/i.exec(header)?.[1];
  const quoted = /filename\s*=\s*"([^"]*)"/i.exec(header)?.[1];
  const bare = /filename\s*=\s*([^;]+)/i.exec(header)?.[1];
  const raw = extended ?? quoted ?? bare;
  if (!raw) {
    return null;
  }
  let value = raw.trim();
  if (extended) {
    try {
      value = decodeURIComponent(value);
    } catch {
      // Keep the raw value when the header is not valid percent-encoding.
    }
  }
  const name = downloadFilename(value);
  return name && name.length > 0 ? name : null;
}

function declaredSize(value: string | number | null | undefined): number | null {
  if (value === null || value === undefined || value === '') {
    return null;
  }
  const bytes = Number(value);
  return Number.isSafeInteger(bytes) && bytes > 0 ? bytes : null;
}

function essence(contentType: string | null): string {
  return (contentType ?? '').split(';')[0]?.trim().toLowerCase() ?? '';
}

function looksLikeMedia(url: string, contentType: string): boolean {
  return (
    MEDIA_TYPES.test(contentType) ||
    PLAYLIST_TYPES.test(contentType) ||
    MEDIA_EXTENSIONS.test(new URL(url).pathname)
  );
}

function isSegment(url: string, contentType: string): boolean {
  return SEGMENT_TYPES.test(contentType) || SEGMENT_EXTENSIONS.test(new URL(url).pathname);
}

function wholeFile(url: string): string {
  const parsed = new URL(url);
  const kept = parsed.search
    .slice(1)
    .split('&')
    .filter((field) => field && !RANGE_FIELD.test(field));
  parsed.search = kept.join('&');
  return parsed.href;
}

function hasRangeField(url: string): boolean {
  return new URL(url).search.slice(1).split('&').some((field) => RANGE_FIELD.test(field));
}

// The size of the whole file, when a response is one piece of it.
function rangeTotal(contentRange: string): number | null {
  const total = /^bytes\s+(?:\d+-\d+|\*)\/(\d+)$/i.exec(contentRange.trim())?.[1];
  return total === undefined ? null : declaredSize(total);
}

function downloadFilename(filename: string | undefined): string | null {
  const name = filename?.split(/[\\/]/).pop()?.trim();
  return name ? [...name].slice(0, 200).join('') : null;
}

const declaredFilenames = new Map<string, { name: string; at: number }>();
const DECLARED_FILENAME_TTL_MS = 5 * 60 * 1000;

function rememberDeclaredFilename(url: string, name: string): void {
  const now = Date.now();
  declaredFilenames.set(url, { name, at: now });
  for (const [key, entry] of declaredFilenames) {
    if (now - entry.at >= DECLARED_FILENAME_TTL_MS) {
      declaredFilenames.delete(key);
    }
  }
}

function declaredFilename(url: string): string | null {
  const entry = declaredFilenames.get(url);
  return entry && Date.now() - entry.at < DECLARED_FILENAME_TTL_MS ? entry.name : null;
}

function urlBasename(url: string): string | null {
  try {
    const last = new URL(url).pathname.split('/').pop() ?? '';
    let decoded = last;
    try {
      decoded = decodeURIComponent(last);
    } catch {
      // Keep the raw path segment when it is not valid percent-encoding.
    }
    return downloadFilename(decoded);
  } catch {
    return null;
  }
}

function schemeHost(url: string): { scheme: string; host: string } {
  try {
    const parsed = new URL(url);
    return { scheme: parsed.protocol, host: parsed.host };
  } catch {
    return { scheme: '', host: '' };
  }
}

async function rememberDownload(
  item: chrome.downloads.DownloadItem,
  outcome: BrowserDownloadOutcome,
  reason: string | null = null,
): Promise<void> {
  const { scheme, host } = schemeHost(item.url);
  const diagnostic: BrowserDownloadDiagnostic = {
    at: Date.now(),
    scheme,
    host,
    mime: item.mime || '',
    filename: downloadFilename(item.filename),
    by_extension: Boolean(item.byExtensionId),
    outcome,
    reason,
  };
  await chrome.storage.session.set({ last_download: diagnostic });
}

function rememberFor(map: Map<number, number>, id: number): void {
  const now = Date.now();
  map.set(id, now);
  for (const [key, at] of map) {
    if (now - at >= HANDLED_DOWNLOAD_TTL_MS) {
      map.delete(key);
    }
  }
}

// Chrome does not always expose byExtensionId on download creation, so a
// restored download is recognised by the URL it was started with.
function downloadKey(url: string): string {
  try {
    const parsed = new URL(url);
    parsed.hash = '';
    return parsed.href;
  } catch {
    return url;
  }
}

function rememberRestoredDownload(url: string): void {
  const now = Date.now();
  restoredDownloads.set(downloadKey(url), now + HANDLED_DOWNLOAD_TTL_MS);
  for (const [key, expires] of restoredDownloads) {
    if (expires <= now) {
      restoredDownloads.delete(key);
    }
  }
}

function takeRestoredDownload(url: string): boolean {
  const key = downloadKey(url);
  const expires = restoredDownloads.get(key);
  if (expires === undefined) {
    return false;
  }
  restoredDownloads.delete(key);
  return expires > Date.now();
}

function reportBrowserDownload(
  item: chrome.downloads.DownloadItem,
  outcome: BrowserDownloadOutcome = 'kept',
  reason: string | null = null,
): void {
  if (reportedDownloads.has(item.id)) {
    return;
  }
  rememberFor(reportedDownloads, item.id);

  if (item.byExtensionId) {
    void count('ignored_by_extension');
    void rememberDownload(item, 'ignored_extension');
    return;
  }
  if (!/^https?:/i.test(item.url)) {
    void count('ignored_non_http');
    void rememberDownload(item, 'ignored_non_http');
    return;
  }

  void count('browser_download');
  void rememberDownload(item, outcome, reason);
  reportCandidate({
    url: item.url,
    content_type: item.mime || null,
    size_bytes: declaredSize(item.fileSize) ?? declaredSize(item.totalBytes),
    page_url: /^https?:/i.test(item.referrer) ? item.referrer : item.url,
    page_title: null,
    filename: downloadFilename(item.filename),
  });
}

function canInterceptBrowserDownload(item: chrome.downloads.DownloadItem): boolean {
  return (
    !item.byExtensionId &&
    /^https?:/i.test(item.url) &&
    greeted &&
    connection?.readyState === WebSocket.OPEN &&
    serverFeatures.has(BROWSER_DOWNLOAD_FEATURE)
  );
}

type BrowserDownloadPrompt = {
  download_id: number;
  url: string;
  content_type: string | null;
  size_bytes: number | null;
  page_url: string;
  page_title: string | null;
  filename: string;
  directory: string;
};

async function requestBrowserDownload(
  prompt: BrowserDownloadPrompt,
  directory: string,
  filename: string,
): Promise<DownloadResponse> {
  if (!(await waitForCaptureConnection())) {
    return { kind: 'unavailable', reason: 'connection_unavailable' };
  }

  return new Promise((resolve) => {
    const timer = setTimeout(() => {
      const index = downloadRequests.findIndex((request) => request.resolve === resolve);
      if (index >= 0) {
        downloadRequests.splice(index, 1);
      }
      resolve({ kind: 'unavailable', reason: 'timeout' });
    }, BROWSER_DOWNLOAD_TIMEOUT_MS);
    downloadRequests.push({ resolve, timer });
    const headers = headersFor(prompt.url);
    pinnedHeaders.delete(prompt.url);
    connection?.send(
      JSON.stringify({
        kind: 'download_browser',
        url: prompt.url,
        content_type: prompt.content_type,
        size_bytes: prompt.size_bytes,
        page_url: prompt.page_url,
        page_title: prompt.page_title,
        filename,
        directory,
        ...(headers.length > 0 ? { headers } : {}),
      }),
    );
  });
}

function cancelBrowserDownload(id: number): Promise<boolean> {
  return new Promise((resolve) => {
    try {
      chrome.downloads.cancel(id, () => {
        if (chrome.runtime.lastError) {
          // The browser may have finished the file before Start was pressed.
          removeBrowserDownloadFile(id, resolve);
          return;
        }
        eraseBrowserDownload(id, resolve);
      });
    } catch {
      resolve(false);
    }
  });
}

function eraseBrowserDownload(id: number, resolve: (value: boolean) => void): void {
  try {
    chrome.downloads.erase({ id }, () => {
      void chrome.runtime.lastError;
      resolve(true);
    });
  } catch {
    resolve(true);
  }
}

function removeBrowserDownloadFile(
  id: number,
  resolve: (value: boolean) => void,
): void {
  try {
    chrome.downloads.removeFile(id, () => {
      if (chrome.runtime.lastError) {
        resolve(false);
        return;
      }
      eraseBrowserDownload(id, resolve);
    });
  } catch {
    resolve(false);
  }
}

function filenameExtension(filename: string | null): string | null {
  if (!filename) {
    return null;
  }
  const match = /\.([a-z0-9]{1,10})$/i.exec(filename);
  return match?.[1]?.toLowerCase() ?? null;
}

function mimeExtension(mime: string | null): string | null {
  const known: Record<string, string> = {
    'application/pdf': 'pdf',
    'application/zip': 'zip',
    'audio/mpeg': 'mp3',
    'audio/mp4': 'm4a',
    'video/mp4': 'mp4',
    'video/quicktime': 'mov',
    'video/webm': 'webm',
    'video/x-flv': 'flv',
    'video/x-matroska': 'mkv',
  };
  return known[essence(mime)] ?? null;
}

function urlExtension(url: string): string | null {
  try {
    return filenameExtension(new URL(url).pathname.split('/').pop() ?? null);
  } catch {
    return null;
  }
}

const GENERIC_FILENAME_STEMS = new Set([
  'attachment',
  'blob',
  'document',
  'download',
  'file',
  'get',
  'index',
  'media',
  'play',
  'stream',
  'uc',
  'video',
]);

function isGenericDownloadName(name: string): boolean {
  const stem = name
    .replace(/\.[a-z0-9]{1,10}$/i, '')
    .replace(/\s*\(\d+\)$/, '')
    .trim()
    .toLowerCase();
  return GENERIC_FILENAME_STEMS.has(stem);
}

function isGenericPageTitle(title: string): boolean {
  const lower = title.trim().toLowerCase();
  return (
    lower === 'drive' ||
    lower === 'google drive' ||
    lower.startsWith('google drive - ') ||
    lower.startsWith('google drive:')
  );
}

function browserFilename(
  item: chrome.downloads.DownloadItem,
  pageTitle: string | null,
  declaredName: string | null,
): string {
  const browserName = downloadFilename(item.filename);
  const extension =
    filenameExtension(browserName) ??
    filenameExtension(declaredName) ??
    mimeExtension(item.mime) ??
    urlExtension(item.finalUrl || item.url) ??
    'bin';

  if (browserName && !isGenericDownloadName(browserName)) {
    return browserName;
  }
  if (declaredName && !isGenericDownloadName(declaredName)) {
    return declaredName;
  }

  const fromUrl = urlBasename(item.finalUrl || item.url);
  if (fromUrl && filenameExtension(fromUrl) && !isGenericDownloadName(fromUrl)) {
    return fromUrl;
  }

  if (pageTitle && !isGenericPageTitle(pageTitle)) {
    const fromTitle = titleFilename(pageTitle, extension);
    if (!isGenericDownloadName(fromTitle)) {
      return fromTitle;
    }
  }
  for (const candidate of [browserName, declaredName]) {
    if (candidate && filenameExtension(candidate)) {
      return candidate;
    }
  }
  return `download.${extension}`;
}

function driveFileId(url: string): string | null {
  try {
    const parsed = new URL(url);
    const host = parsed.hostname.toLowerCase();
    if (host.endsWith('drive.google.com')) {
      const match = /^\/file\/d\/([A-Za-z0-9_-]{10,})/.exec(parsed.pathname);
      return match?.[1] ?? null;
    }
    if (
      host.endsWith('googleusercontent.com') ||
      host.endsWith('usercontent.google.com')
    ) {
      const id = parsed.searchParams.get('id');
      return id && /^[A-Za-z0-9_-]{10,}$/.test(id) ? id : null;
    }
  } catch {
    // Fall through to the other page resolution steps.
  }
  return null;
}

async function pageForReferrer(
  referrer: string,
  downloadUrl: string,
): Promise<{ url: string; title: string | null } | null> {
  try {
    const tabs = await chrome.tabs.query({});
    const fileId = driveFileId(downloadUrl);
    if (fileId) {
      const drive = tabs.find(
        (candidate) => candidate.url && driveFileId(candidate.url) === fileId,
      );
      if (drive?.url && /^https?:/i.test(drive.url)) {
        return { url: drive.url, title: drive.title ?? null };
      }
    }
    if (/^https?:/i.test(referrer)) {
      let wanted: URL | null = null;
      try {
        wanted = new URL(referrer);
      } catch {
        // Keep the active tab fallback below.
      }
      const tab =
        tabs.find((candidate) => candidate.url === referrer) ??
        tabs.find((candidate) => {
          if (!candidate.url || !wanted) {
            return false;
          }
          try {
            const current = new URL(candidate.url);
            return (
              current.origin === wanted.origin &&
              current.pathname === wanted.pathname
            );
          } catch {
            return false;
          }
        });
      if (tab?.url && /^https?:/i.test(tab.url)) {
        return { url: referrer, title: tab.title ?? null };
      }
    }

    const active = tabs.find(
      (candidate) => candidate.active && candidate.url && /^https?:/i.test(candidate.url),
    );
    if (active?.url) {
      return { url: active.url, title: active.title ?? null };
    }
  } catch {
    // The tabs permission may be unavailable in an incognito split.
  }
  return null;
}

function parentDirectory(filename: string | undefined): string {
  const value = filename?.trim();
  if (!value) {
    return '';
  }
  const index = Math.max(value.lastIndexOf('\\'), value.lastIndexOf('/'));
  return index > 0 ? value.slice(0, index) : '';
}

async function browserDirectory(item: chrome.downloads.DownloadItem): Promise<string> {
  try {
    const stored = await chrome.storage.local.get('browser_directory');
    const last =
      typeof stored.browser_directory === 'string'
        ? stored.browser_directory.trim()
        : '';
    if (last) {
      return last;
    }
  } catch {
    // Fall back to the folder Chrome is using.
  }
  return parentDirectory(item.filename);
}

async function browserDownloadPrompt(
  item: chrome.downloads.DownloadItem,
): Promise<BrowserDownloadPrompt> {
  const downloadUrl = /^https?:/i.test(item.finalUrl) ? item.finalUrl : item.url;
  pinHeaders(downloadUrl, item.url);
  const page = await pageForReferrer(item.referrer, downloadUrl);
  const pageUrl =
    page?.url ??
    (/^https?:/i.test(item.referrer) ? item.referrer : item.finalUrl || item.url);
  const pageTitle = page?.title ?? null;

  return {
    download_id: item.id,
    url: downloadUrl,
    content_type: item.mime || null,
    size_bytes: declaredSize(item.fileSize) ?? declaredSize(item.totalBytes),
    page_url: pageUrl,
    page_title: pageTitle,
    filename: browserFilename(
      item,
      pageTitle,
      declaredFilename(downloadUrl) ?? declaredFilename(item.url),
    ),
    directory: await browserDirectory(item),
  };
}

function openBrowserDownloadWindow(prompt: BrowserDownloadPrompt): Promise<boolean> {
  const url = new URL(chrome.runtime.getURL('download.html'));
  url.searchParams.set('browser_prompt', '1');
  url.searchParams.set('download_id', String(prompt.download_id));
  url.searchParams.set('url', prompt.url);
  if (prompt.content_type) {
    url.searchParams.set('content_type', prompt.content_type);
  }
  if (prompt.size_bytes !== null) {
    url.searchParams.set('size_bytes', String(prompt.size_bytes));
  }
  url.searchParams.set('page_url', prompt.page_url);
  if (prompt.page_title) {
    url.searchParams.set('page_title', prompt.page_title);
  }
  url.searchParams.set('filename', prompt.filename);
  url.searchParams.set('directory', prompt.directory);
  return new Promise((resolve) => {
    try {
      chrome.windows.create(
        {
          url: url.href,
          type: 'popup',
          width: 560,
          height: 560,
        },
        (created) => {
          resolve(!chrome.runtime.lastError && created !== undefined);
        },
      );
    } catch {
      resolve(false);
    }
  });
}

function restoreBrowserDownload(prompt: BrowserDownloadPrompt): Promise<boolean> {
  return new Promise((resolve) => {
    try {
      rememberRestoredDownload(prompt.url);
      chrome.downloads.download(
        {
          url: prompt.url,
          filename: prompt.filename,
          conflictAction: 'uniquify',
          saveAs: false,
        },
        (id) => {
          const error = chrome.runtime.lastError;
          const restored = typeof id === 'number' && !error;
          if (!restored) {
            restoredDownloads.delete(downloadKey(prompt.url));
          }
          resolve(restored);
        },
      );
    } catch {
      restoredDownloads.delete(downloadKey(prompt.url));
      resolve(false);
    }
  });
}

async function rememberBrowserPrompt(
  prompt: BrowserDownloadPrompt,
  outcome: BrowserDownloadOutcome,
  reason: string | null,
): Promise<void> {
  const { scheme, host } = schemeHost(prompt.url);
  await chrome.storage.session.set({
    last_download: {
      at: Date.now(),
      scheme,
      host,
      mime: prompt.content_type ?? '',
      filename: downloadFilename(prompt.filename),
      by_extension: false,
      outcome,
      reason,
    },
  });
}

async function promptBrowserDownload(
  item: chrome.downloads.DownloadItem,
): Promise<void> {
  const cancelled = await cancelBrowserDownload(item.id);
  if (!cancelled) {
    await count('browser_download_cancel_failed');
    await count('browser_download_kept');
    reportBrowserDownload(item, 'kept', 'cancel_failed');
    return;
  }

  let prompt: BrowserDownloadPrompt;
  try {
    prompt = await browserDownloadPrompt(item);
  } catch {
    await restoreBrowserDownload({
      download_id: item.id,
      url: /^https?:/i.test(item.finalUrl) ? item.finalUrl : item.url,
      content_type: item.mime || null,
      size_bytes: declaredSize(item.fileSize) ?? declaredSize(item.totalBytes),
      page_url: item.url,
      page_title: null,
      filename: browserFilename(item, null, null),
      directory: '',
    });
    await count('browser_download_kept');
    reportBrowserDownload(item, 'kept', 'prompt_failed');
    return;
  }

  const opened = await openBrowserDownloadWindow(prompt);
  if (!opened) {
    await restoreBrowserDownload(prompt);
    await count('browser_download_kept');
    reportBrowserDownload(item, 'kept', 'prompt_failed');
    return;
  }

  await count('browser_download_prompted');
}

type BrowserPromptMessage = Extract<
  RuntimeMessage,
  { kind: 'start-browser-download' | 'cancel-browser-download' }
>;

function browserPromptFromMessage(
  message: BrowserPromptMessage,
): BrowserDownloadPrompt {
  return {
    download_id: message.download_id,
    url: message.url,
    content_type: message.content_type,
    size_bytes: message.size_bytes,
    page_url: message.page_url,
    page_title: message.page_title,
    filename: message.filename.trim(),
    directory: message.directory.trim(),
  };
}

async function startBrowserDownload(
  message: Extract<RuntimeMessage, { kind: 'start-browser-download' }>,
): Promise<DownloadResponse> {
  const prompt = browserPromptFromMessage(message);
  if (!prompt.directory || !prompt.filename) {
    return { kind: 'unavailable', reason: 'invalid_destination' };
  }
  if (!Number.isSafeInteger(prompt.download_id) || prompt.download_id < 0) {
    return { kind: 'unavailable', reason: 'invalid_download' };
  }

  if (!(await waitForCaptureConnection())) {
    await count('browser_download_kept');
    await rememberBrowserPrompt(prompt, 'kept', 'connection_unavailable');
    await restoreBrowserDownload(prompt);
    return { kind: 'unavailable', reason: 'connection_unavailable' };
  }

  const response = await requestBrowserDownload(
    prompt,
    prompt.directory,
    prompt.filename,
  );
  if (response.kind === 'queued') {
    await chrome.storage.local.set({ browser_directory: prompt.directory });
    await count('browser_download_intercepted');
    await rememberBrowserPrompt(prompt, 'intercepted', null);
    return response;
  }

  await count('browser_download_kept');
  await restoreBrowserDownload(prompt);
  await rememberBrowserPrompt(prompt, 'kept', response.reason);
  return response;
}

async function keepBrowserDownload(
  message: Extract<RuntimeMessage, { kind: 'cancel-browser-download' }>,
): Promise<{ restored: boolean }> {
  const prompt = browserPromptFromMessage(message);
  if (!prompt.url || !Number.isSafeInteger(prompt.download_id)) {
    return { restored: false };
  }

  const restored = await restoreBrowserDownload(prompt);
  if (restored) {
    await count('browser_download_kept');
    await rememberBrowserPrompt(prompt, 'kept', 'prompt_cancelled');
  } else {
    await rememberBrowserPrompt(prompt, 'kept', 'restore_failed');
  }
  return { restored };
}

function beginBrowserIntercept(item: chrome.downloads.DownloadItem): boolean {
  if (handledDownloads.has(item.id) || !canInterceptBrowserDownload(item)) {
    return false;
  }

  rememberFor(handledDownloads, item.id);
  void promptBrowserDownload(item);
  return true;
}

async function attribute(tabId: number): Promise<{ url: string; title: string | null } | null> {
  try {
    const tab = await chrome.tabs.get(tabId);
    if (!tab.url || !/^https?:/i.test(tab.url)) {
      return null;
    }
    return { url: tab.url, title: tab.title ?? null };
  } catch {
    return null;
  }
}

function runtimeMessage(value: unknown): RuntimeMessage | null {
  if (!value || typeof value !== 'object' || !('kind' in value)) {
    return null;
  }

  const message = value as RuntimeMessage;
  if (message.kind === 'candidate' && typeof message.url === 'string') {
    return message;
  }
  if (
    message.kind === 'source' &&
    typeof message.source_url === 'string' &&
    message.document !== null &&
    typeof message.document === 'object'
  ) {
    return message;
  }
  if (
    (message.kind === 'start-browser-download' ||
      message.kind === 'cancel-browser-download') &&
    typeof message.url === 'string' &&
    typeof message.page_url === 'string' &&
    typeof message.filename === 'string' &&
    typeof message.directory === 'string'
  ) {
    return message;
  }
  return message.kind === 'reconnect' ||
    message.kind === 'forget' ||
    message.kind === 'list-formats' ||
    message.kind === 'download-status' ||
    message.kind === 'show-download' ||
    message.kind === 'open-download' ||
    message.kind === 'choose-folder' ||
    message.kind === 'start-download'
    ? message
    : null;
}

chrome.webRequest.onResponseStarted.addListener(
  (details) => {
    if (details.tabId < 0) {
      return;
    }

    const contentType = essence(headerValue(details.responseHeaders, 'content-type'));
    if (details.type !== 'media' && !looksLikeMedia(details.url, contentType)) {
      return;
    }

    if (isSegment(details.url, contentType)) {
      return;
    }
    // A piece of a file is reported as the file: the daemon drops the range fields.
    const contentRange = headerValue(details.responseHeaders, 'content-range');
    let size: number | null = null;
    if (contentRange) {
      size = rangeTotal(contentRange);
    } else if (details.statusCode === 200 && !hasRangeField(details.url)) {
      size = declaredSize(headerValue(details.responseHeaders, 'content-length'));
    }

    void attribute(details.tabId).then((page) => {
      if (page) {
        reportCandidate({
          url: details.url,
          content_type: contentType || null,
          size_bytes: size,
          page_url: page.url,
          page_title: page.title,
        });
      }
    });
  },
  {
    urls: ['<all_urls>'],
    types: ['media', 'xmlhttprequest', 'other', 'object', 'sub_frame'],
  },
  ['responseHeaders'],
);

chrome.webRequest.onBeforeRequest.addListener(
  (details) => {
    reportPlaybackSession(details);
    return undefined;
  },
  { urls: ['https://*.googlevideo.com/videoplayback*'], types: ['xmlhttprequest', 'other'] },
  ['requestBody'],
);

chrome.webRequest.onSendHeaders.addListener(
  (details) => {
    if (!useBrowserSession || details.tabId < 0 || !/^https?:/i.test(details.url)) {
      return;
    }
    const headers = sessionHeaders(details.requestHeaders);
    if (headers.length > 0) {
      rememberHeaders(sentHeaders, details.url, headers, SENT_HEADERS_LIMIT);
    }
    const site = headers.filter((header) => SITE_HEADERS.has(header.name));
    if (site.length > 0) {
      rememberHeaders(
        siteHeaders,
        `${details.tabId} ${new URL(details.url).origin}`,
        site,
        SITE_HEADERS_LIMIT,
      );
    }
  },
  {
    urls: ['<all_urls>'],
    types: ['main_frame', 'sub_frame', 'media', 'xmlhttprequest', 'other', 'object'],
  },
  ['requestHeaders', 'extraHeaders'],
);

chrome.webRequest.onHeadersReceived.addListener(
  (details) => {
    const name = dispositionFilename(
      headerValue(details.responseHeaders, 'content-disposition'),
    );
    if (name) {
      rememberDeclaredFilename(details.url, name);
    }
    return undefined;
  },
  {
    urls: ['<all_urls>'],
    types: ['main_frame', 'object', 'other', 'sub_frame'],
  },
  ['responseHeaders'],
);

chrome.downloads.onCreated.addListener((item) => {
  if (handledDownloads.has(item.id)) {
    return;
  }
  if (takeRestoredDownload(item.url)) {
    rememberFor(handledDownloads, item.id);
    return;
  }
  if (beginBrowserIntercept(item)) {
    return;
  }
  reportBrowserDownload(item);
});

chrome.runtime.onMessage.addListener((value: unknown, sender, sendResponse) => {
  const message = runtimeMessage(value);
  if (!message) {
    return;
  }

  if (message.kind === 'reconnect') {
    disconnect();
    connect();
    return;
  }

  if (message.kind === 'forget') {
    pendingEpoch += 1;
    pendingLoad = Promise.resolve();
    pending.length = 0;
    savePending();
    disconnect();
    connect();
    return;
  }

  if (message.kind === 'list-formats') {
    if (!sender.tab?.url || !/^https?:/i.test(sender.tab.url)) {
      return;
    }
    void requestPageFormats(formatPage(sender.tab.url, message.page_url)).then(sendResponse);
    return true;
  }

  if (message.kind === 'download-status') {
    void requestDownloadStatus(message.id).then(sendResponse);
    return true;
  }

  if (message.kind === 'show-download') {
    void showDownloadWindow(message.id).then(sendResponse);
    return true;
  }

  if (message.kind === 'start-browser-download') {
    void startBrowserDownload(message).then(sendResponse);
    return true;
  }

  if (message.kind === 'cancel-browser-download') {
    void keepBrowserDownload(message).then(sendResponse);
    return true;
  }

  if (message.kind === 'open-download') {
    if (!sender.tab?.url || !/^https?:/i.test(sender.tab.url)) {
      return;
    }
    openDownloadWindow(sender.tab.url, sender.tab.title, message);
    sendResponse({ opened: true });
    return;
  }

  if (message.kind === 'choose-folder') {
    void chooseDownloadFolder().then(sendResponse);
    return true;
  }

  if (message.kind === 'start-download') {
    void requestPageDownload(
      message.page_url,
      message.capture_id,
      message.format,
      message.directory,
      message.filename,
    ).then(sendResponse);
    return true;
  }

  if (!sender.tab?.url || !/^https?:/i.test(sender.tab.url)) {
    return;
  }

  const frame =
    sender.tab.id !== undefined
      ? { tabId: sender.tab.id, url: sender.url ?? sender.tab.url }
      : undefined;

  if (message.kind === 'source') {
    reportSource(
      {
        source_url: message.source_url,
        page_url: sender.tab.url,
        page_title: sender.tab.title ?? null,
        document: message.document,
      },
      frame,
    );
    return;
  }

  if (message.kind === 'candidate') {
    reportCandidate(
      {
        url: message.url,
        content_type: message.content_type ?? null,
        size_bytes: message.size_bytes ?? null,
        page_url: sender.tab.url,
        page_title: sender.tab.title ?? null,
      },
      frame,
    );
  }
});

void loadPending().then(() => {
  if (pending.length > 0) {
    connect();
  }
});

chrome.runtime.onInstalled.addListener(() => connect());
chrome.runtime.onStartup.addListener(() => connect());

void chrome.alarms.create('gunda-capture-keepalive', { periodInMinutes: 1 });
chrome.alarms.onAlarm.addListener((alarm) => {
  if (alarm.name === 'gunda-capture-keepalive') {
    connect();
  }
});
