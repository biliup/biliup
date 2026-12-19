import assert from 'node:assert/strict'
import { existsSync } from 'node:fs'
import { mkdtemp, readdir, rm } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { after, test } from 'node:test'
import { fileURLToPath, pathToFileURL } from 'node:url'
import { build } from 'esbuild'

globalThis.requestAnimationFrame ??= cb => setTimeout(() => cb(performance.now()), 16)
globalThis.cancelAnimationFrame ??= id => clearTimeout(id)

const root = fileURLToPath(new URL('../../', import.meta.url))
const directory = await mkdtemp(join(tmpdir(), 'biliup-editor-masks-scenes-test-'))
const bundle = join(directory, 'editor-locked-masks-and-scene-ids.mjs')

after(async () => {
  await rm(directory, { recursive: true, force: true }).catch(() => {})
})

const builtinModulesPath = join(root, 'app/lib/editor/core/timeline/builtin-modules.ts')
const builtinFiles = existsSync(builtinModulesPath)
  ? []
  : (await readdir(join(root, 'resources/editor/modules/builtin')))
      .filter(file => file.endsWith('.json'))
      .sort()

await build({
  absWorkingDir: root,
  plugins: existsSync(builtinModulesPath)
    ? []
    : [
        {
          name: 'fallback-builtin-modules',
          setup(b) {
            b.onResolve({ filter: /builtin-modules$/ }, () => ({
              path: 'virtual:builtin-modules',
              namespace: 'builtin-modules',
            }))
            b.onLoad({ filter: /.*/, namespace: 'builtin-modules' }, () => ({
              contents: [
                ...builtinFiles.map(
                  (file, index) => `import module${index} from './resources/editor/modules/builtin/${file}';`,
                ),
                `export const builtinModules = new Map([${builtinFiles.map((_, index) => `module${index}`).join(', ')}].map(module => [module.id, module]));`,
              ].join('\n'),
              loader: 'ts',
              resolveDir: root,
            }))
          },
        },
      ],
  stdin: {
    contents: `
      export { emptyProject, editorProblems } from './app/lib/editor/project'
      export { applyEdit, createSession, EditError } from './app/lib/editor/core/timeline/apply-ops'
      export { lockedSectionProblem, sectionContent } from './app/lib/editor/core/timeline/sections'
      export { RECORDING_MASK, maskRegions } from './app/lib/editor/core/timeline/masks'
      export { planReplaceRange } from './app/lib/editor/core/timeline/arrange/replace'
      export { takenIds, planPlaceMedia } from './app/lib/editor/core/timeline/arrange/place'
      export { validateProject } from './app/lib/editor/core/timeline/validate'
      export { planImportSubtitles } from './app/lib/editor/core/text/subtitles'
      export { planMakeCaptions } from './app/lib/editor/core/text/captions/plans'
      export { EditorSession } from './app/lib/editor/session'
    `,
    resolveDir: root,
  },
  bundle: true,
  format: 'esm',
  platform: 'node',
  outfile: bundle,
})

const {
  emptyProject,
  editorProblems,
  applyEdit,
  createSession,
  EditError,
  lockedSectionProblem,
  sectionContent,
  RECORDING_MASK,
  maskRegions,
  planReplaceRange,
  takenIds,
  planPlaceMedia,
  validateProject,
  planImportSubtitles,
  planMakeCaptions,
  EditorSession,
} = await import(pathToFileURL(bundle))

function makeMaskRegion(id, intervals, overrides = {}) {
  return {
    id,
    effect_type: 'mosaic',
    x: 0.1,
    y: 0.2,
    width: 0.3,
    height: 0.25,
    strength: 12,
    color: '#000000',
    opacity: 1,
    lock_aspect: true,
    intervals,
    ...overrides,
  }
}

function makeMaskEffect(regions, bypass = false) {
  return {
    module: RECORDING_MASK,
    ...(bypass ? { bypass: true } : {}),
    params: { regions },
  }
}

function makeMaskedProject({
  fps = 30,
  duration = 300,
  locked = [100, 200],
  regions = [makeMaskRegion('r1', [{ from_ms: 1000, to_ms: 8000 }])],
  freeTrack = false,
} = {}) {
  const base = emptyProject('Mask test', { width: 1920, height: 1080, fps }).project
  const media = [
    {
      id: 'm1',
      name: 'recording.mp4',
      path: 'media/recording.mp4',
      kind: 'video',
      probe: { width: 1920, height: 1080, fps, frames: 600, hasAudio: true },
    },
    {
      id: 'm2',
      name: 'cutaway.mp4',
      path: 'media/cutaway.mp4',
      kind: 'video',
      probe: { width: 1920, height: 1080, fps, frames: 600, hasAudio: true },
    },
  ]
  const clip = {
    id: 'c1',
    type: 'clip',
    media: 'm1',
    in: 0,
    ...(freeTrack ? { start: 0 } : {}),
    duration,
    effects: [makeMaskEffect(regions)],
  }
  const tracks = freeTrack
    ? [
        { id: 'v-overlay', kind: 'video', name: 'Overlay', items: [clip] },
        { id: 'main', kind: 'video', role: 'main', name: 'Main', items: [{ id: 'bg', type: 'clip', media: 'm1', in: 0, duration }] },
      ]
    : [{ id: 'main', kind: 'video', role: 'main', name: 'Main', items: [clip] }]

  return {
    ...base,
    media,
    tracks,
    ...(locked
      ? { sections: [{ id: 'sec-1', start: locked[0], end: locked[1], state: 'locked' }] }
      : {}),
  }
}

test('locked sections allow splitting and range-replacing a masked clip before or after the locked span', () => {
  // 30 fps: locked [100, 200) (~3333 ms .. 6667 ms), mask covers [1000 ms, 8000 ms) (frames 30..240).
  const project = makeMaskedProject()
  const session = createSession(project)

  // Non-integer millisecond split at frame 61 (2033.333... ms) before locked [100, 200).
  const afterSplitBefore = applyEdit(
    session,
    {
      actor: 'user',
      ops: [{ op: 'split_item', item: 'c1', at: 61, newId: 'c2' }],
    },
    editorProblems,
  )
  assert.equal(lockedSectionProblem(project, afterSplitBefore.project), undefined)
  assert.equal(sectionContent(project, 100, 200), sectionContent(afterSplitBefore.project, 100, 200))

  // Two consecutive non-integer-ms splits inside one edit (planReplaceRange over [31, 62) before locked [100, 200)).
  const replacePlan = planReplaceRange(project, {
    item: 'c1',
    from: 31,
    to: 62,
    media: 'm2',
    in: 15,
  })
  assert.ok(!('problem' in replacePlan), 'problem' in replacePlan ? replacePlan.problem : '')
  const afterReplaceBefore = applyEdit(session, { actor: 'user', ops: replacePlan.ops }, editorProblems)
  assert.equal(lockedSectionProblem(project, afterReplaceBefore.project), undefined)

  // Split after locked [100, 200) at frame 215.
  const afterSplitAfter = applyEdit(
    session,
    {
      actor: 'user',
      ops: [{ op: 'split_item', item: 'c1', at: 215, newId: 'c-tail' }],
    },
    editorProblems,
  )
  assert.equal(lockedSectionProblem(project, afterSplitAfter.project), undefined)
})

test('locked sections allow edits to mask intervals strictly outside the locked section and reject edits inside it', () => {
  // Region only active in [0, 1000 ms) = frames [0, 30), strictly before locked [100, 200).
  const project = makeMaskedProject({
    regions: [makeMaskRegion('r-early', [{ from_ms: 0, to_ms: 1000 }])],
  })
  const session = createSession(project)

  // Splitting at frame 50 drops `effects` completely on the second half `c2` covering [100, 200).
  const splitOut = applyEdit(
    session,
    {
      actor: 'user',
      ops: [{ op: 'split_item', item: 'c1', at: 50, newId: 'c2' }],
    },
    editorProblems,
  )
  const secondHalf = splitOut.project.tracks[0].items.find(i => i.id === 'c2')
  assert.equal(secondHalf.effects, undefined)
  assert.equal(lockedSectionProblem(project, splitOut.project), undefined)

  // Adding another mask interval in [7500, 9000 ms) = frames [225, 270) strictly after [100, 200) is allowed.
  const addLate = applyEdit(
    session,
    {
      actor: 'user',
      ops: [
        {
          op: 'update_item',
          item: 'c1',
          set: {
            effects: [
              makeMaskEffect([
                makeMaskRegion('r-early', [
                  { from_ms: 0, to_ms: 1500 },
                  { from_ms: 7500, to_ms: 9000 },
                ]),
              ]),
            ],
          },
        },
      ],
    },
    editorProblems,
  )
  assert.equal(lockedSectionProblem(project, addLate.project), undefined)

  // Extending a mask into frames [120, 150) ([4000, 5000 ms)) inside locked [100, 200) MUST be rejected.
  assert.throws(
    () =>
      applyEdit(
        session,
        {
          actor: 'user',
          ops: [
            {
              op: 'update_item',
              item: 'c1',
              set: {
                effects: [makeMaskEffect([makeMaskRegion('r-early', [{ from_ms: 4000, to_ms: 5000 }])])],
              },
            },
          ],
        },
        editorProblems,
      ),
    err => err instanceof EditError && /locked section/i.test(err.message),
  )

  // Changing mask geometry or bypassing a mask active inside locked [100, 200) MUST be rejected.
  const activeSession = createSession(makeMaskedProject())
  assert.throws(
    () =>
      applyEdit(
        activeSession,
        {
          actor: 'user',
          ops: [
            {
              op: 'update_item',
              item: 'c1',
              set: {
                effects: [
                  makeMaskEffect([makeMaskRegion('r1', [{ from_ms: 1000, to_ms: 8000 }], { x: 0.35 })]),
                ],
              },
            },
          ],
        },
        editorProblems,
      ),
    err => err instanceof EditError && /locked section/i.test(err.message),
  )
  assert.throws(
    () =>
      applyEdit(
        activeSession,
        {
          actor: 'user',
          ops: [
            {
              op: 'update_item',
              item: 'c1',
              set: {
                effects: [makeMaskEffect([makeMaskRegion('r1', [{ from_ms: 1000, to_ms: 8000 }])], true)],
              },
            },
          ],
        },
        editorProblems,
      ),
    err => err instanceof EditError && /locked section/i.test(err.message),
  )
})

test('free-track start/end trims via trim_item and update_item outside a locked section preserve mask alignment', () => {
  const project = makeMaskedProject({ freeTrack: true })
  const session = createSession(project)

  // Start trim via trim_item by 45 frames before locked [100, 200).
  const trimmedStart = applyEdit(
    session,
    {
      actor: 'user',
      ops: [{ op: 'trim_item', item: 'c1', edge: 'start', frames: 45 }],
    },
    editorProblems,
  )
  assert.equal(lockedSectionProblem(project, trimmedStart.project), undefined)

  // Equivalent start trim via update_item { start: 45, in: 45, duration: 255 } before locked [100, 200).
  const updatedStart = applyEdit(
    session,
    {
      actor: 'user',
      ops: [{ op: 'update_item', item: 'c1', set: { start: 45, in: 45, duration: 255 } }],
    },
    editorProblems,
  )
  assert.equal(lockedSectionProblem(project, updatedStart.project), undefined)
  assert.deepEqual(
    maskRegions(updatedStart.project.tracks[0].items[0])[0].intervals,
    maskRegions(trimmedStart.project.tracks[0].items[0])[0].intervals,
  )

  // End trim after locked [100, 200) cutting into the mask tail at frame 220.
  const trimmedEnd = applyEdit(
    session,
    {
      actor: 'user',
      ops: [{ op: 'trim_item', item: 'c1', edge: 'end', frames: 80 }],
    },
    editorProblems,
  )
  assert.equal(lockedSectionProblem(project, trimmedEnd.project), undefined)
})

test('update_item shifts and slices mask intervals by the actual source in-point delta', () => {
  // 30 fps clip: duration = 120 (4000 ms), in = 30 (1000 ms into media), masks at [0, 500) and [1500, 2500).
  const base = makeMaskedProject({
    locked: null,
    duration: 120,
    regions: [
      makeMaskRegion('r1', [
        { from_ms: 0, to_ms: 500 },
        { from_ms: 1500, to_ms: 2500 },
      ]),
    ],
  })
  base.tracks[0].items[0].in = 30
  const session = createSession(base)

  // 1. Slip edit: only `in` advances by +30 frames (+1000 ms), duration stays 120.
  // [0, 500) falls before the new start and disappears; [1500, 2500) shifts to [500, 1500).
  const slipped = applyEdit(
    session,
    {
      actor: 'user',
      ops: [{ op: 'update_item', item: 'c1', set: { in: 60 } }],
    },
    editorProblems,
  )
  assert.deepEqual(maskRegions(slipped.project.tracks[0].items[0])[0].intervals, [
    { from_ms: 500, to_ms: 1500 },
  ])

  // 2. Extending clip start earlier: `in` moves from 30 back to 0 (-30 frames = -1000 ms), duration 120 -> 150.
  // Existing [0, 500) and [1500, 2500) shift forward by +1000 ms to [1000, 1500) and [2500, 3500).
  const extended = applyEdit(
    session,
    {
      actor: 'user',
      ops: [{ op: 'update_item', item: 'c1', set: { in: 0, duration: 150 } }],
    },
    editorProblems,
  )
  assert.deepEqual(maskRegions(extended.project.tracks[0].items[0])[0].intervals, [
    { from_ms: 1000, to_ms: 1500 },
    { from_ms: 2500, to_ms: 3500 },
  ])

  // 3. Combined `in` + `speed` + `duration` change:
  // Clip at speed = 2, in = 10, duration = 60 (covers media frames 10..130, clip time 0..2000 ms).
  // Mask at [500, 1500) (clip frames 15..45 => media frames 40..100).
  // Update to { in: 30, speed: null (1x), duration: 80 } (covers media frames 30..110, clip time 0..2667 ms).
  // Old clip-local start = (30 - 10) / 2 = 10 frames (333.33 ms), span = 80 * (1 / 2) = 40 frames -> [10, 50),
  // rescaled by ratio = 80 / 40 = 2 => [(500 - 333.33) * 2, (1500 - 333.33) * 2] = [333, 2333].
  const fastProject = makeMaskedProject({
    locked: null,
    duration: 60,
    regions: [makeMaskRegion('r-fast', [{ from_ms: 500, to_ms: 1500 }])],
  })
  fastProject.tracks[0].items[0].in = 10
  fastProject.tracks[0].items[0].speed = 2
  const retimed = applyEdit(
    createSession(fastProject),
    {
      actor: 'user',
      ops: [{ op: 'update_item', item: 'c1', set: { in: 30, speed: null, duration: 80 } }],
    },
    editorProblems,
  )
  assert.deepEqual(maskRegions(retimed.project.tracks[0].items[0])[0].intervals, [
    { from_ms: 333, to_ms: 2333 },
  ])

  // 4. Replacing media (`media: 'm2', in: 90`) keeps clip-relative intervals anchored at 0 of the clip.
  const replaced = applyEdit(
    session,
    {
      actor: 'user',
      ops: [{ op: 'update_item', item: 'c1', set: { media: 'm2', in: 90 } }],
    },
    editorProblems,
  )
  assert.deepEqual(maskRegions(replaced.project.tracks[0].items[0])[0].intervals, [
    { from_ms: 0, to_ms: 500 },
    { from_ms: 1500, to_ms: 2500 },
  ])
})

test('planImportSubtitles and planMakeCaptions avoid colliding with project.scenes IDs', () => {
  const base = emptyProject('Scenes collision test', { width: 1920, height: 1080, fps: 30 }).project
  const project = {
    ...base,
    media: [
      {
        id: 'm1',
        name: 'talk.mp4',
        path: 'media/talk.mp4',
        kind: 'video',
        probe: { width: 1920, height: 1080, fps: 30, frames: 300, hasAudio: true },
      },
    ],
    tracks: [
      {
        id: 'main',
        kind: 'video',
        role: 'main',
        name: 'Main',
        items: [{ id: 'c1', type: 'clip', media: 'm1', in: 0, duration: 300 }],
      },
    ],
    scenes: [
      { id: 'subtitles-track-1', name: 'Intro', start: 0, end: 90 },
      { id: 'sub-1', name: 'Topic 1', start: 90, end: 180 },
      { id: 'captions-track-1', name: 'Topic 2', start: 180, end: 240 },
      { id: 'captions-1', name: 'Outro', start: 240, end: 300 },
    ],
  }

  // 1. Subtitle import skips scene IDs `subtitles-track-1` and `sub-1`.
  const subPlan = planImportSubtitles(
    project,
    [
      { start: 0, end: 1, text: 'Hello' },
      { start: 1.5, end: 2.5, text: 'World' },
    ],
    'subs.srt',
  )
  assert.ok(!('problem' in subPlan), 'problem' in subPlan ? subPlan.problem : '')
  assert.equal(subPlan.trackId, 'subtitles-track-2')
  const afterSubs = applyEdit(createSession(project), { actor: 'user', ops: subPlan.ops }, editorProblems)
  assert.deepEqual(editorProblems(afterSubs.project), [])
  const subTrack = afterSubs.project.tracks.find(t => t.id === 'subtitles-track-2')
  assert.deepEqual(
    subTrack.items.map(i => i.id),
    ['sub-2', 'sub-3'],
  )

  // 2. Make captions skips scene IDs `captions-track-1` and `captions-1`, and rejects explicit `req.id` colliding with a scene ID.
  const transcript = {
    language: 'en',
    seconds: 10,
    words: [
      { text: 'Hello', start: 0.1, end: 0.5 },
      { text: 'world.', start: 0.6, end: 1.1 },
    ],
  }

  const collidingExplicit = planMakeCaptions(project, {
    media: 'm1',
    transcript,
    id: 'sub-1',
  })
  assert.ok('problem' in collidingExplicit)
  assert.match(collidingExplicit.problem, /already used/)

  const capPlan = planMakeCaptions(project, {
    media: 'm1',
    transcript,
  })
  assert.ok(!('problem' in capPlan), 'problem' in capPlan ? capPlan.problem : '')
  assert.equal(capPlan.itemId, 'captions-2')
  const afterCaps = applyEdit(createSession(project), { actor: 'user', ops: capPlan.ops }, editorProblems)
  assert.deepEqual(editorProblems(afterCaps.project), [])
})

test('EditorSession.importFiles uses takenIds including project.scenes when placing media onto the timeline', async () => {
  const baseDoc = emptyProject('Import scene IDs', { width: 1920, height: 1080, fps: 30 })
  const base = baseDoc.project
  const initialProject = {
    ...base,
    media: [
      {
        id: 'm-main',
        name: 'main.mp4',
        path: 'media/main.mp4',
        kind: 'video',
        probe: { width: 1920, height: 1080, fps: 30, frames: 300, hasAudio: true },
      },
    ],
    tracks: [
      {
        id: 'main',
        kind: 'video',
        role: 'main',
        name: 'Main',
        items: [{ id: 'c-main', type: 'clip', media: 'm-main', in: 0, duration: 300 }],
      },
    ],
    scenes: [
      { id: 'video-track-1', name: 'Scene Track Name', start: 0, end: 150 },
      { id: 'clip-1', name: 'Scene Clip Name', start: 150, end: 300 },
    ],
  }

  // Direct check on takenIds + planPlaceMedia
  const taken = takenIds(initialProject)
  assert.equal(taken.has('video-track-1'), true)
  assert.equal(taken.has('clip-1'), true)
  const placed = planPlaceMedia(
    initialProject,
    [
      {
        id: 'm-broll',
        name: 'broll.mp4',
        kind: 'video',
        probe: { width: 1920, height: 1080, fps: 30, frames: 90, hasAudio: false },
      },
    ],
    { frame: 30 },
    taken,
  )
  assert.ok(!('problem' in placed))
  assert.equal(placed.placed[0].trackId, 'video-track-2')
  assert.equal(placed.placed[0].itemId, 'clip-2')

  // End-to-end EditorSession.importFiles check exercising session.ts placement path
  let savedRevision = 1
  let savedDocument = {
    ...baseDoc,
    project: structuredClone(initialProject),
    sources: {
      'm-main': { kind: 'file', assetId: 'asset-main', durationMs: 10000, fileName: 'main.mp4' },
    },
  }
  const makeSaved = () => ({
    id: 75,
    name: 'Import scene IDs',
    revision: savedRevision,
    updated_at: Date.now(),
    history: { branchRevision: savedRevision, canUndo: false, canRedo: false, nodes: [] },
    document: structuredClone(savedDocument),
  })

  const originalFetch = globalThis.fetch
  globalThis.fetch = async (input, init = {}) => {
    const url = typeof input === 'string' ? input : input.url
    const method = (init.method ?? 'GET').toUpperCase()
    const json = body =>
      new Response(JSON.stringify(body), {
        status: 200,
        headers: { 'Content-Type': 'application/json' },
      })
    if (url.includes('/v1/editor/projects/75/imports') && method === 'POST') {
      return json({
        media: {
          id: 'm-imported',
          name: 'overlay.mp4',
          path: 'imports/overlay.mp4',
          kind: 'video',
          probe: { width: 1920, height: 1080, fps: 30, frames: 60, hasAudio: false },
        },
        source: { kind: 'file', assetId: 'asset-imported', fileName: 'overlay.mp4', durationMs: 2000 },
      })
    }
    if (url.endsWith('/v1/editor/projects/75') && method === 'PUT') {
      const payload = JSON.parse(String(init.body))
      savedRevision += 1
      savedDocument = payload.document
      return json(makeSaved())
    }
    if (url.endsWith('/v1/editor/projects/75') && method === 'GET') {
      return json(makeSaved())
    }
    if (url.includes('/history')) {
      return json({ currentRevision: savedRevision, branchRevision: savedRevision, nodes: [] })
    }
    if (url.includes('/fonts') || url.includes('/exports') || url.includes('/analysis') || url.includes('/generate')) {
      return json([])
    }
    if (url.includes('/shaders')) {
      return json({ revision: 0, definitions: [] })
    }
    if (url.includes('/agent') || url.includes('/models') || url.includes('/transcription') || url.includes('/brand')) {
      return json({})
    }
    return json({})
  }

  const editorSession = new EditorSession(75, () => true)
  try {
    await editorSession.open()
    const file = new File([new Uint8Array([0, 1, 2, 3])], 'overlay.mp4', { type: 'video/mp4' })
    const result = await editorSession.importFiles([file], { drop: { frame: 15, fps: 30 } })
    assert.deepEqual(result.failed, [])
    assert.deepEqual(editorProblems(savedDocument.project), [])
    assert.ok(savedDocument.project.tracks.some(t => t.id === 'video-track-2'))
    assert.ok(savedDocument.project.tracks.flatMap(t => t.items).some(i => i.id === 'clip-2'))
  } finally {
    editorSession.dispose()
    globalThis.fetch = originalFetch
  }
})
