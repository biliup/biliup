import assert from 'node:assert/strict'
import { existsSync } from 'node:fs'
import { mkdtemp, rm } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { after, beforeEach, test } from 'node:test'
import { fileURLToPath, pathToFileURL } from 'node:url'
import { build } from 'esbuild'

const root = fileURLToPath(new URL('../../', import.meta.url))
const directory = await mkdtemp(join(tmpdir(), 'biliup-pr81-test-'))
const bundlePath = join(directory, 'pr81-bundle.mjs')

after(async () => {
  await rm(directory, { recursive: true, force: true })
})

class FakeElement {
  constructor(tagName = 'div') {
    this.tagName = tagName.toUpperCase()
    this.children = []
    this.parentElement = null
    this.dataset = {}
    this.style = {}
    this.attributes = new Map()
    this.textContent = ''
    this.src = ''
    this.width = 0
    this.height = 0
    this.onload = null
    this.onerror = null
  }
  setAttribute(k, v) {
    this.attributes.set(k, String(v))
    if (k.startsWith('data-')) {
      const camel = k.slice(5).replace(/-([a-z])/g, (_, c) => c.toUpperCase())
      this.dataset[camel] = String(v)
    }
  }
  append(...nodes) {
    for (const n of nodes) {
      if (n instanceof FakeElement) {
        n.remove()
        n.parentElement = this
        this.children.push(n)
      }
    }
  }
  remove() {
    if (!this.parentElement) return
    const idx = this.parentElement.children.indexOf(this)
    if (idx >= 0) this.parentElement.children.splice(idx, 1)
    this.parentElement = null
  }
  querySelector(selector) {
    for (const child of this.children) {
      if (selector === 'style[data-fonts="biliup"]' && child.tagName === 'STYLE' && child.dataset.fonts === 'biliup') {
        return child
      }
      const nested = child.querySelector?.(selector)
      if (nested) return nested
    }
    return null
  }
  getContext() {
    return {
      clearRect() {},
      drawImage() {},
      save() {},
      restore() {},
      fillRect() {},
      imageSmoothingEnabled: true,
      globalAlpha: 1,
      fillStyle: '#000',
      filter: 'none',
    }
  }
}

class FakeAudioParam {
  constructor(value = 1) {
    this.value = value
  }
  cancelScheduledValues() {}
  setValueAtTime(v) {
    this.value = v
  }
  linearRampToValueAtTime(v) {
    this.value = v
  }
}

class FakeAudioNode {
  constructor(context) {
    this.context = context
    this.connections = new Set()
    this.disconnected = false
  }
  connect(dest) {
    this.connections.add(dest)
    return dest
  }
  disconnect(dest) {
    if (dest) this.connections.delete(dest)
    else {
      this.connections.clear()
      this.disconnected = true
    }
  }
}

const createdAudioContexts = []
const addedWorkletModules = []

class FakeAudioContext {
  constructor() {
    this.state = 'running'
    this.currentTime = 0
    this.sampleRate = 48000
    this.destination = new FakeAudioNode(this)
    this.audioWorklet = {
      addModule: async (url) => {
        addedWorkletModules.push(url)
      },
    }
    createdAudioContexts.push(this)
  }
  createGain() {
    const node = new FakeAudioNode(this)
    node.gain = new FakeAudioParam(1)
    return node
  }
  createAnalyser() {
    const node = new FakeAudioNode(this)
    node.fftSize = 2048
    node.getFloatTimeDomainData = () => {}
    return node
  }
  createDynamicsCompressor() {
    const node = new FakeAudioNode(this)
    node.knee = new FakeAudioParam(0)
    node.ratio = new FakeAudioParam(1)
    node.attack = new FakeAudioParam(0.003)
    node.release = new FakeAudioParam(0.25)
    node.threshold = new FakeAudioParam(-24)
    node.reduction = 0
    return node
  }
  createWaveShaper() {
    const node = new FakeAudioNode(this)
    node.oversample = 'none'
    node.curve = null
    return node
  }
  createChannelSplitter() {
    return new FakeAudioNode(this)
  }
  createChannelMerger() {
    return new FakeAudioNode(this)
  }
  createBiquadFilter() {
    const node = new FakeAudioNode(this)
    node.type = 'peaking'
    node.frequency = new FakeAudioParam(1000)
    node.Q = new FakeAudioParam(1)
    node.gain = new FakeAudioParam(0)
    return node
  }
  createMediaElementSource() {
    return new FakeAudioNode(this)
  }
  async suspend() {
    if (this.state !== 'closed') this.state = 'suspended'
  }
  async resume() {
    if (this.state !== 'closed') this.state = 'running'
  }
  async close() {
    this.state = 'closed'
  }
}

const historyCalls = []
const headEl = new FakeElement('head')
const bodyEl = new FakeElement('body')
const fontLoads = []

const windowObj = {
  location: {
    pathname: '/workbench',
    search: '',
    href: 'https://example.com/workbench',
  },
  history: {
    pushState(_state, _title, url) {
      historyCalls.push({ kind: 'pushState', url })
    },
    replaceState(_state, _title, url) {
      historyCalls.push({ kind: 'replaceState', url })
    },
  },
  addEventListener() {},
  removeEventListener() {},
}

globalThis.window = windowObj
globalThis.location = windowObj.location
globalThis.document = {
  head: headEl,
  body: bodyEl,
  fonts: {
    load: async (spec) => {
      fontLoads.push(spec)
      return []
    },
    add() {},
    delete() {},
  },
  createElement: (tag) => new FakeElement(tag),
}
globalThis.HTMLCanvasElement = FakeElement
globalThis.HTMLVideoElement = class HTMLVideoElement extends FakeElement {}
globalThis.HTMLImageElement = class HTMLImageElement extends FakeElement {}
globalThis.HTMLAudioElement = class HTMLAudioElement extends FakeElement {}
globalThis.AudioContext = FakeAudioContext
globalThis.performance = globalThis.performance ?? { now: () => 0 }

const stubPlugin = {
  name: 'pr81-stubs',
  setup(b) {
    const stubs = new Map([
      [
        'react-harness',
        `
        let currentInstance = null
        export function __createHarness(Component) {
          const inst = {
            states: [],
            refs: [],
            memos: [],
            effects: [],
            layoutEffects: [],
            cursor: 0,
            refCursor: 0,
            memoCursor: 0,
            render(props) {
              inst.cursor = 0
              inst.refCursor = 0
              inst.memoCursor = 0
              inst.effects = []
              inst.layoutEffects = []
              currentInstance = inst
              try {
                return Component(props)
              } finally {
                currentInstance = null
              }
            },
            flushEffects() {
              const cleanups = []
              for (const fn of inst.layoutEffects) {
                const c = fn()
                if (typeof c === 'function') cleanups.push(c)
              }
              for (const fn of inst.effects) {
                const c = fn()
                if (typeof c === 'function') cleanups.push(c)
              }
              return cleanups
            },
          }
          return inst
        }
        export const Fragment = Symbol.for('react.fragment')
        export const createElement = (type, props, ...children) => ({
          type,
          props: { ...(props ?? {}), ...(children.length ? { children: children.length === 1 ? children[0] : children } : {}) },
        })
        export const createContext = (defaultValue) => ({
          _currentValue: defaultValue,
          Provider: ({ value, children }) => ({ type: 'Provider', props: { value, children } }),
        })
        export const useContext = (ctx) => ctx?._currentValue
        export function useState(init) {
          const inst = currentInstance
          const i = inst.cursor++
          if (!(i in inst.states)) inst.states[i] = typeof init === 'function' ? init() : init
          const set = (next) => {
            inst.states[i] = typeof next === 'function' ? next(inst.states[i]) : next
          }
          return [inst.states[i], set]
        }
        export function useRef(init) {
          const inst = currentInstance
          if (!inst) return { current: init }
          const i = inst.refCursor++
          if (!(i in inst.refs)) inst.refs[i] = { current: init }
          return inst.refs[i]
        }
        export function useMemo(fn) { return fn() }
        export function useCallback(fn) { return fn }
        export function useSyncExternalStore(_sub, get) { return get() }
        export function useEffect(cb) { currentInstance?.effects.push(cb) }
        export function useLayoutEffect(cb) { currentInstance?.layoutEffects.push(cb) }
  export const forwardRef = (render) => render
        export default { Fragment, createElement, createContext, useContext, forwardRef, useState, useRef, useMemo, useCallback, useSyncExternalStore, useEffect, useLayoutEffect }
      `,
      ],
      [
        'react-jsx',
        `
        export const Fragment = Symbol.for('react.fragment')
        export function jsx(type, props, key) { return { type, props: props ?? {}, key } }
        export const jsxs = jsx
      `,
      ],
      [
        'api-streamer',
        `
        export const API_BASE = ''
        export const fetcher = async () => ({ id: 7, name: 'Test Project' })
      `,
      ],
      [
        'renders-stub',
        `
        export let __assPreviewImpl = async () => ({
          ass: '[Script Info]\\nTitle: test',
          width: 1920,
          height: 1080,
          origin_ms: 0,
          font_urls: [],
        })
        export function __setAssPreviewImpl(fn) { __assPreviewImpl = fn }
        export const assPreview = (...args) => __assPreviewImpl(...args)
        export const apiResourceUrl = (u) => u
        export const defaultRecipe = () => ({ danmaku: { font: 'Noto Sans SC' } })
      `,
      ],
      [
        'workbench-deps',
        `
        export let __searchParams = 'new=1'
        export function __setSearchParams(val) { __searchParams = val }
        export const useSearchParams = () => new URLSearchParams(__searchParams)
        export const createPortal = (children) => children
        export default function useSWR() { return { data: { id: 7, name: 'Demo' } } }
        export const mutate = async () => {}
        export const useMe = () => ({ can: () => true })
        export class EditorSession {
          constructor(id, canEdit, close) {
            this.id = id
            this.canEdit = canEdit
            this.close = close
          }
          hasPendingWork() { return false }
          dispose() {}
        }
        export const openRecording = async () => ({ id: 42, at: 1500, end: 4500 })
        export const projectsUrl = '/v1/editor/projects'
        export const saveProject = async () => ({ id: 99 })
        export const NumInput = () => null
      `,
      ],
      [
        'empty-css',
        `export const Toast = { error() {}, info() {}, success() {}, warning() {} }; export default {}`,
      ],
      [
        'builtin-modules-fallback',
        `export const builtinModules = []`,
      ],
    ])

    b.onResolve({ filter: /^react$/ }, () => ({ path: 'react-harness', namespace: 'pr81-stubs' }))
    b.onResolve({ filter: /^react\/jsx(-dev)?-runtime$/ }, () => ({ path: 'react-jsx', namespace: 'pr81-stubs' }))
    b.onResolve({ filter: /^@douyinfe\/semi-(ui|icons)$/ }, () => ({ path: 'empty-css', namespace: 'pr81-stubs' }))
    b.onResolve({ filter: /^@\/app\/lib\/api-streamer$/ }, () => ({ path: 'api-streamer', namespace: 'pr81-stubs' }))
    b.onResolve({ filter: /^@\/app\/lib\/renders$/ }, () => ({ path: 'renders-stub', namespace: 'pr81-stubs' }))
    b.onResolve(
      {
        filter:
          /^(next\/navigation|react-dom|swr|@\/app\/lib\/use-me|@\/app\/lib\/editor\/session|@\/app\/lib\/editor\/open-recording|@\/app\/lib\/editor\/api|\.\.\/inspector\/controls)$/,
      },
      () => ({ path: 'workbench-deps', namespace: 'pr81-stubs' }),
    )
    b.onResolve({ filter: /^\.\/EditorWorkspace$/ }, () => ({
      path: 'editor-workspace-stub',
      namespace: 'pr81-stubs',
    }))
    stubs.set(
      'editor-workspace-stub',
      `export default function EditorWorkspace(props) { return { type: 'EditorWorkspace', props } }`,
    )
    b.onResolve({ filter: /\/builtin-modules$/ }, () => {
      if (existsSync(join(root, 'app/lib/editor/core/timeline/builtin-modules.ts'))) return null
      return { path: 'builtin-modules-fallback', namespace: 'pr81-stubs' }
    })
    b.onResolve({ filter: /\.css$/ }, () => ({ path: 'empty-css', namespace: 'pr81-stubs' }))
    b.onLoad({ filter: /.*/, namespace: 'pr81-stubs' }, (args) => ({
      contents: stubs.get(args.path),
      loader: 'js',
      resolveDir: root,
    }))
  },
}

await build({
  absWorkingDir: root,
  stdin: {
    contents: `
      export { __createHarness } from 'react'
      export { editorBasePath, editorPublicUrl, sfxUrl } from './app/lib/editor/state/store/urls'
      export { activateEditorStore } from './app/lib/editor/state/store/core'
      export { loadFonts } from './app/ui/editor/preview/fonts'
      export { loadAssRenderer } from './app/ui/editor/preview/ass-renderer'
      export { RecordingEffectsRenderer } from './app/ui/editor/preview/recordingEffects'
      export { loadDenoise } from './app/ui/editor/audio/mix/nodes'
      export { liveOutputs, muteOutput, outputMuted } from './app/ui/editor/audio/mix/elements'
      export { Mix } from './app/ui/editor/audio/audio'
      export { default as WorkbenchEditor } from './app/ui/editor/WorkbenchEditor'
      export { WorkbenchShell } from './app/ui/editor/workspace/WorkbenchShell'
      export { __setAssPreviewImpl } from '@/app/lib/renders'
      export { __setSearchParams } from 'next/navigation'
    `,
    resolveDir: root,
  },
  plugins: [stubPlugin],
  bundle: true,
  format: 'esm',
  platform: 'node',
  outfile: bundlePath,
})

const mod = await import(pathToFileURL(bundlePath))

function findNodes(node, pred, out = []) {
  if (!node || typeof node !== 'object') return out
  if (Array.isArray(node)) {
    for (const item of node) findNodes(item, pred, out)
    return out
  }
  if (pred(node)) out.push(node)
  const children = node.props?.children
  if (children !== undefined) findNodes(children, pred, out)
  return out
}

function makeFakeStore(dir = 'biliup:1') {
  const listeners = new Set()
  let snap = {
    connection: 'connected',
    biliupCanEdit: true,
    snapshot: { dir, revision: 1 },
    notice: undefined,
  }
  return {
    getSnapshot: () => snap,
    subscribe: (fn) => {
      listeners.add(fn)
      return () => listeners.delete(fn)
    },
    set: (patch) => {
      snap = { ...snap, ...patch }
      for (const fn of listeners) fn()
    },
  }
}

beforeEach(() => {
  delete process.env.NEXT_PUBLIC_BASE_PATH
  windowObj.location.pathname = '/workbench'
  windowObj.location.href = 'https://example.com/workbench'
  historyCalls.length = 0
  headEl.children.length = 0
  bodyEl.children.length = 0
  fontLoads.length = 0
  createdAudioContexts.length = 0
  addedWorkletModules.length = 0
  mod.liveOutputs.clear()
  mod.muteOutput(false)
})

test('editorBasePath and editorPublicUrl resolve NEXT_PUBLIC_BASE_PATH and reverse-proxy subpath mounts cleanly', () => {
  assert.equal(mod.editorBasePath('/workbench', ''), '')
  assert.equal(mod.editorBasePath('/workbench/projects', ''), '')
  assert.equal(mod.editorBasePath('/streamers/editor', ''), '', '/streamers/editor at root must not treat /streamers as basePath')
  assert.equal(mod.editorBasePath('/biliup/workbench', ''), '/biliup')
  assert.equal(mod.editorBasePath('/biliup/workbench/projects', ''), '/biliup')
  assert.equal(mod.editorBasePath('/proxy/sub/workbench.html', ''), '/proxy/sub')
  assert.equal(mod.editorBasePath('/biliup/editor', ''), '/biliup')
  assert.equal(mod.editorBasePath('/biliup/streamers/editor', ''), '/biliup')

  // Explicit NEXT_PUBLIC_BASE_PATH takes precedence and normalizes slashes
  assert.equal(mod.editorBasePath('/biliup/workbench', '/custom-root/'), '/custom-root')
  assert.equal(mod.editorBasePath('/workbench', 'subpath'), '/subpath')
  assert.equal(mod.editorBasePath('/workbench', '/'), '')

  windowObj.location.pathname = '/biliup/workbench'
  assert.equal(mod.sfxUrl('whoosh 1.m4a'), '/biliup/editor-sfx/whoosh%201.m4a')
  assert.equal(mod.editorPublicUrl('/workbench'), '/biliup/workbench')

  process.env.NEXT_PUBLIC_BASE_PATH = '/mounted/'
  assert.equal(mod.sfxUrl('bell.m4a'), '/mounted/editor-sfx/bell.m4a')
})

test('fonts, ASS renderer script, denoise AudioWorklet, and Workbench history navigation honor subpath prefix', async () => {
  windowObj.location.pathname = '/biliup/workbench'

  // 1. loadFonts() injects subpath-prefixed @font-face CSS
  await mod.loadFonts()
  const style = headEl.querySelector('style[data-fonts="biliup"]')
  assert.ok(style)
  assert.match(style.textContent, /\/biliup\/editor-fonts\/DMSans-Variable\.woff2/)
  assert.match(style.textContent, /\/biliup\/editor-fonts\/DMMono-Regular\.woff2/)
  assert.match(style.textContent, /\/biliup\/editor-fonts\/DMMono-Medium\.woff2/)

  // 2. loadAssRenderer() loads /biliup/jassub/renderer.js
  globalThis.BiliupASS = { default: class FakeJassub {} }
  const assPromise = mod.loadAssRenderer()
  const script = headEl.children.find((el) => el.tagName === 'SCRIPT')
  assert.ok(script)
  assert.equal(script.src, '/biliup/jassub/renderer.js')
  script.onload()
  await assPromise

  // 3. loadDenoise(ctx) loads /biliup/editor-workers/denoise.js
  const ctx = new FakeAudioContext()
  const ready = await mod.loadDenoise(ctx)
  assert.equal(ready, true)
  assert.deepEqual(addedWorkletModules, ['/biliup/editor-workers/denoise.js'])

  // 4. WorkbenchEditor close and RecordingEntry replaceState honor /biliup/workbench
  const editorHarness = mod.__createHarness(mod.WorkbenchEditor)
  const tree = editorHarness.render({
    sourceId: null,
    selectionId: null,
    projectId: 5,
    active: true,
    initialT: null,
    initialEnd: null,
  })
  const wsNode = findNodes(tree, (n) => typeof n.type === 'function' && n.type.name === 'EditorWorkspace')[0]
  assert.ok(wsNode)
  wsNode.props.onClose()
  assert.equal(historyCalls.at(-1)?.url, '/biliup/workbench')

  // RecordingEntry replaceState
  const recHarness = mod.__createHarness(mod.WorkbenchEditor)
  const recShell = recHarness.render({
    sourceId: 12,
    selectionId: null,
    projectId: null,
    active: true,
    initialT: 1500,
    initialEnd: null,
  })
  const recEntry = recShell.props.children
  const entryHarness = mod.__createHarness(recEntry.type)
  entryHarness.render(recEntry.props)
  entryHarness.flushEffects()
  await new Promise((r) => setTimeout(r, 10))
  assert.equal(historyCalls.at(-1)?.url, '/biliup/workbench?project=42&t=1500&end=4500')

  // 5. WorkbenchShell CreateProject cancel strips trailing '?' and preserves subpath
  mod.__setSearchParams('new=1')
  const shellHarness = mod.__createHarness(mod.WorkbenchShell)
  const shellTree = shellHarness.render({ hasEditor: false, children: null })
  const createNode = findNodes(shellTree, (n) => typeof n.type === 'function' && n.type.name === 'CreateProject')[0]
  assert.ok(createNode)
  const createHarness = mod.__createHarness(createNode.type)
  const createTree = createHarness.render({})
  const cancelBtn = findNodes(createTree, (n) => n.type === 'button' && n.props?.['aria-label'])[0]
  cancelBtn.props.onClick()
  assert.equal(historyCalls.at(-1)?.url, '/biliup/workbench', 'empty query params must not leave trailing ?')

  // Submit CreateProject pushes /biliup/workbench?project=99
  const formNode = findNodes(createTree, (n) => n.type === 'form')[0]
  await formNode.props.onSubmit({ preventDefault() {} })
  assert.equal(historyCalls.at(-1)?.url, '/biliup/workbench?project=99')
})

test('Mix.destroy() deletes destroyed output GainNodes from global liveOutputs so AudioContext graphs can be GCd', () => {
  const project = {
    canvas: { width: 1920, height: 1080, fps: 30 },
    tracks: [],
    media: [],
  }
  const mix1 = new mod.Mix()
  const mix2 = new mod.Mix()

  mix1.render(project, 0, true)
  mix2.render(project, 0, true)
  assert.equal(mod.liveOutputs.size, 2, 'two active Mix instances register two output GainNodes')

  mod.muteOutput(true)
  for (const out of mod.liveOutputs) assert.equal(out.gain.value, 0)

  mix1.destroy()
  assert.equal(mod.liveOutputs.size, 1, 'destroying mix1 immediately removes its GainNode from liveOutputs')
  assert.equal(createdAudioContexts[0].state, 'closed')

  mix2.destroy()
  assert.equal(mod.liveOutputs.size, 0, 'destroying mix2 leaves zero retained GainNodes in liveOutputs')
  assert.equal(createdAudioContexts[1].state, 'closed')
})

test('RecordingEffectsRenderer disposes JASSUB Worker and removes hidden canvas if deactivated while awaiting renderer.ready', async () => {
  windowObj.location.pathname = '/danmaku-sub/workbench'
  const jassubInstances = []
  let resolveReady
  let rejectReady

  class ControlledJassub {
    constructor(opts) {
      this.opts = opts
      this.destroyed = 0
      this.ready = new Promise((res, rej) => {
        resolveReady = res
        rejectReady = rej
      })
      jassubInstances.push(this)
    }
    async destroy() {
      this.destroyed++
    }
    async manualRender() {}
  }

  globalThis.BiliupASS = { default: ControlledJassub }
  // Prime loadAssRenderer for '/danmaku-sub/jassub/renderer.js'
  const p = mod.loadAssRenderer()
  const pendingScript = headEl.children.find((el) => el.tagName === 'SCRIPT' && el.src === '/danmaku-sub/jassub/renderer.js')
  assert.ok(pendingScript, 'loadAssRenderer dynamically switches script src for new mount prefix')
  pendingScript.onload()
  await p

  const project = {
    canvas: { width: 1920, height: 1080, fps: 30 },
    media: [{ id: 'm1', name: 'rec.mp4', path: 'rec.mp4', kind: 'video', probe: { width: 1920, height: 1080 } }],
    tracks: [],
  }
  const sources = {
    m1: { kind: 'recording', sessionId: 10, segmentId: 1, sourceStartMs: 0, durationMs: 60000 },
  }
  const item = {
    id: 'dan1',
    type: 'danmaku',
    media: 'm1',
    start: 0,
    duration: 300,
    danmaku: { settings: { enabled: true, opacity: 0.8, font_size: 36, area: 0.5, speed: 1 } },
  }
  const picture = new FakeElement('canvas')
  picture.width = 1920
  picture.height = 1080

  // Case A: Store deactivated while awaiting renderer.ready (resolved)
  const storeA = makeFakeStore('biliup:101')
  const storeB = makeFakeStore('biliup:202')
  const releaseA = mod.activateEditorStore(storeA)

  const fx = new mod.RecordingEffectsRenderer(() => {})
  fx.draw(project, sources, item, picture, 1, 1)
  // Advance past 180ms debounce in requestComments
  await new Promise((r) => setTimeout(r, 210))
  assert.equal(jassubInstances.length, 1, 'JASSUB worker instantiated')
  assert.equal(jassubInstances[0].opts.workerUrl, '/danmaku-sub/jassub/worker.js')
  assert.equal(jassubInstances[0].opts.wasmUrl, '/danmaku-sub/jassub/jassub-worker.wasm')
  assert.equal(jassubInstances[0].opts.modernWasmUrl, '/danmaku-sub/jassub/jassub-worker-modern.wasm')
  assert.equal(bodyEl.children.length, 1, 'hidden offscreen measurement canvas mounted on document.body')

  // Switch active store BEFORE renderer.ready settles (without calling fx.dispose())
  const releaseB = mod.activateEditorStore(storeB)
  resolveReady()
  await new Promise((r) => setTimeout(r, 10))

  assert.equal(jassubInstances[0].destroyed, 1, 'deactivated JASSUB worker immediately destroyed upon ready')
  assert.equal(bodyEl.children.length, 0, 'hidden canvas removed from document.body upon inactive exit')
  releaseB()
  releaseA()

  // Case B: Store deactivated while awaiting renderer.ready AND renderer.ready rejects
  const storeC = makeFakeStore('biliup:303')
  const releaseC = mod.activateEditorStore(storeC)
  const fx2 = new mod.RecordingEffectsRenderer(() => {})
  fx2.draw(project, sources, item, picture, 2, 2)
  await new Promise((r) => setTimeout(r, 210))
  assert.equal(jassubInstances.length, 2)
  assert.equal(bodyEl.children.length, 1)

  const releaseD = mod.activateEditorStore(storeB)
  rejectReady(new Error('worker init failed'))
  await new Promise((r) => setTimeout(r, 10))

  assert.equal(jassubInstances[1].destroyed, 1, 'rejected JASSUB worker still destroyed when inactive')
  assert.equal(bodyEl.children.length, 0, 'hidden canvas still removed when ready rejects after deactivation')
  releaseD()
  releaseC()
})
