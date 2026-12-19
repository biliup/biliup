import assert from 'node:assert/strict'
import { mkdtemp, rm } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { after, beforeEach, test } from 'node:test'
import { fileURLToPath, pathToFileURL } from 'node:url'
import { build } from 'esbuild'

const root = fileURLToPath(new URL('../../', import.meta.url))
const directory = await mkdtemp(join(tmpdir(), 'biliup-scrub-source-'))
const bundle = join(directory, 'scrub-source.mjs')

after(async () => {
  await rm(directory, { recursive: true, force: true })
})

await build({
  absWorkingDir: root,
  stdin: {
    contents: `
      export { ScrubCache } from './app/ui/editor/preview/scrub/cache'
      export { ScrubSource, sameFile } from './app/ui/editor/preview/scrub/source'
    `,
    resolveDir: root,
  },
  bundle: true,
  format: 'esm',
  platform: 'node',
  outfile: bundle,
})

const { ScrubCache, ScrubSource } = await import(pathToFileURL(bundle))

// ---- Minimal ISO-BMFF H.264 MP4 builder for real readMp4Index parsing ----

function u32be(n) {
  const b = new Uint8Array(4)
  new DataView(b.buffer).setUint32(0, n >>> 0)
  return b
}

function u16be(n) {
  const b = new Uint8Array(2)
  new DataView(b.buffer).setUint16(0, n & 0xffff)
  return b
}

function concatBytes(...parts) {
  const total = parts.reduce((sum, p) => sum + p.byteLength, 0)
  const out = new Uint8Array(total)
  let at = 0
  for (const p of parts) {
    out.set(p, at)
    at += p.byteLength
  }
  return out
}

function box(type, ...payloads) {
  const body = concatBytes(...payloads)
  const head = new Uint8Array(8)
  new DataView(head.buffer).setUint32(0, 8 + body.byteLength)
  for (let i = 0; i < 4; i++) head[4 + i] = type.charCodeAt(i)
  return concatBytes(head, body)
}

function fullBox(type, versionFlags, ...payloads) {
  return box(type, u32be(versionFlags), ...payloads)
}

function buildTestMp4() {
  const ftyp = box('ftyp', new TextEncoder().encode('isom\x00\x00\x02\x00isomavc1'))
  const sampleSize = 64
  const sampleCount = 2

  // Compute mdat offset iteratively so stco points into mdat accurately
  const makeMoov = (mdatDataOffset) => {
    const mvhdBody = new Uint8Array(96)
    new DataView(mvhdBody.buffer).setUint32(8, 1000) // movie timescale = 1000
    const mvhd = fullBox('mvhd', 0, mvhdBody)

    const mdhdBody = new Uint8Array(20)
    new DataView(mdhdBody.buffer).setUint32(8, 1000) // track timescale = 1000
    const mdhd = fullBox('mdhd', 0, mdhdBody)

    const hdlr = fullBox('hdlr', 0, u32be(0), new TextEncoder().encode('vide'), new Uint8Array(12))

    // avc1 visual sample entry: 6 reserved + 2 dref + 16 pre + 2 width + 2 height + 50 rest = 78 bytes before child boxes
    const avc1Header = new Uint8Array(78)
    const avc1View = new DataView(avc1Header.buffer)
    avc1View.setUint16(6, 1)
    avc1View.setUint16(24, 640)
    avc1View.setUint16(26, 360)
    // Minimal avcC record: configurationVersion=1, profile=0x42, compat=0x00, level=0x1e, lengthSizeMinusOne=0xff, numSPS=0xe0, numPPS=0
    const avcC = box('avcC', new Uint8Array([1, 0x42, 0x00, 0x1e, 0xff, 0xe0, 0x00]))
    const avc1 = box('avc1', avc1Header, avcC)
    const stsd = fullBox('stsd', 0, u32be(1), avc1)

    // 2 samples, 1000 ticks (1s) each -> t=0s and t=1s, both keyframes in separate chunks
    const stts = fullBox('stts', 0, u32be(1), u32be(sampleCount), u32be(1000))
    const stsc = fullBox('stsc', 0, u32be(1), u32be(1), u32be(1), u32be(1))
    const stsz = fullBox('stsz', 0, u32be(sampleSize), u32be(sampleCount))
    const stco = fullBox('stco', 0, u32be(2), u32be(mdatDataOffset), u32be(mdatDataOffset + sampleSize + 4096))
    const stss = fullBox('stss', 0, u32be(2), u32be(1), u32be(2))

    const stbl = box('stbl', stsd, stts, stsc, stsz, stco, stss)
    const minf = box('minf', stbl)
    const mdia = box('mdia', mdhd, hdlr, minf)
    const trak = box('trak', mdia)
    return box('moov', mvhd, trak)
  }

  const probeMoov = makeMoov(0)
  const mdatPayload = new Uint8Array(sampleSize * 2 + 4096)
  mdatPayload.fill(0xab)
  const mdatHeaderSize = 8
  const mdatDataOffset = ftyp.byteLength + probeMoov.byteLength + mdatHeaderSize
  const moov = makeMoov(mdatDataOffset)
  const mdat = box('mdat', mdatPayload)
  return concatBytes(ftyp, moov, mdat)
}

const TEST_MP4 = buildTestMp4()

function installWebCodecsMocks() {
  globalThis.requestAnimationFrame = (cb) => setTimeout(() => cb(performance.now()), 0)
  globalThis.cancelAnimationFrame = (id) => clearTimeout(id)

  globalThis.EncodedVideoChunk = class EncodedVideoChunk {
    constructor(init) {
      Object.assign(this, init)
    }
  }

  globalThis.VideoDecoder = class MockVideoDecoder extends EventTarget {
    static async isConfigSupported(config) {
      return { supported: true, config }
    }
    constructor({ output, error }) {
      super()
      this._output = output
      this._error = error
      this.state = 'unconfigured'
      this.decodeQueueSize = 0
    }
    configure() {
      this.state = 'configured'
    }
    decode(chunk) {
      // No-op or emit synthetic frame when flushed
      this._lastChunk = chunk
    }
    async flush() {}
    reset() {
      if (this.state !== 'closed') this.state = 'unconfigured'
    }
    close() {
      this.state = 'closed'
    }
  }
}

function parseRange(rangeHeader, totalSize) {
  const m = /^bytes=(\d+)-(\d+)$/.exec(rangeHeader ?? '')
  if (!m) return null
  const start = Number(m[1])
  const end = Math.min(totalSize - 1, Number(m[2]))
  return { start, end }
}

async function waitFor(predicate, timeoutMs = 1000) {
  const deadline = Date.now() + timeoutMs
  while (Date.now() < deadline) {
    if (predicate()) return
    await new Promise((r) => setTimeout(r, 5))
  }
  assert.ok(predicate(), 'Condition timed out')
}

beforeEach(() => {
  installWebCodecsMocks()
})

test('ScrubSource passes credentials: "include" and AbortSignal on both init and read Range fetches', async () => {
  const calls = []
  globalThis.fetch = async (url, init = {}) => {
    calls.push({ url, credentials: init.credentials, range: init.headers?.Range, signal: init.signal })
    const r = parseRange(init.headers?.Range, TEST_MP4.byteLength)
    assert.ok(r, 'Expected Range header')
    const slice = TEST_MP4.slice(r.start, r.end + 1)
    return new Response(slice, {
      status: 206,
      headers: {
        'Content-Range': `bytes ${r.start}-${r.end}/${TEST_MP4.byteLength}`,
        'Content-Length': String(slice.byteLength),
      },
    })
  }

  const cache = new ScrubCache(() => {})
  const source = new ScrubSource('https://api.example.com/v1/editor/media/1.mp4', cache)
  await waitFor(() => source.state === 'ready')

  // Trigger a sample read via want()
  const callsBeforeWant = calls.length
  source.want(0, 1)
  await waitFor(() => calls.length > callsBeforeWant)

  assert.ok(calls.length >= 3, 'Expected init + mp4 index + sample decode Range fetches')
  for (const call of calls) {
    assert.equal(call.credentials, 'include', `Fetch (${call.range}) must pass credentials: "include"`)
    assert.ok(call.signal instanceof AbortSignal, `Fetch (${call.range}) must attach an AbortSignal`)
  }
  source.drop()
})

test('close() and abort() immediately abort in-flight init and read AbortSignals', async () => {
  // 1. close() while init() fetch is pending
  let initSignal
  globalThis.fetch = (_url, init = {}) => {
    initSignal = init.signal
    return new Promise((_resolve, reject) => {
      init.signal.addEventListener('abort', () => {
        const err = new DOMException('Aborted', 'AbortError')
        reject(err)
      })
    })
  }
  const cache = new ScrubCache(() => {})
  const loadingSource = new ScrubSource('https://api.example.com/init-cancel.mp4', cache)
  await waitFor(() => Boolean(initSignal))
  assert.equal(initSignal.aborted, false)
  loadingSource.close()
  assert.equal(initSignal.aborted, true, 'close() must abort in-flight init fetch signal')

  // 2. Scrubbing / abort() / close() while sample decode read() fetch is pending
  const readSignals = []
  let holdReads = false
  globalThis.fetch = async (_url, init = {}) => {
    const r = parseRange(init.headers?.Range, TEST_MP4.byteLength)
    if (holdReads) {
      readSignals.push(init.signal)
      return new Promise((_resolve, reject) => {
        init.signal.addEventListener('abort', () => reject(new DOMException('Aborted', 'AbortError')))
      })
    }
    const slice = TEST_MP4.slice(r.start, r.end + 1)
    return new Response(slice, {
      status: 206,
      headers: {
        'Content-Range': `bytes ${r.start}-${r.end}/${TEST_MP4.byteLength}`,
        'Content-Length': String(slice.byteLength),
      },
    })
  }

  const readySource = new ScrubSource('https://api.example.com/read-cancel.mp4', cache)
  await waitFor(() => readySource.state === 'ready')

  holdReads = true
  // Start decoding GOP 0 (t = 0s)
  readySource.want(0, 1)
  await waitFor(() => readSignals.length === 1)
  assert.equal(readSignals[0].aborted, false)

  // Scrubbing to GOP 1 (t = 1s) invokes abort() internally and cancels GOP 0's fetch!
  readySource.want(1, 1)
  assert.equal(readSignals[0].aborted, true, 'scrubbing to a new GOP must abort previous read fetch signal')
  await waitFor(() => readSignals.length === 2)
  assert.equal(readSignals[1].aborted, false)

  // Calling abort() directly cancels GOP 1's fetch!
  readySource.abort()
  assert.equal(readSignals[1].aborted, true, 'abort() must abort active read fetch signal')
  readySource.drop()
})

test('200 OK with multi-GB Content-Length aborts immediately without calling arrayBuffer() or pulling body', async () => {
  let pullCount = 0
  let arrayBufferCalled = false
  let capturedSignal

  globalThis.fetch = async (_url, init = {}) => {
    capturedSignal = init.signal
    const stream = new ReadableStream({
      pull(controller) {
        pullCount++
        controller.enqueue(new Uint8Array(1024 * 1024))
      },
    })
    const response = new Response(stream, {
      status: 200,
      headers: {
        'Content-Length': String(5 * 1024 * 1024 * 1024), // 5 GiB
      },
    })
    response.arrayBuffer = async () => {
      arrayBufferCalled = true
      throw new Error('arrayBuffer() must never be called on a multi-GB 200 OK response')
    }
    return response
  }

  const cache = new ScrubCache(() => {})
  const source = new ScrubSource('https://api.example.com/5gb-live-recording.mp4', cache)
  await waitFor(() => source.state === 'broken')

  assert.equal(capturedSignal.aborted, true, 'fetch signal must be aborted immediately on oversized 200 OK')
  assert.equal(arrayBufferCalled, false, 'r.arrayBuffer() must never be called')
  assert.ok(pullCount <= 1, `multi-GB body stream must not be drained (pulled ${pullCount} chunks)`)
  assert.match(source.reason, /Range|exceed/i)
})

test('200 OK chunked multi-GB stream without Content-Length aborts as soon as bytes cross 16 MiB cap', async () => {
  const CHUNK_BYTES = 1024 * 1024 // 1 MiB per chunk
  const TOTAL_CHUNKS = 4096 // 4 GiB if unguarded!
  let producedChunks = 0
  let cancelled = false
  let capturedSignal

  globalThis.fetch = async (_url, init = {}) => {
    capturedSignal = init.signal
    const stream = new ReadableStream({
      pull(controller) {
        if (producedChunks >= TOTAL_CHUNKS) {
          controller.close()
          return
        }
        producedChunks++
        controller.enqueue(new Uint8Array(CHUNK_BYTES))
      },
      cancel() {
        cancelled = true
      },
    })
    return new Response(stream, { status: 200 })
  }

  const cache = new ScrubCache(() => {})
  const source = new ScrubSource('https://api.example.com/chunked-4gb.mp4', cache)
  await waitFor(() => source.state === 'broken')

  assert.equal(capturedSignal.aborted, true, 'fetch signal must be aborted when stream crosses 16 MiB cap')
  assert.equal(cancelled, true, 'ReadableStream reader must be cancelled immediately')
  assert.ok(producedChunks <= 18, `Expected stream to abort right after 16 MiB, but pulled ${producedChunks} MiB`)
})

test('200 OK on non-zero byte offset fails immediately, while small <= 16 MiB file returning 200 OK at offset 0 indexes cleanly', async () => {
  // 1. Small <= 16 MiB MP4 returning 200 OK at offset 0 succeeds during init()
  globalThis.fetch = async (_url, init = {}) => {
    const r = parseRange(init.headers?.Range, TEST_MP4.byteLength)
    if (r && r.start === 0) {
      return new Response(TEST_MP4, {
        status: 200,
        headers: { 'Content-Length': String(TEST_MP4.byteLength) },
      })
    }
    // Non-zero offset where proxy ignores Range and returns 200 OK:
    return new Response(TEST_MP4, {
      status: 200,
      headers: { 'Content-Length': String(TEST_MP4.byteLength) },
    })
  }

  const cache = new ScrubCache(() => {})
  const source = new ScrubSource('https://api.example.com/small-200.mp4', cache)
  await waitFor(() => source.state === 'ready')
  assert.equal(source.state, 'ready', 'small <= 16 MiB MP4 returning 200 OK at offset 0 should index cleanly')
  assert.ok(source.index.description.buffer.byteLength < TEST_MP4.byteLength, 'sliced metadata must not pin the entire response ArrayBuffer')

  // 2. When decoding a sample at offset > 0 and server returns 200 OK instead of 206 Partial Content,
  // ScrubSource must abort immediately and fail gracefully so <video> takes over.
  source.want(0, 1)
  await waitFor(() => source.state === 'broken')
  assert.match(source.reason, /Range|offset/i)
  source.drop()
})
