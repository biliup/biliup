import assert from 'node:assert/strict'
import { mkdtemp, readFile, rm } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { after, test } from 'node:test'
import { fileURLToPath, pathToFileURL } from 'node:url'
import Ajv2020 from 'ajv/dist/2020.js'
import { build } from 'esbuild'

globalThis.requestAnimationFrame ??= cb => setTimeout(() => cb(performance.now()), 16)
globalThis.cancelAnimationFrame ??= id => clearTimeout(id)

const root = fileURLToPath(new URL('../../', import.meta.url))
const directory = await mkdtemp(join(tmpdir(), 'biliup-editor-sync-undo-test-'))
const bundle = join(directory, 'editor-sync-and-undo.mjs')
after(async () => {
  await rm(directory, { recursive: true, force: true }).catch(() => {})
})

await build({
  absWorkingDir: root,
  stdin: {
    contents: `
      export { emptyProject } from './app/lib/editor/project'
      export { createHistory, editHistory, undoHistory, redoHistory, projectRestoreOps } from './app/lib/editor/history'
      export { applyEdit, createSession, EditError } from './app/lib/editor/core/timeline/apply-ops'
      export { validateOps } from './app/lib/editor/core/timeline/validate'
      export { manualEditsNote } from './app/lib/editor/core/timeline/edit-log'
      export { createEditorStore } from './app/lib/editor/project-store'
      export { activateEditorStore, getState } from './app/lib/editor/state/store/core'
      export { applyFromServer, applyFromCall, resetSyncedRevision } from './app/lib/editor/state/store/sync'
      export { attachCommands } from './app/lib/editor/state/store/server'
      export { timelineEdit } from './app/lib/editor/state/store/edits'
      export { getPlayback, playback } from './app/ui/editor/preview/playback'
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
  createHistory,
  editHistory,
  undoHistory,
  redoHistory,
  projectRestoreOps,
  applyEdit,
  createSession,
  EditError,
  validateOps,
  manualEditsNote,
  createEditorStore,
  activateEditorStore,
  getState,
  applyFromServer,
  applyFromCall,
  resetSyncedRevision,
  attachCommands,
  timelineEdit,
  getPlayback,
  playback,
  EditorSession,
} = await import(pathToFileURL(bundle))

const editOpsSchema = JSON.parse(await readFile(join(root, 'schemas/editor/edit-ops.schema.json'), 'utf8'))
const ajv = new Ajv2020({ allErrors: true, strict: false })
const checkEditOpsSchema = ajv.compile(editOpsSchema)

function projectWithDuration(name, duration) {
  const doc = emptyProject(name, { width: 1920, height: 1080, fps: 30 })
  return {
    ...doc,
    project: {
      ...doc.project,
      tracks: doc.project.tracks.map(track =>
        track.id === 'titles'
          ? {
              ...track,
              items: duration > 0
                ? [{ id: 'title-1', type: 'text', text: '标题', start: 0, duration }]
                : [],
            }
          : track
      ),
    },
  }
}

function snapshotOf(dir, revision, duration, name = '测试工程') {
  return {
    dir,
    revision,
    project: projectWithDuration(name, duration).project,
    canUndo: revision > 0,
    canRedo: false,
  }
}

function assertLogSchemaValid(history) {
  for (const entry of history.current.log) {
    const valid = checkEditOpsSchema(entry.ops)
    assert.equal(valid, true, `Ajv schema rejected ops at revision ${entry.revision}: ${JSON.stringify(checkEditOpsSchema.errors)}`)
    const problems = validateOps(entry.ops)
    assert.deepEqual(problems, [])
    for (const op of entry.ops) {
      if (op.op === 'update_project') {
        for (const forbidden of ['format', 'media', 'tracks']) {
          assert.equal(Object.hasOwn(op.set, forbidden), false, `update_project.set must not contain ${forbidden}`)
        }
      }
    }
  }
}

test('resetSyncedRevision re-anchors watermark after conflict so lower server revisions update playback', () => {
  const store = createEditorStore()
  const release = activateEditorStore(store)
  try {
    playback.reset()
    resetSyncedRevision()

    applyFromServer(snapshotOf('biliup:1', 6, 60))
    assert.equal(getPlayback().frames, 60)
    assert.equal(getPlayback().end, 60)

    // Simulate local draft revisions reaching 9 before conflict resolution.
    applyFromCall(snapshotOf('biliup:1', 9, 180))
    assert.equal(getPlayback().frames, 180)
    assert.equal(getState().snapshot.revision, 9)

    // Stale lower call before reset is ignored.
    applyFromCall(snapshotOf('biliup:1', 7, 90))
    assert.equal(getPlayback().frames, 180)
    assert.equal(getState().snapshot.revision, 9)

    // Conflict resolves back to authoritative server revision 6.
    const serverSnap = snapshotOf('biliup:1', 6, 60)
    resetSyncedRevision('biliup:1', serverSnap.revision, store)
    applyFromServer(serverSnap, { resetRevision: true })
    assert.equal(getPlayback().frames, 60)
    assert.equal(getPlayback().end, 60)

    // Subsequent edits at revisions 7, 8, 9 are no longer dropped by applyFromCall.
    for (const [rev, frames] of [[7, 90], [8, 120], [9, 150]]) {
      applyFromCall(snapshotOf('biliup:1', rev, frames))
      assert.equal(getState().snapshot.revision, rev)
      assert.equal(getPlayback().frames, frames)
      assert.equal(getPlayback().end, frames)
    }
  } finally {
    release()
  }
})

test('EditorSession.resolveSave re-anchors newestRevision for both server and local conflict choices', async () => {
  for (const choice of ['server', 'local']) {
    let serverSaved = {
      id: 42,
      session_id: null,
      name: '冲突工程',
      revision: 6,
      created_at: 1000,
      updated_at: 2000,
      document: projectWithDuration('冲突工程', 60),
      history: { canUndo: true, canRedo: false, undoRevision: 5, redoRevision: null, branchRevision: 6 },
    }
    let forceConflict = false

    const originalFetch = globalThis.fetch
    globalThis.fetch = async (input, init = {}) => {
      const url = typeof input === 'string' ? input : input.url
      const method = (init.method ?? 'GET').toUpperCase()
      const json = (body, status = 200) =>
        new Response(JSON.stringify(body), { status, headers: { 'Content-Type': 'application/json' } })

      if (url.endsWith('/v1/editor/projects/42') && method === 'GET') {
        return json(structuredClone(serverSaved))
      }
      if (url.endsWith('/v1/editor/projects/42') && method === 'PUT') {
        const payload = JSON.parse(String(init.body))
        if (forceConflict || payload.revision !== serverSaved.revision) {
          return json({ error: 'conflict' }, 409)
        }
        serverSaved = {
          ...serverSaved,
          name: payload.document.project.name,
          revision: serverSaved.revision + 1,
          updated_at: serverSaved.updated_at + 1000,
          document: structuredClone(payload.document),
          history: {
            canUndo: true,
            canRedo: false,
            undoRevision: serverSaved.revision,
            redoRevision: null,
            branchRevision: serverSaved.revision + 1,
          },
        }
        return json(structuredClone(serverSaved))
      }
      if (url.includes('/v1/editor/projects/42/history')) {
        return json({ revisions: [], nextBefore: null })
      }
      if (url.includes('/v1/editor/projects/42/agent')) {
        return json({ running: null, turns: [], plan: { reviews: [] }, historyCursor: null })
      }
      if (url.includes('/v1/editor/projects/42/shaders')) {
        return json({ revision: 0, definitions: [] })
      }
      if (url.includes('/v1/editor/projects/42/resources') || url.includes('/brand')) {
        return json({ active: [], kits: [], skills: [], templates: [] })
      }
      if (url.includes('/fonts')) {
        return json([])
      }
      if (url.includes('/v1/editor/transcription')) {
        return json({ selected: 'small', models: [], downloads: [] })
      }
      return json([])
    }

    const session = new EditorSession(42, () => true, () => {})
    const releaseStore = activateEditorStore(session.store)
    const releaseCommands = attachCommands(session.run, session.importFiles, session.uploadOne)

    try {
      playback.reset()
      await session.open()
      assert.equal(getPlayback().frames, 60)
      assert.equal(session.store.getSnapshot().snapshot.revision, 6)

      // Remote advances to revision 7 (frames 75) behind this tab's back.
      serverSaved = {
        ...serverSaved,
        revision: 7,
        document: projectWithDuration('冲突工程', 75),
        history: { ...serverSaved.history, branchRevision: 7 },
      }

      // First local edit hits 409 ProjectSaveConflict (local revision becomes 7).
      const firstApplied = await timelineEdit({
        summary: '延长标题 1',
        ops: [{ op: 'update_item', item: 'title-1', set: { duration: 120 } }],
      })
      assert.equal(firstApplied, false)
      assert.equal(session.store.getSnapshot().biliupSaveConflict, true)
      assert.equal(session.store.getSnapshot().biliupDirty, true)
      assert.equal(getPlayback().frames, 120)

      // Three more local edits during conflict push local draft revision up to 10 (frames 210).
      for (const duration of [150, 180, 210]) {
        const ok = await timelineEdit({
          summary: `本地草稿 ${duration}`,
          ops: [{ op: 'update_item', item: 'title-1', set: { duration } }],
        })
        assert.equal(ok, true)
        assert.equal(getPlayback().frames, duration)
      }
      assert.equal(session.store.getSnapshot().snapshot.revision, 10)

      // Review & resolve conflict.
      const review = await session.reviewSave()
      await session.resolveSave(review, choice)

      const expectedResolvedRev = choice === 'server' ? 7 : 8
      const expectedResolvedFrames = choice === 'server' ? 75 : 210
      assert.equal(session.store.getSnapshot().biliupSaveConflict, false)
      assert.equal(session.store.getSnapshot().biliupDirty, false)
      assert.equal(session.store.getSnapshot().snapshot.revision, expectedResolvedRev)
      assert.equal(getPlayback().frames, expectedResolvedFrames)
      assert.equal(getPlayback().end, expectedResolvedFrames)

      // Subsequent edits at revisions <= 10 (8, 9, 10) MUST NOT be dropped by applyFromCall!
      for (const [step, nextDuration] of [[1, 240], [2, 270], [3, 300]]) {
        const ok = await timelineEdit({
          summary: `解决冲突后编辑 ${step}`,
          ops: [{ op: 'update_item', item: 'title-1', set: { duration: nextDuration } }],
        })
        assert.equal(ok, true)
        assert.equal(session.store.getSnapshot().snapshot.revision, expectedResolvedRev + step)
        assert.equal(getPlayback().frames, nextDuration)
        assert.equal(getPlayback().end, nextDuration)
      }
    } finally {
      session.dispose()
      releaseCommands()
      releaseStore()
      globalThis.fetch = originalFetch
    }
  }
})

test('undoHistory and redoHistory roll back motionBlur sub-fields and emit Ajv schema-valid ops', () => {
  const initial = emptyProject('离线撤销测试').project
  let history = createHistory(initial)

  // Step 1: set motionBlur.samples = 4 only.
  history = editHistory(history, {
    actor: 'user',
    summary: '设置采样数',
    ops: [{ op: 'update_project', set: { motionBlur: { samples: 4 } } }],
  })
  assert.deepEqual(history.current.project.motionBlur, { samples: 4 })

  // Step 2: merge on: false and shutter: 180 into motionBlur.
  history = editHistory(history, {
    actor: 'user',
    summary: '关闭运动模糊并调整快门',
    ops: [{ op: 'update_project', set: { motionBlur: { on: false, shutter: 180 } } }],
  })
  assert.deepEqual(history.current.project.motionBlur, { samples: 4, on: false, shutter: 180 })

  // Undo Step 2: on and shutter MUST be completely removed, leaving only { samples: 4 }.
  const afterUndo1 = undoHistory(history)
  assert.equal(afterUndo1.current.revision, 3)
  assert.deepEqual(afterUndo1.current.project.motionBlur, { samples: 4 })
  assert.equal(Object.hasOwn(afterUndo1.current.project.motionBlur, 'on'), false)
  assert.equal(Object.hasOwn(afterUndo1.current.project.motionBlur, 'shutter'), false)
  assertLogSchemaValid(afterUndo1)

  // Undo Step 1: motionBlur MUST be completely removed from project.
  const afterUndo2 = undoHistory(afterUndo1)
  assert.equal(afterUndo2.current.revision, 4)
  assert.equal(afterUndo2.current.project.motionBlur, undefined)
  assert.equal(Object.hasOwn(afterUndo2.current.project, 'motionBlur'), false)
  assertLogSchemaValid(afterUndo2)

  // Redo Step 1 and Step 2: restores exact motionBlur states monotonically.
  const afterRedo1 = redoHistory(afterUndo2)
  assert.equal(afterRedo1.current.revision, 5)
  assert.deepEqual(afterRedo1.current.project.motionBlur, { samples: 4 })
  assertLogSchemaValid(afterRedo1)

  const afterRedo2 = redoHistory(afterRedo1)
  assert.equal(afterRedo2.current.revision, 6)
  assert.deepEqual(afterRedo2.current.project.motionBlur, { samples: 4, on: false, shutter: 180 })
  assertLogSchemaValid(afterRedo2)

  const note = manualEditsNote(afterRedo2.current, 0)
  assert.equal(note.includes('format'), false)
  assert.equal(note.includes('tracks'), false)
})

test('offline undo/redo with media, tracks, items, and locked sections stays schema-compliant and rejects forbidden update_project keys', () => {
  const base = emptyProject('综合时间轴撤销').project
  let history = createHistory(base)

  history = editHistory(history, {
    actor: 'user',
    summary: '导入片段与锁定区段',
    ops: [
      {
        op: 'add_media',
        media: { id: 'vid-1', kind: 'video', name: 'source.mp4', path: 'media/source.mp4', probe: { width: 1920, height: 1080, fps: 30, frames: 300, hasAudio: true } },
      },
      {
        op: 'insert_item',
        track: 'main',
        item: { id: 'clip-1', type: 'clip', media: 'vid-1', in: 0, duration: 90 },
      },
      {
        op: 'update_project',
        set: {
          name: '已添加片段',
          markers: [{ frame: 30, label: '高能点' }],
          sections: [{ id: 'sec-1', start: 0, end: 60, state: 'locked' }],
        },
      },
    ],
  })

  // Verify generated restore ops also replay cleanly through applyEdit on unlocked session.
  const unlockedFrom = { ...history.current.project, sections: undefined }
  const restoreOps = projectRestoreOps(unlockedFrom, base)
  assert.equal(checkEditOpsSchema(restoreOps), true)
  assert.deepEqual(validateOps(restoreOps), [])
  const replayed = applyEdit(createSession(unlockedFrom), { actor: 'user', ops: restoreOps })
  assert.deepEqual(replayed.project, base)

  // Offline undo succeeds even when current draft had a locked section, and log stays Ajv-valid.
  const undone = undoHistory(history)
  assert.deepEqual(undone.current.project, base)
  assertLogSchemaValid(undone)

  const redone = redoHistory(undone)
  assert.equal(redone.current.project.name, '已添加片段')
  assert.equal(redone.current.project.media.length, 1)
  assert.deepEqual(redone.current.project.sections, [{ id: 'sec-1', start: 0, end: 60, state: 'locked' }])
  assertLogSchemaValid(redone)

  // Direct applyEdit rejects forbidden structural keys on update_project.
  for (const badKey of ['format', 'media', 'tracks']) {
    assert.throws(
      () => applyEdit(createSession(base), { actor: 'user', ops: [{ op: 'update_project', set: { [badKey]: base[badKey] } }] }),
      EditError
    )
  }
})
