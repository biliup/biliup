import assert from 'node:assert/strict'
import { mkdtemp, rm } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { after, before, test } from 'node:test'
import { fileURLToPath, pathToFileURL } from 'node:url'
import { build, stop as stopEsbuild } from 'esbuild'

const repoRoot = fileURLToPath(new URL('../..', import.meta.url))

class MockElement {
  nodeType = 1
  children = []
  parentElement = null
  dataset = {}
  style = {}
  className = ''
  textContent = ''
  title = ''
  isConnected = true
  #listeners = new Map()
  #attrs = new Map()

  constructor(tagName = 'div') {
    this.tagName = tagName.toUpperCase()
    this.nodeName = this.tagName
    this.ownerDocument = globalThis.document ?? null
  }

  addEventListener(type, listener) {
    let set = this.#listeners.get(type)
    if (!set) {
      set = new Set()
      this.#listeners.set(type, set)
    }
    set.add(listener)
  }

  removeEventListener(type, listener) {
    this.#listeners.get(type)?.delete(listener)
  }

  setAttribute(name, value) {
    const str = String(value)
    this.#attrs.set(name, str)
    if (name === 'class') this.className = str
    if (name.startsWith('data-')) {
      const camel = name.slice(5).replace(/-([a-z])/g, (_, c) => c.toUpperCase())
      this.dataset[camel] = str
    }
  }

  getAttribute(name) {
    if (name === 'class') return this.className
    return this.#attrs.get(name) ?? null
  }

  removeAttribute(name) {
    this.#attrs.delete(name)
  }

  appendChild(node) {
    if (!node || typeof node !== 'object') return node
    node.remove?.()
    node.parentElement = this
    node.isConnected = this.isConnected
    this.children.push(node)
    return node
  }

  insertBefore(node, refNode) {
    if (!refNode) return this.appendChild(node)
    node.remove?.()
    node.parentElement = this
    node.isConnected = this.isConnected
    const idx = this.children.indexOf(refNode)
    if (idx === -1) this.children.push(node)
    else this.children.splice(idx, 0, node)
    return node
  }

  removeChild(node) {
    const idx = this.children.indexOf(node)
    if (idx !== -1) {
      this.children.splice(idx, 1)
      node.parentElement = null
      node.isConnected = false
    }
    return node
  }

  remove() {
    if (!this.parentElement) return
    this.parentElement.removeChild(this)
  }

  querySelectorAll(selector) {
    const out = []
    const visit = el => {
      for (const child of el.children ?? []) {
        if (
          (selector === '.caption-card' && String(child.className ?? '').split(/\s+/).includes('caption-card')) ||
          (selector === '.caption-cards' && String(child.className ?? '').split(/\s+/).includes('caption-cards'))
        ) {
          out.push(child)
        }
        visit(child)
      }
    }
    visit(this)
    return out
  }
}

function installBrowserMocks() {
  globalThis.IS_REACT_ACT_ENVIRONMENT = true
  globalThis.MessageChannel = class {
    constructor() {
      this.port1 = { onmessage: null }
      this.port2 = {
        postMessage: () => {
          setTimeout(() => this.port1.onmessage?.(), 0)
        },
      }
    }
  }
  globalThis.Element = MockElement
  globalThis.HTMLElement = MockElement
  globalThis.HTMLDivElement = MockElement
  globalThis.HTMLIFrameElement = class extends MockElement {}
  globalThis.IntersectionObserver = class {
    observe() {}
    unobserve() {}
    disconnect() {}
  }
  globalThis.ResizeObserver = class {
    observe() {}
    unobserve() {}
    disconnect() {}
  }
  const storage = new Map()
  globalThis.localStorage = {
    getItem: k => (storage.has(k) ? storage.get(k) : null),
    setItem: (k, v) => storage.set(k, String(v)),
    removeItem: k => storage.delete(k),
  }
  const docRoot = new MockElement('div')
  globalThis.document = {
    nodeType: 9,
    body: docRoot,
    documentElement: docRoot,
    defaultView: globalThis,
    activeElement: null,
    createElement: tag => new MockElement(tag),
    createTextNode: text => ({ nodeType: 3, textContent: String(text), remove() {} }),
    addEventListener() {},
    removeEventListener() {},
  }
  docRoot.ownerDocument = globalThis.document
  globalThis.window = globalThis
  globalThis.addEventListener = () => {}
  globalThis.removeEventListener = () => {}
  Object.defineProperty(globalThis, 'navigator', {
    value: { platform: 'Win32', userAgent: 'Mozilla/5.0' },
    configurable: true,
  })
}

let tempDir = ''
let bundle = null

before(async () => {
  installBrowserMocks()
  tempDir = await mkdtemp(join(tmpdir(), 'biliup-pr79-'))
  const entry = join(tempDir, 'entry.ts')
  const outfile = join(tempDir, 'bundle.mjs')
  await build({
    stdin: {
      contents: `
        export {
          SCROLL_QUANTUM_PX,
          quantizeScrollLeft,
          timelineViewportWindow,
          visibleRulerTicks,
        } from '@/app/ui/editor/timeline/Timeline';
        export {
          ItemBox,
          sameBox,
          sameCaptionCards,
          sameHorizontalWindow,
          visibleCaptionCardRange,
          visibleCaptionCards,
        } from '@/app/ui/editor/timeline/ItemBox';
        export { createEditorStore, activateEditorStore } from '@/app/lib/editor/state/store/core';
        export * as React from 'react';
        export { createRoot } from 'react-dom/client';
      `,
      resolveDir: repoRoot,
      sourcefile: entry,
      loader: 'ts',
    },
    bundle: true,
    format: 'esm',
    platform: 'browser',
    target: 'es2022',
    outfile,
    tsconfig: join(repoRoot, 'tsconfig.json'),
    logLevel: 'silent',
  })
  await stopEsbuild()
  bundle = await import(pathToFileURL(outfile).href)
})

after(async () => {
  if (tempDir) await rm(tempDir, { recursive: true, force: true })
})

function makeSyntheticCards(count) {
  const cards = []
  for (let i = 0; i < count; i++) {
    const from = i * 60
    const to = from + 45
    cards.push({
      from,
      to,
      clip: 'clip-main',
      lines: [2],
      words: [
        { index: i * 2, text: `word${i * 2}`, from, to: from + 20 },
        { index: i * 2 + 1, text: `word${i * 2 + 1}`, from: from + 22, to },
      ],
    })
  }
  return cards
}

test('V3-P2-20: quantizeScrollLeft, timelineViewportWindow, and visibleRulerTicks window 6-hour recordings cleanly', () => {
  assert.equal(bundle.quantizeScrollLeft(-50), 0)
  assert.equal(bundle.quantizeScrollLeft(0), 0)
  assert.equal(bundle.quantizeScrollLeft(255), 0)
  assert.equal(bundle.quantizeScrollLeft(256), 256)
  assert.equal(bundle.quantizeScrollLeft(520), 512)

  // Short project at fit zoom: matches full [0, width] tick sequence identically
  const fullTicks = bundle.visibleRulerTicks(5, 30, 2, 950)
  assert.deepEqual(fullTicks, [0, 5, 10, 15])

  // 6-hour recording (21,600s) at 30fps, high zoom ppf = 3 px/frame (90 px/s -> step = 1s), totalWidth = 1,944,200 px
  const fps = 30
  const ppf = 3
  const stepSec = 1
  const totalWidth = 21600 * fps * ppf + 200
  const viewportWidth = 1200
  const scrollLeft = 600_000
  const win = bundle.timelineViewportWindow(scrollLeft, viewportWidth, totalWidth)
  assert.equal(win.startPx, 600_000 - 1200)
  assert.equal(win.endPx, 600_000 + 1200 + 1200)

  const ticks = bundle.visibleRulerTicks(stepSec, fps, ppf, totalWidth, win)
  assert.ok(ticks.length > 0 && ticks.length <= 45, `Expected ~41 windowed ticks instead of 21,603, got ${ticks.length}`)
  for (const s of ticks) {
    const px = s * fps * ppf
    assert.ok(px >= win.startPx - stepSec * fps * ppf && px <= win.endPx, `Tick at ${px}px must lie within overscanned window`)
  }
})

test('V3-P2-20: visibleCaptionCardRange and visibleCaptionCards slice multi-hour transcripts in O(log N) and preserve straddling cards', () => {
  const cards = makeSyntheticCards(5000) // 5,000 cards spanning 300,000 frames (2h46m @ 30fps)
  const ppf = 2

  // Mid-stream viewport [120,000px .. 123,600px] => frames [60,000 .. 61,800] (~30 cards instead of 5,000)
  const win = { startPx: 120_000, endPx: 123_600 }
  const range = bundle.visibleCaptionCardRange(cards, ppf, win)
  assert.ok(range)
  const sliced = bundle.visibleCaptionCards(cards, ppf, win)
  assert.equal(sliced.length, range.endIndex - range.startIndex)
  assert.ok(sliced.length >= 29 && sliced.length <= 32, `Expected ~31 visible cards out of 5,000, got ${sliced.length}`)

  // Wide card straddling the entire viewport window [startPx, endPx] must stay mounted:
  const spanning = [{ from: 100, to: 5000, clip: 'c1', lines: [1], words: [{ index: 0, text: 'long', from: 100, to: 5000 }] }]
  assert.equal(bundle.visibleCaptionCards(spanning, 2, { startPx: 1000, endPx: 3000 }).length, 1)

  // Non-monotonic multi-track fallback still filters accurately:
  const nonMonotonic = [
    { from: 200, to: 400, clip: 'c1', lines: [1], words: [{ index: 0, text: 'a', from: 200, to: 400 }] },
    { from: 100, to: 800, clip: 'c2', lines: [1], words: [{ index: 1, text: 'b', from: 100, to: 800 }] },
    { from: 900, to: 950, clip: 'c1', lines: [1], words: [{ index: 2, text: 'c', from: 900, to: 950 }] },
  ]
  assert.equal(bundle.visibleCaptionCardRange(nonMonotonic, 1, { startPx: 500, endPx: 700 }), undefined)
  const fallback = bundle.visibleCaptionCards(nonMonotonic, 1, { startPx: 500, endPx: 700 })
  assert.deepEqual(fallback.map(c => c.clip), ['c2'])
})

test('V3-P2-20: ItemBox sameBox and React.memo resist inline captionCards allocations and virtualize DOM .caption-card nodes', async () => {
  const { createRoot } = bundle
  const { act } = bundle.React

  const store = bundle.createEditorStore()
  const releaseStore = bundle.activateEditorStore(store)

  const words = []
  for (let i = 0; i < 400; i++) {
    const startSec = i * 3
    words.push({ text: `caption_${i}`, start: startSec, end: startSec + 1.2 })
  }
  const captionsItem = {
    id: 'cap-1',
    type: 'captions',
    source: 'm-speech',
    coversMain: true,
    duration: 36000,
    words,
  }
  const project = {
    version: 1,
    title: 'Long Stream Captions',
    canvas: { width: 1920, height: 1080, fps: 30, background: '#000000' },
    media: [
      {
        id: 'm-speech',
        name: 'stream.mp4',
        path: 'stream.mp4',
        kind: 'video',
        probe: { width: 1920, height: 1080, frames: 36000, fps: 30, hasAudio: true },
      },
    ],
    tracks: [
      { id: 't-cap', name: 'Captions', kind: 'video', items: [captionsItem] },
      { id: 't-main', name: 'Main', kind: 'video', role: 'main', items: [{ id: 'clip-1', type: 'clip', media: 'm-speech', in: 0, duration: 36000 }] },
    ],
  }
  store.set({ connection: 'connected', biliupCanEdit: true, snapshot: { dir: 'biliup:79', revision: 1, project } })

  // 1. Direct sameBox check with freshly allocated captionCards arrays and cardWindow objects:
  const cardsA = makeSyntheticCards(20)
  const cardsB = makeSyntheticCards(20) // distinct array & object references, identical content
  assert.notEqual(cardsA, cardsB)
  const baseProps = {
    project,
    item: captionsItem,
    start: 0,
    duration: 36000,
    ppf: 2,
    className: '',
    data: { 'data-testid': 'timeline-item', 'data-item': 'cap-1', 'data-start': 0, 'data-duration': 36000 },
    edges: false,
  }
  assert.equal(
    bundle.sameBox(
      { ...baseProps, cards: cardsA, cardWindow: { startPx: 0, endPx: 1200 }, onPointerDown: () => {} },
      { ...baseProps, cards: cardsB, cardWindow: { startPx: 0, endPx: 1200 }, onPointerDown: () => {} },
    ),
    true,
    'Freshly allocated identical cards[] and cardWindow{} must not defeat sameBox',
  )

  // 2. Mounted ItemBox component: verifies DOM virtualization AND zero extra itemRenders on re-render!
  const container = new MockElement('div')
  const root = createRoot(container)
  try {
    const beforeStats = globalThis.__biliupTimeline.stats().itemRenders
    const win = { startPx: 0, endPx: 900 } // frames 0..450 -> ~5 cards out of 400!
    await act(async () => {
      root.render(bundle.React.createElement(bundle.ItemBox, { ...baseProps, cardWindow: win, onPointerDown: () => {} }))
    })
    const afterFirstRender = globalThis.__biliupTimeline.stats().itemRenders
    assert.equal(afterFirstRender - beforeStats, 1, 'Initial mount renders ItemBox once')

    const cardsWrap = container.querySelectorAll('.caption-cards')[0]
    assert.ok(cardsWrap, '.caption-cards wrapper mounted')
    assert.equal(cardsWrap.dataset.count, '400', 'data-count preserves full logical card count (400)')
    const mountedCards = container.querySelectorAll('.caption-card')
    assert.ok(
      mountedCards.length > 0 && mountedCards.length <= 8,
      `Expected <= 8 virtualized .caption-card DOM nodes out of 400, got ${mountedCards.length}`,
    )

    // Re-rendering with fresh handler closures, fresh data object, and fresh identical cardWindow object must NOT re-render ItemBox!
    await act(async () => {
      root.render(
        bundle.React.createElement(bundle.ItemBox, {
          ...baseProps,
          data: { ...baseProps.data },
          cardWindow: { startPx: 0, endPx: 900 },
          onPointerDown: () => {},
        }),
      )
    })
    assert.equal(
      globalThis.__biliupTimeline.stats().itemRenders,
      afterFirstRender,
      'React.memo(ItemBox, sameBox) skips re-render when cards and visible window are unchanged',
    )

    // Also re-rendering with freshly allocated explicit `cards` arrays skips re-render when cards match:
    await act(async () => {
      root.render(bundle.React.createElement(bundle.ItemBox, { ...baseProps, cards: makeSyntheticCards(10), cardWindow: { startPx: 0, endPx: 900 } }))
    })
    const afterExplicitCards = globalThis.__biliupTimeline.stats().itemRenders
    await act(async () => {
      root.render(bundle.React.createElement(bundle.ItemBox, { ...baseProps, cards: makeSyntheticCards(10), cardWindow: { startPx: 0, endPx: 900 } }))
    })
    assert.equal(
      globalThis.__biliupTimeline.stats().itemRenders,
      afterExplicitCards,
      'Freshly allocated identical explicit cards[] prop does not re-render ItemBox',
    )
  } finally {
    await act(async () => {
      root.unmount()
    })
    releaseStore()
  }
})
