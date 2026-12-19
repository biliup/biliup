import assert from 'node:assert/strict'
import { mkdtemp, rm, rmdir } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { after, test } from 'node:test'
import { fileURLToPath, pathToFileURL } from 'node:url'
import { build } from 'esbuild'

const root = fileURLToPath(new URL('../../', import.meta.url))
const directory = await mkdtemp(join(tmpdir(), 'biliup-player-cleanup-test-'))
const bundle = join(directory, 'player-and-preview-cleanup.mjs')

after(async () => {
  await rm(bundle, { force: true })
  await rmdir(directory)
})

const virtualStubsPlugin = {
  name: 'virtual-stubs',
  setup(buildApi) {
    const stubs = new Map([
      [
        'artplayer',
        `export default class Artplayer {
          constructor(opts) { this.opts = opts; this.isDestroy = false; this.notice = {}; this.plugins = {}; this.listeners = new Map(); }
          on(ev, fn) { this.listeners.set(ev, fn); }
          destroy() { this.isDestroy = true; this.listeners.get('destroy')?.(); }
        }`,
      ],
      ['artplayer-plugin-danmuku', `export default function artplayerPluginDanmuku() { return () => ({}) }`],
      [
        'mpegts.js',
        `const state = { calls: [] };
        globalThis.__mpegtsTestState = state;
        class BaseLoader { constructor() {} destroy() {} }
        const mpegts = {
          BaseLoader,
          LoaderStatus: { kConnecting: 1, kBuffering: 2, kComplete: 3, kError: 4 },
          LoaderErrors: { HTTP_STATUS_CODE_INVALID: 'http_code', EARLY_EOF: 'eof', EXCEPTION: 'ex' },
          ErrorTypes: { NETWORK_ERROR: 'net', MEDIA_ERROR: 'media' },
          ErrorDetails: { NETWORK_STATUS_CODE_INVALID: 'code', MEDIA_CODEC_UNSUPPORTED: 'codec', MEDIA_MSE_ERROR: 'mse' },
          Events: { ERROR: 'error', MEDIA_INFO: 'media_info', LOADING_COMPLETE: 'complete' },
          isSupported: () => true,
          createPlayer(mediaDataSource, config) {
            const player = {
              mediaDataSource,
              config,
              listeners: new Map(),
              on(ev, fn) { this.listeners.set(ev, fn); },
              off(ev) { this.listeners.delete(ev); },
              attachMediaElement() {},
              load() {},
              play() { return Promise.resolve(); },
              unload() {},
              detachMediaElement() {},
              destroy() {},
            };
            state.calls.push(player);
            return player;
          },
        };
        export default mpegts;`,
      ],
      [
        'hls.js',
        `const state = { instances: [] };
        globalThis.__hlsTestState = state;
        export default class Hls {
          static isSupported() { return true; }
          static Events = { ERROR: 'hlsError', LEVEL_UPDATED: 'hlsLevelUpdated', MANIFEST_PARSED: 'hlsManifestParsed' };
          static ErrorTypes = { NETWORK_ERROR: 'networkError', MEDIA_ERROR: 'mediaError' };
          constructor(config) {
            this.config = config;
            this.listeners = new Map();
            this.destroyed = false;
            state.instances.push(this);
          }
          on(ev, fn) { this.listeners.set(ev, fn); }
          loadSource(url) { this.url = url; }
          attachMedia(video) { this.video = video; }
          destroy() { this.destroyed = true; }
        }`,
      ],
      [
        '@douyinfe/semi-ui',
        `export const Toast = { warning() {}, error() {}, info() {} };
         export const Notification = { error() {}, info() {}, success() {} };
         export const Modal = () => null;
         export const SideSheet = () => null;
         export const Tooltip = () => null;
         export const Button = () => null;
         export const Pagination = () => null;
         export const Table = () => null;
         export const Typography = { Text: () => null };`,
      ],
      ['@douyinfe/semi-icons', `export const IconFolderOpen = () => null; export const IconClose = () => null;`],
      ['@douyinfe/semi-ui/lib/es/table', `export const SortOrder = {};`],
      ['next/dynamic', `export default function dynamic() { return () => null; }`],
      ['next/link', `export default function Link() { return null; }`],
      ['swr', `export default function useSWR() { return {}; } export const mutate = async () => {};`],
    ])

    buildApi.onResolve({ filter: /^(artplayer|artplayer-plugin-danmuku|mpegts\.js|hls\.js|@douyinfe\/semi-ui.*|@douyinfe\/semi-icons.*|next\/.*|swr)$/ }, (args) => ({
      path: args.path,
      namespace: 'stub',
    }))
    buildApi.onLoad({ filter: /.*/, namespace: 'stub' }, (args) => ({
      contents: stubs.get(args.path) ?? 'export default {}',
      loader: 'js',
    }))
    buildApi.onLoad({ filter: /\.scss$/ }, () => ({
      contents: 'export default {}',
      loader: 'js',
    }))
  },
}

await build({
  absWorkingDir: root,
  stdin: {
    contents: `
      export {
        mediaTypeFromUrl,
        liveTypeFromContentType,
        shouldUseCredentials,
        probeLiveType,
        playWithMpegts,
        playWithHls,
        playWithMediaSource,
        attachDanmakuWithPolling,
      } from './app/ui/Player'
      export { recordingMediaType } from './app/(app)/workbench/FilesTab'
      export { relayLease, releasePreview } from './app/lib/preview-lease'
    `,
    resolveDir: root,
  },
  bundle: true,
  format: 'esm',
  platform: 'node',
  plugins: [virtualStubsPlugin],
  define: {
    'process.env.NEXT_PUBLIC_API_SERVER': '"https://api.biliup.local:19159"',
  },
  outfile: bundle,
})

const {
  mediaTypeFromUrl,
  liveTypeFromContentType,
  shouldUseCredentials,
  probeLiveType,
  playWithMpegts,
  playWithHls,
  playWithMediaSource,
  attachDanmakuWithPolling,
  recordingMediaType,
  relayLease,
  releasePreview,
} = await import(pathToFileURL(bundle))

function createMockVideo() {
  const listeners = new Map()
  return {
    muted: false,
    paused: false,
    playbackRate: 1,
    currentTime: 0,
    readyState: 4,
    error: null,
    src: '',
    crossOrigin: null,
    buffered: { length: 0, start: () => 0, end: () => 0 },
    addEventListener(type, fn) {
      const list = listeners.get(type) ?? []
      list.push(fn)
      listeners.set(type, list)
    },
    removeEventListener(type, fn) {
      const list = listeners.get(type) ?? []
      listeners.set(
        type,
        list.filter((item) => item !== fn)
      )
    },
    removeAttribute(name) {
      if (name === 'crossorigin') this.crossOrigin = null
    },
    emit(type) {
      for (const fn of [...(listeners.get(type) ?? [])]) fn()
    },
    play() {
      return Promise.resolve()
    },
    canPlayType() {
      return ''
    },
  }
}

function createMockArt() {
  const listeners = new Map()
  return {
    isDestroy: false,
    notice: {},
    on(ev, fn) {
      listeners.set(ev, fn)
    },
    destroy() {
      this.isDestroy = true
      listeners.get('destroy')?.()
    },
  }
}

test('media extension detection handles .ts, case-insensitive .FLV/.M3U8, query/hash stripping, and encoded basenames', () => {
  assert.equal(mediaTypeFromUrl('/static/streamer_2026-12-19.ts'), 'mpegts')
  assert.equal(mediaTypeFromUrl('https://api.biliup.local:19159/static/rec.TS?token=1#t=10'), 'mpegts')
  assert.equal(mediaTypeFromUrl('/static/%E4%B8%BB%E6%92%AD%231.m2ts?v=2'), 'mpegts')
  assert.equal(mediaTypeFromUrl('/static/segment.MTS'), 'mpegts')
  assert.equal(mediaTypeFromUrl('https://cdn.example.com/live/room.FLV?token=1&wsSecret=abc#live'), 'flv')
  assert.equal(mediaTypeFromUrl('https://cdn.example.com/live/index.M3U8?sign=xyz#0'), 'hls')

  // Native formats and extensionless live endpoints stay null (not misclassified by hostname or query params).
  assert.equal(mediaTypeFromUrl('/static/archive.mp4?download=1'), null)
  assert.equal(mediaTypeFromUrl('/v1/streamers/7/live?snapshot_ms=2000&format=.ts'), null)
  assert.equal(mediaTypeFromUrl('https://mirror.ts'), null)

  // FilesTab helper routes .ts/.flv/.m3u8 explicitly (preserving literal #/? in stream titles) while leaving .mp4 undefined for native <video>.
  assert.equal(recordingMediaType('主播#1_2026.ts'), 'mpegts')
  assert.equal(recordingMediaType('主播?回放_2026.FLV'), 'flv')
  assert.equal(recordingMediaType('playlist.M3U8'), 'hls')
  assert.equal(recordingMediaType('archive.mp4'), undefined)

  assert.equal(liveTypeFromContentType('video/mp2t'), 'mpegts')
  assert.equal(liveTypeFromContentType('application/vnd.apple.mpegurl'), 'hls')
})

test('shouldUseCredentials scopes credentials strictly to same-origin and configured API_BASE, never external CDNs', () => {
  const opts = {
    currentOrigin: 'https://console.biliup.local',
    apiBase: 'https://api.biliup.local:19159',
  }
  // Same-origin & configured cross-origin API_BASE relay URLs include credentials:
  assert.equal(shouldUseCredentials('/v1/streamers/1/live?snapshot_ms=2000', opts), true)
  assert.equal(shouldUseCredentials('https://console.biliup.local/static/rec.ts', opts), true)
  assert.equal(shouldUseCredentials('https://api.biliup.local:19159/v1/streamers/1/live', opts), true)
  assert.equal(shouldUseCredentials('https://api.biliup.local:19159/static/rec.ts', { ...opts, credentialed: true }), true)

  // Direct transport or explicit credentialed=false never includes credentials:
  assert.equal(shouldUseCredentials('https://api.biliup.local:19159/v1/streamers/1/live', { ...opts, transport: 'direct' }), false)
  assert.equal(shouldUseCredentials('https://api.biliup.local:19159/v1/streamers/1/live', { ...opts, credentialed: false }), false)

  // Arbitrary third-party direct CDN URLs NEVER get credentials, even if credentialed=true is passed:
  assert.equal(shouldUseCredentials('https://cn-hbwh-fx.bilivideo.com/live-bvc/stream.flv?token=1', { ...opts, credentialed: true }), false)
  assert.equal(shouldUseCredentials('//cdn.douyincdn.com/stage/playlist.m3u8', { ...opts, credentialed: true }), false)

  // Subpath-prefixed API_BASE enforces path boundary:
  const subpathOpts = {
    currentOrigin: 'https://console.biliup.local',
    apiBase: 'https://gateway.biliup.local/biliup-api',
  }
  assert.equal(shouldUseCredentials('https://gateway.biliup.local/biliup-api/v1/streamers/1/live', subpathOpts), true)
  assert.equal(shouldUseCredentials('https://gateway.biliup.local/biliup-api-other/v1/streamers/1/live', subpathOpts), false)
})

test('probeLiveType, playWithMpegts, playWithHls, and releasePreview attach credentials only to relay/API targets', async () => {
  const fetchCalls = []
  const originalFetch = globalThis.fetch
  globalThis.fetch = async (url, init) => {
    fetchCalls.push({ url: String(url), init })
    return new Response('', { status: 200, headers: { 'content-type': 'video/mp2t' } })
  }
  try {
    const relayType = await probeLiveType('https://api.biliup.local:19159/v1/streamers/3/live', {
      currentOrigin: 'https://console.biliup.local',
    })
    assert.equal(relayType, 'mpegts')
    assert.equal(fetchCalls.at(-1).init.credentials, 'include')

    await probeLiveType('https://cdn.thirdparty.example/live/stream', {
      currentOrigin: 'https://console.biliup.local',
      credentialed: true,
    })
    assert.equal(fetchCalls.at(-1).init.credentials, 'omit')

    // mpegts.js withCredentials scoping:
    globalThis.__mpegtsTestState.calls.length = 0
    const video = createMockVideo()
    const art = createMockArt()
    playWithMpegts(video, 'https://api.biliup.local:19159/static/test.ts', art, {
      type: 'mpegts',
      isLive: false,
      transport: 'relay',
      buffer: () => ({ target: 5, max: 7, hard: 20, rate: 1.1 }),
      autoplay: false,
      credentialed: true,
      currentOrigin: 'https://console.biliup.local',
    })
    assert.equal(globalThis.__mpegtsTestState.calls.at(-1).mediaDataSource.withCredentials, true)

    playWithMpegts(video, 'https://pull-flv.cdn.example/live.flv', art, {
      type: 'flv',
      isLive: true,
      transport: 'direct',
      buffer: () => ({ target: 2, max: 3.5, hard: 12, rate: 1.1 }),
      autoplay: false,
      credentialed: false,
      currentOrigin: 'https://console.biliup.local',
    })
    assert.equal(globalThis.__mpegtsTestState.calls.at(-1).mediaDataSource.withCredentials, false)

    // hls.js xhrSetup scoping (relay manifest gets credentials, external CDN segment does not):
    if (globalThis.__hlsTestState) globalThis.__hlsTestState.instances.length = 0
    await playWithHls(video, 'https://api.biliup.local:19159/v1/streamers/3/live.m3u8', art, {
      autoplay: false,
      isLive: true,
      credentialed: true,
      transport: 'relay',
      currentOrigin: 'https://console.biliup.local',
    })
    const relayHls = globalThis.__hlsTestState.instances.at(-1)
    const relayXhr = { withCredentials: false }
    relayHls.config.xhrSetup(relayXhr, 'https://api.biliup.local:19159/v1/streamers/3/seg0.ts')
    assert.equal(relayXhr.withCredentials, true)
    const cdnSegXhr = { withCredentials: true }
    relayHls.config.xhrSetup(cdnSegXhr, 'https://external-cdn.example/seg0.ts')
    assert.equal(cdnSegXhr.withCredentials, false)

    // preview-lease releasePreview sends DELETE with keepalive + credentials: 'include':
    const leased = relayLease(9).attach('https://api.biliup.local:19159/v1/streamers/9/live')
    leased.release()
    const releaseCall = fetchCalls.at(-1)
    assert.match(releaseCall.url, /^https:\/\/api\.biliup\.local:19159\/v1\/streamers\/9\/live\?conn=/)
    assert.equal(releaseCall.init.method, 'DELETE')
    assert.equal(releaseCall.init.keepalive, true)
    assert.equal(releaseCall.init.credentials, 'include')

    releasePreview(9, 'manual.1')
    assert.equal(fetchCalls.at(-1).init.credentials, 'include')
  } finally {
    globalThis.fetch = originalFetch
  }
})

test('playWithMediaSource fail() invokes dispose() to abort in-flight fMP4 fetch stream and revoke object URL', async () => {
  const originalFetch = globalThis.fetch
  const originalMediaSource = globalThis.MediaSource
  const originalCreateObjectURL = URL.createObjectURL
  const originalRevokeObjectURL = URL.revokeObjectURL

  let fetchSignal = null
  let fetchCredentials = null
  let readerCancelled = false
  let revokedUrl = null
  let sourceBufferListeners = new Map()

  class MockMediaSource {
    static isTypeSupported() {
      return true
    }
    constructor() {
      this.readyState = 'open'
      this.listeners = new Map()
    }
    addEventListener(type, fn) {
      this.listeners.set(type, fn)
    }
    addSourceBuffer() {
      sourceBufferListeners = new Map()
      return {
        mode: 'segments',
        updating: false,
        addEventListener(type, fn) {
          sourceBufferListeners.set(type, fn)
        },
        appendBuffer() {},
        remove() {},
      }
    }
    endOfStream() {
      this.readyState = 'ended'
    }
    open() {
      this.listeners.get('sourceopen')?.()
    }
  }

  let latestMediaSource = null
  globalThis.MediaSource = class extends MockMediaSource {
    constructor() {
      super()
      latestMediaSource = this
    }
  }
  URL.createObjectURL = () => 'blob:mock-fmp4-url'
  URL.revokeObjectURL = (u) => {
    revokedUrl = u
  }
  globalThis.fetch = async (_url, init) => {
    fetchSignal = init.signal
    fetchCredentials = init.credentials
    return {
      ok: true,
      status: 200,
      body: {
        getReader() {
          return {
            read() {
              return new Promise((_resolve, reject) => {
                init.signal.addEventListener('abort', () => {
                  const err = new Error('Aborted')
                  err.name = 'AbortError'
                  reject(err)
                })
              })
            },
            cancel() {
              readerCancelled = true
              return Promise.resolve()
            },
          }
        },
      },
    }
  }

  try {
    const video = createMockVideo()
    video.playbackRate = 1.1
    const art = createMockArt()
    const errors = []

    playWithMediaSource(video, 'https://api.biliup.local:19159/v1/streamers/5/live', art, {
      codecs: 'avc1.64001f,mp4a.40.2',
      autoplay: false,
      buffer: () => ({ target: 4, max: 6, hard: 14, rate: 1.1 }),
      credentialed: true,
      transport: 'relay',
      currentOrigin: 'https://console.biliup.local',
      onError: (msg) => errors.push(msg),
    })

    assert.ok(latestMediaSource)
    latestMediaSource.open()
    await Promise.resolve()

    assert.equal(fetchCredentials, 'include')
    assert.equal(fetchSignal.aborted, false)

    // Trigger MSE sourceBuffer error while fetch stream is still open (component NOT unmounted):
    sourceBufferListeners.get('error')?.()
    await Promise.resolve()

    assert.deepEqual(errors, ['MSE 解码失败'])
    assert.equal(fetchSignal.aborted, true, 'in-flight fMP4 fetch must abort immediately on fail()')
    assert.equal(revokedUrl, 'blob:mock-fmp4-url', 'Blob URL must be revoked on fail()')
    assert.equal(readerCancelled, false)
  } finally {
    globalThis.fetch = originalFetch
    globalThis.MediaSource = originalMediaSource
    URL.createObjectURL = originalCreateObjectURL
    URL.revokeObjectURL = originalRevokeObjectURL
  }
})

test('attachDanmakuWithPolling clears 300ms timer immediately on probeLiveType failure and on unmount', () => {
  const originalSetInterval = globalThis.setInterval
  const originalClearInterval = globalThis.clearInterval
  const activeTimers = new Map()
  let nextTimerId = 1

  globalThis.setInterval = (fn, ms) => {
    const id = nextTimerId++
    activeTimers.set(id, { fn, ms })
    return id
  }
  globalThis.clearInterval = (id) => {
    activeTimers.delete(id)
  }

  try {
    let settled = false
    let plugin = undefined
    let unsubscribed = 0
    const feed = {
      subscribe(_id, _cb) {
        return () => {
          unsubscribed += 1
        }
      },
    }

    // 1. Probe failure path: timer starts at 300ms while probing, and immediately clears on settle()!
    const handleOnFail = attachDanmakuWithPolling({
      id: 42,
      feed,
      getPlugin: () => plugin,
      isSettled: () => settled,
    })
    assert.equal(activeTimers.size, 1)
    assert.equal([...activeTimers.values()][0].ms, 300)

    settled = true
    handleOnFail.settle()
    assert.equal(activeTimers.size, 0, '300ms danmaku polling timer must stop immediately on probe failure')

    // Toggling danmaku after probe already failed must NOT start a new zombie timer:
    const handleAfterFail = attachDanmakuWithPolling({
      id: 42,
      feed,
      getPlugin: () => undefined,
      isSettled: () => true,
    })
    assert.equal(activeTimers.size, 0)
    handleAfterFail.dispose()

    // 2. Unmount during active probe path + subscription teardown:
    settled = false
    const handleUnmount = attachDanmakuWithPolling({
      id: 42,
      feed,
      getPlugin: () => plugin,
      isSettled: () => settled,
    })
    assert.equal(activeTimers.size, 1)
    plugin = { show() {}, hide() {}, emit() {} }
    // Simulate 300ms tick attaching plugin and stopping timer:
    const [tickTimer] = activeTimers.values()
    tickTimer.fn()
    assert.equal(activeTimers.size, 0)

    handleUnmount.dispose()
    assert.equal(unsubscribed, 1)
  } finally {
    globalThis.setInterval = originalSetInterval
    globalThis.clearInterval = originalClearInterval
  }
})
