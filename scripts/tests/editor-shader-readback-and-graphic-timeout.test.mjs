import assert from 'node:assert/strict'
import { mkdtemp, readdir, readFile, rm, rmdir } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { after, test } from 'node:test'
import { fileURLToPath, pathToFileURL } from 'node:url'
import vm from 'node:vm'
import { build } from 'esbuild'

const root = fileURLToPath(new URL('../../', import.meta.url))
const directory = await mkdtemp(join(tmpdir(), 'biliup-pr76-test-'))
const bundle = join(directory, 'pr76-bundle.mjs')

after(async () => {
  await rm(bundle, { force: true })
  await rmdir(directory).catch(() => {})
})

// Provide virtual builtin-modules so `node --test` succeeds even on a clean tree without prebuild artifacts.
const builtinModulesPlugin = {
  name: 'virtual-builtin-modules',
  setup(buildApi) {
    buildApi.onResolve({ filter: /builtin-modules$/ }, () => ({
      path: 'builtin-modules',
      namespace: 'virtual-builtin',
    }))
    buildApi.onLoad({ filter: /.*/, namespace: 'virtual-builtin' }, async () => {
      const builtinDir = join(root, 'resources/editor/modules/builtin')
      const files = (await readdir(builtinDir)).filter(f => f.endsWith('.json')).sort()
      const entries = await Promise.all(
        files.map(async file => JSON.parse(await readFile(join(builtinDir, file), 'utf8')))
      )
      return {
        contents: `export const builtinModules = new Map(${JSON.stringify(entries.map(m => [m.id, m]))});`,
        loader: 'js',
      }
    })
  },
}

await build({
  absWorkingDir: root,
  stdin: {
    contents: `
      export { frameStart, frameNext } from './app/lib/editor/export/frame-runtime'
      export { checkShaders, frameShade } from './app/lib/editor/export/runtime'
      export { GRAPHIC_MEDIA_BOOT, GRAPHIC_MEDIA_TIMEOUT_MS } from './app/lib/editor/core/visual/graphicMedia'
      export { ShaderRunner } from './app/ui/editor/preview/shaderRunner'
    `,
    resolveDir: root,
  },
  bundle: true,
  format: 'esm',
  platform: 'node',
  outfile: bundle,
  plugins: [builtinModulesPlugin],
})

globalThis.addEventListener ??= () => {}

const {
  frameStart,
  frameNext,
  checkShaders,
  frameShade,
  GRAPHIC_MEDIA_BOOT,
  GRAPHIC_MEDIA_TIMEOUT_MS,
  ShaderRunner,
} = await import(pathToFileURL(bundle))

function makeShaderProject() {
  return {
    format: 1,
    name: 'Shader Fallback Test',
    canvas: { width: 1920, height: 1080, fps: 30, background: '#000000' },
    media: [
      {
        id: 'm1',
        name: 'intro.mp4',
        path: 'intro.mp4',
        kind: 'video',
        probe: { width: 1920, height: 1080, fps: 30, frames: 90, hasAudio: false },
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
            id: 'clip-1',
            name: 'Hero Shot',
            type: 'clip',
            media: 'm1',
            in: 0,
            duration: 60,
            effects: [
              {
                module: 'effect.shader',
                params: {
                  shader: 'project.chromatic',
                  name: 'Chromatic Shift',
                  fields: [],
                  wgsl: 'fn effect(uv: vec2f, t: f32, size: vec2f) -> vec4f { return frame(uv); }',
                },
              },
            ],
          },
        ],
      },
    ],
  }
}

async function driveFramePlanner(input, onStep) {
  let packet = await frameStart(input)
  while (packet && 'step' in packet) {
    const reply = await onStep(packet.step)
    packet = await frameNext(reply)
  }
  if (packet?.error) throw new Error(packet.error)
  return packet.done
}

test('V3-P2-15: frame-runtime records a diagnostic fallback note when WebGPU shader rendering fails', async () => {
  const ffmpegInputsSeen = []
  const frames = await driveFramePlanner(
    {
      project: makeShaderProject(),
      paths: { m1: '/tmp/intro.mp4' },
      graphics: {},
      assets: { fonts: [], logos: {}, warnings: [] },
      directory: '/tmp/frames',
      frames: [12],
      width: 640,
    },
    async step => {
      if (step.kind === 'ffmpeg') {
        ffmpegInputsSeen.push(step.args)
        return { value: { code: 0, stderr: '' } }
      }
      if (step.kind === 'shader') {
        return { error: 'No usable WebGPU adapter is available.' }
      }
      return { value: null }
    }
  )

  assert.equal(frames.length, 1)
  assert.equal(frames[0].frame, 12)
  assert.ok(Array.isArray(frames[0].notes) && frames[0].notes.length === 1)
  assert.match(frames[0].notes[0], /Frame 12/)
  assert.match(frames[0].notes[0], /Chromatic Shift/)
  assert.match(frames[0].notes[0], /Hero Shot/)
  assert.match(frames[0].notes[0], /No usable WebGPU adapter is available\./)
  assert.match(frames[0].notes[0], /showing the clip without it/)
  // Final composite FFmpeg command must fall back to the unshaded source clip rather than missing -shader.rgba
  const finalArgs = ffmpegInputsSeen.at(-1)
  assert.ok(finalArgs.includes('/tmp/intro.mp4'))
  assert.ok(!finalArgs.some(arg => String(arg).endsWith('-shader.rgba')))
})

test('V3-P2-15: frame-runtime emits no fallback note when WebGPU shader rendering succeeds', async () => {
  const ffmpegInputsSeen = []
  const frames = await driveFramePlanner(
    {
      project: makeShaderProject(),
      paths: { m1: '/tmp/intro.mp4' },
      graphics: {},
      assets: { fonts: [], logos: {}, warnings: [] },
      directory: '/tmp/frames',
      frames: [5],
      width: 640,
    },
    async step => {
      if (step.kind === 'ffmpeg') {
        ffmpegInputsSeen.push(step.args)
        return { value: { code: 0, stderr: '' } }
      }
      return { value: null }
    }
  )

  assert.equal(frames.length, 1)
  assert.equal(frames[0].notes, undefined)
  const finalArgs = ffmpegInputsSeen.at(-1)
  assert.ok(finalArgs.some(arg => String(arg).endsWith('-shader.rgba')))
})

function createGraphicMediaSandbox() {
  let now = 0
  let nextTimerId = 1
  const timers = new Map()
  const listeners = new Map()
  const posted = []

  const parent = {
    postMessage(msg, targetOrigin) {
      posted.push({ msg, targetOrigin })
    },
  }

  const sandbox = {
    Blob,
    Error,
    TypeError,
    Map,
    WeakMap,
    Set,
    Promise,
    Number,
    String,
    Math,
    Object,
    RegExp,
    URL: {
      createObjectURL: () => 'blob:mock-graphic-media',
    },
    console: { error() {} },
    parent,
    document: {
      querySelectorAll: () => [],
      images: [],
    },
    createImageBitmap: async blob => ({
      width: 320,
      height: 180,
      size: blob.size,
      closed: false,
      close() {
        this.closed = true
      },
    }),
    addEventListener(type, fn) {
      const list = listeners.get(type) ?? []
      list.push(fn)
      listeners.set(type, list)
    },
    setTimeout(fn, ms) {
      const id = nextTimerId++
      timers.set(id, { fn, due: now + ms })
      return id
    },
    clearTimeout(id) {
      timers.delete(id)
    },
  }
  sandbox.window = sandbox
  vm.runInNewContext(GRAPHIC_MEDIA_BOOT, sandbox)

  return {
    window: sandbox,
    parent,
    posted,
    timers,
    dispatch(type, event) {
      for (const fn of listeners.get(type) ?? []) fn(event)
    },
    advance(ms) {
      now += ms
      while (true) {
        const ready = [...timers.entries()]
          .filter(([, entry]) => entry.due <= now)
          .sort((a, b) => a[1].due - b[1].due || a[0] - b[0])
        if (!ready.length) break
        const [id, entry] = ready[0]
        timers.delete(id)
        entry.fn()
      }
    },
  }
}

test('V3-P2-16: GRAPHIC_MEDIA_BOOT times out unanswered host media requests and resets pending count', async () => {
  const env = createGraphicMediaSandbox()
  const reqPromise = env.window.biliup.frame('clip-1', 1.25, { width: 640, height: 360 })

  assert.equal(env.posted.length, 1)
  assert.equal(env.window.__biliupMedia.stats().pending, 1)
  assert.equal(env.timers.size, 1)

  // Before timeout, still waiting:
  env.advance(GRAPHIC_MEDIA_TIMEOUT_MS - 1)
  assert.equal(env.window.__biliupMedia.stats().pending, 1)

  // Reaching GRAPHIC_MEDIA_TIMEOUT_MS rejects cleanly and decrements pending back to 0:
  env.advance(1)
  await assert.rejects(reqPromise, /timed out/i)
  await Promise.resolve()
  assert.equal(env.window.__biliupMedia.stats().pending, 0)
  assert.equal(env.timers.size, 0)

  // Failed cache entry was evicted so a retry issues a brand-new request and can succeed:
  const retryPromise = env.window.biliup.frame('clip-1', 1.25, { width: 640, height: 360 })
  assert.equal(env.posted.length, 2)
  env.dispatch('message', {
    source: env.parent,
    data: { biliup: 'media-reply', seq: env.posted[1].msg.seq, blob: new Blob(['ok']) },
  })
  const bitmap = await retryPromise
  assert.equal(bitmap.width, 320)
  assert.equal(env.window.__biliupMedia.stats().pending, 0)
  assert.equal(env.timers.size, 0)
})

test('V3-P2-16: GRAPHIC_MEDIA_BOOT pagehide teardown rejects in-flight and queued paced asks immediately', async () => {
  const env = createGraphicMediaSandbox()
  env.window.__biliupMedia.begin({ playing: true })

  // 1st paced request goes in-flight; 2nd and 3rd queue behind it in `r.next`:
  const p1 = env.window.biliup.frame('clip-1', 0.1, { width: 320, height: 180 })
  const p2 = env.window.biliup.frame('clip-1', 0.2, { width: 320, height: 180 })
  const p3 = env.window.biliup.frame('clip-1', 0.3, { width: 320, height: 180 })
  // Also an unpaced blob URL request:
  const pUrl = env.window.biliup.url('still-2', 0)

  assert.equal(env.posted.length, 2)
  assert.equal(env.window.__biliupMedia.stats().pending, 2)
  assert.ok(env.timers.size >= 2)

  // Unmount / pagehide fires when Compositor removes the iframe:
  env.dispatch('pagehide', {})
  await Promise.all([
    assert.rejects(p1, /unloaded/i),
    assert.rejects(p2, /unloaded/i),
    assert.rejects(p3, /unloaded/i),
    assert.rejects(pUrl, /unloaded/i),
  ])
  await Promise.resolve()

  assert.equal(env.window.__biliupMedia.stats().pending, 0)
  assert.equal(env.timers.size, 0)

  // Subsequent asks on an unloaded graphic fail fast without leaking timers or postMessages:
  await assert.rejects(env.window.biliup.frame('clip-1', 0.5), /unloaded/i)
  assert.equal(env.posted.length, 2)
  assert.equal(env.timers.size, 0)
})

function installMockWebGPU(options = {}) {
  const state = {
    requestDeviceCalls: 0,
    activeMaps: 0,
    maxConcurrentMaps: 0,
    scopeDepth: 0,
    readbackBuffers: [],
    failGetMappedRangeOnce: false,
    loseDuringMapOnce: false,
    triggerLoss: null,
  }

  class MockGPUBuffer {
    mapState = 'unmapped'
    destroyed = false
    constructor(desc) {
      this.size = desc.size
      this.usage = desc.usage
      this.bytes = new Uint8Array(desc.size)
      if (desc.usage & 0x1) state.readbackBuffers.push(this)
    }
    async mapAsync() {
      if (this.destroyed) throw new Error('GPUBuffer is destroyed')
      if (this.mapState !== 'unmapped') throw new Error(`Invalid mapAsync in state ${this.mapState}`)
      this.mapState = 'pending'
      state.activeMaps++
      state.maxConcurrentMaps = Math.max(state.maxConcurrentMaps, state.activeMaps)
      await new Promise(resolve => setTimeout(resolve, options.mapDelayMs ?? 10))
      state.activeMaps--
      if (state.loseDuringMapOnce) {
        state.loseDuringMapOnce = false
        this.destroyed = true
        this.mapState = 'unmapped'
        state.triggerLoss?.()
        return
      }
      if (this.destroyed) throw new Error('GPUBuffer destroyed during mapAsync')
      this.mapState = 'mapped'
    }
    getMappedRange() {
      if (this.mapState !== 'mapped') throw new Error('GPUBuffer is not mapped')
      if (state.failGetMappedRangeOnce) {
        state.failGetMappedRangeOnce = false
        throw new Error('Simulated getMappedRange failure')
      }
      return this.bytes.buffer
    }
    unmap() {
      if (this.destroyed) throw new Error('GPUBuffer already destroyed')
      if (this.mapState !== 'mapped') throw new Error(`unmap called in state ${this.mapState}`)
      this.mapState = 'unmapped'
    }
    destroy() {
      this.destroyed = true
      this.mapState = 'unmapped'
    }
  }

  class MockGPUTexture {
    destroyed = false
    constructor(desc) {
      this.width = desc.size[0]
      this.height = desc.size[1]
      this.rgba = new Uint8Array(this.width * this.height * 4)
    }
    createView() {
      return { texture: this }
    }
    destroy() {
      this.destroyed = true
    }
  }

  function makeDevice() {
    let resolveLost
    const lost = new Promise(resolve => {
      resolveLost = resolve
    })
    state.triggerLoss = () => resolveLost({ message: 'Device lost' })
    let lastUploaded = new Uint8Array(0)

    return {
      lost,
      createSampler: () => ({}),
      createBuffer: desc => new MockGPUBuffer(desc),
      createTexture: desc => new MockGPUTexture(desc),
      createShaderModule: ({ code }) => ({
        code,
        getCompilationInfo: async () => ({ messages: [] }),
      }),
      createRenderPipelineAsync: async () => ({
        getBindGroupLayout: () => ({}),
      }),
      createBindGroup: () => ({}),
      pushErrorScope() {
        state.scopeDepth++
      },
      async popErrorScope() {
        if (state.scopeDepth <= 0) throw new Error('Unbalanced error scope stack')
        state.scopeDepth--
        return null
      },
      createCommandEncoder() {
        const ops = []
        return {
          beginRenderPass({ colorAttachments }) {
            const target = colorAttachments[0].view.texture
            return {
              setPipeline() {},
              setBindGroup() {},
              draw() {
                ops.push(() => {
                  target.rgba.set(lastUploaded.subarray(0, target.rgba.length))
                })
              },
              end() {},
            }
          },
          copyTextureToBuffer(src, dst, [w, h]) {
            ops.push(() => {
              if (dst.buffer.destroyed) throw new Error('copyTextureToBuffer on destroyed buffer')
              if (dst.buffer.mapState !== 'unmapped') {
                throw new Error(`copyTextureToBuffer while buffer is ${dst.buffer.mapState}`)
              }
              dst.buffer.bytes.fill(0)
              for (let y = 0; y < h; y++) {
                const rowSlice = src.texture.rgba.subarray(y * w * 4, (y + 1) * w * 4)
                dst.buffer.bytes.set(rowSlice, y * dst.bytesPerRow)
              }
            })
          },
          finish: () => ops,
        }
      },
      queue: {
        writeTexture(_dest, data) {
          lastUploaded = new Uint8Array(data)
        },
        writeBuffer() {},
        copyExternalImageToTexture() {},
        submit(commandBuffers) {
          for (const ops of commandBuffers) for (const op of ops) op()
        },
      },
      destroy() {},
    }
  }

  Object.defineProperty(globalThis, 'navigator', {
    configurable: true,
    writable: true,
    value: {
      gpu: {
        async requestAdapter() {
          await new Promise(resolve => setTimeout(resolve, options.adapterDelayMs ?? 5))
          return {
            async requestDevice() {
              state.requestDeviceCalls++
              await new Promise(resolve => setTimeout(resolve, options.deviceDelayMs ?? 5))
              return makeDevice()
            },
          }
        },
      },
    },
  })

  return state
}

test('V3-P2-17: ShaderRunner.drawToPixels serializes concurrent readbacks and always unmaps in finally', async () => {
  const gpuState = installMockWebGPU({ mapDelayMs: 12 })
  const runner = await ShaderRunner.create()
  assert.ok(!('problem' in runner))

  const makeInput = (w, h, r, g, b, a) => {
    const data = new Uint8Array(w * h * 4)
    for (let i = 0; i < data.length; i += 4) {
      data[i] = r
      data[i + 1] = g
      data[i + 2] = b
      data[i + 3] = a
    }
    return {
      src: { kind: 'rgba', data, width: w, height: h },
      draw: { width: w, height: h, code: '/* test */', frame: new ArrayBuffer(16) },
    }
  }

  const c1 = makeInput(4, 2, 11, 22, 33, 255)
  const c2 = makeInput(70, 3, 44, 55, 66, 200)
  const c3 = makeInput(8, 4, 77, 88, 99, 128)

  // 1. Concurrent drawToPixels across varying dimensions/row-strides never overlap on readback mapAsync:
  const [out1, out2, out3] = await Promise.all([
    runner.drawToPixels(c1.src, c1.draw),
    runner.drawToPixels(c2.src, c2.draw),
    runner.drawToPixels(c3.src, c3.draw),
  ])

  assert.equal(gpuState.maxConcurrentMaps, 1)
  assert.equal(gpuState.scopeDepth, 0)
  assert.deepEqual([...out1.slice(0, 4)], [11, 22, 33, 255])
  assert.equal(out2.length, 70 * 3 * 4)
  assert.deepEqual([...out2.slice(0, 4)], [44, 55, 66, 200])
  assert.deepEqual([...out3.slice(0, 4)], [77, 88, 99, 128])
  assert.equal(gpuState.readbackBuffers.at(-1).mapState, 'unmapped')

  // 2. Extraction error inside mapped range still unmaps buffer in finally and leaves queue healthy:
  gpuState.failGetMappedRangeOnce = true
  await assert.rejects(runner.drawToPixels(c3.src, c3.draw), /Simulated getMappedRange failure/)
  assert.equal(gpuState.readbackBuffers.at(-1).mapState, 'unmapped')

  const recovered = await runner.drawToPixels(c3.src, c3.draw)
  assert.deepEqual([...recovered.slice(0, 4)], [77, 88, 99, 128])

  // 3. Device loss during mapAsync rejects cleanly without calling unmap on destroyed buffer:
  gpuState.loseDuringMapOnce = true
  await assert.rejects(runner.drawToPixels(c1.src, c1.draw), /WebGPU device was lost/)
  runner.dispose()
})

test('V3-P2-17: export/runtime deduplicates concurrent ShaderRunner initialization across frameShade calls', async () => {
  const gpuState = installMockWebGPU({ adapterDelayMs: 10, deviceDelayMs: 10, mapDelayMs: 8 })
  const encodeRgba = bytes => Buffer.from(bytes).toString('base64')

  const rawA = new Uint8Array([10, 20, 30, 255, 40, 50, 60, 255])
  const rawB = new Uint8Array([90, 80, 70, 255, 60, 50, 40, 255])

  const [resA, resB] = await Promise.all([
    frameShade(2, 1, '/* a */', [2, 1, 0, 0], undefined, encodeRgba(rawA)),
    frameShade(2, 1, '/* b */', [2, 1, 0.5, 0], undefined, encodeRgba(rawB)),
    checkShaders(),
  ])

  assert.equal(gpuState.requestDeviceCalls, 1)
  assert.equal(gpuState.maxConcurrentMaps, 1)
  assert.deepEqual([...Buffer.from(resA, 'base64')], [...rawA])
  assert.deepEqual([...Buffer.from(resB, 'base64')], [...rawB])
})
