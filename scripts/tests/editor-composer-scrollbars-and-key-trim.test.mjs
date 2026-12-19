import assert from 'node:assert/strict'
import { mkdtemp, rm } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { after, beforeEach, test } from 'node:test'
import { fileURLToPath, pathToFileURL } from 'node:url'
import { build } from 'esbuild'

const root = fileURLToPath(new URL('../../', import.meta.url))
const directory = await mkdtemp(join(tmpdir(), 'biliup-pr80-test-'))
const bundlePath = join(directory, 'pr80-bundle.mjs')

after(async () => {
  await rm(directory, { recursive: true, force: true })
})

class FakeClassList {
  constructor(owner) {
    this.owner = owner
    this.set = new Set()
  }
  add(...names) {
    for (const n of names) if (n) this.set.add(n)
    this.sync()
  }
  remove(...names) {
    for (const n of names) this.set.delete(n)
    this.sync()
  }
  contains(name) {
    return this.set.has(name)
  }
  sync() {
    this.owner._className = [...this.set].join(' ')
  }
}

class FakeTarget {
  constructor() {
    this._listeners = new Map()
  }
  addEventListener(type, fn, opts) {
    const capture = typeof opts === 'boolean' ? opts : !!opts?.capture
    const signal = typeof opts === 'object' && opts ? opts.signal : undefined
    if (signal?.aborted) return
    const list = this._listeners.get(type) ?? []
    list.push({ fn, capture })
    this._listeners.set(type, list)
    if (signal) {
      signal.addEventListener('abort', () => this.removeEventListener(type, fn, opts), { once: true })
    }
  }
  removeEventListener(type, fn, opts) {
    const capture = typeof opts === 'boolean' ? opts : !!opts?.capture
    const list = this._listeners.get(type)
    if (!list) return
    const idx = list.findIndex((e) => e.fn === fn && e.capture === capture)
    if (idx >= 0) list.splice(idx, 1)
  }
  dispatchEvent(event) {
    if (!event.target) event.target = this
    event.currentTarget = this
    const list = [...(this._listeners.get(event.type) ?? [])]
    for (const entry of list) {
      if (event._immediateStopped) break
      if (typeof entry.fn === 'function') entry.fn.call(this, event)
      else entry.fn?.handleEvent?.(event)
    }
    return !event.defaultPrevented
  }
}

class FakeElement extends FakeTarget {
  constructor(tagName = 'div') {
    super()
    this.tagName = tagName.toUpperCase()
    this.children = []
    this.parentElement = null
    this.dataset = {}
    this.style = {}
    this.classList = new FakeClassList(this)
    this._className = ''
    this.scrollTop = 0
    this.scrollLeft = 0
    this.scrollHeight = 100
    this.clientHeight = 100
    this.scrollWidth = 100
    this.clientWidth = 100
    this.offsetWidth = 160
    this.offsetHeight = 90
    this._rect = { left: 0, top: 0, right: 100, bottom: 100, width: 100, height: 100 }
    this._overflowY = 'visible'
    this._overflowX = 'visible'
    this._connected = false
    this.capturedPointers = new Set()
  }
  get className() {
    return this._className
  }
  set className(val) {
    this._className = String(val)
    this.classList.set = new Set(String(val).split(/\s+/).filter(Boolean))
  }
  get isConnected() {
    return this._connected || (this.parentElement ? this.parentElement.isConnected : false)
  }
  append(...nodes) {
    for (const node of nodes) {
      if (node instanceof FakeElement) {
        node.remove()
        node.parentElement = this
        this.children.push(node)
      }
    }
  }
  remove() {
    if (!this.parentElement) return
    const idx = this.parentElement.children.indexOf(this)
    if (idx >= 0) this.parentElement.children.splice(idx, 1)
    this.parentElement = null
  }
  contains(other) {
    for (let cur = other; cur; cur = cur.parentElement) {
      if (cur === this) return true
    }
    return false
  }
  matches(selector) {
    if (selector === '[data-scrollbars=off]') return this.dataset.scrollbars === 'off'
    if (selector === 'button') return this.tagName === 'BUTTON'
    if (selector.startsWith('.')) {
      const classes = selector.slice(1).split('.')
      return classes.every((c) => this.classList.contains(c))
    }
    return false
  }
  closest(selector) {
    for (let cur = this; cur; cur = cur.parentElement) {
      if (cur.matches?.(selector)) return cur
    }
    return null
  }
  querySelector(selector) {
    for (const child of this.children) {
      if (child.matches?.(selector)) return child
      const found = child.querySelector?.(selector)
      if (found) return found
    }
    return null
  }
  querySelectorAll(selector) {
    const out = []
    for (const child of this.children) {
      if (child.matches?.(selector)) out.push(child)
      out.push(...(child.querySelectorAll?.(selector) ?? []))
    }
    return out
  }
  cloneNode() {
    const copy = new FakeElement(this.tagName.toLowerCase())
    copy.className = this.className
    copy.offsetWidth = this.offsetWidth
    copy.offsetHeight = this.offsetHeight
    return copy
  }
  getBoundingClientRect() {
    return this._rect
  }
  setPointerCapture(id) {
    this.capturedPointers.add(id)
  }
}

function makeEvent(type, props = {}) {
  return {
    type,
    defaultPrevented: false,
    _immediateStopped: false,
    preventDefault() {
      this.defaultPrevented = true
    },
    stopPropagation() {},
    stopImmediatePropagation() {
      this._immediateStopped = true
    },
    ...props,
  }
}

const windowTarget = new FakeTarget()
const documentTarget = new FakeTarget()
documentTarget.hidden = false
documentTarget.visibilityState = 'visible'
documentTarget.body = new FakeElement('body')
documentTarget.body._connected = true
documentTarget.createElement = (tag) => new FakeElement(tag)
documentTarget.querySelector = (sel) => documentTarget.body.querySelector(sel)

windowTarget.location = { search: '', href: 'http://localhost/workbench', pathname: '/workbench' }
windowTarget.matchMedia = () => ({ matches: false })
let rafId = 1
const rafQueue = new Map()
const scheduleRaf = (cb) => {
  const id = rafId++
  rafQueue.set(id, cb)
  return id
}
const cancelRaf = (id) => {
  rafQueue.delete(id)
}

globalThis.Node = FakeElement
globalThis.Element = FakeElement
globalThis.HTMLElement = FakeElement
globalThis.HTMLDivElement = FakeElement
globalThis.window = Object.assign(windowTarget, {
  requestAnimationFrame: scheduleRaf,
  cancelAnimationFrame: cancelRaf,
})
globalThis.document = documentTarget
globalThis.requestAnimationFrame = scheduleRaf
globalThis.cancelAnimationFrame = cancelRaf
globalThis.getComputedStyle = (el) => ({
  overflowY: el._overflowY ?? 'visible',
  overflowX: el._overflowX ?? 'visible',
})

const stubPlugin = {
  name: 'pr80-stubs',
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
            cursor: { state: 0, ref: 0, memo: 0 },
            render(props) {
              inst.cursor = { state: 0, ref: 0, memo: 0 }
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
              for (const eff of inst.layoutEffects) eff.cb()
              for (const eff of inst.effects) eff.cb()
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
          Provider: ({ value, children }) => {
            return { type: 'Provider', props: { value, children } }
          },
        })
        export const useContext = (ctx) => ctx?._currentValue
        export const forwardRef = (render) => render
        export function useState(init) {
          const inst = currentInstance
          const i = inst.cursor.state++
          if (!(i in inst.states)) inst.states[i] = typeof init === 'function' ? init() : init
          const set = (next) => {
            inst.states[i] = typeof next === 'function' ? next(inst.states[i]) : next
          }
          return [inst.states[i], set]
        }
        export function useRef(init) {
          const inst = currentInstance
          const i = inst.cursor.ref++
          if (!(i in inst.refs)) inst.refs[i] = { current: init }
          return inst.refs[i]
        }
        export function useMemo(fn, deps) {
          const inst = currentInstance
          const i = inst.cursor.memo++
          const prev = inst.memos[i]
          if (!prev || !deps || deps.some((d, idx) => !Object.is(d, prev.deps[idx]))) {
            inst.memos[i] = { value: fn(), deps }
          }
          return inst.memos[i].value
        }
        export function useEffect(cb, deps) {
          currentInstance?.effects.push({ cb, deps })
        }
        export function useLayoutEffect(cb, deps) {
          currentInstance?.layoutEffects.push({ cb, deps })
        }
        export function useSyncExternalStore(_sub, get) {
          return get()
        }
        export default { Fragment, createElement, createContext, useContext, forwardRef, useState, useRef, useMemo, useEffect, useLayoutEffect, useSyncExternalStore }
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
        'store-stub',
        `
        export let __appState = {
          agentDraft: '',
          agentMentions: [],
          agentQueued: undefined,
          agentFocus: 0,
          agentImages: [],
          snapshot: { dir: 'biliup:1', revision: 1, project: { canvas: { width: 1920, height: 1080, fps: 30 }, tracks: [], media: [] } },
          brand: { kits: [], skills: [] },
          templates: [],
          agentSending: false,
          biliupCanEdit: true,
          uploading: undefined,
          connection: 'connected',
          keys: [],
          keysError: undefined,
        }
        export const __calls = {
          setAgentDraft: [],
          setKey: [],
          removeKey: [],
          applyTransition: [],
        }
        export let __setKeyImpl = async (provider, value) => {
          __calls.setKey.push({ provider, value })
          return true
        }
        export function __setSetKeyImpl(fn) { __setKeyImpl = fn }
        export const useApp = () => __appState
        export const actions = {
          setAgentDraft: (text, mentions) => {
            __appState.agentDraft = text
            if (mentions) __appState.agentMentions = mentions
            __calls.setAgentDraft.push({ text, mentions })
          },
          setAgentImages: () => {},
          templatesGet: async () => {},
          useTemplate: async () => {},
          agentSubmitDraft: async () => true,
          agentRetryQueued: async () => {},
          agentEditQueued: async () => {},
          agentClearQueued: () => {},
          agentCancel: async () => {},
          applyTransition: async (id, opts) => { __calls.applyTransition.push({ id, opts }) },
          setKey: (provider, value) => __setKeyImpl(provider, value),
          removeKey: async (provider) => { __calls.removeKey.push(provider) },
          listKeys: async () => {},
          copy: async () => {},
          refreshTranscription: async () => {},
          selectModel: async () => {},
          cancelModelDownload: async () => {},
          downloadModel: async () => {},
        }
      `,
      ],
      [
        'simple-ui-stubs',
        `
        export const useMe = () => ({ can: () => true })
        export const useEditorAction = () => ({ run: async (fn) => fn(), busy: false })
        export const usePlayback = (sel) => sel({ frame: 0, selected: undefined, cut: undefined })
        export const currentFileImporter = () => undefined
        export const chooseEditorFiles = async () => ({ files: [], problems: [] })
        export const readDroppedFiles = async () => ({ files: [], problems: [] })
        export const EDITOR_FILE_ACCEPT = '*/*'
        export const openMenu = () => {}
        export const attachComposerFiles = async () => []
        export const ComposerChoices = () => null
        export const ACCESS_INFO = {}
        export const ProviderMark = () => null
        export const TokenMeter = () => null
        export const Tooltip = ({ children }) => children
        export const useTransitionSeconds = () => undefined
      `,
      ],
    ])

    b.onResolve({ filter: /^react$/ }, (args) => {
      if (args.importer.includes('pr80-stubs')) return null
      return { path: 'react-harness', namespace: 'pr80-stubs' }
    })
    b.onResolve({ filter: /^react\/jsx(-dev)?-runtime$/ }, () => ({
      path: 'react-jsx',
      namespace: 'pr80-stubs',
    }))
    b.onResolve({ filter: /^@\/app\/lib\/editor\/state\/store$/ }, () => ({
      path: 'store-stub',
      namespace: 'pr80-stubs',
    }))
    b.onResolve(
      {
        filter:
          /^(@\/app\/lib\/use-me|\.\.\/controls\/useEditorAction|@\/app\/ui\/editor\/preview\/playback|@\/app\/lib\/editor\/state\/store\/server|@\/app\/lib\/editor\/browser-imports|@\/app\/ui\/editor\/timeline\/ContextMenu|@\/app\/ui\/editor\/panels\/composer\/attachments|@\/app\/ui\/editor\/panels\/composer\/Choices|@\/app\/ui\/editor\/panels\/TokenMeter|@\/app\/ui\/editor\/controls\/Tooltip|@\/app\/ui\/editor\/timeline\/transitionLength)$/,
      },
      () => ({ path: 'simple-ui-stubs', namespace: 'pr80-stubs' }),
    )
    b.onLoad({ filter: /.*/, namespace: 'pr80-stubs' }, (args) => ({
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
      export { bindEditorRoot, editorRoot } from './app/lib/editor/environment'
      export { activateEditorStore } from './app/lib/editor/state/store/core'
      export * as dnd from './app/ui/editor/timeline/dnd'
      export { TRANSITIONS } from './app/lib/editor/core/visual/transitions'
      export { Composer } from './app/ui/editor/panels/Composer'
      export { startTileDrag } from './app/ui/editor/panels/Transitions'
      export { installScrollbars } from './app/ui/editor/workspace/scrollbars'
      export { KeyRow } from './app/ui/editor/onboarding/rows'
      export { __appState, __calls, __setSetKeyImpl } from '@/app/lib/editor/state/store'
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

function makeFakeStore() {
  const listeners = new Set()
  let snap = {
    connection: 'connected',
    biliupCanEdit: true,
    snapshot: {
      dir: 'biliup:1',
      revision: 1,
      project: { canvas: { width: 1920, height: 1080, fps: 30 }, tracks: [], media: [] },
    },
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
  documentTarget.hidden = false
  documentTarget.visibilityState = 'visible'
  documentTarget.body.children = []
  mod.__calls.setAgentDraft.length = 0
  mod.__calls.setKey.length = 0
  mod.__appState.agentDraft = ''
  mod.__appState.agentMentions = []
  mod.__setSetKeyImpl(async (provider, value) => {
    mod.__calls.setKey.push({ provider, value })
    return true
  })
})

test('Composer clamps @mention pick index when candidate list shrinks before useEffect resets pick', () => {
  const makeProject = (names) => ({
    version: 1,
    canvas: { width: 1920, height: 1080, fps: 30 },
    media: names.map((name, i) => ({ id: `m${i}`, name: `${name}.mp4`, path: `${name}.mp4`, kind: 'video' })),
    tracks: [],
    markers: [],
  })

  const harness = mod.__createHarness(mod.Composer)
  const fullProject = makeProject(['alpha', 'bravo', 'charlie', 'delta'])

  let tree = harness.render({
    project: fullProject,
    online: true,
    blocked: false,
    turns: [],
    running: null,
    provider: 'openai',
  })
  const textarea1 = findNodes(tree, (n) => n.props?.['data-testid'] === 'agent-input')[0]
  assert.ok(textarea1)

  // Type "@" at caret 1 so all 4 media items match
  textarea1.props.onChange({ target: { value: '@', selectionStart: 1 } })
  tree = harness.render({
    project: fullProject,
    online: true,
    blocked: false,
    turns: [],
    running: null,
    provider: 'openai',
  })

  // Move pick down to index 3 ('delta.mp4')
  let textarea = findNodes(tree, (n) => n.props?.['data-testid'] === 'agent-input')[0]
  for (let i = 0; i < 3; i++) {
    textarea.props.onKeyDown({
      key: 'ArrowDown',
      nativeEvent: { isComposing: false },
      currentTarget: { selectionStart: 1, selectionEnd: 1 },
      preventDefault() {},
    })
    tree = harness.render({
      project: fullProject,
      online: true,
      blocked: false,
      turns: [],
      running: null,
      provider: 'openai',
    })
    textarea = findNodes(tree, (n) => n.props?.['data-testid'] === 'agent-input')[0]
  }

  // Shrink project media list from 4 items down to 2 items while query "@" stays identical (pick === 3 > matches.length - 1)!
  const shrunkProject = makeProject(['alpha', 'bravo'])
  tree = harness.render({
    project: shrunkProject,
    online: true,
    blocked: false,
    turns: [],
    running: null,
    provider: 'openai',
  })

  const options = findNodes(tree, (n) => n.props?.['data-testid'] === 'mention-option')
  assert.equal(options.length, 2, 'shrunk mention list has 2 candidates while pick was 3')
  assert.equal(options[1].props['aria-selected'], true, 'clamped activePick highlights last available option')

  // Pressing Enter must clamp pick (Math.min(3, 1) === 1 -> bravo.mp4) instead of throwing TypeError!
  textarea = findNodes(tree, (n) => n.props?.['data-testid'] === 'agent-input')[0]
  assert.doesNotThrow(() => {
    textarea.props.onKeyDown({
      key: 'Enter',
      shiftKey: false,
      nativeEvent: { isComposing: false },
      currentTarget: { selectionStart: 1, selectionEnd: 1 },
      preventDefault() {},
    })
  })
  assert.equal(mod.__appState.agentDraft, '@bravo.mp4 ')
  assert.equal(mod.__appState.agentMentions.at(-1)?.label, 'bravo.mp4')
})

test('Transitions startTileDrag cleans up drag chip and root class on window blur and document visibilitychange', () => {
  const rootEl = new FakeElement('div')
  documentTarget.body.append(rootEl)
  const releaseRoot = mod.bindEditorRoot(rootEl)
  const store = makeFakeStore()
  const releaseStore = mod.activateEditorStore(store)
  let dropped = 0
  const releaseDrop = mod.dnd.onTransitionDrop(() => {
    dropped++
    return true
  })

  try {
    const tile = new FakeElement('div')
    const thumb = new FakeElement('div')
    thumb.className = 'thumb'
    tile.append(thumb)
    rootEl.append(tile)
    const transition = mod.TRANSITIONS[0]

    // 1. Cancel on window blur
    let draggedCount = 0
    mod.startTileDrag(
      { button: 0, target: tile, currentTarget: tile, pointerId: 7, clientX: 10, clientY: 10 },
      transition,
      () => {
        draggedCount++
      },
    )
    windowTarget.dispatchEvent(makeEvent('pointermove', { pointerId: 7, clientX: 30, clientY: 30 }))
    assert.ok(rootEl.querySelector('.drag-chip'), 'drag chip mounted during drag')
    assert.equal(rootEl.classList.contains('tile-dragging'), true)
    assert.ok(mod.dnd.activeEditorDrag())

    windowTarget.dispatchEvent(makeEvent('blur'))
    assert.equal(rootEl.querySelector('.drag-chip'), null, 'blur removes drag chip')
    assert.equal(rootEl.classList.contains('tile-dragging'), false, 'blur removes tile-dragging class')
    assert.equal(mod.dnd.activeEditorDrag(), undefined)
    assert.equal(dropped, 0, 'blur cancels without dropping transition')
    assert.equal(draggedCount, 1)

    // 2. Cancel on document visibilitychange
    mod.startTileDrag(
      { button: 0, target: tile, currentTarget: tile, pointerId: 8, clientX: 10, clientY: 10 },
      transition,
      () => {
        draggedCount++
      },
    )
    windowTarget.dispatchEvent(makeEvent('pointermove', { pointerId: 8, clientX: 40, clientY: 40 }))
    assert.ok(rootEl.querySelector('.drag-chip'))
    assert.equal(rootEl.classList.contains('tile-dragging'), true)

    documentTarget.hidden = true
    documentTarget.visibilityState = 'hidden'
    documentTarget.dispatchEvent(makeEvent('visibilitychange'))
    assert.equal(rootEl.querySelector('.drag-chip'), null, 'visibilitychange removes drag chip')
    assert.equal(rootEl.classList.contains('tile-dragging'), false)
    assert.equal(mod.dnd.activeEditorDrag(), undefined)
    assert.equal(dropped, 0)
  } finally {
    releaseDrop()
    releaseStore()
    releaseRoot()
  }
})

test('installScrollbars reference-counts overlapping mounts and releases thumb drag on lostpointercapture', () => {
  const rootEl = new FakeElement('div')
  documentTarget.body.append(rootEl)
  const releaseRoot = mod.bindEditorRoot(rootEl)

  try {
    const releaseFirst = mod.installScrollbars()
    const releaseSecond = mod.installScrollbars()
    assert.equal(typeof releaseFirst, 'function')
    assert.equal(typeof releaseSecond, 'function')
    assert.ok(rootEl.querySelector('.overlay-scrollbars-layer'))
    assert.equal(rootEl.classList.contains('overlay-scrollbars'), true)

    // Releasing the earlier workspace instance must NOT tear down the active second instance's layer
    releaseFirst()
    releaseFirst() // idempotent double release must not decrement refcount twice
    const layer = rootEl.querySelector('.overlay-scrollbars-layer')
    assert.ok(layer, 'scrollbar layer survives first workspace cleanup')
    assert.equal(rootEl.classList.contains('overlay-scrollbars'), true)

    // Scrolling an overflow container still renders a scrollbar and supports thumb drag
    const area = new FakeElement('div')
    area._overflowY = 'auto'
    area.clientHeight = 100
    area.scrollHeight = 500
    area._rect = { left: 0, top: 0, right: 200, bottom: 100, width: 200, height: 100 }
    rootEl.append(area)

    rootEl.dispatchEvent(makeEvent('scroll', { target: area }))
    const track = layer.querySelector('.overlay-scrollbar')
    const thumb = layer.querySelector('.overlay-thumb')
    assert.ok(track && thumb, 'scrollbar track and thumb created on active layer')
    track._rect = { left: 190, top: 2, right: 200, bottom: 98, width: 10, height: 96 }
    thumb._rect = { left: 190, top: 2, right: 200, bottom: 26, width: 10, height: 24 }

    thumb.dispatchEvent(makeEvent('pointerdown', { button: 0, pointerId: 3, clientX: 195, clientY: 10 }))
    assert.equal(track.dataset.held, 'true')
    assert.equal(thumb.capturedPointers.has(3), true)

    thumb.dispatchEvent(makeEvent('pointermove', { pointerId: 3, clientX: 195, clientY: 46 }))
    assert.ok(area.scrollTop > 0, 'thumb drag scrolls area')
    const scrolledAt = area.scrollTop

    // Browser revokes pointer capture without firing pointerup/pointercancel
    thumb.dispatchEvent(makeEvent('lostpointercapture', { pointerId: 3 }))
    assert.equal(track.dataset.held, undefined, 'lostpointercapture clears held dataset')

    // Subsequent pointermove must no longer drag scroll position
    thumb.dispatchEvent(makeEvent('pointermove', { pointerId: 3, clientX: 195, clientY: 82 }))
    assert.equal(area.scrollTop, scrolledAt, 'pointermove listener detached after lostpointercapture')

    // Releasing the final workspace instance tears down the layer cleanly
    releaseSecond()
    assert.equal(rootEl.querySelector('.overlay-scrollbars-layer'), null)
    assert.equal(rootEl.classList.contains('overlay-scrollbars'), false)
  } finally {
    releaseRoot()
  }
})

test('KeyRow trims API key whitespace, ignores Enter during IME composition, and recovers saving state on error', async () => {
  const info = { provider: 'openai', name: 'OpenAI', set: false, usedBy: ['Transcripts'] }
  const harness = mod.__createHarness(mod.KeyRow)

  let tree = harness.render({ info, offline: false })
  harness.flushEffects()
  let input = findNodes(tree, (n) => n.props?.['data-testid'] === 'key-input-openai')[0]
  assert.ok(input)

  input.props.onChange({ target: { value: '  sk-test-trimmed-key\n\t ' } })
  tree = harness.render({ info, offline: false })
  input = findNodes(tree, (n) => n.props?.['data-testid'] === 'key-input-openai')[0]

  // 1. Enter while IME isComposing is true (or keyCode 229) must NOT trigger save
  input.props.onKeyDown({
    key: 'Enter',
    nativeEvent: { key: 'Enter', isComposing: true },
    preventDefault() {},
  })
  input.props.onKeyDown({
    key: 'Enter',
    nativeEvent: { key: 'Enter', isComposing: false, keyCode: 229 },
    preventDefault() {},
  })
  assert.equal(mod.__calls.setKey.length, 0, 'IME composition Enter must not submit API key')

  // 2. Rejected setKey recovers saving=false via try/finally instead of locking the Save button
  const store = makeFakeStore()
  const releaseStore = mod.activateEditorStore(store)
  try {
    mod.__setSetKeyImpl(async () => {
      throw new Error('network down')
    })
    let prevented = false
    input.props.onKeyDown({
      key: 'Enter',
      nativeEvent: { key: 'Enter', isComposing: false },
      preventDefault() {
        prevented = true
      },
    })
    assert.equal(prevented, true)
    await new Promise((r) => setTimeout(r, 10))
    assert.equal(store.getSnapshot().keysError, 'network down')
  } finally {
    releaseStore()
  }

  tree = harness.render({ info, offline: false })
  const saveBtnAfterError = findNodes(tree, (n) => n.props?.['data-testid'] === 'key-save-openai')[0]
  assert.equal(saveBtnAfterError.props.disabled, false, 'Save button re-enabled after rejected save')

  // 3. Subsequent save submits trimmed key and clears input on success
  mod.__setSetKeyImpl(async (provider, value) => {
    mod.__calls.setKey.push({ provider, value })
    return true
  })
  await saveBtnAfterError.props.onClick()
  assert.deepEqual(mod.__calls.setKey, [{ provider: 'openai', value: 'sk-test-trimmed-key' }])

  tree = harness.render({ info, offline: false })
  input = findNodes(tree, (n) => n.props?.['data-testid'] === 'key-input-openai')[0]
  assert.equal(input.props.value, '', 'input cleared after successful save')
})
