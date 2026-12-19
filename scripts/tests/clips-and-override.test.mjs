import assert from 'node:assert/strict'
import { mkdtemp, rm, rmdir } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { after, test } from 'node:test'
import { fileURLToPath, pathToFileURL } from 'node:url'
import { build } from 'esbuild'

const root = fileURLToPath(new URL('../../', import.meta.url))
const directory = await mkdtemp(join(tmpdir(), 'biliup-clips-override-test-'))
const bundle = join(directory, 'clips-and-override.mjs')
const mockedPolledBundle = join(directory, 'use-polled-hook.mjs')

after(async () => {
  await rm(bundle, { force: true })
  await rm(mockedPolledBundle, { force: true })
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
      export { listRefresh, oneRefresh, resolvePollInterval } from './app/lib/clips'
      export { deriveClipToastStatus, isClipGoneError } from './app/ui/MarkerControls'
      export { pluginSwitchInitValue } from './app/ui/plugins'
      export {
        buildOverrideFormInitValues,
        buildOverrideSavePayload,
        cloneFormSnapshot,
        matchPlatformPattern,
        mergeOverrideValues,
        syncFormFieldsFromOverride,
      } from './app/ui/OverrideModal'
    `,
    resolveDir: root,
  },
  bundle: true,
  format: 'esm',
  platform: 'node',
  plugins: [ignoreStylesPlugin],
  outfile: bundle,
})

await build({
  absWorkingDir: root,
  stdin: {
    contents: `
      export { usePolled, useClip } from './app/lib/clips'
    `,
    resolveDir: root,
  },
  bundle: true,
  format: 'esm',
  platform: 'node',
  plugins: [
    ignoreStylesPlugin,
    {
      name: 'mock-react-and-swr',
      setup(buildApi) {
        buildApi.onResolve({ filter: /^@douyinfe\/semi-ui$/ }, () => ({ path: 'mock-semi', namespace: 'mock' }))
        buildApi.onResolve({ filter: /^react$/ }, () => ({ path: 'mock-react', namespace: 'mock' }))
        buildApi.onResolve({ filter: /^swr$/ }, () => ({ path: 'mock-swr', namespace: 'mock' }))
        buildApi.onLoad({ filter: /^mock-semi$/, namespace: 'mock' }, () => ({
          contents: `export const Toast = { warning() {}, info() {}, error() {}, success() {}, close() {} }`,
          loader: 'js',
        }))
        buildApi.onLoad({ filter: /^mock-react$/, namespace: 'mock' }, () => ({
          contents: `
            export function useState(init) {
              const slot = globalThis.__hookState
              if (!('value' in slot)) slot.value = typeof init === 'function' ? init() : init
              return [slot.value, next => { slot.value = next }]
            }
          `,
          loader: 'js',
        }))
        buildApi.onLoad({ filter: /^mock-swr$/, namespace: 'mock' }, () => ({
          contents: `
            export default function useSWR(key, _fetcher, config) {
              globalThis.__swrCalls.push({ key, config })
              return globalThis.__swrReturn
            }
            export function mutate() {}
          `,
          loader: 'js',
        }))
      },
    },
  ],
  outfile: mockedPolledBundle,
})

const {
  listRefresh,
  oneRefresh,
  resolvePollInterval,
  deriveClipToastStatus,
  isClipGoneError,
  pluginSwitchInitValue,
  buildOverrideFormInitValues,
  buildOverrideSavePayload,
  cloneFormSnapshot,
  matchPlatformPattern,
  mergeOverrideValues,
  syncFormFieldsFromOverride,
} = await import(pathToFileURL(bundle))

const { useClip } = await import(pathToFileURL(mockedPolledBundle))

function makeClip(overrides = {}) {
  return {
    id: 42,
    session_id: 7,
    marker_id: null,
    in_ms: 0,
    out_ms: 30_000,
    cut_in_ms: null,
    cut_out_ms: null,
    mode: 'quick',
    title: '精彩片段',
    state: 'exporting',
    file_name: null,
    output_bytes: null,
    duration_ms: null,
    error: null,
    template_id: null,
    studio_override: {},
    archive_bvid: null,
    published_at: null,
    submit_state: null,
    created_by: 1,
    created_at: 1_700_000_000,
    updated_at: 1_700_000_000,
    progress: { phase: '切分中', ratio: 0.5 },
    ...overrides,
  }
}

test('useClip / usePolled stops 1Hz polling immediately on 404/403/500 even when SWR retains stale exporting data', () => {
  assert.equal(resolvePollInterval('/v1/clips/42', undefined, undefined, oneRefresh), 1000)
  assert.equal(resolvePollInterval('/v1/clips/42', makeClip({ state: 'exporting' }), undefined, oneRefresh), 1000)
  assert.equal(resolvePollInterval('/v1/clips/42', makeClip({ state: 'ready' }), undefined, oneRefresh), 0)

  // Initial fetch fails with 404 / 403 / 500 while data is undefined
  for (const msg of ['切片不存在，可能已经被删掉了', '没有权限执行此操作', 'HTTP 500']) {
    const err = new Error(msg)
    assert.equal(oneRefresh(undefined, err), 0)
    assert.equal(resolvePollInterval('/v1/clips/42', undefined, err, oneRefresh), 0)
  }

  // Exporting clip deleted mid-poll: SWR retains stale `data.state === 'exporting'` alongside `error`
  const staleExporting = makeClip({ state: 'exporting' })
  const notFoundError = new Error('切片不存在，可能已经被删掉了')
  assert.equal(oneRefresh(staleExporting, notFoundError), 0)
  assert.equal(resolvePollInterval('/v1/clips/42', staleExporting, notFoundError, oneRefresh), 0)
  assert.equal(
    resolvePollInterval('/v1/sessions/7/clips', { clips: [staleExporting] }, new Error('HTTP 500'), listRefresh),
    0
  )

  // Verify hook state machine transitions ms: 0 -> 1000 (exporting) -> 0 (deleted 404 with stale data)
  globalThis.__hookState = {}
  globalThis.__swrCalls = []
  globalThis.__swrReturn = { data: staleExporting, error: undefined }
  useClip(42)
  assert.equal(globalThis.__hookState.value, 1000)
  assert.equal(globalThis.__swrCalls.at(-1).config.shouldRetryOnError, false)

  globalThis.__swrReturn = { data: staleExporting, error: notFoundError }
  useClip(42)
  assert.equal(globalThis.__hookState.value, 0)
})

test('ClipToast transitions cleanly out of exporting and schedules auto-close on 404 or fetch errors', () => {
  const initial = makeClip({ state: 'exporting' })
  const staleExporting = makeClip({ state: 'exporting' })

  assert.equal(isClipGoneError(new Error('切片不存在，可能已经被删掉了')), true)
  assert.equal(isClipGoneError(new Error('HTTP 404')), true)
  assert.equal(isClipGoneError(new Error('HTTP 500')), false)

  // Deleted while stale data is still 'exporting' -> must transition to 'gone' and auto-close
  const goneStatus = deriveClipToastStatus(initial, staleExporting, new Error('切片不存在，可能已经被删掉了'))
  assert.deepEqual(goneStatus, { state: 'gone', autoCloseMs: 6000 })

  // 403 / 500 error while stale data is still 'exporting' -> must transition to 'error' and auto-close
  const errStatus = deriveClipToastStatus(initial, staleExporting, new Error('HTTP 500'))
  assert.deepEqual(errStatus, { state: 'error', message: 'HTTP 500', autoCloseMs: 6000 })

  // Ready -> auto-closes after 12s; backend export failed (200 OK with state='failed') -> stays open for retry
  assert.deepEqual(deriveClipToastStatus(initial, makeClip({ state: 'ready' }), undefined), {
    state: 'ready',
    autoCloseMs: 12000,
  })
  assert.deepEqual(deriveClipToastStatus(initial, makeClip({ state: 'failed', error: 'ffmpeg 失败' }), undefined), {
    state: 'failed',
    autoCloseMs: null,
  })
})

test('platform switch initValue leaves unset room overrides undefined without clobbering global false', () => {
  const roomEntity = {
    id: 1,
    url: 'https://www.huya.com/123456',
    remark: '虎牙房间',
    filename: '',
    override: { huya_cdn: 'TX' },
  }
  const switches = [
    'huya_imgplus',
    'huya_use_wup',
    'twitch_disable_ads',
    'youtube_enable_download_live',
    'youtube_enable_download_playback',
  ]

  for (const field of switches) {
    assert.equal(
      pluginSwitchInitValue({ entity: roomEntity, initValues: roomEntity.override }, field),
      undefined,
      `${field} should stay undefined in OverrideModal when absent from entity.override`
    )
    assert.equal(
      pluginSwitchInitValue(
        { entity: roomEntity, initValues: { [field]: false } },
        field
      ),
      false,
      `${field} should hydrate explicit false in OverrideModal`
    )
    assert.equal(
      pluginSwitchInitValue({ bare: true, entity: {} }, field),
      true,
      `${field} should still default to true in global configuration (bare=true)`
    )
    assert.equal(
      pluginSwitchInitValue({ bare: true, entity: { [field]: false } }, field),
      false,
      `${field} should preserve explicit false in global configuration (bare=true)`
    )
  }

  // Saving Huya room override modal when only segment_time was touched must NOT inject huya_imgplus/huya_use_wup
  const initValues = buildOverrideFormInitValues(roomEntity)
  const baseline = cloneFormSnapshot(initValues)
  const submitted = {
    ...initValues,
    segment_time: '00:10:00',
  }
  const merged = mergeOverrideValues(submitted.override_text, baseline, submitted)
  assert.deepEqual(merged, {
    huya_cdn: 'TX',
    segment_time: '00:10:00',
  })
})

test('OverrideModal hydrates downloader, file_size, and filtering_threshold on non-SupportedPlatforms like Kuaishou', () => {
  const kuaishouEntity = {
    id: 9,
    url: 'https://live.kuaishou.com/u/example',
    remark: '快手主播',
    filename: './video/%Y-%m-%d/%H_%M_%S{title}',
    upload_streamers_id: 3,
    override: {
      downloader: 'ffmpeg',
      file_size: 2_147_483_648,
      filtering_threshold: 50,
    },
  }

  assert.equal(matchPlatformPattern(kuaishouEntity.url), undefined)
  const initValues = buildOverrideFormInitValues(kuaishouEntity)
  assert.equal(initValues.downloader, 'ffmpeg')
  assert.equal(initValues.file_size, 2_147_483_648)
  assert.equal(initValues.filtering_threshold, 50)

  const baseline = cloneFormSnapshot(initValues)
  const merged = mergeOverrideValues(initValues.override_text, baseline, initValues)
  const payload = buildOverrideSavePayload(kuaishouEntity, merged)
  assert.deepEqual(payload.override, {
    downloader: 'ffmpeg',
    file_size: 2_147_483_648,
    filtering_threshold: 50,
  })
  assert.equal(payload.upload_streamers_id, 3)
})

test('OverrideModal raw JSON edits and deletions are synced to form and never overwritten on Save', () => {
  const entity = {
    id: 12,
    url: 'https://www.huya.com/8888',
    remark: '测试主播',
    filename: 'video',
    upload_streamers_id: null,
    override: {
      downloader: 'ffmpeg',
      huya_cdn: 'TX',
      huya_imgplus: true,
      file_size: 1_073_741_824,
      user: { bili_cookie: 'SESSDATA=old' },
    },
  }

  const formState = buildOverrideFormInitValues(entity)
  let baseline = cloneFormSnapshot(formState)

  const setByPath = (obj, path, val) => {
    const parts = path.split('.')
    if (parts.length === 1) {
      if (val === undefined) delete obj[path]
      else obj[path] = val
      return
    }
    const [head, tail] = parts
    if (val === undefined) {
      if (obj[head] && typeof obj[head] === 'object') {
        delete obj[head][tail]
        if (Object.keys(obj[head]).length === 0) delete obj[head]
      }
    } else {
      obj[head] = { ...(obj[head] ?? {}), [tail]: val }
    }
  }
  const mockFormApi = {
    getValues: () => formState,
    setValue: (field, val) => setByPath(formState, field, val),
  }

  // User edits raw JSON: changes downloader, deletes huya_cdn / huya_imgplus / user.bili_cookie, sets file_size: null
  const editedJson = JSON.stringify(
    {
      downloader: 'mesio',
      file_size: null,
      custom_flag: 'keep-me',
    },
    null,
    2
  )
  formState.override_text = editedJson

  // Case 1: Even before syncFormFieldsFromOverride runs, mergeOverrideValues respects raw JSON edits/deletions
  assert.deepEqual(mergeOverrideValues(editedJson, baseline, formState), {
    downloader: 'mesio',
    file_size: null,
    custom_flag: 'keep-me',
  })

  // Case 2: syncFormFieldsFromOverride updates live form fields & baseline, then user also toggles huya_danmaku
  baseline = syncFormFieldsFromOverride(mockFormApi, baseline, JSON.parse(editedJson))
  assert.equal(formState.downloader, 'mesio')
  assert.equal(formState.huya_cdn, undefined)
  assert.equal(formState.huya_imgplus, undefined)
  assert.equal(formState.file_size, null)
  assert.equal(formState.user, undefined)

  formState.huya_danmaku = true
  const finalOverride = mergeOverrideValues(formState.override_text, baseline, formState)
  assert.deepEqual(finalOverride, {
    downloader: 'mesio',
    file_size: null,
    custom_flag: 'keep-me',
    huya_danmaku: true,
  })
})
