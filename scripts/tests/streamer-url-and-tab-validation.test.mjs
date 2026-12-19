import assert from 'node:assert/strict'
import { mkdtemp, rm, rmdir } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { after, test } from 'node:test'
import { fileURLToPath, pathToFileURL } from 'node:url'
import { build } from 'esbuild'

const root = fileURLToPath(new URL('../../', import.meta.url))
const directory = await mkdtemp(join(tmpdir(), 'biliup-pr70-test-'))
const bundle = join(directory, 'pr70-helpers.mjs')

after(async () => {
  await rm(bundle, { force: true })
  await rmdir(directory)
})

await build({
  absWorkingDir: root,
  stdin: {
    contents: `
      export { safeHttpHref } from './app/ui/StreamerCard'
      export {
        STREAMER_URL_SCHEME_MESSAGE,
        isValidStreamerUrl,
        flowNodeForFieldPath,
        resolveStreamerErrorNode,
      } from './app/ui/StreamerEditor'
      export {
        fieldMarksCss,
        errorFieldPaths,
        findInvalidFieldElements,
        focusFirstInvalidField,
        formatDashboardError,
      } from './app/lib/fleet-config'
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
  safeHttpHref,
  STREAMER_URL_SCHEME_MESSAGE,
  isValidStreamerUrl,
  flowNodeForFieldPath,
  resolveStreamerErrorNode,
  fieldMarksCss,
  errorFieldPaths,
  findInvalidFieldElements,
  focusFirstInvalidField,
  formatDashboardError,
} = await import(pathToFileURL(bundle))

function createMockField({
  fieldId,
  tab,
  platform,
  flowNode,
  order = 0,
}) {
  let scrolled = false
  let focused = false
  const input = {
    focus() {
      focused = true
    },
  }
  const el = {
    order,
    get scrolled() {
      return scrolled
    },
    get focused() {
      return focused
    },
    getAttribute(name) {
      return name === 'x-field-id' ? fieldId : null
    },
    closest(selector) {
      if (selector === '[data-tab]' && tab) return { dataset: { tab } }
      if (selector === '[data-platform]' && platform) return { dataset: { platform } }
      if (selector === '[data-flow-node]' && flowNode) return { dataset: { flowNode } }
      return null
    },
    scrollIntoView() {
      scrolled = true
    },
    querySelector() {
      return input
    },
    compareDocumentPosition(other) {
      return this.order < other.order ? 4 : 2
    },
  }
  return el
}

function createMockContainer(fields) {
  return {
    querySelectorAll(selector) {
      if (selector === '.semi-form-field[x-field-id]') return fields
      return []
    },
  }
}

test('safeHttpHref and isValidStreamerUrl allow http(s) URLs and block dangerous or malformed schemes', () => {
  assert.equal(safeHttpHref('https://live.bilibili.com/1000'), 'https://live.bilibili.com/1000')
  assert.equal(safeHttpHref('  HTTP://192.168.1.10:8080/live.flv  '), 'HTTP://192.168.1.10:8080/live.flv')
  assert.equal(safeHttpHref('https://[::1]:8443/stream'), 'https://[::1]:8443/stream')
  assert.equal(isValidStreamerUrl('https://www.twitch.tv/streamer'), true)

  for (const unsafe of [
    '',
    '   ',
    null,
    undefined,
    'javascript:alert(document.domain)',
    'JAVASCRIPT:alert(1)',
    'data:text/html,<script>alert(1)</script>',
    'ms-msdt:/id PCWDiagnostic',
    'file:///etc/passwd',
    'smb://10.0.0.1/share',
    'ftp://example.com/stream',
    '//evil.example/live',
    '/relative/room',
    'http://',
    'https://',
    'https://example.com/\njavascript:alert(1)',
  ]) {
    assert.equal(safeHttpHref(unsafe), null, `expected null for ${String(unsafe)}`)
    assert.equal(isValidStreamerUrl(unsafe), false, `expected invalid for ${String(unsafe)}`)
  }
  assert.match(STREAMER_URL_SCHEME_MESSAGE, /http:\/\//)
})

test('fieldMarksCss emits valid hide-all rule instead of invalid :not() when marks.show is empty', () => {
  const emptyCss = fieldMarksCss('local-secrets', { show: [] })
  assert.equal(emptyCss, '[data-field-scope="local-secrets"] .semi-form-field[x-field-id]{display:none}')
  assert.equal(emptyCss.includes(':not()'), false)

  const blankFilteredCss = fieldMarksCss('fleet-test', { show: [''] })
  assert.equal(blankFilteredCss, '[data-field-scope="fleet-test"] .semi-form-field[x-field-id]{display:none}')

  const populatedCss = fieldMarksCss('fleet-global', {
    show: ['downloader', 'uploader'],
    lock: ['pool1_size'],
    badges: [{ keys: ['pool1_size'], text: '按节点', tone: 'grey' }],
  })
  assert.match(
    populatedCss,
    /\[data-field-scope="fleet-global"\] \.semi-form-field\[x-field-id\]:not\(\[x-field-id="downloader"\],\[x-field-id="uploader"\]\)\{display:none\}/,
  )
  assert.match(populatedCss, /pointer-events:none/)
})

test('errorFieldPaths flattens nested objects and ArrayField errors while ignoring cleared falsy keys', () => {
  const paths = errorFieldPaths({
    url: undefined,
    remark: '',
    user: {
      bili_cookie: '必填',
      douyin_cookie: null,
    },
    excluded_keywords: [undefined, '该项为必填项'],
    jsxError: { $$typeof: Symbol.for('react.transitional.element') },
  })
  assert.deepEqual(paths, ['user.bili_cookie', 'excluded_keywords[1]', 'jsxError'])
})

test('focusFirstInvalidField scopes lookup to container, switches tab & platform, and focuses first field in DOM order', () => {
  const douyuField = createMockField({
    fieldId: 'douyu_cookie',
    tab: 'platform',
    platform: 'douyu',
    order: 2,
  })
  const biliField = createMockField({
    fieldId: 'user.bili_cookie',
    tab: 'platform',
    platform: 'user',
    order: 1,
  })
  const sheetContainer = createMockContainer([douyuField, biliField])

  let activeTab = 'global'
  let activePlatform = 'bilibili'
  const notifications = []

  const result = focusFirstInvalidField(
    {
      douyu_cookie: '格式错误',
      user: { bili_cookie: 'Cookie 不能为空' },
    },
    sheetContainer,
    {
      onTab: (tab) => {
        activeTab = tab
      },
      onPlatform: (platform) => {
        activePlatform = platform
      },
      notify: (msg) => notifications.push(msg),
    },
  )

  assert.deepEqual(result, {
    count: 2,
    tab: 'platform',
    platform: 'user',
    fieldPath: 'user.bili_cookie',
  })
  assert.equal(activeTab, 'platform')
  assert.equal(activePlatform, 'user')
  assert.equal(biliField.scrolled, true)
  assert.equal(biliField.focused, true)
  assert.equal(douyuField.focused, false)
  assert.equal(notifications[0], '有 2 项未通过校验，已定位到第一项')
})

test('findInvalidFieldElements falls back to base field id when a non-ArrayField reports array errors', () => {
  const tagsField = createMockField({ fieldId: 'tags', tab: '1', order: 0 })
  const container = createMockContainer([tagsField])
  const { fields } = findInvalidFieldElements({ tags: ['至少填写一个标签', '标签过长'] }, container)
  assert.equal(fields.length, 1)
  assert.equal(fields[0].path, 'tags')
  assert.equal(fields[0].el, tagsField)
})

test('flowNodeForFieldPath and resolveStreamerErrorNode map fields to their actual node instead of blindly jumping to download', () => {
  assert.equal(flowNodeForFieldPath('remark'), 'start')
  assert.equal(flowNodeForFieldPath('url'), 'start')
  assert.equal(flowNodeForFieldPath('required_labels'), 'start')
  assert.equal(flowNodeForFieldPath('node_id'), 'start')
  assert.equal(flowNodeForFieldPath('excluded_keywords[0]'), 'download')
  assert.equal(flowNodeForFieldPath('opt_args[2]'), 'download')
  assert.equal(flowNodeForFieldPath('override.downloader'), 'download')
  assert.equal(flowNodeForFieldPath('upload_streamers_id'), 'upload')
  assert.equal(flowNodeForFieldPath('processing_flow.postprocessor[0]'), 'postprocessor')
  assert.equal(flowNodeForFieldPath('auto_clip_after_live'), 'downloaded_processor')

  // Custom extraFields mounted in start node resolve via data-flow-node DOM attribute
  const customStartField = createMockField({
    fieldId: 'custom_fleet_field',
    flowNode: 'start',
    order: 0,
  })
  const container = createMockContainer([customStartField])
  assert.equal(resolveStreamerErrorNode({ custom_fleet_field: '无效配置' }, container), 'start')
  assert.equal(resolveStreamerErrorNode({ excluded_keywords: ['该项为必填项'] }), 'download')
  assert.equal(resolveStreamerErrorNode({ required_labels: '无效标签' }), 'start')
})

test('formatDashboardError extracts readable messages and never renders empty object JSON', () => {
  assert.equal(formatDashboardError(new Error('HTTP 500')), 'HTTP 500')
  assert.equal(formatDashboardError(new Error('{"message":"数据库连接超时"}')), '数据库连接超时')
  assert.equal(formatDashboardError({ message: '服务暂不可用' }), '服务暂不可用')
  assert.equal(formatDashboardError(new Error('')), '加载失败')
  assert.equal(formatDashboardError({}), '加载失败')
  assert.equal(formatDashboardError(null), '加载失败')
})
