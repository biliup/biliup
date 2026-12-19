import assert from 'node:assert/strict'
import { mkdtemp, rm } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { after, before, beforeEach, test } from 'node:test'
import { fileURLToPath, pathToFileURL } from 'node:url'
import { build, stop as stopEsbuild } from 'esbuild'

const repoRoot = fileURLToPath(new URL('../..', import.meta.url))

class MockEventTarget {
  #listeners = new Map()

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

  dispatchEvent(event) {
    const set = this.#listeners.get(event.type)
    if (!set) return true
    for (const listener of [...set]) listener(event)
    return !event.defaultPrevented
  }

  listenerCount(type) {
    return this.#listeners.get(type)?.size ?? 0
  }
}

class MockElement extends MockEventTarget {
  nodeType = 1
  children = []
  parentElement = null
  dataset = {}
  style = {}
  className = ''
  textContent = ''
  title = ''
  tabIndex = 0
  isConnected = true
  #attrs = new Map()
  #offset = { left: 120, top: 240, width: 360, height: 84 }
  offsetReads = 0

  constructor(tagName = 'div') {
    super()
    this.tagName = tagName.toUpperCase()
    this.nodeName = this.tagName
    this.ownerDocument = globalThis.document ?? null
    this.classList = {
      toggle: (cls, force) => {
        const parts = new Set(this.className.split(/\s+/).filter(Boolean))
        const on = force ?? !parts.has(cls)
        if (on) parts.add(cls)
        else parts.delete(cls)
        this.className = [...parts].join(' ')
        return on
      },
      contains: cls => this.className.split(/\s+/).includes(cls),
    }
  }

  setOffsetBox(box) {
    this.#offset = { ...box }
  }

  get offsetWidth() {
    this.offsetReads++
    return this.#offset.width
  }

  get offsetHeight() {
    return this.#offset.height
  }

  get offsetLeft() {
    return this.#offset.left
  }

  get offsetTop() {
    return this.#offset.top
  }

  get clientWidth() {
    return this.#offset.width
  }

  get clientHeight() {
    return this.#offset.height
  }

  get firstElementChild() {
    return this.children[0] ?? null
  }

  get lastElementChild() {
    return this.children.at(-1) ?? null
  }

  get nextElementSibling() {
    if (!this.parentElement) return null
    const idx = this.parentElement.children.indexOf(this)
    return idx >= 0 ? (this.parentElement.children[idx + 1] ?? null) : null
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

  append(...nodes) {
    for (const node of nodes) this.appendChild(node)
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

  after(node) {
    if (!this.parentElement) return
    const idx = this.parentElement.children.indexOf(this)
    node.remove?.()
    node.parentElement = this.parentElement
    node.isConnected = this.parentElement.isConnected
    this.parentElement.children.splice(idx + 1, 0, node)
  }

  replaceWith(node) {
    if (!this.parentElement) return
    const parent = this.parentElement
    const idx = parent.children.indexOf(this)
    if (idx === -1) return
    node.remove?.()
    this.parentElement = null
    this.isConnected = false
    node.parentElement = parent
    node.isConnected = parent.isConnected
    parent.children[idx] = node
  }

  remove() {
    if (!this.parentElement) return
    const idx = this.parentElement.children.indexOf(this)
    if (idx !== -1) this.parentElement.children.splice(idx, 1)
    this.parentElement = null
    this.isConnected = false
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

  contains(target) {
    let cur = target
    while (cur) {
      if (cur === this) return true
      cur = cur.parentElement
    }
    return false
  }

  matches(selector) {
    const itemMatch = /\.pv-text\.sel-box\[data-item="([^"]+)"\]/.exec(selector)
    if (itemMatch) {
      return (
        this.classList.contains('pv-text') &&
        this.classList.contains('sel-box') &&
        this.dataset.item === itemMatch[1]
      )
    }
    if (selector === '[data-missing]') return this.dataset.missing !== undefined
    return false
  }

  querySelector(selector) {
    for (const child of this.children) {
      if (child.matches?.(selector)) return child
      const hit = child.querySelector?.(selector)
      if (hit) return hit
    }
    return null
  }

  getBoundingClientRect() {
    return {
      left: this.#offset.left,
      top: this.#offset.top,
      width: this.#offset.width,
      height: this.#offset.height,
      right: this.#offset.left + this.#offset.width,
      bottom: this.#offset.top + this.#offset.height,
    }
  }
}

class MockHTMLVideoElement extends MockElement {
  muted = false
  crossOrigin = null
  playsInline = false
  preload = 'auto'
  paused = true
  ended = false
  seeking = false
  readyState = 4
  currentTime = 0
  duration = 60
  videoWidth = 1920
  videoHeight = 1080
  playbackRate = 1
  src = ''
  error = null

  constructor() {
    super('video')
  }

  load() {}
  play() {
    this.paused = false
    this.dispatchEvent({ type: 'play' })
    return Promise.resolve()
  }
  pause() {
    this.paused = true
    this.dispatchEvent({ type: 'pause' })
  }
}

class MockHTMLImageElement extends MockElement {
  alt = ''
  draggable = true
  crossOrigin = null
  complete = true
  naturalWidth = 1920
  naturalHeight = 1080
  currentSrc = ''
  src = ''

  constructor() {
    super('img')
  }
}

class MockHTMLCanvasElement extends MockElement {
  width = 300
  height = 150

  constructor() {
    super('canvas')
  }

  getContext(kind) {
    if (kind === '2d') {
      return {
        drawImage() {},
        clearRect() {},
        fillRect() {},
        beginPath() {},
        arc() {},
        moveTo() {},
        lineTo() {},
        fill() {},
        putImageData() {},
        createLinearGradient: () => ({ addColorStop() {} }),
        globalCompositeOperation: 'source-over',
        fillStyle: '#000',
      }
    }
    return null
  }
}

const rafCallbacks = new Map()
let nextRafId = 1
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
  globalThis.HTMLVideoElement = MockHTMLVideoElement
  globalThis.HTMLImageElement = MockHTMLImageElement
  globalThis.HTMLCanvasElement = MockHTMLCanvasElement
  globalThis.CSS = { escape: s => String(s).replace(/"/g, '\\"') }
  const storage = new Map()
  globalThis.localStorage = {
    getItem: k => (storage.has(k) ? storage.get(k) : null),
    setItem: (k, v) => storage.set(k, String(v)),
    removeItem: k => storage.delete(k),
  }
  const docRoot = new MockElement('div')
  globalThis.document = {
    body: docRoot,
    documentElement: docRoot,
    defaultView: globalThis,
    nodeType: 9,
    activeElement: null,
    fullscreenEnabled: false,
    fullscreenElement: null,
    createElement(tag) {
      const lower = String(tag).toLowerCase()
      if (lower === 'video') return new MockHTMLVideoElement()
      if (lower === 'img') return new MockHTMLImageElement()
      if (lower === 'canvas') return new MockHTMLCanvasElement()
      return new MockElement(lower)
    },
    createTextNode(text) {
      return { nodeType: 3, textContent: String(text), remove() {} }
    },
    addEventListener() {},
    removeEventListener() {},
  }
  docRoot.ownerDocument = globalThis.document
  globalThis.window = globalThis
  globalThis.addEventListener = () => {}
  globalThis.removeEventListener = () => {}
  Object.defineProperty(globalThis, 'navigator', {
    value: { platform: 'MacIntel', userAgent: 'Mozilla/5.0 AppleWebKit/605.1.15 Safari/605.1.15' },
    configurable: true,
  })
  globalThis.devicePixelRatio = 1
  globalThis.requestAnimationFrame = cb => {
    const id = nextRafId++
    rafCallbacks.set(id, cb)
    return id
  }
  globalThis.cancelAnimationFrame = id => {
    rafCallbacks.delete(id)
  }
}

function flushRaf(now = performance.now()) {
  const pending = [...rafCallbacks.entries()]
  rafCallbacks.clear()
  for (const [, cb] of pending) cb(now)
}

let tempDir = ''
let bundle = null

before(async () => {
  installBrowserMocks()
  tempDir = await mkdtemp(join(tmpdir(), 'biliup-pr78-'))
  const entry = join(tempDir, 'entry.ts')
  const outfile = join(tempDir, 'bundle.mjs')
  await build({
    stdin: {
      contents: `
        export { scheduleIdleTask, cancelIdleTask, observeVideoFrames } from '@/app/ui/editor/preview/compositor/base';
        export { Compositor } from '@/app/ui/editor/preview/compositor/Compositor';
        export { presentedFrames } from '@/app/ui/editor/preview/fx';
        export { setGpuCompositorOn } from '@/app/ui/editor/settings/gpu';
        export { setScrubCacheOn } from '@/app/ui/editor/settings/scrub';
        export { selectMaskPlaybackKey, MaskSelection } from '@/app/ui/editor/preview/stage/MaskSelection';
        export { selectClipSelectionFrame, selectTextSelectionKey, ClipSelection, TextSelection } from '@/app/ui/editor/preview/stage/selection';
        export { selectClipEditorFrame } from '@/app/ui/editor/inspector/clip';
        export { selectMultiInspectorFrame } from '@/app/ui/editor/inspector/multi';
        export { selectEffectsLibraryFrame } from '@/app/ui/editor/panels/Effects';
        export { playback, getPlayback, usePlayback } from '@/app/ui/editor/preview/playback';
        export { findItem } from '@/app/ui/editor/timeline/edit';
        export { keyFrames } from '@/app/ui/editor/timeline/clip';
        export { RECORDING_MASK } from '@/app/lib/editor/recording-effects';
        export { createEditorStore, activateEditorStore, EditorStoreContext } from '@/app/lib/editor/state/store/core';
        export { bindEditorRoot } from '@/app/lib/editor/environment';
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

beforeEach(() => {
  rafCallbacks.clear()
  delete globalThis.requestIdleCallback
  delete globalThis.cancelIdleCallback
  delete MockHTMLVideoElement.prototype.requestVideoFrameCallback
  delete MockHTMLVideoElement.prototype.cancelVideoFrameCallback
  bundle?.playback.reset()
})

after(async () => {
  if (tempDir) await rm(tempDir, { recursive: true, force: true })
})

function makeProject() {
  return {
    version: 1,
    title: 'WebKit & Playback Perf Test',
    canvas: { width: 1920, height: 1080, fps: 30, background: '#000000' },
    media: [
      {
        id: 'm-video',
        name: 'stream.mp4',
        path: 'stream.mp4',
        kind: 'video',
        probe: { width: 1920, height: 1080, frames: 300, fps: 30, hasAudio: true },
      },
    ],
    tracks: [
      {
        id: 't-text',
        name: 'Titles',
        kind: 'video',
        items: [
          {
            id: 'txt-static',
            type: 'text',
            start: 30,
            duration: 90,
            text: 'Static stream title',
            animation: { in: { module: 'move.fade', duration: 15 } },
          },
          {
            id: 'txt-typewriter',
            type: 'text',
            start: 150,
            duration: 60,
            text: 'Typing live intro',
            animation: { in: { module: 'move.typewriter', duration: 12 } },
          },
        ],
      },
      {
        id: 't-main',
        name: 'Main',
        kind: 'video',
        role: 'main',
        items: [
          {
            id: 'clip-plain',
            type: 'clip',
            media: 'm-video',
            in: 0,
            duration: 90,
          },
          {
            id: 'clip-masked-static',
            type: 'clip',
            media: 'm-video',
            in: 90,
            duration: 90,
            effects: [
              {
                module: 'effect.biliup-mask',
                params: {
                  regions: [{ id: 'r1', mode: 'blur', x: 0.1, y: 0.1, width: 0.2, height: 0.2, strength: 16, intervals: [] }],
                },
              },
            ],
          },
          {
            id: 'clip-masked-timed',
            type: 'clip',
            media: 'm-video',
            in: 180,
            duration: 90,
            effects: [
              {
                module: 'effect.biliup-mask',
                params: {
                  regions: [
                    {
                      id: 'r-timed',
                      mode: 'pixelate',
                      x: 0.2,
                      y: 0.2,
                      width: 0.3,
                      height: 0.2,
                      strength: 12,
                      intervals: [{ from_ms: 500, to_ms: 1500 }],
                    },
                  ],
                },
              },
            ],
          },
          {
            id: 'clip-keyed',
            type: 'clip',
            media: 'm-video',
            in: 0,
            duration: 60,
            keys: [
              { frame: 0, x: 0, opacity: 0.5 },
              { frame: 30, x: 200, opacity: 1 },
            ],
          },
        ],
      },
    ],
  }
}

test('V3-P2-02: scheduleIdleTask and cancelIdleTask fall back to setTimeout/clearTimeout when requestIdleCallback is missing', async () => {
  assert.equal(typeof globalThis.requestIdleCallback, 'undefined')
  assert.equal(typeof globalThis.cancelIdleCallback, 'undefined')

  let cancelledRan = false
  const cancelled = bundle.scheduleIdleTask(() => {
    cancelledRan = true
  })
  assert.equal(cancelled.kind, 'timeout')
  bundle.cancelIdleTask(cancelled)

  let completedRan = false
  const completed = bundle.scheduleIdleTask(() => {
    completedRan = true
  })
  assert.equal(completed.kind, 'timeout')
  await new Promise(resolve => setTimeout(resolve, 240))
  assert.equal(cancelledRan, false, 'Cancelled fallback idle task must not execute')
  assert.equal(completedRan, true, 'Fallback idle task must execute via setTimeout')
})

test('V3-P2-02: observeVideoFrames and Compositor work without requestIdleCallback or video.requestVideoFrameCallback', () => {
  bundle.setGpuCompositorOn(false)
  bundle.setScrubCacheOn(false)
  assert.equal(typeof globalThis.requestIdleCallback, 'undefined')
  assert.equal(typeof MockHTMLVideoElement.prototype.requestVideoFrameCallback, 'undefined')

  const store = bundle.createEditorStore()
  const releaseStore = bundle.activateEditorStore(store)
  const root = new MockElement('div')
  const releaseRoot = bundle.bindEditorRoot(root)
  const dir = 'biliup:78'
  const project = makeProject()
  store.set({ connection: 'connected', biliupCanEdit: true, snapshot: { dir, revision: 1, project } })

  const frameEl = new MockElement('div')
  const mediaLayer = new MockElement('div')
  const textLayer = new MockElement('div')
  frameEl.append(mediaLayer, textLayer)
  root.append(frameEl)

  const compositor = new bundle.Compositor(dir, frameEl, mediaLayer, textLayer)
  try {
    compositor.setProject(project)
    const wrap = compositor.boxOf('clip-plain')
    assert.ok(wrap, 'Video clip box wrapper mounted without ReferenceError')
    const video = wrap.children.find(c => c.tagName === 'VIDEO')
    assert.ok(video, 'Video element created without requestVideoFrameCallback')
    assert.equal(bundle.presentedFrames.get(video), 0)

    // Paused seek / timeupdate fallback bumps presentedFrames:
    video.currentTime = 0.5
    video.dispatchEvent({ type: 'seeked' })
    assert.equal(bundle.presentedFrames.get(video), 1)

    // Playing rAF fallback advances presentedFrames only when currentTime changes and stops on pause:
    video.play()
    video.currentTime = 0.533
    flushRaf()
    assert.equal(bundle.presentedFrames.get(video), 2)
    // Unchanged currentTime on next rAF does not double-count:
    flushRaf()
    assert.equal(bundle.presentedFrames.get(video), 2)

    video.pause()
    assert.equal(rafCallbacks.size, 0, 'rAF loop cancelled immediately on video pause')
  } finally {
    compositor.destroy()
    releaseRoot()
    releaseStore()
  }
})

test('V3-P2-19: playback selectors stay constant across 60fps playback ticks when unselected, static, or playing', () => {
  const project = makeProject()
  const baseState = {
    ...bundle.getPlayback(),
    frames: 330,
    end: 330,
    fps: 30,
    playing: true,
    hover: undefined,
    hoverMedia: undefined,
  }

  // 1. EffectsLibrary: returns -1 throughout playback even when a clip is selected, and updates once paused.
  const fxPlayingValues = new Set()
  for (let f = 0; f < 90; f += 0.5) {
    fxPlayingValues.add(bundle.selectEffectsLibraryFrame({ ...baseState, selected: 'clip-plain', playing: true, frame: f }, true))
  }
  assert.deepEqual([...fxPlayingValues], [-1], 'EffectsLibrary selector never changes while playing')
  assert.equal(bundle.selectEffectsLibraryFrame({ ...baseState, selected: 'clip-plain', playing: false, frame: 42 }, true), 42)
  assert.equal(bundle.selectEffectsLibraryFrame({ ...baseState, selected: undefined, playing: false, frame: 42 }, false), -1)

  // 2. MaskSelection: 'off' when plain clip selected; 'in' across entire static-masked clip; 'm:...' only flips at timed interval edges.
  const plainPlaced = bundle.findItem(project, 'clip-plain')
  const staticMaskPlaced = bundle.findItem(project, 'clip-masked-static')
  const timedMaskPlaced = bundle.findItem(project, 'clip-masked-timed')

  const plainMaskKeys = new Set()
  for (let f = 0; f < 180; f += 0.5) {
    plainMaskKeys.add(bundle.selectMaskPlaybackKey({ ...baseState, frame: f }, plainPlaced, false, false, [], 30))
  }
  assert.deepEqual([...plainMaskKeys], ['off'])

  const staticMaskRegions = staticMaskPlaced.item.effects[0].params.regions
  const staticInsideKeys = new Set()
  for (let f = staticMaskPlaced.start + 1; f < staticMaskPlaced.start + staticMaskPlaced.item.duration - 1; f += 0.5) {
    staticInsideKeys.add(bundle.selectMaskPlaybackKey({ ...baseState, frame: f }, staticMaskPlaced, true, false, staticMaskRegions, 30))
  }
  assert.deepEqual([...staticInsideKeys], ['in'], 'Static mask clip does not re-render per frame during playback')

  const timedRegions = timedMaskPlaced.item.effects[0].params.regions
  const timedTransitions = []
  let prevTimed = ''
  for (let f = timedMaskPlaced.start; f < timedMaskPlaced.start + timedMaskPlaced.item.duration; f += 1) {
    const k = bundle.selectMaskPlaybackKey({ ...baseState, frame: f }, timedMaskPlaced, true, false, timedRegions, 30)
    if (k !== prevTimed) {
      timedTransitions.push(k)
      prevTimed = k
    }
  }
  assert.deepEqual(timedTransitions, ['m:0', 'm:1', 'm:0'], 'Timed mask transitions only when entering and leaving [500ms, 1500ms]')

  // 3. ClipSelection: constant for static clip inside [start, start + duration), -1 outside, per-frame for keyed clip inside.
  const keyedPlaced = bundle.findItem(project, 'clip-keyed')
  const staticClipFrames = new Set()
  for (let f = plainPlaced.start; f <= plainPlaced.start + plainPlaced.item.duration - 1; f += 0.25) {
    staticClipFrames.add(bundle.selectClipSelectionFrame({ ...baseState, frame: f }, plainPlaced, true, false))
  }
  assert.deepEqual([...staticClipFrames], [plainPlaced.start])
  assert.equal(bundle.selectClipSelectionFrame({ ...baseState, frame: 200 }, plainPlaced, true, false), -1)
  assert.equal(bundle.selectClipSelectionFrame({ ...baseState, frame: 0 }, keyedPlaced, true, true), -1)
  assert.equal(bundle.selectClipSelectionFrame({ ...baseState, frame: keyedPlaced.start }, keyedPlaced, true, true), keyedPlaced.start)
  assert.equal(bundle.selectClipSelectionFrame({ ...baseState, frame: keyedPlaced.start + 12 }, keyedPlaced, true, true), keyedPlaced.start + 12)

  // 4. TextSelection: 'in' across entire fade-animated text, per-frame only during active typewriter window.
  const staticTextPlaced = bundle.findItem(project, 'txt-static')
  const typewriterPlaced = bundle.findItem(project, 'txt-typewriter')
  const staticTextKeys = new Set()
  for (let f = 30; f < 120; f += 0.5) {
    staticTextKeys.add(bundle.selectTextSelectionKey({ ...baseState, frame: f }, project, staticTextPlaced, true))
  }
  assert.deepEqual([...staticTextKeys], ['in'], 'Fade-in text selection never re-renders across playback')
  assert.equal(bundle.selectTextSelectionKey({ ...baseState, frame: 155 }, project, typewriterPlaced, true), 't:5')
  assert.equal(bundle.selectTextSelectionKey({ ...baseState, frame: 175 }, project, typewriterPlaced, true), 'in')

  // 5. ClipBoxEditor & MultiInspector: constant when unkeyed or outside keyed range.
  const plainKeyFrames = bundle.keyFrames(plainPlaced.item)
  const clipEditorStatic = new Set()
  for (let f = 0; f < 89; f += 0.5) {
    clipEditorStatic.add(bundle.selectClipEditorFrame({ ...baseState, frame: f }, plainPlaced, plainKeyFrames))
  }
  assert.deepEqual([...clipEditorStatic], [plainPlaced.start])

  const multiUnkeyed = new Set()
  for (let f = 0; f < 300; f += 0.5) {
    multiUnkeyed.add(bundle.selectMultiInspectorFrame({ ...baseState, frame: f }, 0, -1, false))
  }
  assert.deepEqual([...multiUnkeyed], [0])
})

test('V3-P2-19: TextSelection caches offsetWidth measurement to avoid duplicate synchronous reflows on unchanged text DOM', async () => {
  // Minimal custom hook host verification using TextSelection's exact DOM measurement contract:
  // mount TextSelection via react-test-renderer / react-dom or verify DOM offsetReads directly.
  const { createRoot } = bundle
  const { act } = bundle.React

  const store = bundle.createEditorStore()
  const releaseStore = bundle.activateEditorStore(store)
  const project = makeProject()
  store.set({ connection: 'connected', biliupCanEdit: true, snapshot: { dir: 'biliup:79', revision: 1, project } })

  const textLayer = new MockElement('div')
  const textNode = new MockElement('div')
  textNode.className = 'pv-text sel-box'
  textNode.dataset.item = 'txt-static'
  textNode.textContent = 'Static stream title'
  textNode.setOffsetBox({ left: 200, top: 300, width: 480, height: 72 })
  textLayer.append(textNode)

  bundle.playback.setProject(330, 30, 330)
  bundle.playback.select('txt-static')
  bundle.playback.seek(40)

  const container = new MockElement('div')
  const root = createRoot(container)
  const layerRef = { current: textLayer }
  const renderWithStore = currentProject =>
    bundle.React.createElement(
      bundle.EditorStoreContext.Provider,
      { value: store },
      bundle.React.createElement(bundle.TextSelection, { layer: layerRef, project: currentProject }),
    )
  try {
    await act(async () => {
      root.render(renderWithStore(project))
    })
    assert.equal(textNode.offsetReads, 1, 'Initial mount reads offsetWidth once in useLayoutEffect')

    // Flushing the post-render rAF must hit the cached measurement instead of forcing a second reflow!
    await act(async () => {
      flushRaf()
    })
    assert.equal(textNode.offsetReads, 1, 'Post-render rAF reuses cached measurement (0 second forced reflow)')

    // Advancing frames inside [30, 120) must not trigger any re-render or offsetWidth reflow:
    for (let f = 41; f <= 80; f++) {
      await act(async () => {
        bundle.playback.seek(f)
        flushRaf()
      })
    }
    assert.equal(textNode.offsetReads, 1, 'Seeking/playing across static text causes 0 additional offsetWidth reads')

    // Re-rendering with a new project object whose unrelated clip changed keeps the cached box (0 reflows):
    const unrelatedProject = { ...project, title: 'Renamed Project' }
    await act(async () => {
      root.render(renderWithStore(unrelatedProject))
    })
    await act(async () => {
      flushRaf()
    })
    assert.equal(textNode.offsetReads, 1, 'Unrelated project update causes 0 additional offsetWidth reads')

    // Updating the actual text content & replacing the DOM element measures the new box once:
    const updatedTextNode = new MockElement('div')
    updatedTextNode.className = 'pv-text sel-box'
    updatedTextNode.dataset.item = 'txt-static'
    updatedTextNode.textContent = 'Much wider updated title text'
    updatedTextNode.setOffsetBox({ left: 160, top: 300, width: 640, height: 72 })
    textNode.replaceWith(updatedTextNode)
    const updatedProject = {
      ...project,
      tracks: project.tracks.map(t =>
        t.id === 't-text'
          ? { ...t, items: t.items.map(it => (it.id === 'txt-static' ? { ...it, text: 'Much wider updated title text' } : it)) }
          : t,
      ),
    }
    await act(async () => {
      root.render(renderWithStore(updatedProject))
    })
    await act(async () => {
      flushRaf()
    })
    assert.equal(updatedTextNode.offsetReads, 1, 'Changed text element is measured exactly once')
    const handleSe = container.children.find(el => el.dataset?.corner === 'se')
    assert.equal(handleSe?.style.left, '800px')
    assert.equal(handleSe?.style.top, '372px')
  } finally {
    await act(async () => {
      root.unmount()
    })
    releaseStore()
  }
})
