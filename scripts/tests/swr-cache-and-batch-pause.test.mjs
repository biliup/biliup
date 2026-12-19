import assert from 'node:assert/strict'
import { mkdtemp, rm, rmdir } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { after, test } from 'node:test'
import { fileURLToPath, pathToFileURL } from 'node:url'
import { build } from 'esbuild'

const root = fileURLToPath(new URL('../../', import.meta.url))
const directory = await mkdtemp(join(tmpdir(), 'biliup-pr72-test-'))
const bundle = join(directory, 'pr72-helpers.mjs')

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
      export { isStreamerCacheKey, revalidateStreamers } from './app/lib/markers'
      export {
        executeDesiredPauseChanges,
        selectToggleTargets,
      } from './app/ui/StreamerActions/PauseButton'
      export {
        AUTO_NODE,
        UNASSIGNED_NODE,
        buildTargetNodeOptions,
        draftRoomSpecFromFormValues,
        nodeEligibilityIssue,
        targetNodeIssue,
      } from './app/(app)/nodes/TargetNodeField'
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
  isStreamerCacheKey,
  revalidateStreamers,
  executeDesiredPauseChanges,
  selectToggleTargets,
  AUTO_NODE,
  UNASSIGNED_NODE,
  buildTargetNodeOptions,
  draftRoomSpecFromFormValues,
  nodeEligibilityIssue,
  targetNodeIssue,
} = await import(pathToFileURL(bundle))

const mockedSwr = await build({
  absWorkingDir: root,
  stdin: {
    contents: `
      export * from 'swr'
      export { __setMutationState } from 'swr/mutation'
      export { PauseButton } from './app/ui/StreamerActions/PauseButton'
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
      name: 'mock-swr-bundle',
      setup(buildApi) {
        buildApi.onResolve({ filter: /^swr(\/mutation)?$/ }, (args) => ({
          path: args.path,
          namespace: 'mock-swr',
        }))
        buildApi.onLoad({ filter: /^swr$/, namespace: 'mock-swr' }, () => ({
          contents: `
            let currentMutate = async () => []
            export function __setMutate(fn) { currentMutate = fn }
            export function mutate(...args) { return currentMutate(...args) }
            export function useSWRConfig() { return { mutate: currentMutate } }
          `,
          loader: 'js',
        }))
        buildApi.onLoad({ filter: /^swr\/mutation$/, namespace: 'mock-swr' }, () => ({
          contents: `
            let mutationState = { trigger: async () => {}, isMutating: false }
            export function __setMutationState(next) { mutationState = next }
            export default function useSWRMutation() { return mutationState }
          `,
          loader: 'js',
        }))
        buildApi.onResolve({ filter: /^@douyinfe\/semi-ui$/ }, () => ({
          path: 'semi-ui',
          namespace: 'mock-semi',
        }))
        buildApi.onLoad({ filter: /^semi-ui$/, namespace: 'mock-semi' }, () => ({
          contents: `
            export const Toast = { warning() {}, error() {}, success() {}, info() {} }
            export function Button(props) { return { type: 'Button', props } }
          `,
          loader: 'js',
        }))
        buildApi.onResolve({ filter: /^@douyinfe\/semi-icons$/ }, () => ({
          path: 'semi-icons',
          namespace: 'mock-semi',
        }))
        buildApi.onLoad({ filter: /^semi-icons$/, namespace: 'mock-semi' }, () => ({
          contents: `
            export function IconPause() { return 'IconPause' }
            export function IconPlay() { return 'IconPlay' }
          `,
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
            const React = {
              useRef: (init) => ({ current: init }),
              forwardRef: (fn) => fn,
              createElement: (type, props, ...children) => ({ type, props: { ...props, children } }),
            }
            export default React
            export const useRef = React.useRef
            export const forwardRef = React.forwardRef
          `,
          loader: 'js',
        }))
      },
    },
  ],
})

const pauseBtnModuleUrl = `data:text/javascript;base64,${Buffer.from(mockedSwr.outputFiles[0].text).toString('base64')}`
const { PauseButton, __setMutate, __setMutationState } = await import(pauseBtnModuleUrl)

function makeNode(overrides = {}) {
  return {
    id: 1,
    name: 'node-alpha',
    endpoint_id: 'ep-1',
    labels: ['电信'],
    allow_hooks: false,
    trust_room_settings: true,
    created_at: 1,
    last_seen_at: 1,
    version: '1.3.8',
    online: true,
    connected_at: 1,
    path: 'direct',
    summary: null,
    interval_ms: 10000,
    samples: [],
    proto: 3,
    tools: null,
    assigned_rooms: 0,
    accounts: [{ mid: 10086, uname: 'up-main' }],
    synced: true,
    config: { has_override: false, effective_revision: 1, applied_revision: 1 },
    removing: false,
    local: false,
    ...overrides,
  }
}

test('isStreamerCacheKey and revalidateStreamers cover /v1/streamers, /v1/overview, and paginated /v1/streamers/page* keys', async () => {
  assert.equal(isStreamerCacheKey('/v1/streamers'), true)
  assert.equal(isStreamerCacheKey('/v1/overview'), true)
  assert.equal(isStreamerCacheKey('/v1/streamers/page'), true)
  assert.equal(isStreamerCacheKey('/v1/streamers/page?page=1&page_size=24&search='), true)
  assert.equal(isStreamerCacheKey('/v1/streamers/page?page=2&platform=%E5%93%94%E5%93%A9%E5%93%94%E5%93%A9'), true)

  assert.equal(isStreamerCacheKey('/v1/streamers/7/pause'), false)
  assert.equal(isStreamerCacheKey('/v1/streamers/7/live'), false)
  assert.equal(isStreamerCacheKey('/v1/sessions/12/markers'), false)
  assert.equal(isStreamerCacheKey('/v1/me'), false)
  assert.equal(isStreamerCacheKey(undefined), false)

  const cachedKeys = [
    '/v1/overview',
    '/v1/streamers',
    '/v1/streamers/page?page=1&page_size=24&search=',
    '/v1/streamers/9/pause',
    '/v1/me',
  ]
  const invalidated = []
  await revalidateStreamers(async (matcher) => {
    for (const key of cachedKeys) {
      if (matcher(key)) invalidated.push(key)
    }
    return []
  })
  assert.deepEqual(invalidated, [
    '/v1/overview',
    '/v1/streamers',
    '/v1/streamers/page?page=1&page_size=24&search=',
  ])
})

test('PauseButton binds loading/disabled to isMutating, prevents double-click races, and invalidates all streamer cache keys', async () => {
  const streamer = { id: 42, url: 'https://live.bilibili.com/1', remark: '测试主播', filename: '' }

  let triggerCalls = 0
  let invalidatedKeys = []
  __setMutate(async (matcher) => {
    for (const key of ['/v1/overview', '/v1/streamers', '/v1/streamers/page?page=1', '/v1/me']) {
      if (typeof matcher === 'function' ? matcher(key) : matcher === key) {
        invalidatedKeys.push(key)
      }
    }
    return []
  })

  // While mutating: loading & disabled must be true and clicks must be ignored
  __setMutationState({
    isMutating: true,
    trigger: async () => {
      triggerCalls += 1
    },
  })
  const busyRendered = PauseButton({ streamer })
  assert.equal(busyRendered.props.loading, true)
  assert.equal(busyRendered.props.disabled, true)
  await busyRendered.props.onClick()
  assert.equal(triggerCalls, 0)

  // Idle state: synchronous inFlightRef blocks second rapid click before React re-renders
  let releaseTrigger
  __setMutationState({
    isMutating: false,
    trigger: () =>
      new Promise((resolve) => {
        triggerCalls += 1
        releaseTrigger = resolve
      }),
  })
  let succeeded = 0
  const idleRendered = PauseButton({
    streamer,
    onSuccess: () => {
      succeeded += 1
    },
  })
  assert.equal(idleRendered.props.loading, false)
  assert.equal(idleRendered.props.disabled, false)

  const firstClick = idleRendered.props.onClick()
  const secondRapidClick = idleRendered.props.onClick()
  await secondRapidClick
  assert.equal(triggerCalls, 1)

  releaseTrigger()
  await firstClick
  assert.equal(succeeded, 1)
  assert.deepEqual(invalidatedKeys, ['/v1/overview', '/v1/streamers', '/v1/streamers/page?page=1'])
})

test('TargetNodeField aligns protocol_version, allow_hooks, Bilibili account readiness, labels, and removing state with placementIssue', () => {
  const templates = [
    { id: 10, template_name: '主账号投稿', account_mid: 10086 },
    { id: 11, template_name: '分号投稿', account_mid: 99999 },
  ]
  const nodes = [
    makeNode({ id: 1, name: '兼容节点', allow_hooks: true, labels: ['海外', '电信'], accounts: [{ mid: 10086, uname: 'up' }] }),
    makeNode({ id: 2, name: '旧协议节点', proto: 0, online: true, allow_hooks: true }),
    makeNode({ id: 3, name: '无钩子节点', allow_hooks: false, labels: ['海外'] }),
    makeNode({ id: 4, name: '本机无钩子', allow_hooks: false, local: true, labels: ['海外'] }),
    makeNode({ id: 5, name: '缺账号节点', allow_hooks: true, labels: ['海外'], accounts: [] }),
    makeNode({ id: 6, name: '移除中节点', allow_hooks: true, removing: true }),
    makeNode({ id: 7, name: '离线旧未知协议节点', online: false, proto: null, allow_hooks: true, labels: ['海外'], accounts: [{ mid: 10086, uname: 'up' }] }),
  ]

  // 1. Non-hook steps (including incomplete mid-edit render JSON) do not require allow_hooks and never throw
  const safeSpec = draftRoomSpecFromFormValues({
    processing_flow: {
      segment_processor: [{ cmd: 'render', value: '{incomplete-json' }, { cmd: 'remux', value: 'mp4' }],
      postprocessor: [{ cmd: 'mv', value: 'archive/' }, { cmd: 'rm' }],
    },
    opt_args: [],
  })
  assert.equal(nodeEligibilityIssue(nodes[2], { processing_flow: safeSpec }, templates), null)

  // 2. Adding a run step in processing_flow or ffmpeg opt_args requires allow_hooks
  const hookValues = {
    processing_flow: {
      preprocessor: [{ cmd: 'run', value: 'echo before' }],
    },
    upload_streamers_id: 10,
    required_labels: ['海外'],
  }
  const options = buildTargetNodeOptions(nodes, hookValues, templates)
  assert.equal(options[0].value, AUTO_NODE)
  assert.equal(options[1].value, UNASSIGNED_NODE)

  const byId = new Map(options.slice(2).map((opt) => [opt.value, opt]))
  // Node 1 satisfies proto >= 1, allow_hooks, mid=10086, and label '海外'
  assert.equal(byId.get(1).disabled, false)
  // Node 2 fails protocol version check
  assert.equal(byId.get(2).disabled, true)
  assert.match(byId.get(2).label, /Fleet 协议版本是 0，需要至少 1/)
  // Node 3 & 4 fail allow_hooks check (remote vs local wording)
  assert.equal(byId.get(3).disabled, true)
  assert.match(byId.get(3).label, /--allow-hooks/)
  assert.equal(byId.get(4).disabled, true)
  assert.match(byId.get(4).label, /允许钩子/)
  // Node 5 fails Bilibili account readiness check
  assert.equal(byId.get(5).disabled, true)
  assert.match(byId.get(5).label, /没有登记模板要用的 B 站账号 10086/)
  // Node 6 fails removing check
  assert.equal(byId.get(6).disabled, true)
  assert.match(byId.get(6).label, /正在移除/)
  // Node 7 is offline with proto=null -> allowed because all other constraints match
  assert.equal(byId.get(7).disabled, false)
  assert.match(byId.get(7).label, /（离线）/)

  // 3. Adding an opt_args row also triggers allow_hooks check
  assert.match(
    nodeEligibilityIssue(nodes[2], { opt_args: ['-ss'] }, templates) ?? '',
    /--allow-hooks/
  )

  // 4. Validator rejects a previously selected fixed node when form edits make it ineligible
  assert.equal(targetNodeIssue(AUTO_NODE, nodes, hookValues, templates), null)
  assert.equal(targetNodeIssue(UNASSIGNED_NODE, nodes, hookValues, templates), null)
  assert.equal(targetNodeIssue(1, nodes, hookValues, templates), null)
  assert.match(targetNodeIssue(3, nodes, hookValues, templates) ?? '', /--allow-hooks/)
  assert.match(
    targetNodeIssue(1, nodes, { upload_streamers_id: 11 }, templates) ?? '',
    /99999/
  )
})

test('selectToggleTargets and executeDesiredPauseChanges re-fetch fresh state so already-paused rooms are never toggled back to active', async () => {
  // Server fresh truth: #1 was ALREADY paused by another admin/HA sync, #2 is Working, #3 is Idle, #4 is Fleet-managed
  const freshServerStreamers = [
    { id: 1, url: 'https://live.bilibili.com/1', remark: '已暂停房间', filename: '', status: 'Pause' },
    { id: 2, url: 'https://live.bilibili.com/2', remark: '录制中房间', filename: '', status: 'Working' },
    { id: 3, url: 'https://live.bilibili.com/3', remark: '空闲房间', filename: '', status: 'Idle' },
    { id: 4, url: 'https://live.bilibili.com/4', remark: '托管房间', filename: '', status: 'Working' },
  ]
  const managedIds = new Set([4])

  // Batch pause on [1, 2, 3, 4, 999]: must ONLY toggle [2, 3]; #1 (already Pause), #4 (managed), #999 (deleted) skipped!
  const toggledPauseCalls = []
  const pauseRes = await executeDesiredPauseChanges([1, 2, 3, 4, 999], true, {
    managedIds,
    fetchFreshStreamers: async () => freshServerStreamers,
    toggleStreamer: async (id) => {
      toggledPauseCalls.push(id)
    },
  })
  assert.deepEqual(toggledPauseCalls, [2, 3])
  assert.deepEqual(pauseRes.toggledIds, [2, 3])
  assert.equal(pauseRes.skippedCount, 3)
  assert.deepEqual(pauseRes.missingIds, [999])
  assert.deepEqual(pauseRes.failedIds, [])

  // Batch resume on [1, 2, 3]: must ONLY toggle [1]; #2 (Working) and #3 (Idle) must NEVER be toggled into Pause!
  const toggledResumeCalls = []
  const resumeRes = await executeDesiredPauseChanges([1, 2, 3], false, {
    managedIds,
    fetchFreshStreamers: async () => freshServerStreamers,
    toggleStreamer: async (id) => {
      toggledResumeCalls.push(id)
    },
  })
  assert.deepEqual(toggledResumeCalls, [1])
  assert.deepEqual(resumeRes.toggledIds, [1])
  assert.equal(resumeRes.skippedCount, 2)
  assert.deepEqual(resumeRes.failedIds, [])

  // Partial failure surfaces failedIds and firstError cleanly
  const partialRes = await executeDesiredPauseChanges([2, 3], true, {
    fetchFreshStreamers: async () => freshServerStreamers,
    toggleStreamer: async (id) => {
      if (id === 3) throw new Error('HTTP 500 backend busy')
    },
  })
  assert.deepEqual(partialRes.toggledIds, [2])
  assert.deepEqual(partialRes.failedIds, [3])
  assert.match(String(partialRes.firstError?.message), /HTTP 500 backend busy/)

  // Deduplicates duplicate IDs in input iterable
  const dedup = selectToggleTargets(freshServerStreamers, [2, 2, 2], true)
  assert.equal(dedup.toToggle.length, 1)
})
