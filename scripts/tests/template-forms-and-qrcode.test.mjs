import assert from 'node:assert/strict'
import { mkdtemp, rm, rmdir } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { after, test } from 'node:test'
import { fileURLToPath, pathToFileURL } from 'node:url'
import { build } from 'esbuild'

const root = fileURLToPath(new URL('../../', import.meta.url))
const directory = await mkdtemp(join(tmpdir(), 'biliup-pr71-test-'))
const bundle = join(directory, 'pr71-helpers.mjs')

after(async () => {
  await rm(bundle, { force: true })
  await rmdir(directory)
})

await build({
  absWorkingDir: root,
  stdin: {
    contents: `
      export {
        nextTemplateDialogSelection,
        deleteTemplateSafely,
        parseTemplateEditId,
        resolveTemplateTidField,
        extractTidFromFormValue,
        delayFromDtime,
        dtimeFromDelay,
        applyDtimeWheelChange,
      } from './app/ui/TemplateFields'
      export {
        formatQrError,
        deriveQrViewState,
        executeQrLoginAttempt,
      } from './app/ui/QRcode'
      export { SubmissionLock } from './app/lib/submission-lock'
    `,
    resolveDir: root,
  },
  bundle: true,
  format: 'esm',
  platform: 'node',
  plugins: [
    {
      name: 'ignore-styles',
      setup(buildApi) {
        buildApi.onLoad({ filter: /\.(s?css)$/ }, () => ({
          contents: 'export default {}',
          loader: 'js',
        }))
      },
    },
  ],
  outfile: bundle,
})

const {
  nextTemplateDialogSelection,
  deleteTemplateSafely,
  parseTemplateEditId,
  resolveTemplateTidField,
  extractTidFromFormValue,
  delayFromDtime,
  dtimeFromDelay,
  applyDtimeWheelChange,
  formatQrError,
  deriveQrViewState,
  executeQrLoginAttempt,
  SubmissionLock,
} = await import(pathToFileURL(bundle))

test('nextTemplateDialogSelection clears selected files when switching templates', () => {
  assert.deepEqual(nextTemplateDialogSelection(undefined, 10, ['a.mp4']), [])
  assert.deepEqual(nextTemplateDialogSelection(10, 10, ['a.mp4', 'b.mp4']), ['a.mp4', 'b.mp4'])
  assert.deepEqual(nextTemplateDialogSelection(10, 20, ['a.mp4', 'b.mp4']), [])
})

test('deleteTemplateSafely catches 409 conflict plain-text and JSON errors without unhandled rejection', async () => {
  const errors = []
  let succeeded = 0

  const okConflictPlain = await deleteTemplateSafely(
    async () => {
      throw new Error('还有 2 个主播在用这个模板，先给它们换个模板再删除')
    },
    1,
    {
      onSuccess: () => {
        succeeded += 1
      },
      onError: (msg) => {
        errors.push(msg)
      },
    },
  )
  assert.equal(okConflictPlain, false)
  assert.equal(succeeded, 0)
  assert.equal(errors[0], '还有 2 个主播在用这个模板，先给它们换个模板再删除')

  const okConflictJson = await deleteTemplateSafely(
    async () => {
      throw new Error('{"message":"这个投稿模板由控制面管理，不能在本机删除"}')
    },
    2,
    {
      onError: (msg) => errors.push(msg),
    },
  )
  assert.equal(okConflictJson, false)
  assert.equal(errors[1], '这个投稿模板由控制面管理，不能在本机删除')

  const okDeleted = await deleteTemplateSafely(async () => undefined, 3, {
    onSuccess: () => {
      succeeded += 1
    },
    onError: (msg) => errors.push(msg),
  })
  assert.equal(okDeleted, true)
  assert.equal(succeeded, 1)
  assert.equal(errors.length, 2)
})

test('delayFromDtime and applyDtimeWheelChange commit wheel edits immediately without inner confirm click', () => {
  assert.deepEqual(delayFromDtime(undefined), { hours: 4, minutes: 0 })
  assert.deepEqual(delayFromDtime(5 * 3600 + 27 * 60), { hours: 5, minutes: 25 })
  assert.equal(dtimeFromDelay(6, 30), 23400)

  let state = delayFromDtime(undefined)
  const formValues = {}
  const setValue = (key, val) => {
    formValues[key] = val
  }

  // User scrolls hours to 8, then minutes to 45 without clicking mini confirm
  state = applyDtimeWheelChange(state, { hours: 8 })
  setValue('dtime', state.dtime)
  assert.equal(formValues.dtime, 8 * 3600)

  state = applyDtimeWheelChange(state, { minutes: 45 })
  setValue('dtime', state.dtime)
  assert.equal(formValues.dtime, 8 * 3600 + 45 * 60)
})

test('parseTemplateEditId and resolveTemplateTidField handle missing id, /bili/archive/pre failure, and delisted tid', () => {
  assert.equal(parseTemplateEditId(null), null)
  assert.equal(parseTemplateEditId(''), null)
  assert.equal(parseTemplateEditId('   '), null)
  assert.equal(parseTemplateEditId('0'), null)
  assert.equal(parseTemplateEditId('-3'), null)
  assert.equal(parseTemplateEditId('abc'), null)
  assert.equal(parseTemplateEditId('1.5'), null)
  assert.equal(parseTemplateEditId('42'), 42)

  // /bili/archive/pre failed -> typeTree undefined -> graceful plainTid fallback
  assert.deepEqual(resolveTemplateTidField(172, undefined), {
    plainTid: true,
    tidValue: 172,
    missingParent: false,
  })
  assert.equal(extractTidFromFormValue(172), 172)

  // Normal typeTree match -> Cascader [parent, child]
  const tree = [
    {
      value: 4,
      children: [
        { id: 17, name: '单机游戏', desc: '', children: [] },
        { id: 172, name: '手机游戏', desc: '', children: [] },
      ],
    },
  ]
  assert.deepEqual(resolveTemplateTidField(172, tree), {
    plainTid: false,
    tidValue: [4, 172],
    missingParent: false,
  })
  assert.equal(extractTidFromFormValue([4, 172]), 172)

  // Delisted tid missing from typeTree -> plainTid fallback instead of [undefined, tid]
  assert.deepEqual(resolveTemplateTidField(9999, tree), {
    plainTid: true,
    tidValue: 9999,
    missingParent: true,
  })

  // SubmissionLock prevents concurrent double-submission
  const lock = new SubmissionLock()
  assert.equal(lock.acquire(), true)
  assert.equal(lock.acquire(), false)
  lock.release()
  assert.equal(lock.acquire(), true)
  lock.release()
})

test('executeQrLoginAttempt clears stale QR url on timeout/error, propagates signal, and supports retry', async () => {
  let state = { url: '', error: '' }
  const notifications = []
  const successes = []
  let getSignalSeen = false
  let pollSignalSeen = false

  // 1. Poll timeout after QR code was already displayed -> must clear stale url so error state renders
  const c1 = new AbortController()
  await executeQrLoginAttempt({
    signal: c1.signal,
    getQrcode: async (init) => {
      getSignalSeen = init.signal === c1.signal
      return { data: { url: 'https://passport.bilibili.com/h5-app/passport/login/scan?navhide=1&qrcode_key=expired' } }
    },
    loginByQrcode: async (_qrData, init) => {
      pollSignalSeen = init.signal === c1.signal
      // Verify QR code was visible while polling
      assert.equal(deriveQrViewState(state), 'qrcode')
      throw new Error('{"message":"二维码已失效"}')
    },
    onUrl: (url) => {
      state.url = url
    },
    onError: (error) => {
      state.error = error
    },
    onSuccess: (file) => successes.push(file),
    onNotifyError: (detail) => notifications.push(detail),
  })

  assert.equal(getSignalSeen, true)
  assert.equal(pollSignalSeen, true)
  assert.equal(state.url, '')
  assert.match(state.error, /二维码已失效/)
  assert.equal(deriveQrViewState(state), 'error')
  assert.deepEqual(notifications, ['二维码已失效'])
  assert.equal(successes.length, 0)

  // 2. Abort during unmount or manual refresh -> silently ignored without setting error
  state = { url: '', error: '' }
  const c2 = new AbortController()
  await executeQrLoginAttempt({
    signal: c2.signal,
    getQrcode: async () => ({ data: { url: 'https://passport.bilibili.com/scan?qrcode_key=aborted' } }),
    loginByQrcode: async () => {
      c2.abort()
      throw new Error('aborted by refresh')
    },
    onUrl: (url) => {
      state.url = url
    },
    onError: (error) => {
      state.error = error
    },
    onSuccess: (file) => successes.push(file),
    onNotifyError: (detail) => notifications.push(detail),
  })
  assert.equal(state.error, '')
  assert.equal(notifications.length, 1)

  // 3. One-click retry resets state and completes login cleanly
  state = { url: '', error: '' }
  const c3 = new AbortController()
  await executeQrLoginAttempt({
    signal: c3.signal,
    getQrcode: async () => ({ data: { url: 'https://passport.bilibili.com/scan?qrcode_key=fresh' } }),
    loginByQrcode: async () => ({ filename: 'cookies-12345.json' }),
    onUrl: (url) => {
      state.url = url
    },
    onError: (error) => {
      state.error = error
    },
    onSuccess: (file) => successes.push(file),
  })
  assert.equal(state.error, '')
  assert.equal(state.url, 'https://passport.bilibili.com/scan?qrcode_key=fresh')
  assert.equal(deriveQrViewState(state), 'qrcode')
  assert.deepEqual(successes, ['cookies-12345.json'])
  assert.equal(formatQrError(new Error('{"error":"扫码超时"}')), '扫码超时')
})
