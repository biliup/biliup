import assert from 'node:assert/strict'
import { mkdtemp, rm, rmdir } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { after, test } from 'node:test'
import { fileURLToPath, pathToFileURL } from 'node:url'
import { build } from 'esbuild'

const root = fileURLToPath(new URL('../../', import.meta.url))
const directory = await mkdtemp(join(tmpdir(), 'biliup-editor-test-'))
const bundle = join(directory, 'recording-import.mjs')
after(async () => {
  await rm(bundle, { force: true })
  await rmdir(directory)
})
await build({
  absWorkingDir: root,
  stdin: {
    contents: `
      export { projectFromSession } from './app/lib/editor/project'
      export { createHistory } from './app/lib/editor/history'
      export { planRecordingImport } from './app/lib/editor/recording-import'
    `,
    resolveDir: root,
  },
  bundle: true,
  format: 'esm',
  platform: 'node',
  outfile: bundle,
})
const { createHistory, planRecordingImport, projectFromSession } = await import(pathToFileURL(bundle))

function session(...ranges) {
  return {
    id: 1,
    duration_ms: ranges.at(-1)[1],
    segments: ranges.map(([start_ms, end_ms], index) => ({
      id: index + 1,
      start_ms,
      end_ms,
      state: 'finished',
      container: 'mp4',
      file_name: `source-${index + 1}.mp4`,
      has_danmaku: false,
    })),
  }
}

const mainItems = document => document.project.tracks.find(track => track.role === 'main').items

test('a 1033 ms recording fits a 31-frame clip at 30 fps', () => {
  const document = projectFromSession(session([0, 1033]), {
    probes: { 'recording-1-1': { fps: 30, frames: 30 } },
  })
  assert.equal(document.project.media[0].probe.frames, 31)
  assert.equal(mainItems(document)[0].duration, 31)
})

test('a half-frame selection stays in bounds without shifting the timeline gap', () => {
  const document = projectFromSession(session([20, 1060], [1100, 1180]), {
    canvas: { width: 1920, height: 1080, fps: 25 },
    range: { inMs: 40, outMs: 1180 },
  })
  assert.deepEqual(
    mainItems(document).map(({ in: sourceIn, duration, gap }) => [sourceIn, duration, gap ?? 0]),
    [[0, 26, 0], [0, 2, 1]]
  )
  assert.deepEqual(document.project.media.map(media => media.probe.frames), [26, 2])
})

test('re-importing a recording refreshes the same media entry using the longer snapshot', () => {
  const document = projectFromSession(session([0, 1010]))
  const mediaId = document.project.media[0].id
  const existing = {
    ...document,
    project: {
      ...document.project,
      media: [{ ...document.project.media[0], probe: { frames: 30 } }],
    },
  }
  const next = planRecordingImport(
    createHistory(existing.project),
    existing,
    [{ detail: session([0, 1000]), range: { inMs: 0, outMs: 1000 } }],
    'Import'
  ).document
  assert.equal(next.project.media.length, 1)
  assert.equal(next.project.media[0].probe.frames, 31)
  assert.equal(next.sources[mediaId].durationMs, 1010)
  assert.deepEqual(mainItems(next).map(item => item.media), [mediaId, mediaId])
})
