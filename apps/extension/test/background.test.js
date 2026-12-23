import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import test from 'node:test';
import vm from 'node:vm';

const source = readFileSync(new URL('../dist/background.js', import.meta.url), 'utf8');

function install({
  initialSession = {},
  localValues = {},
  tabs = [{ url: 'https://example.com/reports', title: 'Example' }],
  nativeResponse = { kind: 'error' },
} = {}) {
  const session = { ...initialSession };
  const nativeMessages = [];
  const local = { ...localValues };
  const sockets = [];
  const cancelled = [];
  const erased = [];
  const removedFiles = [];
  const createdWindows = [];
  const restoredDownloads = [];
  let downloadListener = null;
  let runtimeMessageListener = null;
  let headersListener = null;
  let sendHeadersListener = null;
  let beforeRequestListener = null;
  let responseListener = null;
  let cancelFails = false;
  let removalFails = false;

  class MockWebSocket {
    static CONNECTING = 0;
    static OPEN = 1;
    static CLOSED = 3;

    constructor(url) {
      this.url = url;
      this.readyState = MockWebSocket.CONNECTING;
      this.listeners = new Map();
      this.sent = [];
      sockets.push(this);
    }

    addEventListener(name, listener) {
      const listeners = this.listeners.get(name) ?? [];
      listeners.push(listener);
      this.listeners.set(name, listeners);
    }

    send(data) {
      this.sent.push(data);
    }

    close() {
      this.readyState = MockWebSocket.CLOSED;
      this.emit('close', {});
    }

    emit(name, event) {
      for (const listener of this.listeners.get(name) ?? []) {
        listener(event);
      }
    }

    open() {
      this.readyState = MockWebSocket.OPEN;
      this.emit('open', {});
    }

    message(value) {
      this.emit('message', { data: JSON.stringify(value) });
    }
  }

  const storage = (values) => ({
    async get(key) {
      if (typeof key === 'string') {
        return { [key]: values[key] };
      }
      return { ...values };
    },
    async set(next) {
      Object.assign(values, next);
    },
    async remove(keys) {
      for (const key of keys) {
        delete values[key];
      }
    },
    async clear() {
      for (const key of Object.keys(values)) {
        delete values[key];
      }
    },
  });

  const chrome = {
    storage: {
      local: storage(local),
      session: storage(session),
    },
    runtime: {
      lastError: undefined,
      connectNative() {
        throw new Error('native host unavailable');
      },
      sendNativeMessage: async (_host, message) => {
        nativeMessages.push(message);
        return nativeResponse;
      },
      getURL: (path) => `chrome-extension://test/${path}`,
      onInstalled: { addListener() {} },
      onStartup: { addListener() {} },
      onMessage: {
        addListener(listener) {
          runtimeMessageListener = listener;
        },
      },
    },
    downloads: {
      onCreated: {
        addListener(listener) {
          downloadListener = listener;
        },
      },
      cancel(id, callback) {
        cancelled.push(id);
        if (cancelFails) {
          chrome.runtime.lastError = { message: 'cancel failed' };
          callback?.();
          chrome.runtime.lastError = undefined;
          return;
        }
        callback?.();
      },
      erase(query, callback) {
        erased.push(query.id);
        const outer = chrome.runtime.lastError;
        chrome.runtime.lastError = undefined;
        callback?.();
        chrome.runtime.lastError = outer;
      },
      removeFile(id, callback) {
        removedFiles.push(id);
        const outer = chrome.runtime.lastError;
        chrome.runtime.lastError = removalFails ? { message: 'remove failed' } : undefined;
        callback?.();
        chrome.runtime.lastError = outer;
      },
      download(options, callback) {
        restoredDownloads.push(options);
        callback?.(1000 + restoredDownloads.length);
      },
    },
    windows: {
      create(options, callback) {
        const created = { id: createdWindows.length + 1, ...options };
        createdWindows.push(created);
        callback?.(created);
        return Promise.resolve(created);
      },
      onRemoved: { addListener() {} },
      remove(_id, callback) {
        callback?.();
      },
    },
    webRequest: {
      onBeforeRequest: {
        addListener(listener) {
          beforeRequestListener = listener;
        },
      },
      onSendHeaders: {
        addListener(listener) {
          sendHeadersListener = listener;
        },
      },
      onResponseStarted: {
        addListener(listener) {
          responseListener = listener;
        },
      },
      onHeadersReceived: {
        addListener(listener) {
          headersListener = listener;
        },
      },
    },
    tabs: {
      async get() {
        return { url: 'https://example.com/page', title: 'Example' };
      },
      async query() {
        return tabs;
      },
    },
    alarms: {
      create() {},
      onAlarm: { addListener() {} },
    },
  };

  const context = vm.createContext({
    chrome,
    console,
    URL,
    TextEncoder,
    btoa,
    setTimeout,
    clearTimeout,
    WebSocket: MockWebSocket,
  });

  vm.runInContext(source, context);

  return {
    local,
    session,
    sockets,
    cancelled,
    erased,
    removedFiles,
    createdWindows,
    restoredDownloads,
    nativeMessages,
    failCancellation() {
      cancelFails = true;
    },
    failRemoval() {
      removalFails = true;
    },
    reconnect() {
      assert.ok(
        runtimeMessageListener,
        'the runtime message listener is registered',
      );
      runtimeMessageListener({ kind: 'reconnect' }, {}, () => {});
    },
    triggerDownload(item) {
      assert.ok(downloadListener, 'the browser download listener is registered');
      downloadListener(item);
    },
    triggerPlayerRequest(details) {
      assert.ok(beforeRequestListener, 'the request body listener is registered');
      beforeRequestListener(details);
    },
    triggerRequest(details) {
      assert.ok(sendHeadersListener, 'the request header listener is registered');
      sendHeadersListener(details);
    },
    triggerResponse(details) {
      assert.ok(responseListener, 'the response listener is registered');
      responseListener(details);
    },
    triggerHeaders(details) {
      assert.ok(headersListener, 'the response header listener is registered');
      headersListener(details);
    },
    send(message, sender = {}) {
      assert.ok(
        runtimeMessageListener,
        'the runtime message listener is registered',
      );
      return new Promise((resolve) => {
        const result = runtimeMessageListener(message, sender, resolve);
        if (result !== true) {
          resolve(undefined);
        }
      });
    },
  };
}

async function settle() {
  for (let index = 0; index < 8; index += 1) {
    await new Promise((resolve) => setImmediate(resolve));
  }
}

async function connected({ features = ['browser_download'], tabs, settings = {} } = {}) {
  const harness = install({
    localValues: {
      endpoint: 'ws://127.0.0.1:1/capture',
      token: 'a'.repeat(64),
      ...settings,
    },
    tabs,
  });
  harness.reconnect();
  await settle();
  const socket = harness.sockets[0];
  assert.ok(socket, 'the reconnect opens a socket');
  socket.open();
  await settle();
  socket.message({ kind: 'ready', version: 3, features });
  await settle();
  return { ...harness, socket };
}

function downloadItem(overrides = {}) {
  return {
    id: 42,
    url: 'https://example.com/files/report.pdf',
    finalUrl: 'https://example.com/files/report.pdf',
    mime: 'application/pdf',
    referrer: 'https://example.com/reports',
    filename: '/home/user/Downloads/report.pdf',
    fileSize: 8_000_000_000,
    totalBytes: 8_000_000_000,
    byExtensionId: undefined,
    ...overrides,
  };
}

function promptParameters(window) {
  return new URL(window.url).searchParams;
}

function startMessage(window, overrides = {}) {
  const parameters = promptParameters(window);
  const size = parameters.get('size_bytes');
  return {
    kind: 'start-browser-download',
    download_id: Number(parameters.get('download_id')),
    url: parameters.get('url') ?? '',
    content_type: parameters.get('content_type'),
    size_bytes: size === null ? null : Number(size),
    page_url: parameters.get('page_url') ?? '',
    page_title: parameters.get('page_title'),
    directory: parameters.get('directory') ?? '',
    filename: parameters.get('filename') ?? '',
    ...overrides,
  };
}

function browserDownloadRequest(socket) {
  return socket.sent
    .map((entry) => JSON.parse(entry))
    .find((entry) => entry.kind === 'download_browser');
}

test('a pending download survives a worker restart and is sent after pairing', async () => {
  const message = JSON.stringify({
    kind: 'candidate',
    url: 'https://example.com/files/report.pdf',
    content_type: 'application/pdf',
    page_url: 'https://example.com/reports',
    page_title: null,
    filename: 'report.pdf',
  });
  const { session, sockets } = install({
    initialSession: { pending: [message] },
    localValues: {
      endpoint: 'ws://127.0.0.1:1/capture',
      token: 'a'.repeat(64),
    },
  });

  await settle();
  assert.equal(sockets.length, 1);

  const socket = sockets[0];
  socket.open();
  await settle();
  socket.message({ kind: 'ready', version: 3 });
  await settle();

  assert.deepEqual(socket.sent.map((entry) => JSON.parse(entry)), [
    { kind: 'hello', version: 3, token: 'a'.repeat(64), agent: 'gunda-capture/0.1.0' },
    {
      kind: 'candidate',
      url: 'https://example.com/files/report.pdf',
      content_type: 'application/pdf',
      page_url: 'https://example.com/reports',
      page_title: null,
      filename: 'report.pdf',
    },
  ]);
  assert.equal(session.pending.length, 0);
});

test('reports made before the connection opens share one socket', async () => {
  const { sockets, send } = install({
    localValues: {
      endpoint: 'ws://127.0.0.1:1/capture',
      token: 'a'.repeat(64),
    },
  });
  await settle();
  const tab = { tab: { url: 'https://example.com/reports', title: 'Example' } };

  void send({ kind: 'candidate', url: 'https://example.com/files/a.mp4' }, tab);
  void send({ kind: 'candidate', url: 'https://example.com/files/b.mp4' }, tab);
  await settle();

  assert.equal(sockets.length, 1);
});

test('a replaced socket closing late keeps the current connection', async () => {
  const harness = await connected();
  harness.reconnect();
  await settle();
  const current = harness.sockets[1];
  current.open();
  await settle();
  current.message({ kind: 'ready', version: 3, features: ['browser_download'] });
  await settle();

  harness.sockets[0].emit('close', {});
  const tab = { tab: { url: 'https://example.com/watch', title: 'Example' } };
  const response = harness.send({ kind: 'list-formats' }, tab);
  await settle();
  current.message({ kind: 'formats_unavailable', reason: 'no_capture' });

  assert.deepEqual(JSON.parse(JSON.stringify(await response)), {
    kind: 'unavailable',
    reason: 'no_capture',
  });
  assert.equal(harness.sockets.length, 2);
});

test('a source report names the page that supplied it', async () => {
  const { socket, send } = await connected();

  await send(
    {
      kind: 'source',
      source_url: 'https://www.instagram.com/api/graphql?query=reel',
      document: {
        data: {
          media: {
            video_versions: [
              {
                url: 'https://cdn.example.com/reel.mp4',
                width: 1080,
                height: 1920,
              },
            ],
          },
        },
      },
    },
    {
      tab: {
        url: 'https://www.instagram.com/reel/example/',
        title: 'A reel',
      },
    },
  );
  await settle();

  const source = socket.sent
    .map((entry) => JSON.parse(entry))
    .find((entry) => entry.kind === 'source');
  assert.ok(source);
  assert.equal(
    source.source_url,
    'https://www.instagram.com/api/graphql?query=reel',
  );
  assert.equal(source.page_url, 'https://www.instagram.com/reel/example/');
  assert.equal(source.page_title, 'A reel');
  assert.equal(source.document.data.media.video_versions[0].width, 1080);
});

test('a format request uses the post page only on the tab origin', async () => {
  const { socket, send } = await connected();
  const tab = { tab: { url: 'https://www.instagram.com/', title: 'Instagram' } };

  void send({ kind: 'list-formats', page_url: 'https://www.instagram.com/p/ABC123/' }, tab);
  void send({ kind: 'list-formats', page_url: 'https://evil.example/p/ABC123/' }, tab);
  await settle();

  const pages = socket.sent
    .map((entry) => JSON.parse(entry))
    .filter((entry) => entry.kind === 'list_formats')
    .map((entry) => entry.page_url);
  assert.deepEqual(pages, [
    'https://www.instagram.com/p/ABC123/',
    'https://www.instagram.com/',
  ]);
});

test('a started download is shown in the Gunda window', async () => {
  const { send, nativeMessages } = install({ nativeResponse: { kind: 'shown' } });

  const response = await send({ kind: 'show-download', id: 42 });

  assert.deepEqual(JSON.parse(JSON.stringify(response)), { shown: true });
  assert.deepEqual(JSON.parse(JSON.stringify(nativeMessages)), [
    { kind: 'show_download', version: 1, id: 42 },
  ]);
});

test('a download window is not requested for an invalid id', async () => {
  const { send, nativeMessages } = install({ nativeResponse: { kind: 'shown' } });

  const response = await send({ kind: 'show-download', id: -1 });

  assert.deepEqual(JSON.parse(JSON.stringify(response)), { shown: false });
  assert.equal(nativeMessages.length, 0);
});

test('a failed native host keeps progress in the browser dialog', async () => {
  const { send } = install();

  const response = await send({ kind: 'show-download', id: 42 });

  assert.deepEqual(JSON.parse(JSON.stringify(response)), { shown: false });
});

test('a browser download is counted and kept when the channel is unavailable', async () => {
  const { session, triggerDownload } = install();

  triggerDownload(downloadItem());
  await settle();

  assert.equal(session.stats.browser_download, 1);
  assert.equal(Array.isArray(session.pending), true);
  assert.equal(session.pending.length, 1);

  const message = JSON.parse(session.pending[0]);
  assert.equal(message.kind, 'candidate');
  assert.equal(message.url, 'https://example.com/files/report.pdf');
  assert.equal(message.content_type, 'application/pdf');
  assert.equal(message.filename, 'report.pdf');
});

test('downloads started by extensions are counted without being queued', async () => {
  const { session, triggerDownload } = install();

  triggerDownload(
    downloadItem({ byExtensionId: 'another-extension' }),
  );
  await settle();

  assert.equal(session.stats.ignored_by_extension, 1);
  assert.equal(session.pending, undefined);
});

test('downloads with a non-HTTP URL are counted without being queued', async () => {
  const { session, triggerDownload } = install();

  triggerDownload(
    downloadItem({ url: 'blob:https://example.com/1234' }),
  );
  await settle();

  assert.equal(session.stats.ignored_non_http, 1);
  assert.equal(session.pending, undefined);
});

test('a browser download opens a prompt and starts only after Start', async () => {
  const {
    socket,
    session,
    local,
    cancelled,
    erased,
    createdWindows,
    triggerDownload,
    send,
  } = await connected();

  triggerDownload(downloadItem());
  await settle();

  assert.deepEqual(cancelled, [42]);
  assert.deepEqual(erased, [42]);
  assert.equal(createdWindows.length, 1);
  assert.equal(browserDownloadRequest(socket), undefined);

  const parameters = promptParameters(createdWindows[0]);
  assert.equal(parameters.get('browser_prompt'), '1');
  assert.equal(parameters.get('download_id'), '42');
  assert.equal(parameters.get('url'), 'https://example.com/files/report.pdf');
  assert.equal(parameters.get('content_type'), 'application/pdf');
  assert.equal(parameters.get('size_bytes'), '8000000000');
  assert.equal(parameters.get('page_url'), 'https://example.com/reports');
  assert.equal(parameters.get('page_title'), 'Example');
  assert.equal(parameters.get('filename'), 'report.pdf');
  assert.equal(parameters.get('directory'), '/home/user/Downloads');

  const responsePromise = send(startMessage(createdWindows[0]));
  await settle();

  assert.deepEqual(cancelled, [42]);
  assert.deepEqual(erased, [42]);

  const request = browserDownloadRequest(socket);
  assert.ok(request);
  assert.equal(request.url, 'https://example.com/files/report.pdf');
  assert.equal(request.content_type, 'application/pdf');
  assert.equal(request.size_bytes, 8_000_000_000);
  assert.equal(request.page_url, 'https://example.com/reports');
  assert.equal(request.page_title, 'Example');
  assert.equal(request.filename, 'report.pdf');
  assert.equal(request.directory, '/home/user/Downloads');

  socket.message({ kind: 'download_queued', id: 7 });
  const response = await responsePromise;
  assert.equal(response.kind, 'queued');
  assert.equal(response.id, 7);
  await settle();

  assert.equal(session.stats.browser_download_prompted, 1);
  assert.equal(session.stats.browser_download_intercepted, 1);
  assert.equal(session.last_download.outcome, 'intercepted');
  assert.equal(local.browser_directory, '/home/user/Downloads');
});

const SESSION_REQUEST = {
  tabId: 3,
  url: 'https://media.example.com/private/video.m3u8',
  requestHeaders: [
    { name: 'Cookie', value: 'session=abc' },
    { name: 'Referer', value: 'https://example.com/watch' },
    { name: 'Accept-Language', value: 'en' },
  ],
};

function playlistResponse() {
  return {
    tabId: 3,
    url: SESSION_REQUEST.url,
    type: 'xmlhttprequest',
    statusCode: 200,
    responseHeaders: [{ name: 'content-type', value: 'application/vnd.apple.mpegurl' }],
  };
}

const SESSION_FEATURES = ['browser_download', 'browser_session'];

test('a captured resource carries the session headers the browser sent', async () => {
  const { socket, triggerRequest, triggerResponse } = await connected({
    features: SESSION_FEATURES,
  });

  triggerRequest(SESSION_REQUEST);
  triggerResponse(playlistResponse());
  await settle();

  const candidate = socket.sent
    .map((entry) => JSON.parse(entry))
    .find((entry) => entry.kind === 'candidate');
  assert.ok(candidate);
  assert.deepEqual(candidate.headers, [
    { name: 'cookie', value: 'session=abc' },
    { name: 'referer', value: 'https://example.com/watch' },
  ]);
});

test('a source report carries what the tab sends to each media site', async () => {
  const { socket, send, triggerRequest } = await connected({ features: SESSION_FEATURES });
  triggerRequest({
    tabId: 3,
    url: 'https://cdn.example.com/1/360.mp4',
    requestHeaders: [
      { name: 'Cookie', value: 'cdn=1' },
      { name: 'User-Agent', value: 'Browser/1.0' },
      { name: 'Referer', value: 'https://player.example.com/' },
    ],
  });

  await send(
    {
      kind: 'source',
      source_url: 'https://player.example.com/video/1/',
      document: {
        sources: [
          { src: 'https://cdn.example.com/1/360.mp4', quality: '360p' },
          { src: 'https://cdn.example.com/1/1080.mp4', quality: '1080p' },
        ],
      },
    },
    {
      tab: { id: 3, url: 'https://site.example.com/watch/1.html', title: 'A video' },
      url: 'https://player.example.com/video/1/',
    },
  );
  await settle();

  const source = socket.sent
    .map((entry) => JSON.parse(entry))
    .find((entry) => entry.kind === 'source');
  assert.deepEqual(source.headers, [
    {
      origin: 'https://cdn.example.com',
      headers: [
        { name: 'cookie', value: 'cdn=1' },
        { name: 'user-agent', value: 'Browser/1.0' },
        { name: 'referer', value: 'https://player.example.com/' },
      ],
    },
  ]);
});

test('media a page names before loading it gets the page session', async () => {
  const { socket, send, triggerRequest } = await connected({ features: SESSION_FEATURES });
  triggerRequest({
    tabId: 3,
    url: 'https://tube.example.com/videos/1/',
    requestHeaders: [
      { name: 'Cookie', value: 'site=1' },
      { name: 'User-Agent', value: 'Browser/1.0' },
    ],
  });

  await send(
    { kind: 'candidate', url: 'https://tube.example.com/get_file/1/a/1.mp4' },
    {
      tab: { id: 3, url: 'https://tube.example.com/videos/1/', title: 'A video' },
      url: 'https://tube.example.com/videos/1/#player',
    },
  );
  await settle();

  const candidate = socket.sent
    .map((entry) => JSON.parse(entry))
    .find((entry) => entry.kind === 'candidate');
  assert.deepEqual(candidate.headers, [
    { name: 'cookie', value: 'site=1' },
    { name: 'user-agent', value: 'Browser/1.0' },
    { name: 'referer', value: 'https://tube.example.com/videos/1/' },
  ]);
});

test('known media is reported again from another page', async () => {
  const { socket, send } = await connected();
  const url = 'https://video.example.com/master.m3u8';

  for (const page of [
    'https://x.example/home',
    'https://x.example/home',
    'https://x.example/someone/status/1',
  ]) {
    await send({ kind: 'candidate', url }, { tab: { id: 3, url: page, title: 'X' }, url: page });
  }
  await settle();

  const pages = socket.sent
    .map((entry) => JSON.parse(entry))
    .filter((entry) => entry.kind === 'candidate')
    .map((entry) => entry.page_url);
  assert.deepEqual(pages, ['https://x.example/home', 'https://x.example/someone/status/1']);
});

test('pieces of one file are reported once without a size', async () => {
  const { socket, triggerResponse } = await connected();

  for (const [start, end] of [
    [0, 999],
    [1000, 1999],
  ]) {
    triggerResponse({
      tabId: 3,
      url: `https://cdn.example.com/clip.mp4?sig=a%2Bb&bytestart=${start}&byteend=${end}`,
      type: 'xmlhttprequest',
      statusCode: 200,
      responseHeaders: [
        { name: 'content-type', value: 'video/mp4' },
        { name: 'content-length', value: '1000' },
      ],
    });
  }
  await settle();

  const candidates = socket.sent
    .map((entry) => JSON.parse(entry))
    .filter((entry) => entry.kind === 'candidate');
  assert.equal(candidates.length, 1);
  assert.equal(
    candidates[0].url,
    'https://cdn.example.com/clip.mp4?sig=a%2Bb&bytestart=0&byteend=999',
  );
  assert.equal(candidates[0].size_bytes, null);
});

test('a partial response is reported with the size of the whole file', async () => {
  const { socket, triggerResponse } = await connected();

  triggerResponse({
    tabId: 3,
    url: 'https://cdn.example.com/movie.mp4',
    type: 'media',
    statusCode: 206,
    responseHeaders: [
      { name: 'content-type', value: 'video/mp4' },
      { name: 'content-range', value: 'bytes 0-1023/52428800' },
      { name: 'content-length', value: '1024' },
    ],
  });
  await settle();

  const candidate = socket.sent
    .map((entry) => JSON.parse(entry))
    .find((entry) => entry.kind === 'candidate');
  assert.ok(candidate);
  assert.equal(candidate.size_bytes, 52428800);
});

test('a stream segment is not reported', async () => {
  const { socket, triggerResponse } = await connected();

  triggerResponse({
    tabId: 3,
    url: 'https://cdn.example.com/video/chunk-12.m4s',
    type: 'xmlhttprequest',
    statusCode: 200,
    responseHeaders: [{ name: 'content-type', value: 'video/iso.segment' }],
  });
  await settle();

  assert.ok(
    !socket.sent.map((entry) => JSON.parse(entry)).some((entry) => entry.kind === 'candidate'),
  );
});

test('session headers are never queued into browser storage', async () => {
  const harness = install();
  harness.triggerRequest(SESSION_REQUEST);
  harness.triggerResponse(playlistResponse());
  await settle();

  const queued = JSON.stringify(harness.session.pending ?? []);
  assert.match(queued, /video\.m3u8/);
  assert.doesNotMatch(queued, /session=abc/);
});

test('a daemon without the session capability receives no headers', async () => {
  const { socket, triggerRequest, triggerResponse } = await connected();

  triggerRequest(SESSION_REQUEST);
  triggerResponse(playlistResponse());
  await settle();

  const candidate = socket.sent
    .map((entry) => JSON.parse(entry))
    .find((entry) => entry.kind === 'candidate');
  assert.ok(candidate);
  assert.equal(candidate.headers, undefined);
});

test('turning the browser session off sends no headers', async () => {
  const { socket, triggerRequest, triggerResponse } = await connected({
    features: SESSION_FEATURES,
    settings: { use_browser_session: false },
  });

  triggerRequest(SESSION_REQUEST);
  triggerResponse(playlistResponse());
  await settle();

  const candidate = socket.sent
    .map((entry) => JSON.parse(entry))
    .find((entry) => entry.kind === 'candidate');
  assert.ok(candidate);
  assert.equal(candidate.headers, undefined);
});

const PLAYBACK_FEATURES = [...SESSION_FEATURES, 'playback_session'];

function playerRequest(overrides = {}) {
  return {
    tabId: 4,
    method: 'POST',
    url: 'https://rr1---sn-a.googlevideo.com/videoplayback?id=o-abc&sabr=1&rn=3',
    requestBody: { raw: [{ bytes: new Uint8Array([1, 2, 3]).buffer }] },
    ...overrides,
  };
}

function playbackSessions(socket) {
  return socket.sent
    .map((entry) => JSON.parse(entry))
    .filter((entry) => entry.kind === 'playback_session');
}

test('a player request reaches the daemon once per interval and is never stored', async () => {
  const harness = await connected({ features: PLAYBACK_FEATURES });

  harness.triggerPlayerRequest(playerRequest());
  harness.triggerPlayerRequest(playerRequest());
  harness.triggerPlayerRequest(
    playerRequest({ url: 'https://rr1---sn-a.googlevideo.com/videoplayback?id=o-next&sabr=1' }),
  );
  await settle();

  const sent = playbackSessions(harness.socket);
  assert.equal(sent.length, 2);
  assert.equal(sent[0].body, 'AQID');
  assert.match(sent[0].url, /id=o-abc/);
  assert.doesNotMatch(JSON.stringify(harness.session), /AQID/);
  assert.doesNotMatch(JSON.stringify(harness.local), /AQID/);
});

test('a player request is not sent without the capability or the browser session', async () => {
  const older = await connected({ features: SESSION_FEATURES });
  older.triggerPlayerRequest(playerRequest());
  const off = await connected({
    features: PLAYBACK_FEATURES,
    settings: { use_browser_session: false },
  });
  off.triggerPlayerRequest(playerRequest());
  await settle();

  assert.deepEqual(playbackSessions(older.socket), []);
  assert.deepEqual(playbackSessions(off.socket), []);
});

test('only SABR posts to the video host are sent', async () => {
  const { socket, triggerPlayerRequest } = await connected({ features: PLAYBACK_FEATURES });

  triggerPlayerRequest(playerRequest({ method: 'GET' }));
  triggerPlayerRequest(
    playerRequest({ url: 'https://rr1---sn-a.googlevideo.com/videoplayback?id=o-abc' }),
  );
  triggerPlayerRequest(
    playerRequest({ url: 'https://googlevideo.com.example/videoplayback?sabr=1' }),
  );
  triggerPlayerRequest(playerRequest({ requestBody: {} }));
  await settle();

  assert.deepEqual(playbackSessions(socket), []);
});

test('a browser download sends the session it was started with', async () => {
  const { socket, createdWindows, triggerDownload, triggerRequest, send } = await connected({
    features: SESSION_FEATURES,
  });

  triggerRequest({
    tabId: 3,
    url: 'https://example.com/files/report.pdf',
    requestHeaders: [{ name: 'Cookie', value: 'session=abc' }],
  });
  triggerDownload(downloadItem());
  await settle();
  void send(startMessage(createdWindows[0]));
  await settle();

  assert.deepEqual(browserDownloadRequest(socket).headers, [
    { name: 'cookie', value: 'session=abc' },
  ]);
});

test('a browser download is restored when the daemon refuses it', async () => {
  const {
    socket,
    session,
    cancelled,
    createdWindows,
    restoredDownloads,
    triggerDownload,
    send,
  } = await connected();

  triggerDownload(downloadItem());
  await settle();

  const responsePromise = send(startMessage(createdWindows[0]));
  await settle();

  assert.deepEqual(cancelled, [42]);
  assert.equal(restoredDownloads.length, 0);

  socket.message({ kind: 'download_unavailable', reason: 'capture_unavailable' });
  const response = await responsePromise;
  assert.equal(response.kind, 'unavailable');
  assert.equal(response.reason, 'capture_unavailable');
  await settle();

  assert.equal(restoredDownloads.length, 1);
  assert.equal(restoredDownloads[0].url, 'https://example.com/files/report.pdf');
  assert.equal(restoredDownloads[0].filename, 'report.pdf');
  assert.equal(session.stats.browser_download_kept, 1);
  assert.equal(session.last_download.outcome, 'kept');
  assert.equal(session.last_download.reason, 'capture_unavailable');
});

test('a browser download is not prompted without the daemon capability', async () => {
  const { socket, session, cancelled, createdWindows, triggerDownload } =
    await connected({ features: [] });

  triggerDownload(downloadItem());
  await settle();

  assert.deepEqual(cancelled, []);
  assert.equal(createdWindows.length, 0);
  assert.equal(browserDownloadRequest(socket), undefined);
  assert.ok(
    socket.sent
      .map((entry) => JSON.parse(entry))
      .some((entry) => entry.kind === 'candidate'),
  );
  assert.equal(session.stats.browser_download, 1);
});

test('a download started by another extension is not prompted', async () => {
  const { session, cancelled, createdWindows, triggerDownload } =
    await connected();

  triggerDownload(
    downloadItem({ byExtensionId: 'another-extension' }),
  );
  await settle();

  assert.deepEqual(cancelled, []);
  assert.equal(createdWindows.length, 0);
  assert.equal(session.stats.ignored_by_extension, 1);
  assert.equal(session.last_download.outcome, 'ignored_extension');
});

test('a blob download is not prompted', async () => {
  const { session, cancelled, createdWindows, triggerDownload } =
    await connected();

  triggerDownload(
    downloadItem({ url: 'blob:https://example.com/1234' }),
  );
  await settle();

  assert.deepEqual(cancelled, []);
  assert.equal(createdWindows.length, 0);
  assert.equal(session.stats.ignored_non_http, 1);
  assert.equal(session.last_download.scheme, 'blob:');
  assert.equal(session.last_download.outcome, 'ignored_non_http');
});

test('a finished browser download is removed before the prompt when Chrome refuses to cancel it', async () => {
  const {
    socket,
    cancelled,
    erased,
    removedFiles,
    createdWindows,
    triggerDownload,
    send,
    failCancellation,
  } = await connected();
  failCancellation();

  triggerDownload(downloadItem());
  await settle();

  assert.equal(createdWindows.length, 1);
  assert.deepEqual(cancelled, [42]);
  assert.deepEqual(removedFiles, [42]);
  assert.deepEqual(erased, [42]);

  const responsePromise = send(startMessage(createdWindows[0]));
  await settle();

  const request = browserDownloadRequest(socket);
  assert.ok(request);
  assert.equal(request.url, 'https://example.com/files/report.pdf');

  socket.message({ kind: 'download_queued', id: 7 });
  const response = await responsePromise;
  assert.equal(response.kind, 'queued');
  assert.equal(response.id, 7);
});

test('a browser download keeps running when Chrome cannot cancel or remove it', async () => {
  const {
    socket,
    session,
    cancelled,
    restoredDownloads,
    createdWindows,
    triggerDownload,
    failCancellation,
    failRemoval,
  } = await connected();
  failCancellation();
  failRemoval();

  triggerDownload(downloadItem());
  await settle();

  assert.deepEqual(cancelled, [42]);
  assert.equal(createdWindows.length, 0);
  assert.equal(restoredDownloads.length, 0);
  assert.equal(browserDownloadRequest(socket), undefined);
  assert.equal(session.stats.browser_download_cancel_failed, 1);
  assert.equal(session.stats.browser_download_kept, 1);
  assert.equal(session.last_download.outcome, 'kept');
  assert.equal(session.last_download.reason, 'cancel_failed');
});

test('cancelling the prompt restores the browser download', async () => {
  const {
    socket,
    session,
    cancelled,
    createdWindows,
    restoredDownloads,
    triggerDownload,
    send,
  } = await connected();

  triggerDownload(downloadItem());
  await settle();
  assert.equal(createdWindows.length, 1);
  assert.deepEqual(cancelled, [42]);

  const response = await send(
    startMessage(createdWindows[0], { kind: 'cancel-browser-download' }),
  );
  assert.equal(response.restored, true);
  await settle();

  assert.equal(restoredDownloads.length, 1);
  assert.equal(restoredDownloads[0].url, 'https://example.com/files/report.pdf');
  assert.equal(restoredDownloads[0].filename, 'report.pdf');
  assert.equal(browserDownloadRequest(socket), undefined);
  assert.equal(session.stats.browser_download_kept, 1);
  assert.equal(session.last_download.outcome, 'kept');
  assert.equal(session.last_download.reason, 'prompt_cancelled');

  // Chrome reports the restored item without byExtensionId; it must not prompt again.
  triggerDownload(downloadItem({ id: 1001 }));
  await settle();
  assert.equal(createdWindows.length, 1);
  assert.equal(browserDownloadRequest(socket), undefined);

  // The restore marker is one-shot, so a new user download of the URL prompts.
  triggerDownload(downloadItem({ id: 1002 }));
  await settle();
  assert.equal(createdWindows.length, 2);
});

test('a generic Drive filename uses the page title', async () => {
  const { createdWindows, triggerDownload } = await connected({
    tabs: [
      {
        url: 'https://drive.google.com/file/d/abc123456789/view',
        title: 'My video - Google Drive',
      },
    ],
  });

  triggerDownload(
    downloadItem({
      url: 'https://drive.google.com/uc?export=download&id=abc123456789',
      finalUrl:
        'https://drive.usercontent.google.com/download?id=abc123456789&export=download',
      referrer:
        'https://drive.usercontent.google.com/download?id=abc123456789&export=download',
      filename: '/home/user/Downloads/download.mp4',
      mime: 'video/mp4',
    }),
  );
  await settle();

  const parameters = promptParameters(createdWindows[0]);
  assert.equal(parameters.get('filename'), 'My video.mp4');
  assert.equal(
    parameters.get('page_url'),
    'https://drive.google.com/file/d/abc123456789/view',
  );
  assert.equal(
    parameters.get('url'),
    'https://drive.usercontent.google.com/download?id=abc123456789&export=download',
  );
});

test('a generic download without a real name falls back to a plain name', async () => {
  const { createdWindows, triggerDownload } = await connected({
    tabs: [
      {
        url: 'https://drive.google.com/file/d/xyz123456789/view',
        title: 'Google Drive: Aviso de verificação de vírus',
      },
    ],
  });

  triggerDownload(
    downloadItem({
      url: 'https://drive.google.com/uc?export=download&id=other987654321',
      finalUrl:
        'https://drive.usercontent.google.com/download?id=other987654321&export=download',
      referrer: 'https://drive.google.com/file/d/xyz123456789/view',
      filename: '/home/user/Downloads/uc',
      mime: 'video/mp4',
    }),
  );
  await settle();

  const parameters = promptParameters(createdWindows[0]);
  assert.equal(parameters.get('filename'), 'download.mp4');
});

test('a browser download uses the name the server declared', async () => {
  const { createdWindows, triggerDownload, triggerHeaders } = await connected();

  triggerHeaders({
    url: 'https://example.com/files/report.pdf',
    responseHeaders: [
      {
        name: 'Content-Disposition',
        value: "attachment; filename*=UTF-8''Annual%20report.pdf",
      },
    ],
  });

  triggerDownload(
    downloadItem({
      filename: '/home/user/Downloads/download',
      mime: 'application/pdf',
    }),
  );
  await settle();

  const parameters = promptParameters(createdWindows[0]);
  assert.equal(parameters.get('filename'), 'Annual report.pdf');
});

test('a browser download uses the URL name instead of the page title', async () => {
  const { createdWindows, triggerDownload } = await connected();

  triggerDownload(
    downloadItem({
      url: 'https://cdn.example.com/files/Holiday%20clip.mp4',
      finalUrl: 'https://cdn.example.com/files/Holiday%20clip.mp4',
      filename: '/home/user/Downloads/download',
      mime: 'video/mp4',
    }),
  );
  await settle();

  const parameters = promptParameters(createdWindows[0]);
  assert.equal(parameters.get('filename'), 'Holiday clip.mp4');
});

test('a browser prompt prefers the final URL and keeps the known size', async () => {
  const { createdWindows, triggerDownload } = await connected();

  triggerDownload(
    downloadItem({
      url: 'https://example.com/download?id=42',
      finalUrl: 'https://cdn.example.com/files/movie.mp4',
      mime: 'video/mp4',
      filename: '/home/user/Downloads/movie.mp4',
      fileSize: 12_000_000,
      totalBytes: 12_000_000,
    }),
  );
  await settle();

  const parameters = promptParameters(createdWindows[0]);
  assert.equal(parameters.get('url'), 'https://cdn.example.com/files/movie.mp4');
  assert.equal(parameters.get('size_bytes'), '12000000');
});
