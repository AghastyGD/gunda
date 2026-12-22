const MEDIA_SELECTOR = 'video, audio, source';
const INSTAGRAM_MEDIA_PATH = /^\/(?:[^/]+\/)?(?:p|reels?|tv)\/[\w-]+\/?$/;
const FACEBOOK_MEDIA_PATH = /^\/(?:reel\/\d+|(?:[^/]+\/)?videos\/(?:[^/]+\/)?\d+|watch)\/?$/;
const REDDIT_POST_PATH = /\/comments\/([a-z0-9]+)(?:\/|$)/i;
const REDDIT_PLAYLIST_PATH = /\/(?:HLS|DASH)Playlist[^/]*\.(m3u8|mpd)$/i;
const SHADOW_RESCAN_MS = 500;
const OVERLAY_LABEL = 'Download with Gunda';
const OVERLAY_MARGIN = 8;
// Narrower players get the button without its label.
const COMPACT_BELOW = 260;
const DRAG_THRESHOLD = 4;
const FORMATS_FRESH_MS = 30_000;
const FORMATS_RETRY_MS = 1500;
const HOVER_LOOKUP_MS = 400;
const OVERLAY_POSITION_KEY = `overlay-position:${location.hostname}`;
const DOWNLOAD_ICON =
  '<svg width="17" height="17" viewBox="0 0 20 20" fill="none" aria-hidden="true"><path d="M10 2.75v8.5m0 0 3.5-3.5M10 11.25l-3.5-3.5M3.5 12.5v3.75h13V12.5" stroke="currentColor" stroke-width="2.6" stroke-linecap="round" stroke-linejoin="round"/></svg>';
const CHEVRON_ICON =
  '<svg width="14" height="14" viewBox="0 0 16 16" fill="none" aria-hidden="true"><path d="m4 6 4 4 4-4" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"/></svg>';
const OVERLAY_CSS = `
  .controls { all: initial; position: relative; display: inline-block; }
  .button {
    all: unset;
    box-sizing: border-box;
    display: inline-flex;
    align-items: center;
    justify-content: center;
    gap: 10px;
    padding: 8px 12px 8px 15px;
    border: 1px solid rgba(86, 98, 114, .6);
    border-radius: 999px;
    background: rgba(24, 28, 35, .94);
    color: #e8edf3;
    font: 500 13px/1 "Segoe UI Variable Text", "Segoe UI", system-ui, sans-serif;
    white-space: nowrap;
    cursor: pointer;
    touch-action: none;
    user-select: none;
    box-shadow: 0 4px 16px rgba(0, 0, 0, .4);
    opacity: .9;
    transition: background-color .12s ease, border-color .12s ease, opacity .12s ease;
  }
  .button:hover { background: rgba(34, 39, 48, .97); border-color: rgba(110, 124, 142, .7); opacity: 1; }
  .button:focus-visible { outline: 2px solid #519df0; outline-offset: 2px; opacity: 1; }
  .button:disabled { cursor: default; opacity: .62; }
  .button.dragging { cursor: grabbing; opacity: 1; }
  .button.compact { gap: 8px; padding: 8px 10px 8px 11px; }
  .button.compact .label { display: none; }
  .button svg { flex: none; }
  .icon { display: inline-flex; color: #3d8fef; }
  .menu {
    display: inline-flex;
    align-items: center;
    align-self: stretch;
    margin: -2px 0;
    padding-left: 10px;
    border-left: 1px solid rgba(255, 255, 255, .14);
    color: #c9d1db;
  }
  .panel {
    all: initial;
    box-sizing: border-box;
    display: none;
    position: absolute;
    top: calc(100% + 6px);
    right: 0;
    width: 236px;
    max-height: 320px;
    overflow: auto;
    padding: 4px;
    border: 1px solid rgba(86, 98, 114, .6);
    border-radius: 12px;
    background: rgba(24, 28, 35, .98);
    color: #e5ebf2;
    font-family: "Segoe UI Variable Text", "Segoe UI", system-ui, sans-serif;
    box-shadow: 0 10px 28px rgba(0, 0, 0, .45);
    pointer-events: auto;
    scrollbar-width: thin;
    scrollbar-color: #374352 transparent;
  }
  .above .panel { top: auto; bottom: calc(100% + 6px); }
  .start .panel { right: auto; left: 0; }
  .panel::-webkit-scrollbar { width: 8px; }
  .panel::-webkit-scrollbar-thumb { background: #374352; border-radius: 4px; }
  .group {
    padding: 8px 8px 3px;
    color: #9ba8b8;
    font: 600 10px/1.3 "Segoe UI Variable Text", "Segoe UI", system-ui, sans-serif;
  }
  .option {
    all: unset;
    box-sizing: border-box;
    display: block;
    width: 100%;
    padding: 8px;
    border-radius: 8px;
    color: #e8edf3;
    font: 600 12px/1.3 "Segoe UI Variable Text", "Segoe UI", system-ui, sans-serif;
    text-align: left;
    cursor: pointer;
  }
  .option:hover { background: #262c36; }
  .option:focus-visible { outline: 1px solid #519df0; outline-offset: -1px; }
  .option:disabled { cursor: default; opacity: .55; }
  .details {
    display: block;
    margin-top: 2px;
    color: #9ba8b8;
    font: 400 10px/1.35 "Segoe UI Variable Text", "Segoe UI", system-ui, sans-serif;
  }
`;
const overlays = new WeakMap<
  HTMLVideoElement,
  { host: HTMLElement; controls: HTMLElement; button: HTMLButtonElement; panel: HTMLElement }
>();
// Videos inside shadow roots are invisible to document queries, so every
// overlaid video is kept here for repositioning.
const overlaid = new Set<HTMLVideoElement>();
const watchedRoots = new WeakSet<ShadowRoot>();
const draggedButtons = new WeakSet<HTMLButtonElement>();
const formatLookups = new WeakMap<
  HTMLVideoElement,
  { key: string; at: number; result: Promise<FormatResponse | undefined> }
>();
const hoverLookups = new WeakMap<HTMLVideoElement, number>();
let lastShadowScan = 0;
// Fractions of the range from just outside one edge of the video to just
// outside the other, shared by every overlay on the site. Null keeps the
// default corner inside the video.
let overlayAnchor: { x: number; y: number } | null = null;

function extensionAlive(): boolean {
  try {
    return Boolean(chrome.runtime?.id);
  } catch {
    return false;
  }
}

async function sendRuntimeMessage<Response>(message: RuntimeMessage): Promise<Response | undefined> {
  if (!extensionAlive()) {
    removeExtensionUi();
    return undefined;
  }
  try {
    return (await chrome.runtime.sendMessage(message)) as Response | undefined;
  } catch {
    removeExtensionUi();
    return undefined;
  }
}

function removeExtensionUi(): void {
  for (const host of document.querySelectorAll<HTMLElement>('[data-gunda-overlay]')) {
    host.remove();
  }
}

function pageMessage(value: unknown): PageMessage | null {
  if (!value || typeof value !== 'object') {
    return null;
  }
  const message = value as Partial<PageMessage>;
  if (message.source !== 'gunda-page') {
    return null;
  }
  if (
    message.kind === 'source' &&
    typeof message.source_url === 'string' &&
    message.document !== null &&
    typeof message.document === 'object'
  ) {
    return message as PageSource;
  }
  return message.kind === 'candidate' && typeof message.url === 'string'
    ? (message as PageMedia)
    : message.kind === 'refresh'
      ? (message as PageRefresh)
      : null;
}

window.addEventListener('message', (event: MessageEvent<unknown>) => {
  if (event.source !== window || event.origin !== location.origin) {
    return;
  }

  const message = pageMessage(event.data);
  if (message?.kind === 'source') {
    void sendRuntimeMessage({
      kind: 'source',
      source_url: message.source_url,
      document: message.document,
    });
  } else if (message?.kind === 'candidate') {
    void sendRuntimeMessage({
      kind: 'candidate',
      url: message.url,
      content_type: null,
      size_bytes: null,
    });
  }
});

function positionOverlay(video: HTMLVideoElement): void {
  const overlay = overlays.get(video);
  if (!overlay) {
    return;
  }
  if (!video.isConnected) {
    overlay.host.remove();
    overlays.delete(video);
    overlaid.delete(video);
    return;
  }

  const rect = video.getBoundingClientRect();
  if (
    rect.width < 180 ||
    rect.height < 100 ||
    rect.bottom <= 8 ||
    rect.right <= 8 ||
    rect.top >= window.innerHeight ||
    rect.left >= window.innerWidth
  ) {
    overlay.host.style.display = 'none';
    return;
  }

  overlay.host.style.display = 'block';
  overlay.button.classList.toggle('compact', rect.width < COMPACT_BELOW);
  const width = overlay.button.offsetWidth;
  const height = overlay.button.offsetHeight;
  const left = overlayAnchor
    ? rect.left - width + overlayAnchor.x * (rect.width + width)
    : rect.right - width - OVERLAY_MARGIN;
  const top = overlayAnchor
    ? rect.top - height + overlayAnchor.y * (rect.height + height)
    : rect.top + OVERLAY_MARGIN;
  overlay.host.style.left = `${clamp(left, OVERLAY_MARGIN, window.innerWidth - width - OVERLAY_MARGIN)}px`;
  overlay.host.style.top = `${clamp(top, OVERLAY_MARGIN, window.innerHeight - height - OVERLAY_MARGIN)}px`;
  overlay.controls.classList.toggle('start', (overlayAnchor?.x ?? 1) < 0.5);
  overlay.controls.classList.toggle('above', (overlayAnchor?.y ?? 0) > 0.5);
}

function clamp(value: number, min: number, max: number): number {
  return Math.max(min, Math.min(value, max));
}

function anchorFraction(offset: number, span: number): number {
  return span > 0 ? clamp(offset / span, 0, 1) : 0;
}

function dragOverlay(video: HTMLVideoElement, button: HTMLButtonElement, start: PointerEvent): void {
  if (start.button !== 0) {
    return;
  }
  start.stopPropagation();
  const origin = button.getBoundingClientRect();
  let dragging = false;
  button.setPointerCapture(start.pointerId);

  const move = (event: PointerEvent): void => {
    const dx = event.clientX - start.clientX;
    const dy = event.clientY - start.clientY;
    if (!dragging && Math.hypot(dx, dy) < DRAG_THRESHOLD) {
      return;
    }
    dragging = true;
    button.classList.add('dragging');
    const rect = video.getBoundingClientRect();
    overlayAnchor = {
      x: anchorFraction(origin.left + dx - rect.left + origin.width, rect.width + origin.width),
      y: anchorFraction(origin.top + dy - rect.top + origin.height, rect.height + origin.height),
    };
    for (const overlaidVideo of overlaid) {
      positionOverlay(overlaidVideo);
    }
  };
  const end = (): void => {
    button.removeEventListener('pointermove', move);
    button.removeEventListener('pointerup', end);
    button.removeEventListener('pointercancel', end);
    button.classList.remove('dragging');
    if (!dragging) {
      return;
    }
    // The click that follows the release belongs to the drag.
    draggedButtons.add(button);
    window.setTimeout(() => draggedButtons.delete(button), 0);
    saveOverlayAnchor();
  };
  button.addEventListener('pointermove', move);
  button.addEventListener('pointerup', end);
  button.addEventListener('pointercancel', end);
}

function saveOverlayAnchor(): void {
  if (!extensionAlive()) {
    return;
  }
  chrome.storage.local.set({ [OVERLAY_POSITION_KEY]: overlayAnchor }).catch(() => undefined);
}

async function loadOverlayAnchor(): Promise<void> {
  if (!extensionAlive()) {
    return;
  }
  try {
    const stored = (await chrome.storage.local.get(OVERLAY_POSITION_KEY))[OVERLAY_POSITION_KEY] as
      | { x?: unknown; y?: unknown }
      | undefined;
    if (typeof stored?.x === 'number' && typeof stored.y === 'number') {
      overlayAnchor = { x: clamp(stored.x, 0, 1), y: clamp(stored.y, 0, 1) };
      refreshOverlays();
    }
  } catch {
    // The page keeps the default corner.
  }
}

function setButtonLabel(button: HTMLButtonElement, label: string): void {
  const span = button.querySelector<HTMLSpanElement>('.label');
  if (span) {
    span.textContent = label;
  } else {
    button.textContent = label;
  }
}

function setOverlayStatus(
  button: HTMLButtonElement,
  label: string,
  options: { busy?: boolean; resetAfter?: number } = {},
): void {
  setButtonLabel(button, label);
  button.disabled = options.busy === true;
  if (options.resetAfter) {
    window.setTimeout(() => {
      if (button.isConnected && button.textContent === label) {
        setButtonLabel(button, OVERLAY_LABEL);
        button.disabled = false;
      }
    }, options.resetAfter);
  }
}

function clearFormats(panel: HTMLElement): void {
  panel.replaceChildren();
  panel.style.display = 'none';
}

function closeFormats(button: HTMLButtonElement, panel: HTMLElement): void {
  clearFormats(panel);
  button.setAttribute('aria-expanded', 'false');
  setOverlayStatus(button, OVERLAY_LABEL);
}

function closeOpenFormats(except?: EventTarget[]): void {
  for (const video of overlaid) {
    const overlay = overlays.get(video);
    if (overlay?.panel.style.display === 'block' && !except?.includes(overlay.host)) {
      closeFormats(overlay.button, overlay.panel);
    }
  }
}

async function openDownloadStart(
  button: HTMLButtonElement,
  panel: HTMLElement,
  captureId: number,
  format: MediaFormat,
  directory: string | null,
  filename: string | null,
): Promise<void> {
  const opened = await sendRuntimeMessage<{ opened?: boolean }>({
    kind: 'open-download',
    capture_id: captureId,
    format: format.format,
    label: format.group ? `${format.group}: ${format.label}` : format.label,
    details: format.details,
    directory,
    filename,
  });
  if (opened !== undefined) {
    clearFormats(panel);
    button.setAttribute('aria-expanded', 'false');
    setOverlayStatus(button, OVERLAY_LABEL);
  } else {
    clearFormats(panel);
    button.setAttribute('aria-expanded', 'false');
    setOverlayStatus(button, 'Try again', { resetAfter: 3000 });
  }
}

function showFormats(
  button: HTMLButtonElement,
  panel: HTMLElement,
  captureId: number,
  formats: MediaFormat[],
  directory: string | null,
  filename: string | null,
): void {
  panel.replaceChildren();

  const groups = new Map<string | null, MediaFormat[]>();
  for (const format of formats) {
    const group = format.group ?? null;
    const entries = groups.get(group);
    if (entries) {
      entries.push(format);
    } else {
      groups.set(group, [format]);
    }
  }

  for (const [group, entries] of groups) {
    if (group) {
      const heading = document.createElement('div');
      heading.className = 'group';
      heading.textContent = group;
      panel.append(heading);
    }

    for (const format of entries) {
      panel.append(
        formatOption(button, panel, captureId, format, directory, filename),
      );
    }
  }

  panel.style.display = 'block';
  button.disabled = false;
  button.setAttribute('aria-expanded', 'true');
  setButtonLabel(button, OVERLAY_LABEL);
}

function formatOption(
  button: HTMLButtonElement,
  panel: HTMLElement,
  captureId: number,
  format: MediaFormat,
  directory: string | null,
  filename: string | null,
): HTMLButtonElement {
  const option = document.createElement('button');
  option.type = 'button';
  option.className = 'option';
  option.textContent = format.label;
  option.title = format.details;
  option.addEventListener('click', (event) => {
    event.preventDefault();
    event.stopPropagation();
    option.disabled = true;
    void openDownloadStart(
      button,
      panel,
      captureId,
      format,
      directory,
      filename,
    );
  });

  const details = document.createElement('span');
  details.className = 'details';
  details.textContent = format.details;
  option.append(details);

  return option;
}

function onSite(domain: string): boolean {
  const host = location.hostname.toLowerCase();
  return host === domain || host.endsWith(`.${domain}`);
}

function mediaPageUrl(href: string): string | null {
  try {
    const url = new URL(href, location.href);
    if (url.origin !== location.origin) {
      return null;
    }
    if (onSite('instagram.com') && INSTAGRAM_MEDIA_PATH.test(url.pathname)) {
      return url.href;
    }
    if (
      onSite('facebook.com') &&
      FACEBOOK_MEDIA_PATH.test(url.pathname) &&
      (url.pathname.replace(/\/$/, '') !== '/watch' || url.searchParams.has('v'))
    ) {
      return url.href;
    }
  } catch {
    return null;
  }
  return null;
}

// Like `closest`, but continues past the shadow roots a player hides in.
function composedClosest(node: Element, selector: string): Element | null {
  let current: Element | null = node;
  while (current) {
    const found = current.closest(selector);
    if (found) {
      return found;
    }
    const root = current.getRootNode();
    current = root instanceof ShadowRoot ? root.host : null;
  }
  return null;
}

function redditPostPage(post: Element): URL | null {
  try {
    const page = new URL(post.getAttribute('permalink') ?? '', location.origin);
    return page.origin === location.origin && REDDIT_POST_PATH.test(page.pathname) ? page : null;
  } catch {
    return null;
  }
}

function redditPlaylist(url: string | null): URL | null {
  if (!url) {
    return null;
  }
  try {
    const playlist = new URL(url, location.href);
    return playlist.protocol === 'https:' &&
      playlist.hostname === 'v.redd.it' &&
      REDDIT_PLAYLIST_PATH.test(playlist.pathname)
      ? playlist
      : null;
  } catch {
    return null;
  }
}

// The player element that hosts the video names its playlist.
function redditVideoPlaylist(video: HTMLVideoElement, post: Element): URL | null {
  let current: Element | null = video;
  while (current && current !== post) {
    const playlist = redditPlaylist(current.getAttribute('src'));
    if (playlist) {
      return playlist;
    }
    const root = current.getRootNode();
    current = current.parentElement ?? (root instanceof ShadowRoot ? root.host : null);
  }
  for (const element of post.querySelectorAll('[src]')) {
    const playlist = redditPlaylist(element.getAttribute('src'));
    if (playlist) {
      return playlist;
    }
  }
  return null;
}

// Reddit renders posts as HTML, so the post is described to Gunda in the shape
// of Reddit's own post JSON to name the video and its title.
function reportRedditVideo(video: HTMLVideoElement): void {
  if (!onSite('reddit.com')) {
    return;
  }
  const post = composedClosest(video, 'shreddit-post');
  const page = post && redditPostPage(post);
  const id = page && REDDIT_POST_PATH.exec(page.pathname)?.[1];
  const playlist = post && redditVideoPlaylist(video, post);
  if (!post || !page || !id || !playlist) {
    return;
  }
  const field = playlist.pathname.toLowerCase().endsWith('.mpd') ? 'dash_url' : 'hls_url';
  void sendRuntimeMessage({
    kind: 'source',
    source_url: location.href,
    document: {
      id,
      permalink: page.pathname,
      title: post.getAttribute('post-title') ?? '',
      secure_media: { reddit_video: { [field]: playlist.href } },
    },
  });
}

// Feeds show many videos on one page URL, so the post's own link tells Gunda
// which captured video the button belongs to.
function mediaPage(video: HTMLVideoElement): string | null {
  if (onSite('reddit.com')) {
    const post = composedClosest(video, 'shreddit-post');
    return (post && redditPostPage(post)?.href) ?? null;
  }
  if (!onSite('instagram.com') && !onSite('facebook.com')) {
    return null;
  }
  const post = video.closest('article, [role="article"]');
  if (!post) {
    return null;
  }
  for (const link of post.querySelectorAll<HTMLAnchorElement>('a[href]')) {
    const page = mediaPageUrl(link.href);
    if (page) {
      return page;
    }
  }
  return null;
}

function hasFormats(
  response: FormatResponse | undefined,
): response is Extract<FormatResponse, { kind: 'formats' }> {
  return response?.kind === 'formats' && response.formats.length > 0;
}

function listFormats(video: HTMLVideoElement): Promise<FormatResponse | undefined> {
  const page = mediaPage(video);
  return sendRuntimeMessage<FormatResponse>(
    page ? { kind: 'list-formats', page_url: page } : { kind: 'list-formats' },
  );
}

// Media the page has not reported yet is asked for once before giving up.
async function lookupFormats(video: HTMLVideoElement): Promise<FormatResponse | undefined> {
  const first = await listFormats(video);
  const missing =
    first?.kind === 'formats' || (first?.kind === 'unavailable' && first.reason === 'no_capture');
  if (hasFormats(first) || !missing) {
    return first;
  }
  reportRedditVideo(video);
  window.postMessage(
    { source: 'gunda-page', kind: 'refresh' } satisfies PageRefresh,
    location.origin,
  );
  await new Promise((resolve) => setTimeout(resolve, FORMATS_RETRY_MS));
  return listFormats(video);
}

// Shorts and Reels reuse one video element, and players switch quality by
// changing its source, so a list belongs to the page and source it was found on.
function findFormats(video: HTMLVideoElement): Promise<FormatResponse | undefined> {
  const key = `${location.href} ${mediaPage(video) ?? ''} ${video.currentSrc}`;
  const cached = formatLookups.get(video);
  if (cached && cached.key === key && Date.now() - cached.at < FORMATS_FRESH_MS) {
    return cached.result;
  }
  const lookup = { key, at: Date.now(), result: lookupFormats(video) };
  formatLookups.set(video, lookup);
  void lookup.result.then((response) => {
    if (!hasFormats(response) && formatLookups.get(video) === lookup) {
      formatLookups.delete(video);
    }
  });
  return lookup.result;
}

function prefetchFormats(video: HTMLVideoElement): void {
  if (overlays.get(video)?.host.style.display === 'block') {
    void findFormats(video);
  }
}

async function openFormats(
  video: HTMLVideoElement,
  button: HTMLButtonElement,
  panel: HTMLElement,
): Promise<void> {
  if (panel.style.display === 'block') {
    closeFormats(button, panel);
    return;
  }

  setOverlayStatus(button, 'Finding formats', { busy: true });
  button.setAttribute('aria-expanded', 'false');
  clearFormats(panel);

  const response = await findFormats(video);
  if (hasFormats(response)) {
    showFormats(
      button,
      panel,
      response.capture_id,
      response.formats,
      response.directory,
      response.filename,
    );
  } else if (response) {
    setOverlayStatus(button, 'No formats', { resetAfter: 2600 });
  } else {
    setOverlayStatus(button, 'Try again', { resetAfter: 3000 });
  }
}

function addOverlay(video: HTMLVideoElement): void {
  if (!extensionAlive()) {
    removeExtensionUi();
    return;
  }
  if (overlays.has(video)) {
    positionOverlay(video);
    return;
  }

  const host = document.createElement('div');
  host.dataset.gundaOverlay = '';
  host.style.cssText =
    'all: initial; position: fixed; z-index: 2147483647; display: none; pointer-events: none;';
  const shadow = host.attachShadow({ mode: 'open' });
  const style = document.createElement('style');
  style.textContent = OVERLAY_CSS;
  const panel = document.createElement('div');
  panel.className = 'panel';
  panel.setAttribute('role', 'group');
  panel.setAttribute('aria-label', 'Available formats');
  const button = document.createElement('button');
  button.type = 'button';
  button.className = 'button';
  button.setAttribute('aria-haspopup', 'true');
  button.setAttribute('aria-expanded', 'false');
  button.innerHTML = `<span class="icon">${DOWNLOAD_ICON}</span><span class="label">${OVERLAY_LABEL}</span><span class="menu">${CHEVRON_ICON}</span>`;
  button.addEventListener('pointerenter', () => prefetchFormats(video));
  button.addEventListener('pointerdown', (event) => dragOverlay(video, button, event));
  button.addEventListener('click', (event) => {
    event.preventDefault();
    event.stopPropagation();
    if (draggedButtons.has(button)) {
      return;
    }
    void openFormats(video, button, panel);
  });

  const controls = document.createElement('div');
  controls.className = 'controls';
  controls.append(button, panel);
  shadow.append(style, controls);
  document.documentElement.append(host);
  overlays.set(video, { host, controls, button, panel });
  overlaid.add(video);
  video.addEventListener('playing', () => prefetchFormats(video));
  video.addEventListener('pointerenter', () => {
    window.clearTimeout(hoverLookups.get(video));
    hoverLookups.set(
      video,
      window.setTimeout(() => prefetchFormats(video), HOVER_LOOKUP_MS),
    );
  });
  video.addEventListener('pointerleave', () => window.clearTimeout(hoverLookups.get(video)));
  positionOverlay(video);
  reportRedditVideo(video);
}

function refreshOverlays(): void {
  if (!extensionAlive()) {
    removeExtensionUi();
    return;
  }
  for (const video of document.querySelectorAll('video')) {
    if (video instanceof HTMLVideoElement) {
      addOverlay(video);
    }
  }
  // Custom elements often attach their shadow root after insertion, where
  // no mutation reports it.
  const now = Date.now();
  if (now - lastShadowScan >= SHADOW_RESCAN_MS) {
    lastShadowScan = now;
    watchShadowRoots(document);
  }
  for (const video of overlaid) {
    positionOverlay(video);
  }
}

function watchShadowRoot(root: ShadowRoot): void {
  if (watchedRoots.has(root)) {
    return;
  }
  watchedRoots.add(root);
  observer.observe(root, { childList: true, subtree: true });
  scan(root);
}

function watchShadowRoots(node: Element | Document | ShadowRoot): void {
  if (node instanceof Element && node.shadowRoot) {
    watchShadowRoot(node.shadowRoot);
  }
  for (const element of node.querySelectorAll('*')) {
    if (element.shadowRoot) {
      watchShadowRoot(element.shadowRoot);
    }
  }
}

function removeOverlays(node: Node): void {
  const videos =
    node instanceof HTMLVideoElement
      ? [node]
      : node instanceof Element
        ? Array.from(node.querySelectorAll('video'))
        : [];

  for (const video of videos) {
    overlays.get(video)?.host.remove();
    overlays.delete(video);
  }
}

function reportElement(element: HTMLMediaElement | HTMLSourceElement): void {
  const url =
    element instanceof HTMLMediaElement ? element.currentSrc || element.src : element.src;
  if (!url || /^(blob|data|mediasource):/i.test(url)) {
    return;
  }

  let absolute: string;
  try {
    absolute = new URL(url, document.baseURI).href;
  } catch {
    return;
  }

  void sendRuntimeMessage({
    kind: 'candidate',
    url: absolute,
    content_type: element instanceof HTMLSourceElement ? element.type || null : null,
    size_bytes: null,
  });
}

function scan(node: Node): void {
  if (node instanceof HTMLVideoElement) {
    addOverlay(node);
  }

  if (node instanceof HTMLMediaElement || node instanceof HTMLSourceElement) {
    reportElement(node);
    return;
  }

  if (!(node instanceof Element || node instanceof Document || node instanceof ShadowRoot)) {
    return;
  }

  for (const element of node.querySelectorAll<HTMLMediaElement | HTMLSourceElement>(
    MEDIA_SELECTOR,
  )) {
    reportElement(element);
    if (element instanceof HTMLVideoElement) {
      addOverlay(element);
    }
  }
  watchShadowRoots(node);
}

const observer = new MutationObserver((records) => {
  for (const record of records) {
    for (const node of record.addedNodes) {
      scan(node);
    }
    for (const node of record.removedNodes) {
      removeOverlays(node);
    }
  }
});

scan(document);

function observe(): void {
  observer.observe(document.documentElement, { childList: true, subtree: true });
}

if (document.documentElement) {
  observe();
} else {
  window.addEventListener('DOMContentLoaded', observe, { once: true });
}

document.addEventListener(
  'loadedmetadata',
  (event) => {
    if (event.target instanceof Node) {
      scan(event.target);
    }
  },
  true,
);

// Pointer events cross open shadow roots, so hovering a player finds a video
// whose root appeared after the last scan.
document.addEventListener(
  'pointerover',
  (event) => {
    for (const target of event.composedPath()) {
      if (target instanceof HTMLVideoElement) {
        addOverlay(target);
        return;
      }
      if (target instanceof Element && target.shadowRoot) {
        watchShadowRoot(target.shadowRoot);
      }
    }
  },
  true,
);
document.addEventListener('pointerdown', (event) => closeOpenFormats(event.composedPath()), true);
document.addEventListener(
  'keydown',
  (event) => {
    if (event.key === 'Escape') {
      closeOpenFormats();
    }
  },
  true,
);
window.addEventListener('load', () => watchShadowRoots(document), { once: true });
window.addEventListener('scroll', refreshOverlays, true);
window.addEventListener('resize', refreshOverlays);
refreshOverlays();
void loadOverlayAnchor();
document.addEventListener(
  'canplay',
  (event) => {
    if (event.target instanceof Node) {
      scan(event.target);
    }
  },
  true,
);
