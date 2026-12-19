import assert from 'node:assert/strict'
import { mkdtemp, rm } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { after, beforeEach, test } from 'node:test'
import { fileURLToPath, pathToFileURL } from 'node:url'
import { build } from 'esbuild'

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

function createContextEvent(type) {
  return {
    type,
    defaultPrevented: false,
    preventDefault() {
      this.defaultPrevented = true
    },
  }
}

class MockWebGL2RenderingContext {
  VERTEX_SHADER = 0x8b31
  FRAGMENT_SHADER = 0x8b30
  COMPILE_STATUS = 0x8b81
  LINK_STATUS = 0x8b82
  ARRAY_BUFFER = 0x8892
  STATIC_DRAW = 0x88e4
  FLOAT = 0x1406
  TRIANGLES = 0x0004
  TRIANGLE_STRIP = 0x0005
  TEXTURE_2D = 0x0de1
  TEXTURE_3D = 0x806f
  TEXTURE0 = 0x84c0
  TEXTURE1 = 0x84c1
  TEXTURE7 = 0x84c7
  TEXTURE_MIN_FILTER = 0x2801
  TEXTURE_MAG_FILTER = 0x2800
  TEXTURE_WRAP_S = 0x2802
  TEXTURE_WRAP_T = 0x2803
  NEAREST = 0x2600
  LINEAR = 0x2601
  LINEAR_MIPMAP_LINEAR = 0x2703
  CLAMP_TO_EDGE = 0x812f
  FRAMEBUFFER = 0x8d40
  COLOR_ATTACHMENT0 = 0x8ce0
  COLOR_BUFFER_BIT = 0x4000
  BLEND = 0x0be2
  ONE = 1
  ONE_MINUS_SRC_ALPHA = 0x0303
  RGBA = 0x1908
  RGBA8 = 0x8058
  RGBA16F = 0x881a
  RGB = 0x1907
  RGB32F = 0x8815
  UNSIGNED_BYTE = 0x1401
  HALF_FLOAT = 0x140b
  UNPACK_ALIGNMENT = 0x0cf5
  UNPACK_FLIP_Y_WEBGL = 0x9240
  UNPACK_PREMULTIPLY_ALPHA_WEBGL = 0x9241
  UNPACK_COLORSPACE_CONVERSION_WEBGL = 0x9243
  BROWSER_DEFAULT_WEBGL = 0x9244

  #nextId = 1
  lost = false
  loseContextCalls = 0
  events = []

  createdTextures = []
  deletedTextures = []
  createdFramebuffers = []
  deletedFramebuffers = []
  createdBuffers = []
  deletedBuffers = []
  createdPrograms = []
  deletedPrograms = []
  createdShaders = []
  deletedShaders = []
  createdVaos = []
  deletedVaos = []

  constructor(owner, initiallyLost = false) {
    this.owner = owner
    this.lost = initiallyLost
  }

  isContextLost() {
    return this.lost
  }

  #obj(kind) {
    return { kind, id: this.#nextId++, epoch: this.epoch }
  }

  epoch = 1

  triggerTransientLoss() {
    this.lost = true
    const ev = createContextEvent('webglcontextlost')
    this.owner.dispatchEvent(ev)
    return ev
  }

  triggerRestore() {
    this.lost = false
    this.epoch++
    const ev = createContextEvent('webglcontextrestored')
    this.owner.dispatchEvent(ev)
    return ev
  }

  getExtension(name) {
    if (this.lost) return null
    if (name === 'EXT_color_buffer_float') return {}
    if (name === 'WEBGL_lose_context') {
      return {
        loseContext: () => {
          this.loseContextCalls++
          this.events.push('loseContext')
          this.lost = true
          this.owner.dispatchEvent(createContextEvent('webglcontextlost'))
        },
      }
    }
    return null
  }

  createTexture() {
    const tex = this.#obj('texture')
    this.createdTextures.push(tex)
    this.events.push(`createTexture:${tex.id}`)
    return tex
  }

  deleteTexture(tex) {
    assert.ok(tex, 'deleteTexture must not receive undefined/null')
    this.deletedTextures.push(tex)
    this.events.push(`deleteTexture:${tex.id}`)
  }

  createFramebuffer() {
    const fbo = this.#obj('fbo')
    this.createdFramebuffers.push(fbo)
    this.events.push(`createFramebuffer:${fbo.id}`)
    return fbo
  }

  deleteFramebuffer(fbo) {
    assert.ok(fbo, 'deleteFramebuffer must not receive undefined/null')
    this.deletedFramebuffers.push(fbo)
    this.events.push(`deleteFramebuffer:${fbo.id}`)
  }

  createBuffer() {
    const buf = this.#obj('buffer')
    this.createdBuffers.push(buf)
    return buf
  }

  deleteBuffer(buf) {
    if (buf) this.deletedBuffers.push(buf)
  }

  createVertexArray() {
    const vao = this.#obj('vao')
    this.createdVaos.push(vao)
    return vao
  }

  deleteVertexArray(vao) {
    if (vao) this.deletedVaos.push(vao)
  }

  createShader() {
    const shader = this.#obj('shader')
    this.createdShaders.push(shader)
    return shader
  }

  deleteShader(shader) {
    if (shader) this.deletedShaders.push(shader)
  }

  shaderSource() {}
  compileShader() {}
  getShaderParameter(_s, pname) {
    if (pname === this.COMPILE_STATUS) return !this.lost
    return true
  }
  getShaderInfoLog() {
    return this.lost ? 'context lost' : ''
  }

  createProgram() {
    const program = this.#obj('program')
    this.createdPrograms.push(program)
    return program
  }

  deleteProgram(program) {
    if (program) this.deletedPrograms.push(program)
  }

  attachShader() {}
  bindAttribLocation() {}
  linkProgram() {}
  getProgramParameter(_p, pname) {
    if (pname === this.LINK_STATUS) return !this.lost
    return true
  }
  getProgramInfoLog() {
    return this.lost ? 'context lost' : ''
  }
  getUniformLocation(_p, name) {
    return { name }
  }
  useProgram() {}
  bindVertexArray() {}
  bindBuffer() {}
  bufferData() {}
  enableVertexAttribArray() {}
  vertexAttribPointer() {}
  activeTexture() {}
  bindTexture() {}
  texParameteri() {}
  pixelStorei() {}
  texImage2D() {}
  texImage3D() {}
  generateMipmap() {}
  bindFramebuffer() {}
  framebufferTexture2D() {}
  viewport() {}
  clearColor() {}
  clear() {}
  enable() {}
  disable() {}
  blendFunc() {}
  uniform1i() {}
  uniform1f() {}
  uniform2f() {}
  uniform2i() {}
  uniform3f() {}
  uniform4f() {}
  drawArrays() {}
}

const glEnv = {
  webgl2Available: true,
  createInitiallyLost: false,
  contexts: [],
}

function make2dContext() {
  let fillStyle = '#000000'
  return {
    globalCompositeOperation: 'source-over',
    get fillStyle() {
      return fillStyle
    },
    set fillStyle(val) {
      if (typeof val === 'string') {
        const v = val.trim().toLowerCase()
        if (/^#[0-9a-f]{6}$/.test(v)) fillStyle = v
        else if (v === '#fff' || v === 'white') fillStyle = '#ffffff'
        else if (v === '#000' || v === 'black') fillStyle = '#000000'
      }
    },
    setTransform() {},
    clearRect() {},
    fillRect() {},
    beginPath() {},
    moveTo() {},
    lineTo() {},
    arc() {},
    closePath() {},
    fill() {},
    drawImage() {},
    createLinearGradient() {
      return { addColorStop() {} }
    },
  }
}

class MockElement extends MockEventTarget {
  style = {}
  dataset = {}
  children = []
  parentElement = null
  clientWidth = 1920
  clientHeight = 1080
  offsetLeft = 0
  offsetTop = 0
  offsetWidth = 100
  offsetHeight = 40
  #classes = new Set()

  constructor(tagName = 'DIV') {
    super()
    this.tagName = tagName.toUpperCase()
    this.classList = {
      add: (...names) => names.forEach(n => this.#classes.add(n)),
      remove: (...names) => names.forEach(n => this.#classes.delete(n)),
      contains: name => this.#classes.has(name),
      toggle: (name, force) => {
        const on = force === undefined ? !this.#classes.has(name) : !!force
        if (on) this.#classes.add(name)
        else this.#classes.delete(name)
        return on
      },
    }
  }

  get className() {
    return [...this.#classes].join(' ')
  }

  set className(val) {
    this.#classes = new Set(String(val).split(/\s+/).filter(Boolean))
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

  get isConnected() {
    return !!this.parentElement
  }

  append(...nodes) {
    for (const n of nodes) {
      if (!(n instanceof MockElement)) continue
      n.remove()
      n.parentElement = this
      this.children.push(n)
    }
  }

  prepend(...nodes) {
    for (const n of [...nodes].reverse()) {
      if (!(n instanceof MockElement)) continue
      n.remove()
      n.parentElement = this
      this.children.unshift(n)
    }
  }

  insertBefore(node, ref) {
    node.remove()
    node.parentElement = this
    const idx = ref ? this.children.indexOf(ref) : -1
    if (idx < 0) this.children.push(node)
    else this.children.splice(idx, 0, node)
    return node
  }

  after(...nodes) {
    if (!this.parentElement) return
    const parent = this.parentElement
    let idx = parent.children.indexOf(this)
    for (const n of nodes) {
      if (!(n instanceof MockElement)) continue
      n.remove()
      n.parentElement = parent
      parent.children.splice(++idx, 0, n)
    }
  }

  replaceWith(node) {
    if (!this.parentElement) return
    const parent = this.parentElement
    const idx = parent.children.indexOf(this)
    if (idx >= 0) {
      node.remove()
      node.parentElement = parent
      parent.children[idx] = node
      this.parentElement = null
    }
  }

  remove() {
    if (!this.parentElement) return
    const idx = this.parentElement.children.indexOf(this)
    if (idx >= 0) this.parentElement.children.splice(idx, 1)
    this.parentElement = null
  }

  setAttribute(k, v) {
    this[k] = v
  }

  querySelector(sel) {
    if (sel === '[data-missing]') {
      return this.children.find(c => c.dataset?.missing !== undefined) ?? null
    }
    return null
  }

  getBoundingClientRect() {
    return { width: this.clientWidth, height: this.clientHeight, left: 0, top: 0, right: this.clientWidth, bottom: this.clientHeight }
  }
}

class MockHTMLImageElement extends MockElement {
  naturalWidth = 1920
  naturalHeight = 1080
  complete = true
  #src = ''

  constructor() {
    super('IMG')
  }

  get src() {
    return this.#src
  }

  set src(val) {
    this.#src = val
    this.currentSrc = val
  }

  currentSrc = ''
}

class MockHTMLVideoElement extends MockElement {
  videoWidth = 1920
  videoHeight = 1080
  readyState = 4
  paused = true
  seeking = false
  currentTime = 0
  playbackRate = 1
  preservesPitch = true
  muted = true
  currentSrc = 'blob:mock-video'
  error = null

  constructor() {
    super('VIDEO')
  }

  play() {
    this.paused = false
    return Promise.resolve()
  }

  pause() {
    this.paused = true
  }

  requestVideoFrameCallback() {
    return 1
  }
}

class MockHTMLCanvasElement extends MockElement {
  width = 300
  height = 150
  #ctx2d = null
  #gl = null
  #bitmapCtx = null
  transferredBitmaps = []

  constructor() {
    super('CANVAS')
  }

  getContext(kind) {
    if (kind === '2d') {
      this.#ctx2d ??= make2dContext()
      return this.#ctx2d
    }
    if (kind === 'bitmaprenderer') {
      this.#bitmapCtx ??= {
        transferFromImageBitmap: bmp => {
          this.transferredBitmaps.push(bmp)
        },
      }
      return this.#bitmapCtx
    }
    if (kind === 'webgl2') {
      if (!glEnv.webgl2Available) return null
      if (!this.#gl) {
        this.#gl = new MockWebGL2RenderingContext(this, glEnv.createInitiallyLost)
        glEnv.contexts.push(this.#gl)
      }
      return this.#gl
    }
    return null
  }
}

class MockOffscreenCanvas extends MockEventTarget {
  #ctx2d = null
  #gl = null

  constructor(width, height) {
    super()
    this.width = width
    this.height = height
  }

  getContext(kind) {
    if (kind === '2d') {
      this.#ctx2d ??= make2dContext()
      return this.#ctx2d
    }
    if (kind === 'webgl2') {
      if (!glEnv.webgl2Available) return null
      if (!this.#gl) {
        this.#gl = new MockWebGL2RenderingContext(this, glEnv.createInitiallyLost)
        glEnv.contexts.push(this.#gl)
      }
      return this.#gl
    }
    return null
  }

  transferToImageBitmap() {
    return { width: this.width, height: this.height }
  }
}

const storageMap = new Map()
const mockLocalStorage = {
  getItem: k => (storageMap.has(k) ? storageMap.get(k) : null),
  setItem: (k, v) => storageMap.set(k, String(v)),
  removeItem: k => storageMap.delete(k),
}

globalThis.Element = MockElement
globalThis.HTMLElement = MockElement
globalThis.HTMLDivElement = MockElement
globalThis.HTMLImageElement = MockHTMLImageElement
globalThis.HTMLVideoElement = MockHTMLVideoElement
globalThis.HTMLCanvasElement = MockHTMLCanvasElement
globalThis.OffscreenCanvas = MockOffscreenCanvas
globalThis.CSS = { escape: s => String(s) }
globalThis.requestIdleCallback = () => 1
globalThis.cancelIdleCallback = () => {}
globalThis.requestAnimationFrame = () => 1
globalThis.cancelAnimationFrame = () => {}
globalThis.window = {
  devicePixelRatio: 1,
  localStorage: mockLocalStorage,
  setTimeout: (...args) => setTimeout(...args),
  clearTimeout: (...args) => clearTimeout(...args),
  addEventListener() {},
  removeEventListener() {},
}
globalThis.document = {
  activeElement: null,
  body: new MockElement('body'),
  documentElement: new MockElement('html'),
  addEventListener() {},
  removeEventListener() {},
  querySelector() {
    return null
  },
  querySelectorAll() {
    return []
  },
  createElement(tag) {
    const lower = String(tag).toLowerCase()
    if (lower === 'canvas') return new MockHTMLCanvasElement()
    if (lower === 'img') return new MockHTMLImageElement()
    if (lower === 'video') return new MockHTMLVideoElement()
    return new MockElement(lower)
  },
}

const root = fileURLToPath(new URL('../../', import.meta.url))
const directory = await mkdtemp(join(tmpdir(), 'biliup-webgl2-test-'))
const bundle = join(directory, 'editor-webgl2-lifecycle.mjs')
after(async () => {
  await rm(directory, { recursive: true, force: true })
})

await build({
  absWorkingDir: root,
  stdin: {
    contents: `
      export { FxRenderer } from './app/ui/editor/preview/fx'
      export { GpuCompositor } from './app/ui/editor/preview/gpu'
      export { Compositor } from './app/ui/editor/preview/compositor/Compositor'
      export { setGpuCompositorOn } from './app/ui/editor/settings/gpu'
      export { setScrubCacheOn } from './app/ui/editor/settings/scrub'
      export { createEditorStore, activateEditorStore } from './app/lib/editor/state/store/core'
      export { effectsThumbRenderer, whenFxRenderer, resetEffectsThumbRenderer } from './app/ui/editor/panels/Effects'
      export { clipFx, LOOK } from './app/lib/editor/core/visual/fx'
    `,
    resolveDir: root,
  },
  bundle: true,
  format: 'esm',
  platform: 'node',
  outfile: bundle,
})

const {
  FxRenderer,
  GpuCompositor,
  Compositor,
  setGpuCompositorOn,
  setScrubCacheOn,
  createEditorStore,
  activateEditorStore,
  effectsThumbRenderer,
  whenFxRenderer,
  resetEffectsThumbRenderer,
  clipFx,
  LOOK,
} = await import(pathToFileURL(bundle))

beforeEach(() => {
  glEnv.webgl2Available = true
  glEnv.createInitiallyLost = false
  glEnv.contexts.length = 0
  resetEffectsThumbRenderer()
})

function assertTextureAndFboParity(gl) {
  assert.equal(
    gl.deletedTextures.length,
    gl.createdTextures.length,
    `Expected all ${gl.createdTextures.length} textures to be deleted, got ${gl.deletedTextures.length}`
  )
  assert.deepEqual(
    new Set(gl.deletedTextures),
    new Set(gl.createdTextures),
    'Deleted texture set must match created texture set 1:1 without duplicates or leaks'
  )
  assert.equal(
    gl.deletedFramebuffers.length,
    gl.createdFramebuffers.length,
    `Expected all ${gl.createdFramebuffers.length} framebuffers to be deleted, got ${gl.deletedFramebuffers.length}`
  )
  assert.deepEqual(
    new Set(gl.deletedFramebuffers),
    new Set(gl.createdFramebuffers),
    'Deleted framebuffer set must match created framebuffer set 1:1 without duplicates or leaks'
  )
}

test('FxRenderer allocates no orphan texture in constructor and achieves 100% deletion parity on dispose()', () => {
  const fxRenderer = new FxRenderer()
  assert.equal(glEnv.contexts.length, 1)
  const gl = glEnv.contexts[0]
  // Only src + lutTex (2 textures), zero orphan texture from constructor!
  assert.equal(gl.createdTextures.length, 2)
  assert.equal(gl.createdFramebuffers.length, 0)

  const img = new MockHTMLImageElement()
  img.src = 'https://example.invalid/test.png'
  const fx = {
    mirror: true,
    pixelate: 4,
    posterize: 6,
    rgbSplit: 3,
    sharpen: 0.5,
    colour: clipFx({ type: 'clip', effects: [{ module: LOOK, params: { look: 'warm', intensity: 1 } }] })?.colour,
    glow: { radius: 12, threshold: 0.5, amount: 0.8 },
  }
  const ok = fxRenderer.render(img, fx, 320, 180, 0.5, 1, 'fx-1')
  assert.equal(ok, true)
  assert.ok(gl.createdFramebuffers.length >= 5)

  fxRenderer.dispose()
  assertTextureAndFboParity(gl)
  assert.equal(gl.loseContextCalls, 1)
  const loseIdx = gl.events.indexOf('loseContext')
  const lastDeleteIdx = Math.max(
    ...gl.events.map((e, i) => (e.startsWith('deleteTexture:') || e.startsWith('deleteFramebuffer:') ? i : -1))
  )
  assert.ok(lastDeleteIdx < loseIdx, 'All textures/FBOs must be deleted BEFORE loseContext()')
})

test('GpuCompositor achieves 100% texture and FBO deletion parity across blur targets, maskTex, fxTargets, and embedded FxRenderer', () => {
  const box = {
    x: 0,
    y: 0,
    w: 1920,
    h: 1080,
    fit: 'contain',
    scale: 1,
    opacity: 1,
    radius: 0,
    content: { x: 0, y: 0, w: 1920, h: 1080 },
  }
  const img = new MockHTMLImageElement()
  img.src = 'https://example.invalid/frame.png'
  const look = clipFx({ type: 'clip', effects: [{ module: LOOK, params: { look: 'warm', intensity: 1 } }] })

  // Case A: clear() releases blur targets, maskTex, layer textures, fxTargets, and embedded fx, followed by dispose()
  {
    const parent = new MockElement('div')
    const gpu = new GpuCompositor(parent)
    const gl = glEnv.contexts.at(-1)

    gpu.begin({ w: 1920, h: 1080, k: 1 })
    gpu.drawPicture({
      id: 'clip-blur-mask',
      source: img,
      box,
      opacity: 0.9,
      pictureBlur: 8,
      blur: 12,
      mask: [[[0, 0], [960, 0], [960, 540], [0, 540]]],
      fx: { fx: { ...look, glow: { radius: 8, threshold: 0.4, amount: 0.6 } }, size: { w: 1920, h: 1080 }, t: 0 },
    })
    gpu.flush(1)
    gpu.end()

    assert.ok(gl.createdFramebuffers.length >= 6, 'Should allocate fxTarget, embedded fx FBOs, and 3 whole-canvas blur FBOs')
    assert.equal(gl.deletedTextures.length, 0)

    gpu.clear()
    assertTextureAndFboParity(gl)
    assert.equal(gl.loseContextCalls, 0, 'clear() must not lose the WebGL2 context')

    gpu.dispose()
    assertTextureAndFboParity(gl)
    assert.equal(gl.loseContextCalls, 1)
  }

  // Case B: direct dispose() (as in Compositor.destroy()) deletes 100% of textures and FBOs BEFORE loseContext()
  {
    const parent = new MockElement('div')
    const gpu = new GpuCompositor(parent)
    const gl = glEnv.contexts.at(-1)

    gpu.begin({ w: 1920, h: 1080, k: 1 })
    gpu.drawPicture({
      id: 'clip-direct-dispose',
      source: img,
      box,
      opacity: 1,
      blur: 10,
      mask: [[[10, 10], [200, 10], [200, 200]]],
      fx: { fx: look, size: { w: 1920, h: 1080 }, t: 0.2 },
    })
    gpu.flush(1)
    gpu.end()

    gpu.dispose()
    assertTextureAndFboParity(gl)
    assert.equal(gl.loseContextCalls, 1)
    const loseIdx = gl.events.indexOf('loseContext')
    const lastDeleteIdx = Math.max(
      ...gl.events.map((e, i) => (e.startsWith('deleteTexture:') || e.startsWith('deleteFramebuffer:') ? i : -1))
    )
    assert.ok(lastDeleteIdx < loseIdx, 'All textures/FBOs must be deleted BEFORE loseContext()')
    assert.equal(parent.children.length, 0, 'Run canvases must be removed on dispose()')
  }
})

test('Compositor falls back to DOM on WebGL2 context loss and automatically resumes GPU rendering on webglcontextrestored without latching gpuBroken or fxBroken', () => {
  setGpuCompositorOn(true)
  setScrubCacheOn(false)
  const store = createEditorStore()
  const releaseStore = activateEditorStore(store)
  const dir = 'biliup:42'
  const project = {
    version: 1,
    title: 'WebGL2 Recovery',
    canvas: { width: 1920, height: 1080, fps: 30, background: '#000000' },
    media: [
      {
        id: 'm1',
        name: 'still.png',
        path: 'still.png',
        kind: 'image',
        probe: { width: 1920, height: 1080, frames: 300, fps: 30, hasAudio: false },
      },
    ],
    tracks: [
      {
        id: 't-main',
        name: 'Main',
        kind: 'video',
        role: 'main',
        items: [
          {
            id: 'item-1',
            type: 'clip',
            media: 'm1',
            in: 0,
            duration: 90,
            effects: [{ module: LOOK, params: { look: 'warm', intensity: 1 } }],
          },
        ],
      },
    ],
  }
  store.set({
    connection: 'connected',
    snapshot: { dir, revision: 1, project },
  })

  const frameEl = new MockElement('div')
  const mediaLayer = new MockElement('div')
  const textLayer = new MockElement('div')
  frameEl.append(mediaLayer, textLayer)

  const compositor = new Compositor(dir, frameEl, mediaLayer, textLayer)
  try {
    compositor.setProject(project)
    assert.equal(frameEl.dataset.gpuLayers, '1', 'Clip should initially draw on GPU compositor')
    assert.equal(glEnv.contexts.length, 1)
    const gpuGl = glEnv.contexts[0]
    const clipWrap = compositor.boxOf('item-1')
    assert.equal(clipWrap.dataset.gpu, '', 'Clip box should carry data-gpu while GPU compositor is active')

    // Simulate a transient GPU process crash while WebGL2 context creation is also unavailable mid-reset:
    glEnv.webgl2Available = false
    const lostEv = gpuGl.triggerTransientLoss()
    assert.equal(lostEv.defaultPrevented, true, 'webglcontextlost must call preventDefault() to allow restoration')
    assert.equal(gpuGl.loseContextCalls, 0, 'Transient context loss must NOT call loseContext() / dispose()')

    // Compositor must immediately fall back to DOM rendering without latching gpuBroken or fxBroken!
    assert.equal(frameEl.dataset.gpuLayers, '0', 'GPU layer count must drop to 0 during transient context loss')
    assert.equal(clipWrap.dataset.gpu, undefined, 'Clip box must exit GPU mode and show DOM fallback')
    const gpuCanvas = mediaLayer.children.find(c => c.dataset?.gpuCompositor === '0')
    assert.equal(gpuCanvas.style.visibility, 'hidden', 'Stale GPU run canvas must be hidden during context loss')

    // Render additional frames while context is still lost: still must not recreate or latch broken flags.
    compositor.render()
    assert.equal(glEnv.contexts.length, 1, 'Must not synchronously allocate a second GpuCompositor while waiting for restore')

    // Now GPU process finishes restarting and dispatches webglcontextrestored:
    glEnv.webgl2Available = true
    gpuGl.triggerRestore()

    assert.equal(frameEl.dataset.gpuLayers, '1', 'Compositor must automatically resume WebGL2 rendering on webglcontextrestored')
    assert.equal(clipWrap.dataset.gpu, '', 'Clip box must return to GPU compositing after restoration')
    assert.equal(gpuCanvas.style.visibility, '', 'GPU run canvas must become visible again')
  } finally {
    compositor.destroy()
    releaseStore()
  }
})

test('Compositor marks gpuBroken on genuine WebGL2 unavailability', () => {
  glEnv.webgl2Available = false
  setGpuCompositorOn(true)
  setScrubCacheOn(false)
  const store = createEditorStore()
  const releaseStore = activateEditorStore(store)
  const dir = 'biliup:43'
  const project = {
    version: 1,
    title: 'No WebGL2',
    canvas: { width: 1920, height: 1080, fps: 30, background: '#000000' },
    media: [{ id: 'm1', name: 'still.png', path: 'still.png', kind: 'image', probe: { width: 1920, height: 1080, frames: 60, fps: 30, hasAudio: false } }],
    tracks: [{ id: 't-main', name: 'Main', kind: 'video', role: 'main', items: [{ id: 'item-1', type: 'clip', media: 'm1', in: 0, duration: 60 }] }],
  }
  store.set({ connection: 'connected', snapshot: { dir, revision: 1, project } })
  const frameEl = new MockElement('div')
  const mediaLayer = new MockElement('div')
  const textLayer = new MockElement('div')
  frameEl.append(mediaLayer, textLayer)
  const compositor = new Compositor(dir, frameEl, mediaLayer, textLayer)
  try {
    compositor.setProject(project)
    assert.equal(compositor.gpuBroken, true)
    assert.equal(mediaLayer.children.some(c => c.dataset?.gpuCompositor !== undefined), false, 'No orphan pv-gpu canvas left behind')
  } finally {
    compositor.destroy()
    releaseStore()
  }
})

test('Effects.tsx thumbnail renderer recovers from transient creation failure and context loss instead of latching null', () => {
  let notifications = 0
  const off = whenFxRenderer(() => {
    notifications++
  })
  try {
    // 1. Transient WebGL2 unavailability at first open does not permanently latch shared = null:
    glEnv.webgl2Available = false
    assert.equal(effectsThumbRenderer(1000), null)
    // Within cooldown window, avoids spamming context creation:
    glEnv.webgl2Available = true
    assert.equal(effectsThumbRenderer(1500), null)
    // After cooldown, succeeds!
    const r = effectsThumbRenderer(2100)
    assert.ok(r instanceof FxRenderer)
    const gl = glEnv.contexts.at(-1)

    // 2. Context loss temporarily returns null and notifies FxThumb listeners, then webglcontextrestored recovers:
    gl.triggerTransientLoss()
    assert.equal(notifications, 1)
    assert.equal(effectsThumbRenderer(2200), null)

    gl.triggerRestore()
    assert.equal(notifications, 2)
    assert.equal(effectsThumbRenderer(2300), r)
  } finally {
    off()
    resetEffectsThumbRenderer()
  }
})

test('DOM FxRenderer path falls back to plain element on context loss and resumes on webglcontextrestored without latching fxBroken', () => {
  setGpuCompositorOn(false)
  setScrubCacheOn(false)
  const store = createEditorStore()
  const releaseStore = activateEditorStore(store)
  const dir = 'biliup:44'
  const project = {
    version: 1,
    title: 'DOM FX Recovery',
    canvas: { width: 1920, height: 1080, fps: 30, background: '#000000' },
    media: [{ id: 'm1', name: 'still.png', path: 'still.png', kind: 'image', probe: { width: 1920, height: 1080, frames: 60, fps: 30, hasAudio: false } }],
    tracks: [
      {
        id: 't-main',
        name: 'Main',
        kind: 'video',
        role: 'main',
        items: [{ id: 'item-1', type: 'clip', media: 'm1', in: 0, duration: 60, effects: [{ module: LOOK, params: { look: 'warm', intensity: 1 } }] }],
      },
    ],
  }
  store.set({ connection: 'connected', snapshot: { dir, revision: 1, project } })
  const frameEl = new MockElement('div')
  const mediaLayer = new MockElement('div')
  const textLayer = new MockElement('div')
  frameEl.append(mediaLayer, textLayer)
  const compositor = new Compositor(dir, frameEl, mediaLayer, textLayer)
  try {
    compositor.setProject(project)
    const clipWrap = compositor.boxOf('item-1')
    const imgEl = clipWrap.children.find(c => c.tagName === 'IMG')
    const fxCanvas = clipWrap.children.find(c => c.dataset?.fx === 'item-1')
    assert.ok(fxCanvas, 'FxRenderer canvas should be mounted for clip')
    assert.equal(imgEl.style.visibility, 'hidden')
    assert.equal(fxCanvas.style.visibility, '')

    const fxGl = glEnv.contexts[0]
    glEnv.webgl2Available = false
    fxGl.triggerTransientLoss()

    assert.equal(compositor.fxBroken, false, 'fxBroken must not latch on transient context loss')
    assert.equal(imgEl.style.visibility, '', 'Plain media element must immediately become visible on context loss')
    assert.equal(fxCanvas.style.visibility, 'hidden', 'Lost FX canvas must hide during fallback')

    glEnv.webgl2Available = true
    fxGl.triggerRestore()

    assert.equal(compositor.fxBroken, false)
    assert.equal(imgEl.style.visibility, 'hidden', 'Plain media element hides again once FX canvas restores')
    assert.equal(fxCanvas.style.visibility, '', 'FX canvas resumes rendering after webglcontextrestored')
  } finally {
    compositor.destroy()
    releaseStore()
  }
})

