import assert from 'node:assert/strict'
import { mkdtemp, readdir, readFile, rm } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { after, test } from 'node:test'
import { fileURLToPath, pathToFileURL } from 'node:url'
import { build } from 'esbuild'

const root = fileURLToPath(new URL('../../', import.meta.url))
const directory = await mkdtemp(join(tmpdir(), 'biliup-wgsl-mask-test-'))
const bundle = join(directory, 'editor-wgsl-and-mask.mjs')

after(async () => {
  await rm(directory, { recursive: true, force: true })
})

await build({
  absWorkingDir: root,
  stdin: {
    contents: `
      export {
        MAX_LOOPS,
        MAX_LOOP_STEPS,
        MAX_SHADER_CALLS,
        MAX_SHADER_SAMPLES,
        SHADER,
        shaderDefProblems,
        shaderEntry,
        shaderModuleCode,
        shaderWgslProblems,
        stripWgslComments,
      } from './app/lib/editor/core/visual/shaders'
      export { buildShader, resolveShaderFn } from './app/lib/editor/shaders/build'
      export { validateProject } from './app/lib/editor/core/timeline/validate'
      export { builtinModules } from './app/lib/editor/core/timeline/builtin-modules'
      export {
        RECORDING_MASK,
        isMaskActiveAt,
        maskFrameRanges,
        maskFrameSpan,
      } from './app/lib/editor/core/timeline/masks'
      export { maskGraph, planMasks } from './app/lib/editor/export/plan/masks'
      export { planExport, exportCommand } from './app/lib/editor/export/exportPlan'
      export { drawBlurredMaskRegion } from './app/ui/editor/preview/recordingEffects'
      export { default as tgpu } from 'typegpu'
      export * as d from 'typegpu/data'
    `,
    resolveDir: root,
  },
  bundle: true,
  format: 'esm',
  platform: 'node',
  outfile: bundle,
})

const {
  MAX_SHADER_CALLS,
  MAX_SHADER_SAMPLES,
  RECORDING_MASK,
  SHADER,
  buildShader,
  builtinModules,
  d,
  drawBlurredMaskRegion,
  exportCommand,
  isMaskActiveAt,
  maskFrameRanges,
  maskGraph,
  planExport,
  planMasks,
  resolveShaderFn,
  shaderDefProblems,
  shaderEntry,
  shaderModuleCode,
  shaderWgslProblems,
  stripWgslComments,
  tgpu,
  validateProject,
} = await import(pathToFileURL(bundle))

function makeProjectWithEffects(effects, fps = 30) {
  return {
    format: 'biliup.timeline/1',
    name: 'test',
    canvas: { width: 1920, height: 1080, fps },
    media: [
      {
        id: 'vid',
        name: 'vid.mp4',
        kind: 'video',
        path: 'vid.mp4',
        probe: { width: 1920, height: 1080, fps, frames: 300, hasAudio: false },
      },
    ],
    tracks: [
      {
        id: 'main',
        name: 'Main',
        kind: 'video',
        role: 'main',
        items: [
          {
            id: 'clip1',
            type: 'clip',
            media: 'vid',
            in: 0,
            duration: 120,
            effects,
          },
        ],
      },
    ],
  }
}

function evalEnableExpr(expr, n) {
  if (expr === '1') return true
  if (expr === '0') return false
  let sum = 0
  for (const term of expr.split('+')) {
    const m = /^between\(n,(-?\d+),(-?\d+)\)$/.exec(term)
    assert.ok(m, `unexpected FFmpeg enable term: ${term} in ${expr}`)
    const lo = Number(m[1])
    const hi = Number(m[2])
    if (n >= lo && n <= hi) sum += 1
  }
  return sum >= 0.5
}

function extractEnableExpr(graphLines) {
  for (const line of graphLines) {
    const m = /enable='([^']+)'/.exec(line)
    if (m) return m[1]
  }
  throw new Error(`no enable='...' found in ${graphLines.join(';')}`)
}

test('WGSL comment-embedded loops, nested block comments, and spec line-breaks cannot bypass validation', () => {
  const bypassCases = [
    // Block comment between `for` and `(`
    `fn effect(uv: vec2f, t: f32, size: vec2f) -> vec4f { for/*x*/(;;) {} return frame(uv); }`,
    // Nested WGSL block comment `/* /* ... */ */` before unbounded loop
    `fn effect(uv: vec2f, t: f32, size: vec2f) -> vec4f { for /* outer /* inner */ still outer */ (var i = 0; i < 999999; i++) {} return frame(uv); }`,
    // Unclosed nested block comment
    `fn effect(uv: vec2f, t: f32, size: vec2f) -> vec4f { /* outer /* inner */ return frame(uv); }`,
    // Bare CR, NEL (U+0085), LS (U+2028) ending `//` line comment before unbounded loop
    `fn effect(uv: vec2f, t: f32, size: vec2f) -> vec4f {\n// comment\rfor (;;){}\nreturn frame(uv);\n}`,
    `fn effect(uv: vec2f, t: f32, size: vec2f) -> vec4f {\n// comment\u0085for (;;){}\nreturn frame(uv);\n}`,
    `fn effect(uv: vec2f, t: f32, size: vec2f) -> vec4f {\n// comment\u2028for (;;){}\nreturn frame(uv);\n}`,
    // WGSL blankspace NEL / LRM between `for` and `(`
    `fn effect(uv: vec2f, t: f32, size: vec2f) -> vec4f { for\u0085(;;){} return frame(uv); }`,
    `fn effect(uv: vec2f, t: f32, size: vec2f) -> vec4f { for\u200e(;;){} return frame(uv); }`,
    // Fake signature inside comment while real function is missing
    `/* fn effect(uv: vec2f, t: f32, size: vec2f) -> vec4f */ fn other(uv: vec2f) -> vec4f { return frame(uv); }`,
    // 32-bit unsigned wraparound infinite loop (`steps = 1` if unchecked)
    `fn effect(uv: vec2f, t: f32, size: vec2f) -> vec4f { for (var i: u32 = 4294967295u; i <= 4294967295u; i++) {} return frame(uv); }`,
    // Bitshift-assign mutating loop counter (`i >>= 1` keeps i == 0 forever)
    `fn effect(uv: vec2f, t: f32, size: vec2f) -> vec4f { for (var i = 0; i < 8; i++) { i >>= 1; } return frame(uv); }`,
    // 3-deep nested `for` loops with wide spacing after `for`
    `fn effect(uv: vec2f, t: f32, size: vec2f) -> vec4f {
      var c = vec4f(0.0);
      for        (var a = 0; a < 4; a++) {
        for        (var b = 0; b < 4; b++) {
          for        (var k = 0; k < 4; k++) {
            c += vec4f(0.01);
          }
        }
      }
      return c;
    }`,
  ]

  for (const wgsl of bypassCases) {
    assert.ok(shaderWgslProblems(wgsl, []).length > 0, `shaderWgslProblems should reject:\n${wgsl}`)
    assert.ok(shaderDefProblems({ params: [], wgsl }).length > 0, `shaderDefProblems should reject:\n${wgsl}`)
    const project = makeProjectWithEffects([
      {
        module: SHADER,
        params: { shader: 'project.bad', name: 'Bad', fields: [], wgsl, values: {} },
      },
    ])
    assert.ok(validateProject(project, builtinModules).length > 0, `validateProject should reject:\n${wgsl}`)
  }

  // Genuine nested block comments around banned words inside comments are stripped cleanly
  const validWithNestedComments = `
    /* outer comment /* nested for(;;) while(true) @vertex biliupSecret */ still inside outer comment */
    // single line comment with loop and while
    fn effect(uv: vec2f, t: f32, size: vec2f) -> vec4f {
      return frame(uv);
    }
  `
  assert.deepEqual(shaderDefProblems({ params: [], wgsl: validWithNestedComments }), [])
  const compiled = shaderModuleCode({ params: [], wgsl: validWithNestedComments })
  assert.ok(!compiled.includes('/*') && !compiled.includes('biliupSecret'))
  assert.equal(stripWgslComments('a/*1/*2*/3*/b').trim(), 'a b')
})

test('WGSL recursive helpers and exponential helper fn fan-out are rejected', () => {
  // 24-level exponential helper chain -> 2^24 texture samples/px
  const chain24 = [
    'fn f0(uv: vec2f) -> vec4f { return frame(uv) + frame(uv); }',
    ...Array.from({ length: 23 }, (_, idx) => {
      const n = idx + 1
      return `fn f${n}(uv: vec2f) -> vec4f { return f${n - 1}(uv) + f${n - 1}(uv); }`
    }),
    'fn effect(uv: vec2f, t: f32, size: vec2f) -> vec4f { return f23(uv); }',
  ].join('\n')
  const chainProblems = shaderDefProblems({ params: [], wgsl: chain24 })
  assert.ok(chainProblems.some(p => p.includes(`at most ${MAX_SHADER_CALLS}`) || p.includes(`at most ${MAX_SHADER_SAMPLES}`)))

  // Pure ALU exponential helper chain without `frame(uv)` (2^7 - 2 = 126 > 64 helper calls)
  const aluChain = [
    'fn h0(v: vec4f) -> vec4f { return sin(v) + cos(v); }',
    ...Array.from({ length: 6 }, (_, idx) => {
      const n = idx + 1
      return `fn h${n}(v: vec4f) -> vec4f { return h${n - 1}(v) + h${n - 1}(v); }`
    }),
    'fn effect(uv: vec2f, t: f32, size: vec2f) -> vec4f { return h6(vec4f(uv, t, 1.0)); }',
  ].join('\n')
  assert.ok(shaderDefProblems({ params: [], wgsl: aluChain }).some(p => p.includes(`at most ${MAX_SHADER_CALLS}`)))

  // Direct recursion & mutual recursion
  const directRec = `
    fn rec(uv: vec2f) -> vec4f { return rec(uv); }
    fn effect(uv: vec2f, t: f32, size: vec2f) -> vec4f { return rec(uv); }
  `
  assert.ok(shaderDefProblems({ params: [], wgsl: directRec }).some(p => p.includes('recursively')))

  const mutualRec = `
    fn ping(uv: vec2f) -> vec4f { return pong(uv); }
    fn pong(uv: vec2f) -> vec4f { return ping(uv); }
    fn effect(uv: vec2f, t: f32, size: vec2f) -> vec4f { return ping(uv); }
  `
  assert.ok(shaderDefProblems({ params: [], wgsl: mutualRec }).some(p => p.includes('recursively')))

  // Loop-multiplied helper fan-out (16 * 16 = 256 > 64)
  const loopHelperBlowup = `
    fn row(uv: vec2f) -> vec4f {
      var c = vec4f(0.0);
      for (var i = 0; i < 16; i++) {
        c += frame(uv);
      }
      return c;
    }
    fn effect(uv: vec2f, t: f32, size: vec2f) -> vec4f {
      var total = vec4f(0.0);
      for (var j = 0; j < 16; j++) {
        total += row(uv);
      }
      return total / 256.0;
    }
  `
  assert.ok(shaderDefProblems({ params: [], wgsl: loopHelperBlowup }).some(p => p.includes(`at most ${MAX_SHADER_SAMPLES}`)))
})

test('builtin modules, catalog shader examples, and bounded multi-helper TypeGPU shaders pass validation', async () => {
  const builtinFiles = (await readdir(join(root, 'resources/editor/modules/builtin'))).filter(f => f.endsWith('.json'))
  assert.equal(builtinModules.size, builtinFiles.length)
  assert.ok(builtinModules.has(SHADER))
  assert.ok(builtinModules.has(RECORDING_MASK))

  // 1. Documented shader_write example from resources/editor/agent-create-tools.json
  const toolsJson = JSON.parse(await readFile(join(root, 'resources/editor/agent-create-tools.json'), 'utf8'))
  const shaderWriteTool = toolsJson.tools.find(tool => tool.name === 'shader_write')
  assert.ok(shaderWriteTool)
  const heatParams = [{ key: 'amount', label: 'Amount', type: 'number', min: 0, max: 0.1, default: 0.02 }]
  const builtHeat = buildShader(
    heatParams,
    '(uv, t, size, p) { let c = frame(uv + vec2f(sin(uv.y * 40.0 + t * 4.0) * p.amount, 0.0)); return vec4f(c.rgb, 1.0); }'
  )
  assert.ok('wgsl' in builtHeat, JSON.stringify(builtHeat))

  // 2. Catalog/integration shader from export/tests.rs (`project.clock`)
  const clockDef = {
    id: 'project.clock',
    name: '时间与颜色',
    params: [{ key: 'amount', label: '亮度', type: 'number', min: 0, max: 1, default: 1 }],
    wgsl: 'struct Params { amount: f32 } fn effect(uv: vec2f, t: f32, size: vec2f, p: Params) -> vec4f { return vec4f(t, p.amount, frame(uv).b, 1.0); }',
  }
  assert.deepEqual(shaderDefProblems(clockDef), [])
  assert.deepEqual(validateProject(makeProjectWithEffects([shaderEntry(clockDef, { amount: 0.25 })]), builtinModules), [])

  // 3. TypeGPU shader with helper function and bounded 8x8 (= 64 samples) loop
  const Params = d.struct({ tint: d.vec3f, radius: d.f32 })
  const helper = tgpu.fn([d.vec3f, d.vec3f], d.vec3f)`(rgb, tint) { return rgb * tint; }`
  const fn = tgpu.fn([d.vec2f, d.f32, d.vec2f, Params], d.vec4f)`(uv, t, size, p) {
    var acc = vec3f(0.0);
    for (var x = 0; x < 8; x++) {
      for (var y = 0; y < 8; y++) {
        let off = (vec2f(f32(x) - 3.5, f32(y) - 3.5) * p.radius) / size;
        acc += frame(uv + off).rgb;
      }
    }
    return vec4f(helper(acc / 64.0, p.tint), 1.0);
  }`.with({ helper })
  const resolved = resolveShaderFn(fn, [
    { key: 'tint', label: 'Tint', type: 'color', default: '#ffffff' },
    { key: 'radius', label: 'Radius', type: 'number', min: 0, max: 5, default: 1 },
  ])
  assert.ok('wgsl' in resolved, JSON.stringify(resolved))
})

test('privacy mask export matches preview and exact rational bounds frame-for-frame across 24, 25, 29.97, 30, and 60 fps', () => {
  const media = {
    id: 'vid',
    name: 'vid.mp4',
    kind: 'video',
    path: 'vid.mp4',
    probe: { width: 1280, height: 720, fps: 30, frames: 4000, hasAudio: false },
  }

  // Exact regression case from V3-P1-06 / M8-F02: fps=30, frame=masks.start+1, from_ms=100
  {
    const start = 10
    const item = {
      id: 'clip',
      type: 'clip',
      media: 'vid',
      duration: 60,
      effects: [
        {
          module: RECORDING_MASK,
          params: {
            regions: [
              {
                id: 'r1',
                effect_type: 'solid',
                x: 0.1,
                y: 0.1,
                width: 0.2,
                height: 0.2,
                strength: 10,
                color: '#000000',
                opacity: 1,
                lock_aspect: false,
                intervals: [{ from_ms: 100, to_ms: 500 }],
              },
            ],
          },
        },
      ],
    }
    const masks = planMasks(item, media, [media], () => 'vid.mp4', start)
    const layerPass = maskGraph(masks, 'in0', 'out0', 30, start + 1, 1)
    const expr = extractEnableExpr(layerPass.graph)
    assert.equal(expr, 'between(n,2,13)')
    // n=2 corresponds to timeline frame start+3 (3/30s = 100ms), which MUST be masked!
    assert.equal(evalEnableExpr(expr, 1), false)
    assert.equal(evalEnableExpr(expr, 2), true)
    assert.equal(evalEnableExpr(expr, 13), true)
    assert.equal(evalEnableExpr(expr, 14), false)

    // Full planExport + exportCommand range-export verification starting at frame 1 (clip starts at 0)
    const rangeProject = makeProjectWithEffects(item.effects, 30)
    const exportedPlan = planExport(rangeProject, {
      mediaPath: () => 'vid.mp4',
      width: 1920,
      height: 1080,
      range: { from: 1, to: 20 },
    })
    const cmd = exportCommand(exportedPlan, {
      background: 'bg.png',
      rasters: new Map(),
      caps: { encoders: new Set() },
      quality: 'draft',
      output: 'out.mp4',
    })
    assert.ok(cmd.graph.includes("enable='between(n,2,13)'"), `expected exact between(n,2,13) in graph:\n${cmd.graph}`)
  }

  const fpsList = [24, 25, 29.97, 30, 60]
  const intervalSets = [
    [{ from_ms: 100, to_ms: 500 }],
    [{ from_ms: 0, to_ms: 1 }, { from_ms: 33, to_ms: 67 }, { from_ms: 100, to_ms: 200 }],
    [{ from_ms: 16, to_ms: 17 }, { from_ms: 17, to_ms: 34 }, { from_ms: 50, to_ms: 51 }],
    // Tricky float boundary timestamps (e.g. k=201@25fps = 8040ms, k=969@30fps = 32300ms, k=969@60fps = 16150ms)
    [{ from_ms: 8040, to_ms: 8120 }, { from_ms: 16150, to_ms: 16350 }, { from_ms: 32300, to_ms: 32700 }],
  ]

  for (const fps of fpsList) {
    const fpsMilli = BigInt(Math.round(fps * 1000))
    for (const intervals of intervalSets) {
      const start = 7
      const item = {
        id: 'clip',
        type: 'clip',
        media: 'vid',
        duration: 1200,
        effects: [
          {
            module: RECORDING_MASK,
            params: {
              regions: [
                {
                  id: 'r1',
                  effect_type: 'blur',
                  x: 0,
                  y: 0,
                  width: 0.3,
                  height: 0.3,
                  strength: 12,
                  color: '#000000',
                  opacity: 1,
                  lock_aspect: false,
                  intervals,
                },
              ],
            },
          },
        ],
      }
      const masks = planMasks(item, media, [media], () => 'vid.mp4', start)

      for (const layerOffset of [0, 1, 2, 5, 19]) {
        const layerStart = start + layerOffset
        const expr = extractEnableExpr(maskGraph(masks, 'src', 'dst', fps, layerStart, 1).graph)

        // Check frames around 0..80 plus around every interval's boundary frames
        const probeLocalFrames = new Set()
        for (let k = layerOffset; k <= layerOffset + 80; k++) probeLocalFrames.add(k)
        for (const [first, last] of maskFrameRanges(intervals, fps)) {
          for (let k = Math.max(layerOffset, first - 3); k <= last + 3; k++) probeLocalFrames.add(k)
        }

        for (const localFrame of probeLocalFrames) {
          const timelineFrame = start + localFrame
          const n = timelineFrame - layerStart
          const exactExpected = intervals.some(
            span =>
              BigInt(localFrame) * 1_000_000n >= BigInt(span.from_ms) * fpsMilli &&
              BigInt(localFrame) * 1_000_000n < BigInt(span.to_ms) * fpsMilli
          )
          const previewActive = isMaskActiveAt(intervals, localFrame / fps, fps)
          const exportLayerActive = evalEnableExpr(expr, n)
          const singleFrameExpr = extractEnableExpr(maskGraph(masks, 'src', 'dst', fps, timelineFrame, 1).graph)
          const exportSingleFrameActive = evalEnableExpr(singleFrameExpr, 0)

          assert.equal(previewActive, exactExpected, `preview mismatch at fps=${fps}, localFrame=${localFrame}`)
          assert.equal(exportLayerActive, exactExpected, `export layer mismatch at fps=${fps}, offset=${layerOffset}, localFrame=${localFrame}`)
          assert.equal(exportSingleFrameActive, exactExpected, `frame-runtime mismatch at fps=${fps}, localFrame=${localFrame}`)
        }
      }
    }
  }
})

function createSoftwareCanvas(initialW = 1, initialH = 1) {
  let width = initialW
  let height = initialH
  let pixels = new Uint8ClampedArray(width * height * 4)

  const ctx = {
    filter: 'none',
    imageSmoothingEnabled: true,
    fillRect(x, y, w, h, rgba = [255, 255, 255, 255]) {
      for (let py = y; py < y + h; py++) {
        for (let px = x; px < x + w; px++) {
          if (px < 0 || py < 0 || px >= width || py >= height) continue
          const o = (py * width + px) * 4
          pixels[o] = rgba[0]
          pixels[o + 1] = rgba[1]
          pixels[o + 2] = rgba[2]
          pixels[o + 3] = rgba[3]
        }
      }
    },
    drawImage(src, ...args) {
      let sx = 0, sy = 0, sw = src.width, sh = src.height
      let dx = 0, dy = 0, dw = src.width, dh = src.height
      if (args.length === 2) {
        ;[dx, dy] = args
      } else if (args.length === 4) {
        ;[dx, dy, dw, dh] = args
      } else if (args.length === 8) {
        ;[sx, sy, sw, sh, dx, dy, dw, dh] = args
      }
      // Stage into intermediate buffer of this canvas's size, then apply Canvas2D blur (transparent outside [0..width, 0..height))
      const stage = new Float64Array(width * height * 4)
      const srcPixels = src._pixels()
      for (let y = 0; y < dh; y++) {
        const py = dy + y
        if (py < 0 || py >= height) continue
        const srcY = Math.min(src.height - 1, Math.max(0, sy + Math.floor((y * sh) / dh)))
        for (let x = 0; x < dw; x++) {
          const px = dx + x
          if (px < 0 || px >= width) continue
          const srcX = Math.min(src.width - 1, Math.max(0, sx + Math.floor((x * sw) / dw)))
          const so = (srcY * src.width + srcX) * 4
          const doff = (py * width + px) * 4
          const a = srcPixels[so + 3] / 255
          // Premultiplied RGBA staging as Canvas2D filter pipelines use
          stage[doff] = srcPixels[so] * a
          stage[doff + 1] = srcPixels[so + 1] * a
          stage[doff + 2] = srcPixels[so + 2] * a
          stage[doff + 3] = a
        }
      }

      const blurMatch = /^blur\(([\d.]+)px\)$/.exec(this.filter || '')
      let filtered = stage
      if (blurMatch && Number(blurMatch[1]) > 0) {
        const sigma = Number(blurMatch[1])
        const radius = Math.ceil(sigma * 3)
        const weights = []
        let wsum = 0
        for (let k = -radius; k <= radius; k++) {
          const w = Math.exp(-(k * k) / (2 * sigma * sigma))
          weights.push(w)
          wsum += w
        }
        for (let i = 0; i < weights.length; i++) weights[i] /= wsum
        const horiz = new Float64Array(width * height * 4)
        for (let y = 0; y < height; y++) {
          for (let x = 0; x < width; x++) {
            let r = 0, g = 0, b = 0, a = 0
            for (let k = -radius; k <= radius; k++) {
              const nx = x + k
              // Outside the canvas is transparent rgba(0,0,0,0) per HTML Canvas2D spec!
              if (nx < 0 || nx >= width) continue
              const w = weights[k + radius]
              const off = (y * width + nx) * 4
              r += stage[off] * w
              g += stage[off + 1] * w
              b += stage[off + 2] * w
              a += stage[off + 3] * w
            }
            const o = (y * width + x) * 4
            horiz[o] = r; horiz[o + 1] = g; horiz[o + 2] = b; horiz[o + 3] = a
          }
        }
        filtered = new Float64Array(width * height * 4)
        for (let y = 0; y < height; y++) {
          for (let x = 0; x < width; x++) {
            let r = 0, g = 0, b = 0, a = 0
            for (let k = -radius; k <= radius; k++) {
              const ny = y + k
              if (ny < 0 || ny >= height) continue
              const w = weights[k + radius]
              const off = (ny * width + x) * 4
              r += horiz[off] * w
              g += horiz[off + 1] * w
              b += horiz[off + 2] * w
              a += horiz[off + 3] * w
            }
            const o = (y * width + x) * 4
            filtered[o] = r; filtered[o + 1] = g; filtered[o + 2] = b; filtered[o + 3] = a
          }
        }
      }

      // Source-over composite onto destination pixels (restricted to drawn bounds when unfiltered, whole canvas when blurred)
      const x0 = blurMatch ? 0 : Math.max(0, dx)
      const y0 = blurMatch ? 0 : Math.max(0, dy)
      const x1 = blurMatch ? width : Math.min(width, dx + dw)
      const y1 = blurMatch ? height : Math.min(height, dy + dh)
      for (let y = y0; y < y1; y++) {
        for (let x = x0; x < x1; x++) {
          const o = (y * width + x) * 4
          const sa = Math.min(1, Math.max(0, filtered[o + 3]))
          const da = pixels[o + 3] / 255
          const outA = sa + da * (1 - sa)
          if (outA > 0) {
            const dr = pixels[o] * da
            const dg = pixels[o + 1] * da
            const db = pixels[o + 2] * da
            pixels[o] = Math.round((filtered[o] + dr * (1 - sa)) / outA)
            pixels[o + 1] = Math.round((filtered[o + 1] + dg * (1 - sa)) / outA)
            pixels[o + 2] = Math.round((filtered[o + 2] + db * (1 - sa)) / outA)
          }
          pixels[o + 3] = Math.round(outA * 255)
        }
      }
    },
  }

  return {
    get width() {
      return width
    },
    set width(v) {
      width = v
      pixels = new Uint8ClampedArray(width * height * 4)
      ctx.filter = 'none'
      ctx.imageSmoothingEnabled = true
    },
    get height() {
      return height
    },
    set height(v) {
      height = v
      pixels = new Uint8ClampedArray(width * height * 4)
      ctx.filter = 'none'
      ctx.imageSmoothingEnabled = true
    },
    getContext() {
      return ctx
    },
    _pixels() {
      return pixels
    },
  }
}

test('preview blur mask clamps padded edges without bleeding sharp underlying border pixels', () => {
  const main = createSoftwareCanvas(40, 30)
  const mainCtx = main.getContext('2d')
  // Paint sharp high-contrast bright red border pixel (0,0) next to green interior so unpadded blur would leak red
  mainCtx.fillRect(0, 0, 40, 30, [20, 200, 40, 255])
  mainCtx.fillRect(0, 0, 1, 1, [255, 0, 0, 255])
  // Outside the mask region at (25, 15), put pure blue to verify mask doesn't touch outside pixels
  mainCtx.fillRect(25, 15, 5, 5, [0, 0, 255, 255])

  const sample = createSoftwareCanvas()
  const pad = createSoftwareCanvas()
  drawBlurredMaskRegion(mainCtx, main, sample, pad, 0, 0, 16, 12, 4)

  // Inspect sample's center [pad..pad+w, pad..pad+h] directly: alpha MUST be 255 even at top-left corner!
  const samplePad = Math.ceil(4 * 3.5) + 2
  const samplePixels = sample._pixels()
  for (let y = 0; y < 12; y++) {
    for (let x = 0; x < 16; x++) {
      const off = ((samplePad + y) * sample.width + (samplePad + x)) * 4
      assert.equal(samplePixels[off + 3], 255, `blurred mask alpha bled below 255 at (${x}, ${y})`)
    }
  }

  // On main canvas, top-left (0, 0) sharp red spike (255, 0, 0) must be blurred into surrounding green, not left sharp!
  const out = main._pixels()
  assert.ok(out[0] < 170 && out[1] > 80, `expected (0,0) to be blurred, got rgb(${out[0]}, ${out[1]}, ${out[2]})`)
  assert.equal(out[3], 255)

  // Pixel outside mask box at (25, 15) must remain untouched pure blue
  const outside = (15 * 40 + 25) * 4
  assert.deepEqual([...out.slice(outside, outside + 4)], [0, 0, 255, 255])
})
