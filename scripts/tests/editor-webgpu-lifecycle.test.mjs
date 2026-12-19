import assert from 'node:assert/strict'
import { mkdtemp, rm } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { after, beforeEach, test } from 'node:test'
import { fileURLToPath, pathToFileURL } from 'node:url'
import { build } from 'esbuild'

class MockGPUBuffer {
  destroyed = false
  destroyCalls = 0
  mapped = false

  constructor(descriptor) {
    this.size = descriptor.size
    this.usage = descriptor.usage
    this.bytes = new Uint8Array(this.size)
  }

  destroy() {
    this.destroyed = true
    this.destroyCalls++
  }

  async mapAsync() {
    this.mapped = true
  }

  getMappedRange() {
    return this.bytes.buffer
  }

  unmap() {
    this.mapped = false
  }
}

class MockGPUTexture {
  destroyed = false
  destroyCalls = 0

  constructor(descriptor) {
    const [width, height] = descriptor.size
    this.width = width
    this.height = height
    this.format = descriptor.format
    this.usage = descriptor.usage
  }

  createView() {
    return { texture: this }
  }

  destroy() {
    this.destroyed = true
    this.destroyCalls++
  }
}

class MockGPUDevice {
  buffers = []
  textures = []
  destroyed = false
  destroyCalls = 0
  submissions = 0
  #resolveLost

  constructor(id) {
    this.id = id
    this.lost = new Promise(resolve => {
      this.#resolveLost = resolve
    })
    this.queue = {
      writeBuffer: () => {},
      writeTexture: () => {},
      copyExternalImageToTexture: () => {},
      submit: () => {
        if (this.destroyed) throw new Error('Device is lost')
        this.submissions++
      },
    }
  }

  triggerLoss(message = 'GPU reset') {
    this.#resolveLost({ reason: 'unknown', message })
  }

  createSampler(desc) {
    return { desc }
  }

  createBuffer(desc) {
    const buf = new MockGPUBuffer(desc)
    this.buffers.push(buf)
    return buf
  }

  createTexture(desc) {
    const tex = new MockGPUTexture(desc)
    this.textures.push(tex)
    return tex
  }

  createShaderModule({ code }) {
    return {
      code,
      getCompilationInfo: async () => ({ messages: [] }),
    }
  }

  async createRenderPipelineAsync(desc) {
    return {
      desc,
      getBindGroupLayout: () => ({}),
    }
  }

  createBindGroup(desc) {
    return { desc }
  }

  createCommandEncoder() {
    return {
      beginRenderPass: () => ({
        setPipeline() {},
        setBindGroup() {},
        draw() {},
        end() {},
      }),
      copyTextureToBuffer: (_src, dst, [w, h]) => {
        const row = Math.ceil((w * 4) / 256) * 256
        for (let y = 0; y < h; y++) {
          for (let x = 0; x < w; x++) {
            const at = y * row + x * 4
            dst.buffer.bytes[at] = 12
            dst.buffer.bytes[at + 1] = 34
            dst.buffer.bytes[at + 2] = 56
            dst.buffer.bytes[at + 3] = 255
          }
        }
      },
      finish: () => ({}),
    }
  }

  pushErrorScope() {}
  async popErrorScope() {
    return null
  }

  destroy() {
    this.destroyed = true
    this.destroyCalls++
    this.#resolveLost({ reason: 'destroyed', message: 'Destroyed' })
  }
}

const gpuState = {
  enabled: true,
  adapterBehavior: 'ok', // 'ok' | 'null' | 'device-throw'
  requestAdapterCalls: 0,
  devices: [],
}

function installNavigatorGpu() {
  Object.defineProperty(globalThis, 'navigator', {
    configurable: true,
    writable: true,
    value: gpuState.enabled
      ? {
          gpu: {
            getPreferredCanvasFormat: () => 'bgra8unorm',
            requestAdapter: async () => {
              gpuState.requestAdapterCalls++
              if (gpuState.adapterBehavior === 'null') return null
              return {
                requestDevice: async () => {
                  if (gpuState.adapterBehavior === 'device-throw') {
                    throw new Error('Transient GPU process reset')
                  }
                  const dev = new MockGPUDevice(gpuState.devices.length + 1)
                  gpuState.devices.push(dev)
                  return dev
                },
              }
            },
          },
        }
      : {},
  })
}

class MockElement {
  style = {}
  dataset = {}
  children = []
  parentElement = null
  clientWidth = 1920
  clientHeight = 1080
  #listeners = new Map()
  #classes = new Set()

  constructor(tagName = 'DIV') {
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

  addEventListener(type, fn) {
    let set = this.#listeners.get(type)
    if (!set) {
      set = new Set()
      this.#listeners.set(type, set)
    }
    set.add(fn)
  }

  removeEventListener(type, fn) {
    this.#listeners.get(type)?.delete(fn)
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

  remove() {
    if (!this.parentElement) return
    const idx = this.parentElement.children.indexOf(this)
    if (idx >= 0) this.parentElement.children.splice(idx, 1)
    this.parentElement = null
  }

  setAttribute(k, v) {
    this[k] = v
  }

  removeAttribute(k) {
    delete this[k]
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

class MockHTMLVideoElement extends MockElement {
  videoWidth = 1920
  videoHeight = 1080
  readyState = 4
  paused = true
  seeking = false
  currentTime = 1.5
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

  load() {}

  requestVideoFrameCallback() {
    return 1
  }
}

class MockHTMLImageElement extends MockElement {
  naturalWidth = 1920
  naturalHeight = 1080
  complete = true
  src = ''
  currentSrc = ''

  constructor() {
    super('IMG')
  }
}

class MockHTMLCanvasElement extends MockElement {
  width = 300
  height = 150
  configuredDevices = []
  unconfigureCalls = 0
  #webgpuCtx = null

  constructor() {
    super('CANVAS')
  }

  getContext(kind) {
    if (kind === 'webgpu') {
      this.#webgpuCtx ??= {
        configure: ({ device }) => {
          this.configuredDevices.push(device)
        },
        unconfigure: () => {
          this.unconfigureCalls++
        },
        getCurrentTexture: () => new MockGPUTexture({ size: [this.width, this.height], format: 'bgra8unorm', usage: 0x10 }),
      }
      return this.#webgpuCtx
    }
    if (kind === '2d') {
      return {
        fillStyle: '#000000',
        drawImage() {},
        fillRect() {},
      }
    }
    return null
  }
}

globalThis.Element = MockElement
globalThis.HTMLElement = MockElement
globalThis.HTMLDivElement = MockElement
globalThis.HTMLVideoElement = MockHTMLVideoElement
globalThis.HTMLImageElement = MockHTMLImageElement
globalThis.HTMLCanvasElement = MockHTMLCanvasElement
globalThis.requestIdleCallback = () => 1
globalThis.cancelIdleCallback = () => {}
globalThis.requestAnimationFrame = () => 1
globalThis.cancelAnimationFrame = () => {}
const storageMap = new Map()
globalThis.window = {
  devicePixelRatio: 1,
  localStorage: {
    getItem: k => (storageMap.has(k) ? storageMap.get(k) : null),
    setItem: (k, v) => storageMap.set(k, String(v)),
    removeItem: k => storageMap.delete(k),
  },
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
    if (lower === 'video') return new MockHTMLVideoElement()
    if (lower === 'img') return new MockHTMLImageElement()
    return new MockElement(lower)
  },
}
installNavigatorGpu()

const root = fileURLToPath(new URL('../../', import.meta.url))
const directory = await mkdtemp(join(tmpdir(), 'biliup-webgpu-test-'))
const bundle = join(directory, 'editor-webgpu-lifecycle.mjs')
after(async () => {
  await rm(directory, { recursive: true, force: true })
})

await build({
  absWorkingDir: root,
  stdin: {
    contents: `
      export { ShaderRunner } from './app/ui/editor/preview/shaderRunner'
      export { previewRunner, whenRunner, shaderProblem, resetPreviewRunner, ShaderCanvas, SHADER_RETRY_MS } from './app/ui/editor/preview/shader'
      export { Compositor } from './app/ui/editor/preview/compositor/Compositor'
      export { setGpuCompositorOn } from './app/ui/editor/settings/gpu'
      export { setScrubCacheOn } from './app/ui/editor/settings/scrub'
      export { createEditorStore, activateEditorStore } from './app/lib/editor/state/store/core'
      export { shaderEntry } from './app/lib/editor/core/visual/shaders'
    `,
    resolveDir: root,
  },
  bundle: true,
  format: 'esm',
  platform: 'node',
  outfile: bundle,
})

const {
  ShaderRunner,
  previewRunner,
  whenRunner,
  shaderProblem,
  resetPreviewRunner,
  SHADER_RETRY_MS,
  Compositor,
  setGpuCompositorOn,
  setScrubCacheOn,
  createEditorStore,
  activateEditorStore,
  shaderEntry,
} = await import(pathToFileURL(bundle))

const flushMicrotasks = async (rounds = 6) => {
  for (let i = 0; i < rounds; i++) await Promise.resolve()
}

beforeEach(() => {
  resetPreviewRunner()
  gpuState.enabled = true
  gpuState.adapterBehavior = 'ok'
  gpuState.requestAdapterCalls = 0
  gpuState.devices.length = 0
  installNavigatorGpu()
})

test('ShaderRunner.dispose() destroys frameBuf, paramBuf (including resized buffers), readback, and textures cleanly', async () => {
  const runner = await ShaderRunner.create()
  assert.ok(!('problem' in runner))
  const dev = gpuState.devices[0]
  assert.equal(dev.buffers.length, 1, 'frameBuf allocated on construction')
  const frameBuf = dev.buffers[0]

  const pipeline = await runner.pipeline('fn main() {}', 'bgra8unorm')
  assert.equal(typeof pipeline, 'object')
  const canvas = new MockHTMLCanvasElement()
  const ctx = canvas.getContext('webgpu')
  ctx.configure({ device: runner.device, format: 'bgra8unorm', alphaMode: 'premultiplied' })

  // Draw with a 16-byte param buffer, then grow to 32 bytes:
  runner.drawToCanvas(
    pipeline,
    { kind: 'rgba', data: new Uint8Array(4 * 4 * 4), width: 4, height: 4 },
    { code: 'fn main() {}', frame: new ArrayBuffer(16), params: new ArrayBuffer(16), width: 4, height: 4 },
    ctx
  )
  assert.equal(dev.buffers.length, 2, 'frameBuf + 16B paramBuf')
  const firstParamBuf = dev.buffers[1]
  assert.equal(firstParamBuf.destroyed, false)

  runner.drawToCanvas(
    pipeline,
    { kind: 'rgba', data: new Uint8Array(4 * 4 * 4), width: 4, height: 4 },
    { code: 'fn main() {}', frame: new ArrayBuffer(16), params: new ArrayBuffer(32), width: 4, height: 4 },
    ctx
  )
  assert.equal(firstParamBuf.destroyed, true, 'Old paramBuf destroyed on growth')
  const secondParamBuf = dev.buffers[2]
  assert.equal(secondParamBuf.destroyed, false)

  // Also run drawToPixels to allocate target texture & readback buffer:
  const pixels = await runner.drawToPixels(
    { kind: 'rgba', data: new Uint8Array(4 * 4 * 4), width: 4, height: 4 },
    { code: 'fn main() {}', frame: new ArrayBuffer(16), params: new ArrayBuffer(32), width: 4, height: 4 }
  )
  assert.equal(pixels.length, 4 * 4 * 4)
  const readbackBuf = dev.buffers[3]
  assert.ok(readbackBuf)

  runner.dispose()
  // Idempotency check:
  runner.dispose()

  assert.equal(frameBuf.destroyed, true, 'frameBuf must be destroyed on dispose()')
  assert.equal(frameBuf.destroyCalls, 1)
  assert.equal(secondParamBuf.destroyed, true, 'paramBuf must be destroyed on dispose()')
  assert.equal(secondParamBuf.destroyCalls, 1)
  assert.equal(readbackBuf.destroyed, true, 'readback buffer must be destroyed on dispose()')
  assert.equal(readbackBuf.destroyCalls, 1)
  for (const tex of dev.textures) {
    assert.equal(tex.destroyed, true, 'Every GPUTexture must be destroyed on dispose()')
    assert.equal(tex.destroyCalls, 1)
  }
  assert.equal(dev.destroyed, true)
})

test('ShaderRunner device.lost flips lost=true, clears dead pipelines/buffers, and immediately invokes listeners', async () => {
  let createLostCalls = 0
  let whenLostCalls = 0
  const runner = await ShaderRunner.create({
    onLost: () => {
      createLostCalls++
    },
  })
  assert.ok(!('problem' in runner))
  runner.whenLost(() => {
    whenLostCalls++
  })

  await runner.pipeline('fn testShader() {}', 'bgra8unorm')
  await flushMicrotasks()
  assert.notEqual(runner.pipelineNow('fn testShader() {}', 'bgra8unorm'), undefined)

  const dev = gpuState.devices[0]
  dev.triggerLoss('GPU TDR')
  await flushMicrotasks()

  assert.equal(runner.lost, true)
  assert.equal(createLostCalls, 1, 'onLost passed to create() must fire immediately on device.lost')
  assert.equal(whenLostCalls, 1, 'whenLost listener must fire immediately on device.lost')
  assert.equal(runner.pipelineNow('fn testShader() {}', 'bgra8unorm'), undefined, 'Dead pipeline cache must be cleared')
  assert.equal(dev.buffers[0].destroyed, true, 'frameBuf cleaned up on device.lost')
})

test('Paused shader clip unhides underlying <video> immediately on device.lost instead of leaving a black screen, then recovers on fresh GPUDevice', async () => {
  setGpuCompositorOn(false)
  setScrubCacheOn(false)
  const testShaderEffect = shaderEntry(
    {
      id: 'project.test-tint',
      name: 'Test Tint',
      params: [{ key: 'amount', label: 'Amount', type: 'number', min: 0, max: 1, default: 0.75 }],
      wgsl: 'struct Params { amount: f32 }\nfn effect(uv: vec2f, t: f32, size: vec2f, p: Params) -> vec4f { return frame(uv) * p.amount; }',
    },
    { amount: 0.8 }
  )

  const store = createEditorStore()
  const releaseStore = activateEditorStore(store)
  const dir = 'biliup:43'
  const project = {
    version: 1,
    title: 'Paused Shader Loss',
    canvas: { width: 1920, height: 1080, fps: 30, background: '#000000' },
    media: [
      {
        id: 'v1',
        name: 'clip.mp4',
        path: 'clip.mp4',
        kind: 'video',
        probe: { width: 1920, height: 1080, frames: 120, fps: 30, hasAudio: false },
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
            id: 'clip-shader',
            type: 'clip',
            media: 'v1',
            in: 0,
            duration: 90,
            effects: [testShaderEffect],
          },
        ],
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
    // Wait for initial ShaderRunner.create() + async pipeline compilation to finish:
    await flushMicrotasks(12)

    const wrap = compositor.boxOf('clip-shader')
    const videoEl = wrap.children.find(c => c.tagName === 'VIDEO')
    const shaderEl = wrap.children.find(c => c.dataset?.shader === 'clip-shader')
    assert.ok(videoEl && shaderEl)
    assert.equal(shaderEl.dataset.state, 'drawn', 'ShaderCanvas should draw on initial GPUDevice')
    assert.equal(videoEl.style.visibility, 'hidden', 'Underlying <video> is hidden while shader canvas shows')
    assert.equal(shaderEl.style.visibility, '')
    assert.equal(gpuState.devices.length, 1)

    // Now simulate GPU reset while paused (playhead does NOT move, and replacement adapter isn't ready yet):
    gpuState.adapterBehavior = 'null'
    let resolveDelayedAdapter
    navigator.gpu.requestAdapter = () =>
      new Promise(resolve => {
        resolveDelayedAdapter = resolve
      })

    gpuState.devices[0].triggerLoss('Driver reset while paused')
    await flushMicrotasks(4)

    // Immediately upon device.lost (even before replacement adapter resolves!), <video> MUST be unhidden and dead shader canvas hidden!
    assert.equal(videoEl.style.visibility, '', 'Underlying <video> must immediately unhide on paused shader clip when device.lost fires')
    assert.equal(shaderEl.style.visibility, 'hidden', 'Dead WebGPU canvas must hide immediately so no black screen shows')

    // Now let the GPU finish resetting and provide a brand-new GPUDevice:
    const recoveredDevice = new MockGPUDevice(2)
    gpuState.devices.push(recoveredDevice)
    resolveDelayedAdapter({
      requestDevice: async () => recoveredDevice,
    })
    await flushMicrotasks(12)

    assert.equal(shaderEl.dataset.state, 'drawn', 'ShaderCanvas should automatically resume on the new GPUDevice')
    assert.equal(videoEl.style.visibility, 'hidden', 'Underlying <video> hides again once shader redraws on recovered device')
    assert.equal(shaderEl.style.visibility, '', 'Recovered shader canvas becomes visible again')
  } finally {
    compositor.destroy()
    releaseStore()
  }
})

test('shader.ts does not cache transient adapter/device failures forever and recovers after cooldown', async () => {
  let listenerEvents = 0
  const off = whenRunner(() => {
    listenerEvents++
  })
  try {
    // 1. Transient null adapter during GPU reset:
    gpuState.adapterBehavior = 'null'
    assert.equal(previewRunner(1000), undefined)
    await flushMicrotasks(6)
    assert.equal(shaderProblem(1100), 'No usable WebGPU adapter is available.')
    assert.equal(gpuState.requestAdapterCalls, 1)
    assert.equal(listenerEvents, 1)

    // Within cooldown window, does not re-probe:
    gpuState.adapterBehavior = 'device-throw'
    assert.equal(shaderProblem(1100), 'No usable WebGPU adapter is available.')
    assert.equal(gpuState.requestAdapterCalls, 1)

    // 2. After cooldown, retries and sees transient requestDevice() error:
    const t2 = 1000 + SHADER_RETRY_MS + 50
    previewRunner(t2)
    await flushMicrotasks(6)
    assert.match(shaderProblem(t2 + 10) ?? '', /Transient GPU process reset/)
    assert.equal(gpuState.requestAdapterCalls, 2)
    assert.equal(listenerEvents, 2)

    // 3. After next cooldown, GPU is healthy again — recovers into a working ShaderRunner!
    gpuState.adapterBehavior = 'ok'
    const t3 = t2 + SHADER_RETRY_MS + 50
    previewRunner(t3)
    await flushMicrotasks(6)
    const recovered = previewRunner(t3 + 10)
    assert.ok(recovered && !('problem' in recovered), 'Transient problem must clear once GPU adapter recovers')
    assert.equal(shaderProblem(t3 + 10), undefined)
    assert.equal(listenerEvents, 3)
  } finally {
    off()
    resetPreviewRunner()
  }
})
