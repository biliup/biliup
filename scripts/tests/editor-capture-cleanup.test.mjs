import assert from 'node:assert/strict'
import { mkdtemp, rm } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { after, beforeEach, test } from 'node:test'
import { fileURLToPath, pathToFileURL } from 'node:url'
import { build } from 'esbuild'

const root = fileURLToPath(new URL('../../', import.meta.url))
const directory = await mkdtemp(join(tmpdir(), 'biliup-capture-cleanup-'))
const workspaceBundle = join(directory, 'editor-workspace.mjs')

after(async () => {
  await rm(directory, { recursive: true, force: true })
})

const workspaceStubPlugin = {
  name: 'workspace-stubs',
  setup(b) {
    const isWorkspace = (importer) => importer.replace(/\\/g, '/').endsWith('/app/ui/editor/EditorWorkspace.tsx')
    const stubs = new Map([
      ['workspace-react', `
        import * as RealReact from 'react'
        let currentHookList = null
        export function __runWorkspace(fn, props) {
          const hooks = { layoutEffects: [], effects: [], refs: [] }
          currentHookList = hooks
          fn(props)
          currentHookList = null
          return hooks
        }
        export const createContext = RealReact.createContext
        export const useContext = RealReact.useContext
        export const useSyncExternalStore = (_sub, get) => get()
        export const useRef = (init) => { const r = { current: init }; currentHookList?.refs.push(r); return r }
        export const useState = (init) => [typeof init === 'function' ? init() : init, () => {}]
        export const useLayoutEffect = (cb, deps) => { currentHookList?.layoutEffects.push({ cb, deps }) }
        export const useEffect = (cb, deps) => { currentHookList?.effects.push({ cb, deps }) }
      `],
      ['use-me', `export const useMe = () => ({ can: () => true })`],
      ['i18n', `export const editorText = (s) => s; export const useEditorLanguage = () => 'zh-CN'`],
      ['editor-view', `export const Editor = () => null`],
      ['save-recovery', `export const SaveRecovery = () => null`],
      ['scrollbars', `export const installScrollbars = () => () => {}`],
      ['settings', `export const Settings = () => null`],
      ['shortcuts', `export const ShortcutsSheet = () => null`],
      ['leave', `export const installLeave = () => () => {}; export const LeaveDialog = () => null`],
      ['fonts', `export const loadFonts = async () => {}; export const syncKitFonts = async () => []`],
      ['css', `export default { workspace: 'workspace' }`],
    ])
    b.onResolve({ filter: /.*/ }, (args) => {
      if (args.path === '__workspace_react__') return { path: 'workspace-react', namespace: 'stub' }
      if (!isWorkspace(args.importer)) return undefined
      if (args.path === 'react') return { path: 'workspace-react', namespace: 'stub' }
      if (args.path === '@/app/lib/use-me') return { path: 'use-me', namespace: 'stub' }
      if (args.path === '@/app/lib/editor/i18n') return { path: 'i18n', namespace: 'stub' }
      if (args.path === './workspace/Editor') return { path: 'editor-view', namespace: 'stub' }
      if (args.path === './workspace/SaveRecovery') return { path: 'save-recovery', namespace: 'stub' }
      if (args.path === './workspace/scrollbars') return { path: 'scrollbars', namespace: 'stub' }
      if (args.path === './settings/Settings') return { path: 'settings', namespace: 'stub' }
      if (args.path === './settings/Shortcuts') return { path: 'shortcuts', namespace: 'stub' }
      if (args.path === '@/app/lib/editor/state/leave') return { path: 'leave', namespace: 'stub' }
      if (args.path === './preview/fonts') return { path: 'fonts', namespace: 'stub' }
      if (args.path === './workspace.module.css') return { path: 'css', namespace: 'stub' }
      return undefined
    })
    b.onLoad({ filter: /.*/, namespace: 'stub' }, (args) => ({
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
      export { __runWorkspace } from '__workspace_react__'
      export { default as EditorWorkspace } from './app/ui/editor/EditorWorkspace'
      export { createEditorStore, activateEditorStore, currentEditorStore } from './app/lib/editor/state/store/core'
      export { startTake, cancelTake, cancelTakeFor } from './app/ui/editor/capture/recorder/take'
      export * as takeModule from './app/ui/editor/capture/recorder/take'
      export { watchMeter, closeMonitor, openPreview, closePreview } from './app/ui/editor/capture/recorder/devices'
      export { getRecorder } from './app/ui/editor/capture/recorder/state'
      export { liveOutputs, muteOutput } from './app/ui/editor/audio/mix/elements'
      export * as audioElements from './app/ui/editor/audio/mix/elements'
    `,
    resolveDir: root,
  },
  bundle: true,
  format: 'esm',
  platform: 'node',
  plugins: [workspaceStubPlugin],
  outfile: workspaceBundle,
})

const mod = await import(pathToFileURL(workspaceBundle))

function installBrowserMocks() {
  const tracks = []
  const recorders = []
  const audioContexts = []
  const rafScheduled = new Map()
  const rafCancelled = []
  let nextRafId = 1
  let userMediaCalls = 0
  let displayMediaCalls = 0

  class MockTrack extends EventTarget {
    constructor(kind, label) {
      super()
      this.kind = kind
      this.label = label
      this.readyState = 'live'
      this.stopped = false
      tracks.push(this)
    }
    stop() {
      this.stopped = true
      this.readyState = 'ended'
    }
  }

  class MockMediaStream {
    constructor(inputTracks = []) {
      this._tracks = [...inputTracks]
    }
    getTracks() {
      return [...this._tracks]
    }
    getVideoTracks() {
      return this._tracks.filter((t) => t.kind === 'video')
    }
    getAudioTracks() {
      return this._tracks.filter((t) => t.kind === 'audio')
    }
  }

  class MockMediaRecorder {
    static isTypeSupported() {
      return true
    }
    constructor(stream, options = {}) {
      this.stream = stream
      this.mimeType = options.mimeType ?? 'video/webm'
      this.state = 'inactive'
      this.ondataavailable = null
      this.onstart = null
      this.onstop = null
      this.onerror = null
      this.stopCalls = 0
      recorders.push(this)
    }
    start() {
      this.state = 'recording'
      this.onstart?.({ timeStamp: performance.now() })
    }
    emitChunk(bytes = 2048) {
      this.ondataavailable?.({ data: new Blob([new Uint8Array(bytes)], { type: this.mimeType }) })
    }
    pause() {
      this.state = 'paused'
    }
    resume() {
      this.state = 'recording'
    }
    stop() {
      this.stopCalls++
      this.state = 'inactive'
      // Simulate browsers firing final dataavailable/stop asynchronously in a later task:
      // workspace teardown must clean up synchronously without waiting for this task!
      setTimeout(() => {
        this.ondataavailable?.({ data: new Blob([new Uint8Array(512)], { type: this.mimeType }) })
        this.onstop?.()
      }, 20)
    }
  }

  class MockAudioContext {
    constructor() {
      this.closed = false
      audioContexts.push(this)
    }
    createAnalyser() {
      return {
        fftSize: 1024,
        getFloatTimeDomainData(buf) {
          buf.fill(0.25)
        },
      }
    }
    createMediaStreamSource() {
      return { connect() {} }
    }
    async resume() {}
    async close() {
      this.closed = true
    }
  }

  globalThis.MediaStream = MockMediaStream
  globalThis.MediaRecorder = MockMediaRecorder
  globalThis.AudioContext = MockAudioContext
  globalThis.requestAnimationFrame = (cb) => {
    const id = nextRafId++
    rafScheduled.set(id, cb)
    return id
  }
  globalThis.cancelAnimationFrame = (id) => {
    rafCancelled.push(id)
    rafScheduled.delete(id)
  }
  const winTarget = new EventTarget()
  globalThis.window = Object.assign(winTarget, {
    location: { href: 'http://localhost:19159/workbench' },
  })
  globalThis.document = Object.assign(new EventTarget(), {
    hidden: false,
    documentElement: { style: { setProperty() {} } },
  })
  Object.defineProperty(globalThis, 'navigator', {
    configurable: true,
    value: {
      mediaDevices: {
        async enumerateDevices() {
          return [
            { kind: 'audioinput', deviceId: 'mic-1', label: 'Studio Mic' },
            { kind: 'videoinput', deviceId: 'cam-1', label: 'Webcam HD' },
          ]
        },
        async getUserMedia(constraints) {
          userMediaCalls++
          const items = []
          if (constraints?.video) items.push(new MockTrack('video', 'Webcam HD'))
          if (constraints?.audio) items.push(new MockTrack('audio', 'Studio Mic'))
          return new MockMediaStream(items)
        },
        async getDisplayMedia(constraints) {
          displayMediaCalls++
          const items = [new MockTrack('video', 'Entire Screen')]
          if (constraints?.audio) items.push(new MockTrack('audio', 'System Audio'))
          return new MockMediaStream(items)
        },
      },
    },
  })

  return {
    tracks,
    recorders,
    audioContexts,
    rafScheduled,
    rafCancelled,
    counts: () => ({ userMediaCalls, displayMediaCalls }),
    makeStream: (...kinds) => new MockMediaStream(kinds.map((k, i) => new MockTrack(k, `${k}-${i}`))),
  }
}

function makeReadyStore(dir = 'project-alpha') {
  const store = mod.createEditorStore()
  store.set({
    connection: 'connected',
    biliupCanEdit: true,
    snapshot: {
      dir,
      revision: 1,
      project: {
        version: 1,
        name: dir,
        canvas: { width: 1920, height: 1080, fps: 30 },
        media: [],
        tracks: [{ id: 'main', name: 'Main', type: 'video', role: 'main', items: [] }],
      },
    },
  })
  return store
}

let env
beforeEach(() => {
  env = installBrowserMocks()
  mod.cancelTakeFor()
  mod.liveOutputs.clear()
})

test('EditorWorkspace unmount aborts active manual voiceover take, stops tracks, cancels rAF, restores muteOutput(false), and allows next recording', async () => {
  const store1 = makeReadyStore('project-1')
  const session1 = {
    id: 1,
    store: store1,
    open: async () => {},
    run: async () => {},
    importFiles: async () => {},
    uploadOne: async () => {},
    hasPendingWork: () => false,
    dispose: () => {},
  }

  const gainNode = { gain: { value: 1 } }
  mod.liveOutputs.add(gainNode)

  // Mount EditorWorkspace (executes EditorWorkspace's real useLayoutEffect setup)
  const hooks = mod.__runWorkspace(mod.EditorWorkspace, {
    projectId: 1,
    active: true,
    ownedSession: session1,
    onClose: () => {},
  })
  hooks.refs[0].current = { isConnected: true }
  const cleanups = hooks.layoutEffects.map((e) => e.cb()).filter(Boolean)

  // Start a manual voiceover take that plays & mutes the timeline
  await mod.startTake({ mode: 'voiceover', mic: 'mic-1', playTimeline: true, muteTimeline: true })

  const activeTake = mod.takeModule.running
  assert.ok(activeTake, 'manual voiceover take should be running')
  assert.equal(mod.getRecorder().phase, 'recording')
  assert.equal(mod.audioElements.outputMuted, true, 'timeline output should be muted during voiceover')
  assert.equal(gainNode.gain.value, 0, 'live audio output gain should be 0 while muted')

  // Push buffered chunks and verify meter rAF & AudioContext are running (with owned === false)
  assert.equal(env.recorders.length, 1)
  env.recorders[0].emitChunk(4096)
  env.recorders[0].emitChunk(4096)
  assert.equal(activeTake.chunks.length, 2)
  assert.equal(env.audioContexts.length, 1)
  assert.equal(env.audioContexts[0].closed, false)
  assert.ok(env.rafScheduled.size >= 1, '60fps meter rAF loop should be scheduled')
  const activeRafIds = [...env.rafScheduled.keys()]
  assert.ok(env.tracks.length >= 1 && env.tracks.every((t) => !t.stopped))

  // Unmount EditorWorkspace!
  for (const cleanup of cleanups.reverse()) cleanup()

  // Immediately (synchronously on unmount):
  assert.equal(mod.takeModule.running, undefined, 'running take must be cleared immediately')
  assert.equal(mod.getRecorder().phase, 'idle', 'recorder phase must return to idle')
  assert.equal(activeTake.chunks.length, 0, 'buffered Blob chunks must be discarded')
  assert.equal(env.recorders[0].stopCalls, 1, 'MediaRecorder.stop() must be called')
  assert.ok(env.tracks.every((t) => t.stopped && t.readyState === 'ended'), 'all live MediaStreamTracks must be stopped even when owned === false')
  assert.equal(env.rafScheduled.size, 0, 'meter requestAnimationFrame loop must be cancelled')
  assert.ok(activeRafIds.every((id) => env.rafCancelled.includes(id)), 'cancelAnimationFrame must be called for scheduled rAFs')
  assert.equal(env.audioContexts[0].closed, true, 'meter AudioContext must be closed')
  assert.equal(mod.audioElements.outputMuted, false, 'global outputMuted must be restored to false')
  assert.equal(gainNode.gain.value, 1, 'live output gain must be restored to 1')

  // Even after MediaRecorder's delayed async ondataavailable/onstop timer fires, chunks stay empty
  await new Promise((r) => setTimeout(r, 35))
  assert.equal(activeTake.chunks.length, 0)

  // Mount a second workspace / project and verify a subsequent recording succeeds without "Another recording is running."
  const store2 = makeReadyStore('project-2')
  const session2 = { ...session1, id: 2, store: store2 }
  const hooks2 = mod.__runWorkspace(mod.EditorWorkspace, {
    projectId: 2,
    active: true,
    ownedSession: session2,
    onClose: () => {},
  })
  hooks2.refs[0].current = { isConnected: true }
  const cleanups2 = hooks2.layoutEffects.map((e) => e.cb()).filter(Boolean)

  await mod.startTake({ mode: 'screen', place: true })
  assert.ok(mod.takeModule.running, 'subsequent recording in new project must start cleanly')
  assert.equal(mod.getRecorder().phase, 'recording')
  assert.notEqual(mod.getRecorder().message?.text, 'Another recording is running.')

  for (const cleanup of cleanups2.reverse()) cleanup()
  assert.equal(mod.takeModule.running, undefined)
})

test('multi-source screen/camera/mic/system recording cleans up all streams, chunks, preview, and unowned meter on project switch', async () => {
  const store = makeReadyStore('project-a')
  const releaseStore = mod.activateEditorStore(store)

  await mod.openPreview('cam-1', '1080p')
  await mod.startTake({
    mode: 'multi',
    parts: ['screen', 'camera', 'voiceover', 'system'],
    camera: 'cam-1',
    mic: 'mic-1',
    resolution: '1080p',
    layout: 'br',
  })

  const take = mod.takeModule.running
  assert.ok(take, 'multi-source take should be active')
  assert.equal(mod.getRecorder().phase, 'recording')
  assert.equal(take.parts.length, 4)
  for (const part of take.parts) part.recorder.emitChunk(1024)
  const partRefs = [...take.parts]
  const userMediaBeforeSwitch = env.counts().userMediaCalls

  // Switch projects in place by updating snapshot.dir on the store
  store.set({
    ...store.getSnapshot(),
    snapshot: {
      ...store.getSnapshot().snapshot,
      dir: 'project-b',
    },
  })

  assert.equal(mod.takeModule.running, undefined, 'project switch must abort running take')
  assert.equal(mod.getRecorder().phase, 'idle')
  assert.equal(mod.getRecorder().preview, undefined, 'camera preview state must be cleared')
  assert.equal(mod.getRecorder().screenLive, undefined, 'screenLive stream must be cleared')
  assert.equal(env.counts().userMediaCalls, userMediaBeforeSwitch, 'camera preview must not reopen during teardown')
  assert.ok(partRefs.every((p) => p.chunks.length === 0), 'all multi-source Blob chunk buffers must be cleared')
  assert.ok(env.tracks.every((t) => t.stopped), 'every screen/camera/mic/system MediaStreamTrack must be stopped')
  assert.equal(env.rafScheduled.size, 0, 'meter rAF must be cancelled')
  assert.ok(env.audioContexts.every((ctx) => ctx.closed), 'AudioContext must be closed')
  assert.equal(mod.audioElements.outputMuted, false)

  releaseStore()
})

test('closeMonitor(false, true) stops tracks even when watchMeter was created with owned === false', () => {
  const stream = env.makeStream('audio')
  mod.watchMeter(stream, false)
  assert.equal(env.rafScheduled.size, 1)
  assert.equal(env.audioContexts.length, 1)

  // Tab switch previewOnly close preserves unowned recording meter
  mod.closeMonitor(true)
  assert.equal(env.rafScheduled.size, 1)
  assert.equal(stream.getTracks()[0].stopped, false)

  // Forced workspace teardown stops unowned stream tracks, cancels rAF, and closes AudioContext
  mod.closeMonitor(false, true)
  assert.equal(env.rafScheduled.size, 0)
  assert.equal(stream.getTracks()[0].stopped, true)
  assert.equal(env.audioContexts[0].closed, true)
})

test('EditorWorkspace active=false transition aborts active manual recording and restores audio output', async () => {
  const store = makeReadyStore('project-inactive')
  const session = {
    id: 9,
    store,
    open: async () => {},
    run: async () => {},
    importFiles: async () => {},
    uploadOne: async () => {},
    hasPendingWork: () => false,
    dispose: () => {},
  }
  const releaseStore = mod.activateEditorStore(store)
  await mod.startTake({ mode: 'system', playTimeline: true, muteTimeline: true })
  assert.ok(mod.takeModule.running)
  assert.equal(mod.audioElements.outputMuted, true)

  // Render EditorWorkspace with active=false and session already set in useState
  const hooks = mod.__runWorkspace(mod.EditorWorkspace, {
    projectId: 9,
    active: false,
    ownedSession: session,
    onClose: () => {},
  })
  // Execute the [active, session] effect with session populated by passing session via layout setup first
  hooks.refs[0].current = { isConnected: true }
  const layoutCleanups = hooks.layoutEffects.map((e) => e.cb()).filter(Boolean)
  // Re-start take then run unmount/deactivation
  await mod.startTake({ mode: 'system', playTimeline: true, muteTimeline: true })
  assert.ok(mod.takeModule.running)
  for (const c of layoutCleanups.reverse()) c()

  assert.equal(mod.takeModule.running, undefined)
  assert.equal(mod.audioElements.outputMuted, false)
  assert.ok(env.tracks.every((t) => t.stopped))
  releaseStore()
})
