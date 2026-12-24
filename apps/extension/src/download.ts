const parameters = new URLSearchParams(location.search);
let downloadId = Number(parameters.get('id'));
const captureParameter = parameters.get('capture_id');
const captureId = captureParameter === null ? Number.NaN : Number(captureParameter);
const browserPrompt = parameters.get('browser_prompt') === '1';
const browserDownloadValue = Number(parameters.get('download_id'));
const browserDownload =
  Number.isSafeInteger(browserDownloadValue) && browserDownloadValue >= 0
    ? browserDownloadValue
    : null;
const browserUrl = parameters.get('url') ?? '';
const browserContentType = parameters.get('content_type') ?? '';
const browserSizeValue = Number(parameters.get('size_bytes'));
const browserSize =
  Number.isSafeInteger(browserSizeValue) && browserSizeValue > 0
    ? browserSizeValue
    : null;
const browserPageUrl = parameters.get('page_url') ?? '';
const browserPageTitle = parameters.get('page_title') ?? '';
const detectedFilename = parameters.get('filename') ?? 'download';

document.body.classList.toggle('browser-prompt', browserPrompt);

function downloadElement<T extends HTMLElement>(id: string): T {
  const found = document.getElementById(id);
  if (!(found instanceof HTMLElement)) {
    throw new Error(`Missing download element: ${id}`);
  }
  return found as T;
}

const nameField = downloadElement<HTMLElement>('name');
const stateField = downloadElement<HTMLElement>('state');
const writtenField = downloadElement<HTMLElement>('written');
const totalField = downloadElement<HTMLElement>('total');
const percentField = downloadElement<HTMLElement>('percent');
const speedField = downloadElement<HTMLElement>('speed');
const remainingField = downloadElement<HTMLElement>('remaining');
const progressSource = downloadElement<HTMLElement>('progress-source');
const folderLabel = downloadElement<HTMLElement>('folder-label');
const folderField = downloadElement<HTMLElement>('folder');
const failureField = downloadElement<HTMLElement>('failure');
const bar = downloadElement<HTMLElement>('bar');
const closeButton = downloadElement<HTMLButtonElement>('close');
const setup = downloadElement<HTMLElement>('setup');
const progress = downloadElement<HTMLElement>('progress');
const formatLabel = downloadElement<HTMLElement>('format-label');
const formatDetails = downloadElement<HTMLElement>('format-details');
const filenameInput = downloadElement<HTMLInputElement>('filename');
const directoryInput = downloadElement<HTMLInputElement>('directory');
const chooseButton = downloadElement<HTMLButtonElement>('choose');
const startButton = downloadElement<HTMLButtonElement>('start');
const cancelButton = downloadElement<HTMLButtonElement>('cancel');
const setupFailure = downloadElement<HTMLElement>('setup-failure');
const addressField = downloadElement<HTMLInputElement>('address');
const addressFieldRow = downloadElement<HTMLElement>('address-field');
const rememberCheckbox = downloadElement<HTMLInputElement>('remember');
const rememberLabel = downloadElement<HTMLElement>('remember-label');
const sourceRow = downloadElement<HTMLElement>('source-row');
const sourceTitle = downloadElement<HTMLElement>('source-title');

function downloadFormatBytes(value: number): string {
  if (!Number.isFinite(value) || value < 0) {
    return 'Unknown';
  }
  const units = ['B', 'KiB', 'MiB', 'GiB', 'TiB'];
  let amount = value;
  let unit = 0;
  while (amount >= 1024 && unit < units.length - 1) {
    amount /= 1024;
    unit += 1;
  }
  return `${amount.toFixed(unit === 0 ? 0 : 1)} ${units[unit]}`;
}

function downloadFormatRemaining(
  total: number,
  written: number,
  rate: number,
): string {
  const seconds = Math.max(0, Math.ceil((total - written) / rate));
  const minutes = Math.floor(seconds / 60);
  const rest = seconds % 60;
  return `About ${minutes}m ${String(rest).padStart(2, '0')}s`;
}

function typeFromFilename(filename: string): string {
  const extension = /\.([a-z0-9]+)$/i.exec(filename)?.[1]?.toLowerCase() ?? '';
  if (/(mp4|mkv|webm|mov|avi|m4v|ts)/.test(extension)) {
    return 'Video';
  }
  if (/(mp3|m4a|flac|wav|ogg|opus|aac)/.test(extension)) {
    return 'Audio';
  }
  if (/(jpg|jpeg|png|gif|webp|avif|svg)/.test(extension)) {
    return 'Image';
  }
  if (/(zip|rar|7z|tar|gz|bz2|xz|zst)/.test(extension)) {
    return 'Archive';
  }
  if (extension === 'pdf') {
    return 'PDF document';
  }
  if (/(doc|docx|odt|rtf)/.test(extension)) {
    return 'Document';
  }
  if (/(xls|xlsx|ods|csv)/.test(extension)) {
    return 'Spreadsheet';
  }
  if (/(ppt|pptx|odp)/.test(extension)) {
    return 'Presentation';
  }
  return 'File';
}

function downloadTypeLabel(contentType: string, filename: string): string {
  const essence = contentType.split(';')[0]?.trim().toLowerCase() ?? '';
  if (!essence || /octet-stream|binary/.test(essence)) {
    return typeFromFilename(filename);
  }
  if (essence.startsWith('video/')) {
    return 'Video';
  }
  if (essence.startsWith('audio/')) {
    return 'Audio';
  }
  if (essence.startsWith('image/')) {
    return 'Image';
  }
  if (essence === 'application/pdf') {
    return 'PDF document';
  }
  if (essence.startsWith('text/')) {
    return 'Text file';
  }
  if (/zip|compressed|tar|rar|7z/i.test(essence)) {
    return 'Archive';
  }
  if (/(word|document|opendocument\.text)/i.test(essence)) {
    return 'Document';
  }
  if (/(sheet|excel|spreadsheet)/i.test(essence)) {
    return 'Spreadsheet';
  }
  if (/(presentation|powerpoint)/i.test(essence)) {
    return 'Presentation';
  }
  return typeFromFilename(filename);
}

const browserCategory = downloadTypeLabel(browserContentType, detectedFilename);
const CATEGORY_FOLDERS_KEY = 'browserCategoryFolders';

type CategoryFolders = Record<string, string>;

function pageHost(url: string): string {
  try {
    return new URL(url).hostname.replace(/^www\./i, '');
  } catch {
    return '';
  }
}

async function readCategoryFolders(): Promise<CategoryFolders> {
  try {
    const stored = await chrome.storage.local.get(CATEGORY_FOLDERS_KEY);
    const value: unknown = stored[CATEGORY_FOLDERS_KEY];
    if (!value || typeof value !== 'object' || Array.isArray(value)) {
      return {};
    }
    const folders: CategoryFolders = {};
    for (const [key, folder] of Object.entries(value)) {
      if (typeof folder === 'string') {
        folders[key] = folder;
      }
    }
    return folders;
  } catch {
    return {};
  }
}

async function rememberCategoryFolder(
  category: string,
  directory: string,
): Promise<void> {
  if (!directory) {
    return;
  }
  const folders = await readCategoryFolders();
  folders[category] = directory;
  try {
    await chrome.storage.local.set({ [CATEGORY_FOLDERS_KEY]: folders });
  } catch {
    // Remembering the folder is optional.
  }
}

async function applyCategoryFolder(
  category: string,
  fallback: string,
): Promise<void> {
  const folders = await readCategoryFolders();
  const remembered = folders[category];
  if (remembered && directoryInput.value === fallback) {
    directoryInput.value = remembered;
  }
}

function downloadStateLabel(state: string): string {
  switch (state) {
    case 'queued':
      return 'Waiting to start';
    case 'inspecting':
      return 'Reading media information';
    case 'downloading':
      return 'Downloading';
    case 'finalizing':
      return 'Finishing file';
    case 'paused':
      return 'Paused';
    case 'completed':
      return 'Download complete';
    case 'failed':
      return 'Download failed';
    case 'cancelled':
      return 'Download cancelled';
    case 'interrupted':
      return 'Download interrupted';
    default:
      return state;
  }
}

function downloadFailureLabel(failure: string): string {
  switch (failure) {
    case 'network':
      return 'Connection problem.';
    case 'authentication':
      return 'This file needs a sign-in.';
    case 'remote_rejected':
      return 'The site refused the download.';
    case 'invalid_response':
      return 'The site sent an unexpected response.';
    case 'unsupported_resource':
      return 'Gunda cannot download this file type.';
    case 'permission_denied':
      return 'Gunda cannot save the file in the selected folder.';
    case 'disk_full':
      return 'There is not enough disk space.';
    case 'integrity':
      return 'The downloaded file could not be verified.';
    default:
      return 'The download stopped unexpectedly.';
  }
}

function browserStartFailureLabel(reason: string | undefined): string {
  if (!reason) {
    return 'Gunda is not available.';
  }
  switch (reason) {
    case 'connection_unavailable':
      return 'Gunda is not connected. The browser download was restored.';
    case 'invalid_download':
      return 'This download is no longer available. Close this window and try again.';
    case 'invalid_destination':
      return 'Choose a folder and enter a file name.';
    default:
      return 'Gunda could not start this download. The browser download was restored.';
  }
}

function pageStartFailureLabel(reason: string | undefined): string {
  switch (reason) {
    case 'no_capture':
      return 'This format is no longer available. Choose it again.';
    case 'unsupported_media':
      return "Gunda can't download this video.";
    case 'invalid_destination':
      return 'This folder cannot be used. Choose another folder.';
    case 'no_playback_session':
      return 'Play the video for a few seconds, then try again.';
    case 'connection_unavailable':
    case 'connection_closed':
    case 'timeout':
      return 'Gunda is not connected. Open Gunda and try again.';
    default:
      return 'Gunda could not start this download.';
  }
}

async function requestDownloadStatusView(): Promise<DownloadStatusResponse | null> {
  try {
    return (await chrome.runtime.sendMessage({
      kind: 'download-status',
      id: downloadId,
    })) as DownloadStatusResponse | null;
  } catch {
    stateField.textContent = 'Gunda Capture was updated. Reload this page.';
    return null;
  }
}

type DownloadRateSample = {
  id: number;
  written: number;
  at: number;
};

let downloadRateSample: DownloadRateSample | null = null;
let downloadRate = 0;
let downloadTimer: ReturnType<typeof setInterval> | null = null;

async function refreshDownload(): Promise<void> {
  const response = await requestDownloadStatusView();
  if (!response) {
    return;
  }
  if (response.kind !== 'status') {
    stateField.textContent = 'Waiting for Gunda…';
    return;
  }

  const status = response.status;
  const active =
    status.state === 'downloading' || status.state === 'finalizing';
  const now = performance.now();
  if (!active) {
    downloadRateSample = null;
    downloadRate = 0;
  } else if (!downloadRateSample || downloadRateSample.id !== status.id) {
    downloadRateSample = { id: status.id, written: status.written, at: now };
    downloadRate = 0;
  } else {
    const elapsed = (now - downloadRateSample.at) / 1000;
    if (elapsed >= 1) {
      downloadRate = Math.max(
        0,
        (status.written - downloadRateSample.written) / elapsed,
      );
      downloadRateSample = { id: status.id, written: status.written, at: now };
    }
  }

  nameField.textContent = status.name;
  nameField.title = status.name;
  stateField.textContent = downloadStateLabel(status.state);
  writtenField.textContent = downloadFormatBytes(status.written);
  totalField.textContent =
    status.total === null ? 'Size unknown' : downloadFormatBytes(status.total);
  speedField.textContent =
    active && downloadRate > 0 ? `${downloadFormatBytes(downloadRate)}/s` : '-';
  let remaining = '-';
  if (active && downloadRate > 0) {
    remaining =
      status.total === null
        ? 'Unknown'
        : downloadFormatRemaining(status.total, status.written, downloadRate);
  }
  remainingField.textContent = remaining;
  failureField.textContent = status.failure ? downloadFailureLabel(status.failure) : '';

  const source =
    browserPageTitle || pageHost(browserPageUrl) || status.source || '';
  progressSource.textContent = source;
  progressSource.title =
    browserPageTitle && browserPageUrl
      ? `${browserPageTitle}\n${browserPageUrl}`
      : source;
  progressSource.style.display = source ? 'block' : 'none';

  const savedFile = status.output ?? '';
  const folder = savedFile || status.destination || directoryInput.value || '';
  folderLabel.textContent = savedFile ? 'Saved file' : 'Folder';
  folderField.textContent = folder || 'Unknown';
  folderField.title = folder;

  if (status.total !== null && status.total > 0) {
    const percent = Math.min(100, (status.written / status.total) * 100);
    percentField.textContent = `${Math.round(percent)}%`;
    bar.style.width = `${percent.toFixed(1)}%`;
  } else if (status.state === 'completed') {
    percentField.textContent = '100%';
    bar.style.width = '100%';
  } else {
    percentField.textContent = 'Size unknown';
    bar.style.width = '0%';
  }

  if (
    status.state === 'completed' ||
    status.state === 'failed' ||
    status.state === 'cancelled'
  ) {
    if (downloadTimer) {
      clearInterval(downloadTimer);
      downloadTimer = null;
    }
  }
}

function beginProgress(id: number): void {
  downloadId = id;
  setup.style.display = 'none';
  progress.style.display = 'block';
  void refreshDownload();
  downloadTimer = setInterval(() => void refreshDownload(), 750);
}

// Progress stays in this window only when Gunda cannot show its own.
async function handOff(id: number): Promise<void> {
  try {
    const response = (await chrome.runtime.sendMessage({
      kind: 'show-download',
      id,
    })) as { shown?: boolean } | undefined;
    if (response?.shown) {
      window.close();
      return;
    }
  } catch {
    // Fall back to showing progress here.
  }
  beginProgress(id);
}

closeButton.addEventListener('click', () => window.close());
cancelButton.addEventListener('click', () => {
  if (!browserPrompt) {
    window.close();
    return;
  }
  void restoreInBrowser();
});

async function restoreInBrowser(): Promise<void> {
  if (browserDownload === null) {
    window.close();
    return;
  }

  cancelButton.disabled = true;
  startButton.disabled = true;
  setupFailure.textContent = '';
  try {
    const response = (await chrome.runtime.sendMessage({
      kind: 'cancel-browser-download',
      download_id: browserDownload,
      url: browserUrl,
      content_type: browserContentType || null,
      size_bytes: browserSize,
      page_url: browserPageUrl,
      page_title: browserPageTitle || null,
      filename: filenameInput.value.trim() || parameters.get('filename') || 'download',
      directory: directoryInput.value.trim(),
    })) as { restored?: boolean } | undefined;
    if (response?.restored === false) {
      setupFailure.textContent =
        'Chrome could not restart this download. Try again from the page.';
      cancelButton.disabled = false;
      startButton.disabled = false;
      return;
    }
  } catch {
    // Nothing else can be done; the browser item stays cancelled.
  }
  window.close();
}

chooseButton.addEventListener('click', async () => {
  chooseButton.disabled = true;
  try {
    const response = (await chrome.runtime.sendMessage({
      kind: 'choose-folder',
    })) as { path?: string; error?: string } | undefined;
    if (response?.path) {
      directoryInput.value = response.path;
    } else {
      setupFailure.textContent = response?.error ?? 'No folder was selected.';
    }
  } catch {
    setupFailure.textContent = 'The folder picker is unavailable.';
  } finally {
    chooseButton.disabled = false;
  }
});

startButton.addEventListener('click', async () => {
  const pageUrl = parameters.get('page_url') ?? '';
  const format = parameters.get('format') ?? '';
  const directory = directoryInput.value.trim();
  const filename = filenameInput.value.trim();

  if (browserPrompt) {
    if (!browserUrl || !browserPageUrl || browserDownload === null) {
      setupFailure.textContent = 'This download is no longer available.';
      return;
    }
    if (!directory || !filename) {
      setupFailure.textContent = 'Choose a folder and enter a file name.';
      return;
    }

    if (rememberCheckbox.checked) {
      void rememberCategoryFolder(browserCategory, directory);
    }

    startButton.disabled = true;
    setupFailure.textContent = '';
    try {
      const response = (await chrome.runtime.sendMessage({
        kind: 'start-browser-download',
        download_id: browserDownload,
        url: browserUrl,
        content_type: browserContentType || null,
        size_bytes: browserSize,
        page_url: browserPageUrl,
        page_title: browserPageTitle || null,
        directory,
        filename,
      })) as DownloadResponse | undefined;
      if (response?.kind === 'queued') {
        void handOff(response.id);
      } else {
        setupFailure.textContent = browserStartFailureLabel(response?.reason);
        startButton.disabled = response?.reason === 'invalid_download';
      }
    } catch {
      setupFailure.textContent = 'Gunda is not available.';
      startButton.disabled = false;
    }
    return;
  }

  if (!pageUrl || !Number.isSafeInteger(captureId) || captureId < 0) {
    setupFailure.textContent = 'This format is no longer available. Choose it again.';
    return;
  }
  if (!directory || !filename) {
    setupFailure.textContent = 'Choose a folder and enter a file name.';
    return;
  }

  startButton.disabled = true;
  setupFailure.textContent = '';
  try {
    const response = (await chrome.runtime.sendMessage({
      kind: 'start-download',
      page_url: pageUrl,
      capture_id: captureId,
      format,
      directory,
      filename,
    })) as DownloadResponse | undefined;
    if (response?.kind === 'queued') {
      void handOff(response.id);
    } else {
      setupFailure.textContent = pageStartFailureLabel(response?.reason);
      startButton.disabled = false;
    }
  } catch {
    setupFailure.textContent = 'Gunda is not available.';
    startButton.disabled = false;
  }
});

if (Number.isSafeInteger(downloadId) && downloadId > 0) {
  beginProgress(downloadId);
} else if (browserPrompt) {
  const filename = detectedFilename;
  const initialDirectory = parameters.get('directory') ?? '';
  formatLabel.textContent = filename;
  formatDetails.textContent = [
    browserCategory,
    browserSize === null ? 'Size unknown' : downloadFormatBytes(browserSize),
  ].join(' · ');
  filenameInput.value = filename;
  directoryInput.value = initialDirectory;
  addressField.value = browserUrl;
  addressField.title = browserUrl;
  addressField.addEventListener('focus', () => addressField.select());
  if (!browserUrl) {
    addressFieldRow.style.display = 'none';
  }
  rememberLabel.textContent = `Remember this folder for ${browserCategory}`;
  const source = browserPageTitle || pageHost(browserPageUrl);
  if (source) {
    sourceTitle.textContent = source;
    sourceTitle.title = browserPageTitle
      ? `${browserPageTitle}\n${browserPageUrl}`
      : browserPageUrl;
  } else {
    sourceRow.style.display = 'none';
  }
  void applyCategoryFolder(browserCategory, initialDirectory);
  if (!browserUrl || !browserPageUrl || browserDownload === null) {
    setupFailure.textContent = 'This download is no longer available.';
    startButton.disabled = true;
  }
} else {
  formatLabel.textContent = parameters.get('label') ?? 'Selected format';
  formatDetails.textContent = parameters.get('details') ?? '';
  filenameInput.value = parameters.get('filename') ?? 'download.mp4';
  directoryInput.value = parameters.get('directory') ?? '';
  if (!parameters.get('page_url') || !Number.isSafeInteger(captureId) || captureId < 0) {
    setupFailure.textContent = 'This format is no longer available.';
    startButton.disabled = true;
  }
}
