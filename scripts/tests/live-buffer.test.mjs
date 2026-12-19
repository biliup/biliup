import assert from 'node:assert/strict'
import { mkdtemp, rm, rmdir } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { after, test } from 'node:test'
import { fileURLToPath, pathToFileURL } from 'node:url'
import { build } from 'esbuild'

const root = fileURLToPath(new URL('../../', import.meta.url))
const directory = await mkdtemp(join(tmpdir(), 'biliup-live-buffer-test-'))
const bundle = join(directory, 'live-buffer.mjs')

after(async () => {
  await rm(bundle, { force: true })
  await rmdir(directory)
})

await build({
  absWorkingDir: root,
  stdin: {
    contents: `
      export {
        RELAY_PROFILES,
        RELAY_PROFILES_SEGMENTED,
        relayPolicy,
        snapshotMsFor,
        attachLiveBufferControl,
      } from './app/lib/live-buffer'
    `,
    resolveDir: root,
  },
  bundle: true,
  format: 'esm',
  platform: 'node',
  outfile: bundle,
})

const { RELAY_PROFILES, attachLiveBufferControl } = await import(pathToFileURL(bundle))

function makeBuffered(ranges) {
  return {
    get length() {
      return ranges.length
    },
    start(i) {
      return ranges[i][0]
    },
    end(i) {
      return ranges[i][1]
    },
  }
}

function withFakeClock(run) {
  const originalNow = performance.now.bind(performance)
  const originalSetInterval = globalThis.setInterval
  const originalClearInterval = globalThis.clearInterval
  let nowMs = 1_000
  let nextId = 1
  const timers = new Map()

  performance.now = () => nowMs
  globalThis.setInterval = (fn, ms) => {
    const id = nextId++
    timers.set(id, { fn, ms })
    return id
  }
  globalThis.clearInterval = (id) => {
    timers.delete(id)
  }

  const step = (advanceMs = 250) => {
    nowMs += advanceMs
    for (const entry of [...timers.values()]) {
      entry.fn()
    }
  }

  try {
    run({ step, timers, getNow: () => nowMs })
  } finally {
    performance.now = originalNow
    globalThis.setInterval = originalSetInterval
    globalThis.clearInterval = originalClearInterval
  }
}

function createFakeVideo(initialRanges, currentTime = 0) {
  let ranges = initialRanges
  const listeners = new Map()
  const seeks = []
  let current = currentTime
  return {
    paused: false,
    seeking: false,
    readyState: 2,
    playbackRate: 1,
    seeks,
    setRanges(nextRanges) {
      ranges = nextRanges
    },
    get buffered() {
      return makeBuffered(ranges)
    },
    get currentTime() {
      return current
    },
    set currentTime(v) {
      current = v
      seeks.push(v)
    },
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
  }
}

test('clamps live-edge seek to [edge.start, edge.end] during settle and hard-latency catchup when buffered < policy.target', () => {
  withFakeClock(({ step }) => {
    // smooth policy: target = 5s, max = 7s, hard = 20s, rate = 1.1
    const policy = RELAY_PROFILES.smooth
    const video = createFakeVideo([[100.0, 101.5]], 0)
    const detach = attachLiveBufferControl(video, () => policy)

    // 1. Initial align: edge.end - 5 = 96.5 -> clamped to edge.start = 100.0
    step(250)
    assert.equal(video.currentTime, 100.0)

    // 2. Settle phase re-align (t + 600ms < 3000ms): new latest range [110.0, 112.0] has only 2.0s (< target 5s).
    // Latency = 112.0 - 100.0 = 12.0 > target + 1 (6.0). Must clamp to 110.0, NEVER 107.0!
    video.setRanges([
      [100.0, 101.5],
      [110.0, 112.0],
    ])
    step(600)
    assert.equal(video.currentTime, 110.0)
    assert.ok(video.currentTime >= 110.0 && video.currentTime <= 112.0)

    // Advance past settle window (max 15s):
    video.currentTime = 110.5
    step(16_000)

    // 3. Steady-state hard-latency jump: buffer trimmed to [140.0, 141.2] (1.2s < target 5s),
    // while video was stuck at 110.5 (latency = 30.7s > hard 20s).
    // Must clamp into [140.0, 141.2], NEVER jump to 136.2 before b.start(0)!
    video.playbackRate = 1.1
    video.setRanges([[140.0, 141.2]])
    step(250)
    assert.ok(
      video.currentTime >= 140.0 && video.currentTime <= 141.2,
      `expected seek within [140.0, 141.2], got ${video.currentTime}`
    )
    assert.equal(video.playbackRate, 1)

    // Also test hard-latency jump when currentTime is inside an earlier range (not < b.start(0)):
    video.setRanges([
      [140.0, 145.0],
      [170.0, 171.5],
    ])
    video.currentTime = 142.0
    video.readyState = 4
    step(250)
    assert.equal(video.currentTime, 170.0, 'hard-latency seek on multi-range short tail clamps to edge.start')

    detach()
  })
})

test('recovers immediately from single-range pre-buffer gap without waiting 12-20s for policy.hard', () => {
  withFakeClock(({ step }) => {
    const policy = RELAY_PROFILES.smooth // target=5, hard=20
    const video = createFakeVideo([[50.0, 56.0]], 0)
    const detach = attachLiveBufferControl(video, () => policy)

    // Initial align -> 51.0
    step(250)
    assert.equal(video.currentTime, 51.0)

    // Exit settle window:
    video.currentTime = 53.0
    step(4_000)

    // MSE trims [50.0, 54.0), leaving a single range [54.0, 57.0].
    // currentTime is 53.0 (< b.start(0) - 0.05 = 53.95), while latency is only 4.0s (<< hard 20s)!
    video.setRanges([[54.0, 57.0]])
    video.readyState = 1
    step(250)

    assert.ok(
      Math.abs(video.currentTime - 54.05) < 1e-6,
      `expected immediate jump into single buffered range at 54.05, got ${video.currentTime}`
    )

    detach()
  })
})

test('jumps across multi-range discontinuity gap when stalled at range boundary', () => {
  withFakeClock(({ step }) => {
    const policy = RELAY_PROFILES.low
    const video = createFakeVideo([[10.0, 14.0]], 0)
    const detach = attachLiveBufferControl(video, () => policy)

    step(250)
    assert.equal(video.currentTime, 12.0)

    // Exit settle window:
    video.currentTime = 13.8
    step(4_000)

    // Server lagged and sent a discontinuity keyframe range [18.0, 21.0]:
    video.setRanges([
      [10.0, 14.0],
      [18.0, 21.0],
    ])
    video.currentTime = 13.85 // >= 14.0 - 0.3 and < 18.0
    video.readyState = 2 // stalled (< 3)
    step(250)

    assert.ok(
      Math.abs(video.currentTime - 18.05) < 1e-6,
      `expected multi-range gap jump to 18.05, got ${video.currentTime}`
    )

    detach()
  })
})

test('resets video.playbackRate back to 1 on detach/unmount', () => {
  withFakeClock(({ step, timers }) => {
    const policy = RELAY_PROFILES.low // target=2, max=3.5, hard=12, rate=1.1
    const video = createFakeVideo([[0.0, 4.0]], 0)
    const detach = attachLiveBufferControl(video, () => policy)

    // Initial align -> 2.0
    step(250)
    assert.equal(video.currentTime, 2.0)

    // Exit settle window and let buffer grow so latency > policy.max (3.5s):
    step(4_000)
    video.setRanges([[0.0, 7.0]])
    video.currentTime = 2.0 // latency = 5.0 > 3.5 -> rate boosted to 1.1
    step(250)
    assert.equal(video.playbackRate, 1.1)
    assert.equal(timers.size, 1)

    // Detach/unmount must clear interval AND reset playbackRate to 1:
    detach()
    assert.equal(timers.size, 0)
    assert.equal(video.playbackRate, 1)
  })
})
