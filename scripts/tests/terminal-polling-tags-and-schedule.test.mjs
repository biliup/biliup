import assert from 'node:assert/strict'
import { mkdtemp, rm, rmdir } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { after, test } from 'node:test'
import { fileURLToPath, pathToFileURL } from 'node:url'
import { build } from 'esbuild'

const root = fileURLToPath(new URL('../../', import.meta.url))
const directory = await mkdtemp(join(tmpdir(), 'biliup-pr73-test-'))
const bundle = join(directory, 'pr73-helpers.mjs')

after(async () => {
  await rm(bundle, { force: true })
  await rmdir(directory)
})

const ignoreStylesPlugin = {
  name: 'ignore-styles',
  setup(buildApi) {
    buildApi.onLoad({ filter: /\.(s?css)$/ }, () => ({
      contents: 'export default {}',
      loader: 'js',
    }))
  },
}

await build({
  absWorkingDir: root,
  stdin: {
    contents: `
      export {
        expandedTaskFilesPollInterval,
        isUploadSummaryActive,
        isUploadTaskActive,
        uploadQueuePollInterval,
        uploadTaskPollInterval,
      } from './app/ui/upload-queue/UploadTaskList'
      export { isOutputEntryActive, outputsPollInterval } from './app/ui/outputs/Outputs'
      export { automaticProcessingPollInterval } from './app/ui/outputs/AutomaticProcessing'
      export {
        formatTagInput,
        parseTagInput,
        publicationPollInterval,
      } from './app/ui/outputs/PublishOutput'
      export { dtimeProblem, isDisabledDtimeDate } from './app/ui/publish/PublishDrawer'
      export {
        isRenderJobActive,
        renderGpusPollInterval,
        renderJobsPollInterval,
      } from './app/lib/renders'
    `,
    resolveDir: root,
  },
  bundle: true,
  format: 'esm',
  platform: 'node',
  plugins: [ignoreStylesPlugin],
  outfile: bundle,
})

const {
  expandedTaskFilesPollInterval,
  isUploadSummaryActive,
  isUploadTaskActive,
  uploadQueuePollInterval,
  uploadTaskPollInterval,
  isOutputEntryActive,
  outputsPollInterval,
  automaticProcessingPollInterval,
  formatTagInput,
  parseTagInput,
  publicationPollInterval,
  dtimeProblem,
  isDisabledDtimeDate,
  isRenderJobActive,
  renderGpusPollInterval,
  renderJobsPollInterval,
} = await import(pathToFileURL(bundle))

const logViewerBuild = await build({
  absWorkingDir: root,
  stdin: {
    contents: `
      export { default as LogViewer } from './app/ui/runtime/LogViewer'
    `,
    resolveDir: root,
  },
  bundle: true,
  format: 'esm',
  platform: 'node',
  write: false,
  plugins: [
    ignoreStylesPlugin,
    {
      name: 'mock-logviewer-deps',
      setup(buildApi) {
        buildApi.onResolve({ filter: /^swr$/ }, () => ({
          path: 'swr',
          namespace: 'mock-ui',
        }))
        buildApi.onLoad({ filter: /^swr$/, namespace: 'mock-ui' }, () => ({
          contents: `export function mutate() { return Promise.resolve() }`,
          loader: 'js',
        }))
        buildApi.onResolve({ filter: /^@douyinfe\/semi-ui$/ }, () => ({
          path: 'semi-ui',
          namespace: 'mock-ui',
        }))
        buildApi.onLoad({ filter: /^semi-ui$/, namespace: 'mock-ui' }, () => ({
          contents: `
            export function Button(props) { return { type: 'Button', props } }
            export function Spin(props) { return { type: 'Spin', props } }
            export const Typography = { Text: (props) => ({ type: 'Text', props }) }
            export function Tabs(props) { return { type: 'Tabs', props } }
            export function TabPane(props) { return { type: 'TabPane', props } }
            export const Toast = { success() {}, error() {}, warning() {}, info() {} }
          `,
          loader: 'js',
        }))
        buildApi.onResolve({ filter: /^@douyinfe\/semi-icons$/ }, () => ({
          path: 'semi-icons',
          namespace: 'mock-ui',
        }))
        buildApi.onLoad({ filter: /^semi-icons$/, namespace: 'mock-ui' }, () => ({
          contents: `
            export function IconRefresh() { return 'IconRefresh' }
            export function IconClear() { return 'IconClear' }
            export function IconSave() { return 'IconSave' }
          `,
          loader: 'js',
        }))
        buildApi.onResolve({ filter: /^\.\/RuntimeHeader$/ }, () => ({
          path: 'RuntimeHeader',
          namespace: 'mock-ui',
        }))
        buildApi.onLoad({ filter: /^RuntimeHeader$/, namespace: 'mock-ui' }, () => ({
          contents: `export default function RuntimeHeader(props) { return { type: 'RuntimeHeader', props } }`,
          loader: 'js',
        }))
        buildApi.onResolve({ filter: /^@\/app\/lib\/useIsMobile$/ }, () => ({
          path: 'useIsMobile',
          namespace: 'mock-ui',
        }))
        buildApi.onLoad({ filter: /^useIsMobile$/, namespace: 'mock-ui' }, () => ({
          contents: `export function useIsMobile() { return false }`,
          loader: 'js',
        }))
        buildApi.onResolve({ filter: /^react(\/jsx-runtime)?$/ }, (args) => ({
          path: args.path,
          namespace: 'mock-react',
        }))
        buildApi.onLoad({ filter: /^react\/jsx-runtime$/, namespace: 'mock-react' }, () => ({
          contents: `
            export const jsx = (type, props) => ({ type, props })
            export const jsxs = (type, props) => ({ type, props })
            export const Fragment = 'Fragment'
          `,
          loader: 'js',
        }))
        buildApi.onLoad({ filter: /^react$/, namespace: 'mock-react' }, () => ({
          contents: `
            let states = []
            let cursor = 0
            export function __resetStates(initial) {
              states = [...initial]
              cursor = 0
            }
            export function __rewindCursor() {
              cursor = 0
            }
            export function useState(init) {
              const idx = cursor++
              if (!(idx in states)) {
                states[idx] = typeof init === 'function' ? init() : init
              }
              const set = (next) => {
                states[idx] = typeof next === 'function' ? next(states[idx]) : next
              }
              return [states[idx], set]
            }
            export function useEffect() {}
            export function useRef(init) { return { current: init } }
            export default { useState, useEffect, useRef }
          `,
          loader: 'js',
        }))
      },
    },
  ],
})

const logViewerDataUrl = `data:text/javascript;base64,${Buffer.from(logViewerBuild.outputFiles[0].text).toString('base64')}`

const publishOutputBuild = await build({
  absWorkingDir: root,
  stdin: {
    contents: `
      export { __resetHookState, __rerender } from 'react'
      export { PublishOutput } from './app/ui/outputs/PublishOutput'
    `,
    resolveDir: root,
  },
  bundle: true,
  format: 'esm',
  platform: 'node',
  write: false,
  plugins: [
    ignoreStylesPlugin,
    {
      name: 'mock-publish-output-deps',
      setup(buildApi) {
        buildApi.onResolve({ filter: /^swr$/ }, () => ({ path: 'swr', namespace: 'mock-po' }))
        buildApi.onLoad({ filter: /^swr$/, namespace: 'mock-po' }, () => ({
          contents: `
            export default function useSWR(key) {
              if (key === '/v1/upload/streamers') {
                return { data: [{ id: 1, template_name: '默认模板', uploader: 'biliup-rs' }], error: null }
              }
              return { data: undefined, error: null }
            }
            export function mutate() { return Promise.resolve() }
          `,
          loader: 'js',
        }))
        buildApi.onResolve({ filter: /^@douyinfe\/semi-ui$/ }, () => ({
          path: 'semi-ui',
          namespace: 'mock-po',
        }))
        buildApi.onLoad({ filter: /^semi-ui$/, namespace: 'mock-po' }, () => ({
          contents: `export const Toast = { warning() {}, error() {}, success() {}, info() {} }`,
          loader: 'js',
        }))
        buildApi.onResolve({ filter: /^@\/app\/ui\/upload-queue\/UploadTaskList$/ }, () => ({
          path: 'UploadTaskList',
          namespace: 'mock-po',
        }))
        buildApi.onLoad({ filter: /^UploadTaskList$/, namespace: 'mock-po' }, () => ({
          contents: `export function isUploadTaskActive(t) { return ['queued','running','retrying','submitting'].includes(t?.state) }`,
          loader: 'js',
        }))
        buildApi.onResolve({ filter: /^@\/app\/lib\/editor\/i18n$/ }, () => ({
          path: 'i18n',
          namespace: 'mock-po',
        }))
        buildApi.onLoad({ filter: /^i18n$/, namespace: 'mock-po' }, () => ({
          contents: `
            export function editorText(s) { return s }
            export function useEditorLanguage() {}
          `,
          loader: 'js',
        }))
        buildApi.onResolve({ filter: /^@\/app\/lib\/use-streamers$/ }, () => ({
          path: 'use-streamers',
          namespace: 'mock-po',
        }))
        buildApi.onLoad({ filter: /^use-streamers$/, namespace: 'mock-po' }, () => ({
          contents: `export function useTypeTree() { return { typeTree: [], isError: false } }`,
          loader: 'js',
        }))
        buildApi.onResolve({ filter: /^@\/app\/ui\/editor\/controls\/GlobalDialog$/ }, () => ({
          path: 'GlobalDialog',
          namespace: 'mock-po',
        }))
        buildApi.onLoad({ filter: /^GlobalDialog$/, namespace: 'mock-po' }, () => ({
          contents: `export function GlobalDialog(props) { return { type: 'GlobalDialog', props } }`,
          loader: 'js',
        }))
        buildApi.onResolve({ filter: /^\.\/OutputCover$/ }, () => ({
          path: 'OutputCover',
          namespace: 'mock-po',
        }))
        buildApi.onLoad({ filter: /^OutputCover$/, namespace: 'mock-po' }, () => ({
          contents: `export function OutputCover(props) { return { type: 'OutputCover', props } }`,
          loader: 'js',
        }))
        buildApi.onResolve({ filter: /^next\/link$/ }, () => ({ path: 'link', namespace: 'mock-po' }))
        buildApi.onLoad({ filter: /^link$/, namespace: 'mock-po' }, () => ({
          contents: `export default function Link(props) { return { type: 'Link', props } }`,
          loader: 'js',
        }))
        buildApi.onResolve({ filter: /^lucide-react$/ }, () => ({
          path: 'lucide',
          namespace: 'mock-po',
        }))
        buildApi.onLoad({ filter: /^lucide$/, namespace: 'mock-po' }, () => ({
          contents: `export function X() { return 'X' }`,
          loader: 'js',
        }))
        buildApi.onResolve({ filter: /^react(\/jsx-runtime)?$/ }, (args) => ({
          path: args.path,
          namespace: 'mock-po-react',
        }))
        buildApi.onLoad({ filter: /^react\/jsx-runtime$/, namespace: 'mock-po-react' }, () => ({
          contents: `
            export const jsx = (type, props) => ({ type, props })
            export const jsxs = (type, props) => ({ type, props })
            export const Fragment = 'Fragment'
          `,
          loader: 'js',
        }))
        buildApi.onLoad({ filter: /^react$/, namespace: 'mock-po-react' }, () => ({
          contents: `
            let states = []
            let refs = []
            let stateIdx = 0
            let refIdx = 0
            export function __resetHookState(seedStates = []) {
              states = [...seedStates]
              refs = []
              stateIdx = 0
              refIdx = 0
            }
            export function __rerender() {
              stateIdx = 0
              refIdx = 0
            }
            export function useState(init) {
              const i = stateIdx++
              if (!(i in states)) {
                states[i] = typeof init === 'function' ? init() : init
              }
              return [
                states[i],
                (next) => {
                  states[i] = typeof next === 'function' ? next(states[i]) : next
                },
              ]
            }
            export function useRef(init) {
              const i = refIdx++
              if (!(i in refs)) refs[i] = { current: init }
              return refs[i]
            }
            export function useEffect() {}
            export default { useState, useRef, useEffect }
          `,
          loader: 'js',
        }))
      },
    },
  ],
})

const publishOutputUrl = `data:text/javascript;base64,${Buffer.from(publishOutputBuild.outputFiles[0].text).toString('base64')}`

function makeUploadTask(overrides = {}) {
  return {
    id: 'task-1',
    source: 'automatic',
    scheduler_group: 'automatic-pool',
    order: 1,
    queue_position: null,
    title: '测试投稿',
    streamer_name: '主播A',
    session_id: 1,
    template_name: '默认模板',
    state: 'succeeded',
    phase: 'finished',
    processing: null,
    current_file: null,
    bytes_confirmed: 1000,
    total_bytes: 1000,
    speed_bytes_per_sec: 0,
    files_succeeded: 1,
    files_failed: 0,
    retries: 0,
    next_retry_at: null,
    error: null,
    bvid: 'BV1xx411c7mD',
    created_at: 1000,
    updated_at: 2000,
    ...overrides,
  }
}

test('upload queue and expanded task file lists stop 1s polling when empty or in terminal states', () => {
  const idleSummary = {
    uploading: 0,
    working: 0,
    waiting: 0,
    queued: 0,
    attention: 2,
    speed_bytes_per_sec: 0,
  }
  // Empty queue
  assert.equal(uploadQueuePollInterval({ tasks: [], total: 0, summary: idleSummary }), 0)

  // All terminal states (even when summary.attention > 0)
  for (const terminalState of [
    'succeeded',
    'partial',
    'failed',
    'cancelled',
    'interrupted',
    'unknown',
    'paused',
    'skipped',
  ]) {
    const task = makeUploadTask({ state: terminalState })
    assert.equal(isUploadTaskActive(task), false, `expected ${terminalState} to be inactive`)
    assert.equal(uploadTaskPollInterval(task), 0)
    assert.equal(
      expandedTaskFilesPollInterval(true, task, undefined),
      0,
      `expanded ${terminalState} task must not poll`
    )
  }
  assert.equal(
    uploadQueuePollInterval({
      tasks: [makeUploadTask({ state: 'succeeded' }), makeUploadTask({ id: 't2', state: 'failed' })],
      total: 2,
      summary: idleSummary,
    }),
    0
  )

  // Active states continue polling at 1000ms until terminal
  for (const activeState of ['queued', 'running', 'retrying', 'submitting']) {
    const task = makeUploadTask({ state: activeState })
    assert.equal(isUploadTaskActive(task), true)
    assert.equal(uploadTaskPollInterval(task), 1000)
    assert.equal(expandedTaskFilesPollInterval(true, task, undefined), 1000)
    // Collapsed row never polls task details
    assert.equal(expandedTaskFilesPollInterval(false, task, undefined), 0)
  }

  // Active parent row whose fetched detail has already transitioned to succeeded stops polling immediately
  const runningParent = makeUploadTask({ state: 'running' })
  const finishedDetail = makeUploadTask({ state: 'succeeded' })
  assert.equal(expandedTaskFilesPollInterval(true, runningParent, finishedDetail), 0)

  // Summary active counts also keep queue polling active; errors stop polling
  assert.equal(isUploadSummaryActive({ ...idleSummary, uploading: 1 }), true)
  assert.equal(
    uploadQueuePollInterval({ tasks: [], total: 1, summary: { ...idleSummary, uploading: 1 } }),
    1000
  )
  assert.equal(
    uploadQueuePollInterval(
      { tasks: [runningParent], total: 1, summary: { ...idleSummary, uploading: 1 } },
      new Error('network down')
    ),
    0
  )
})

test('outputs, automatic post-processing, publication result, and render hooks stop 1.5-2s polling when idle or terminal', () => {
  const readyClipOutput = {
    id: 1,
    kind: 'clip',
    created_at: 1,
    project_id: null,
    project_name: '场次1',
    project_exists: false,
    retry_id: null,
    publication: { id: 'p1', state: 'succeeded', task_id: 't1', bvid: 'BV1', error: null, updated_at: 1 },
    job: { id: 1, state: 'ready', title: '切片1', file_name: 'a.mp4', duration_ms: 1000, error: null, progress: null },
  }
  const exportingClipOutput = {
    ...readyClipOutput,
    id: 2,
    job: { ...readyClipOutput.job, id: 2, state: 'exporting' },
  }
  const uploadingPubOutput = {
    ...readyClipOutput,
    id: 3,
    publication: { id: 'p2', state: 'uploading', task_id: 't2', bvid: null, error: null, updated_at: 2 },
  }

  assert.equal(outputsPollInterval({ jobs: [], total: 0 }), 0)
  assert.equal(isOutputEntryActive(readyClipOutput), false)
  assert.equal(outputsPollInterval({ jobs: [readyClipOutput], total: 1 }), 0)
  assert.equal(outputsPollInterval({ jobs: [exportingClipOutput], total: 1 }), 1500)
  assert.equal(outputsPollInterval({ jobs: [uploadingPubOutput], total: 1 }), 1500)

  assert.equal(automaticProcessingPollInterval({ tasks: [], total: 0 }), 0)
  assert.equal(
    automaticProcessingPollInterval({
      tasks: [{ task_id: 't1', upload_task: true, title: 'x', streamer_name: null, session_id: 1, step: { state: 'ready' } }],
      total: 1,
    }),
    0
  )
  assert.equal(
    automaticProcessingPollInterval({
      tasks: [{ task_id: 't1', upload_task: true, title: 'x', streamer_name: null, session_id: 1, step: { state: 'running' } }],
      total: 1,
    }),
    1500
  )

  assert.equal(publicationPollInterval(undefined, { state: 'uploading' }), 1500)
  assert.equal(publicationPollInterval(makeUploadTask({ state: 'submitting' }), { state: 'uploading' }), 1500)
  assert.equal(publicationPollInterval(makeUploadTask({ state: 'succeeded' }), { state: 'uploading' }), 0)
  assert.equal(publicationPollInterval(makeUploadTask({ state: 'failed' }), { state: 'uploading' }), 0)

  assert.equal(isRenderJobActive({ state: 'ready' }), false)
  assert.equal(isRenderJobActive({ state: 'running' }), true)
  assert.equal(renderJobsPollInterval({ jobs: [] }), 0)
  assert.equal(renderJobsPollInterval({ jobs: [{ state: 'ready' }, { state: 'failed' }] }), 0)
  assert.equal(renderJobsPollInterval({ jobs: [{ state: 'queued' }] }), 2000)

  assert.equal(renderGpusPollInterval({ devices: [], sampled_at: 1 }), 0)
  assert.equal(renderGpusPollInterval({ devices: [{ id: 'gpu0' }], sampled_at: 1 }), 2000)
  assert.equal(renderGpusPollInterval({ devices: [{ id: 'gpu0' }], sampled_at: 1 }, new Error('500')), 0)
})

test('LogViewer mounts and renders only the active tab log tree instead of duplicating 2,000-line DOM trees', async () => {
  const { LogViewer } = await import(logViewerDataUrl)
  const twoThousandLogs = Array.from({ length: 2000 }, (_, i) => `2026-12-19 line-${i}`)

  function collectNodes(node, predicate, acc = []) {
    if (!node) return acc
    if (Array.isArray(node)) {
      for (const item of node) collectNodes(item, predicate, acc)
      return acc
    }
    if (typeof node === 'object') {
      const evaluated = typeof node.type === 'function' ? node.type(node.props ?? {}) : node
      if (predicate(evaluated)) acc.push(evaluated)
      if (evaluated?.props?.children !== undefined) {
        collectNodes(evaluated.props.children, predicate, acc)
      }
    }
    return acc
  }

  const tree = LogViewer()
  const tabsNodes = collectNodes(tree, (n) => n?.type === 'Tabs' || n?.props?.keepDOM !== undefined)
  assert.equal(tabsNodes.length, 1)
  assert.equal(tabsNodes[0].props.keepDOM, false)

  const panes = collectNodes(tabsNodes[0], (n) => n?.props?.itemKey !== undefined)
  assert.equal(panes.length, 2)
  const dsPane = panes.find((p) => p.props.itemKey === 'ds_update')
  const dlPane = panes.find((p) => p.props.itemKey === 'download')

  // Default activeTab === 'ds_update': dsPane mounts LogContent, dlPane has null children
  assert.notEqual(dsPane.props.children, null)
  assert.equal(dlPane.props.children, null)

  // Verify LogContent itself renders the 2000 lines only once when active
  const renderedActive = dsPane.props.children.type({ logs: twoThousandLogs, isLoading: false })
  assert.equal(renderedActive.props.children.length, 2000)
})

test('PublishOutput tag input handles ASCII and Chinese commas, IME composition, and blur without emitting empty tags', async () => {
  assert.deepEqual(parseTagInput(''), [])
  assert.deepEqual(parseTagInput(' , ， ,  '), [])
  assert.deepEqual(parseTagInput('游戏,'), ['游戏'])
  assert.deepEqual(parseTagInput('游戏，'), ['游戏'])
  assert.deepEqual(parseTagInput(' 游戏 ， 实况 , 录播 , 游戏 ，'), ['游戏', '实况', '录播'])
  assert.equal(formatTagInput([' 游戏 ', '', '实况', '游戏']), '游戏, 实况')

  const { PublishOutput, __resetHookState, __rerender } = await import(publishOutputUrl)

  const entry = {
    id: 1,
    kind: 'editor',
    created_at: 1,
    project_id: 1,
    project_name: '工程1',
    project_exists: true,
    retry_id: null,
    publication: null,
    job: { id: 1, phase: 'done', output: 'out.mp4', progress: 1, seconds: 10 },
  }
  const initialPreview = {
    draft: 'draft-token',
    expires_at: 999999,
    file_name: 'out.mp4',
    duration_ms: 10000,
    template_name: '默认模板',
    problem: null,
    cover_error: null,
    previous: null,
    cover: null,
    studio: {
      title: '标题',
      desc: '简介',
      tags: ['初始标签'],
      tid: 17,
      tid_v2: null,
      copyright: 1,
      source: '',
      dtime: null,
      dynamic: '',
      only_self: false,
    },
  }

  // Seed PublishOutput's useState slots:
  // [0] template, [1] fields, [2] preview, [3] reviewed, [4] confirmed, [5] busy,
  // [6] error, [7] submitted, [8] coverChoice, [9] cover, [10] loadedCover, [11] tagDraft
  __resetHookState([1, {}, initialPreview, false, false, false, '', undefined, { source: 'template' }, null, undefined, null])

  function findTagInput(node) {
    if (!node) return null
    if (Array.isArray(node)) {
      for (const child of node) {
        const found = findTagInput(child)
        if (found) return found
      }
      return null
    }
    if (typeof node === 'object') {
      if (node.type === 'input' && typeof node.props?.onCompositionStart === 'function') {
        return node
      }
      return findTagInput(node.props?.children)
    }
    return null
  }

  let tree = PublishOutput({ entry, onClose: () => {}, onSubmitted: () => {} })
  let input = findTagInput(tree)
  assert.ok(input, 'expected controlled tag input element')
  assert.equal(input.props.value, '初始标签')

  // 1. Typing Chinese comma `，` must NOT be swallowed in controlled value and must NOT create "" tag
  input.props.onChange({ target: { value: '游戏，' } })
  __rerender()
  tree = PublishOutput({ entry, onClose: () => {}, onSubmitted: () => {} })
  input = findTagInput(tree)
  assert.equal(input.props.value, '游戏，')

  // 2. IME composition preserves intermediate raw text and commits clean tags on compositionEnd
  input.props.onCompositionStart()
  input.props.onChange({ target: { value: '游戏，shi kuang' } })
  __rerender()
  tree = PublishOutput({ entry, onClose: () => {}, onSubmitted: () => {} })
  input = findTagInput(tree)
  assert.equal(input.props.value, '游戏，shi kuang')

  input.props.onCompositionEnd({ currentTarget: { value: '游戏，实况 ， ' } })
  input.props.onBlur({ currentTarget: { value: '游戏，实况 ， ' } })
  __rerender()
  tree = PublishOutput({ entry, onClose: () => {}, onSubmitted: () => {} })
  input = findTagInput(tree)
  assert.equal(input.props.value, '游戏, 实况')
})

test('PublishDrawer dtimeProblem validates +4h lower bound dynamically against current time rather than stale openedAt', () => {
  const openedAt = Date.UTC(2026, 11, 19, 12, 0, 0)
  // User selects +4h 1m after opening drawer
  const borderlineTarget = new Date(openedAt + 4 * 3_600_000 + 60_000)
  const form = { dtimeMode: 'at', dtimeAt: borderlineTarget }

  // Valid at T0 (openedAt)
  assert.equal(dtimeProblem(form, openedAt), null)

  // 2 minutes later (user spent 2 minutes picking frame cover): MUST fail +4h validation!
  const twoMinutesLater = openedAt + 2 * 60_000
  assert.equal(dtimeProblem(form, twoMinutesLater), '定时发布要在 4 小时之后')

  // Default `now` uses live Date.now()
  const validLiveTarget = new Date(Date.now() + 4 * 3_600_000 + 5 * 60_000)
  const expiredLiveTarget = new Date(Date.now() + 4 * 3_600_000 - 5_000)
  assert.equal(dtimeProblem({ dtimeMode: 'at', dtimeAt: validLiveTarget }), null)
  assert.equal(
    dtimeProblem({ dtimeMode: 'at', dtimeAt: expiredLiveTarget }),
    '定时发布要在 4 小时之后'
  )

  // Missing date, >15 days, and non-'at' modes
  assert.equal(dtimeProblem({ dtimeMode: 'at', dtimeAt: null }, openedAt), '选一个定时发布的时间')
  assert.equal(
    dtimeProblem({ dtimeMode: 'at', dtimeAt: new Date(openedAt + 16 * 86_400_000) }, openedAt),
    '定时发布最多在 15 天之内'
  )
  assert.equal(dtimeProblem({ dtimeMode: 'now', dtimeAt: expiredLiveTarget }, twoMinutesLater), null)
  assert.equal(dtimeProblem({ dtimeMode: 'template', dtimeAt: null }, twoMinutesLater), null)

  assert.equal(isDisabledDtimeDate(new Date(twoMinutesLater - 2 * 86_400_000), twoMinutesLater), true)
  assert.equal(isDisabledDtimeDate(new Date(twoMinutesLater + 5 * 3_600_000), twoMinutesLater), false)
})
