import assert from 'node:assert/strict'
import { mkdtemp, rm, rmdir } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { after, test } from 'node:test'
import { fileURLToPath, pathToFileURL } from 'node:url'
import { build } from 'esbuild'

const root = fileURLToPath(new URL('../../', import.meta.url))
const directory = await mkdtemp(join(tmpdir(), 'biliup-lan-uuid-log-test-'))
const bundle = join(directory, 'lan-uuid-and-log-urls.mjs')

after(async () => {
  await rm(bundle, { force: true })
  await rmdir(directory)
})

await build({
  absWorkingDir: root,
  stdin: {
    contents: `
      export { default as RecipeFields, safeRandomUUID } from './app/ui/ProcessingRecipeFields'
      export { buildLogDownloadUrl, buildLogSocketUrl, downloadLogFile } from './app/ui/runtime/LogViewer'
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

const { RecipeFields, safeRandomUUID, buildLogDownloadUrl, buildLogSocketUrl, downloadLogFile } =
  await import(pathToFileURL(bundle))

const UUID_V4_RE = /^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/

test('safeRandomUUID uses native randomUUID when available and falls back cleanly on non-HTTPS LAN contexts', () => {
  // 1. Secure context (HTTPS / localhost)
  const nativeId = safeRandomUUID({
    randomUUID: () => '11111111-2222-4333-8444-555555555555',
    getRandomValues: () => {
      throw new Error('should not call getRandomValues when randomUUID succeeds')
    },
  })
  assert.equal(nativeId, '11111111-2222-4333-8444-555555555555')

  // 2. Non-secure LAN HTTP (`http://192.168.1.50:19159`): `randomUUID` is undefined, `getRandomValues` present
  let counter = 0
  const lanHttpCrypto = {
    randomUUID: undefined,
    getRandomValues(buf) {
      for (let i = 0; i < buf.length; i++) {
        buf[i] = (i * 17 + counter * 31) & 0xff
      }
      counter++
      return buf
    },
  }
  const idA = safeRandomUUID(lanHttpCrypto)
  const idB = safeRandomUUID(lanHttpCrypto)
  assert.match(idA, UUID_V4_RE)
  assert.match(idB, UUID_V4_RE)
  assert.notEqual(idA, idB)

  // 3. Engine where `randomUUID` exists on prototype but throws in non-secure context
  const throwingCrypto = {
    randomUUID() {
      throw new TypeError('crypto.randomUUID is not available in insecure contexts')
    },
    getRandomValues(buf) {
      buf.fill(0xff)
      return buf
    },
  }
  const idFromThrowing = safeRandomUUID(throwingCrypto)
  assert.equal(idFromThrowing, 'ffffffff-ffff-4fff-bfff-ffffffffffff')
  assert.match(idFromThrowing, UUID_V4_RE)

  // 4. Last-resort Math.random fallback when crypto is unavailable
  const fallbackId = safeRandomUUID(null)
  assert.match(fallbackId, UUID_V4_RE)

  // 5. End-to-end RecipeFields addRegion button on non-secure LAN HTTP (crypto.randomUUID === undefined)
  const originalCrypto = Object.getOwnPropertyDescriptor(globalThis, 'crypto')
  Object.defineProperty(globalThis, 'crypto', {
    configurable: true,
    value: lanHttpCrypto,
  })
  try {
    let savedStep = null
    const tree = RecipeFields({
      step: { id: 's1', type: 'render', value: '{}' },
      onChange: (next) => {
        savedStep = next
      },
    })
    const findAddButton = (node) => {
      if (!node || typeof node !== 'object') return null
      if (node.type === 'button' && String(node.props?.children).includes('添加区域')) return node
      const children = Array.isArray(node.props?.children)
        ? node.props.children
        : node.props?.children
          ? [node.props.children]
          : []
      for (const child of children) {
        const found = findAddButton(child)
        if (found) return found
      }
      return null
    }
    const addButton = findAddButton(tree)
    assert.ok(addButton, 'expected add region button in RecipeFields')
    addButton.props.onClick()
    const parsed = JSON.parse(savedStep.value)
    assert.equal(parsed.regions.length, 1)
    assert.match(parsed.regions[0].id, UUID_V4_RE)
  } finally {
    if (originalCrypto) Object.defineProperty(globalThis, 'crypto', originalCrypto)
  }
})

test('LogViewer derives WebSocket and download URLs consistently across dev, same-origin prod, and cross-origin API_BASE', () => {
  // Dev mode without NEXT_PUBLIC_API_SERVER (`apiBase = ""`) must fall back to window.location instead of "undefined/..."
  assert.equal(
    buildLogSocketUrl('ds_update', '', { protocol: 'http:', host: 'localhost:3000' }),
    'ws://localhost:3000/v1/ws/logs?file=ds_update.log'
  )
  assert.equal(buildLogDownloadUrl('ds_update', ''), '/static/ds_update.log')

  // Same-origin LAN HTTP & HTTPS production
  assert.equal(
    buildLogSocketUrl('download', '', { protocol: 'http:', host: '192.168.1.50:19159' }),
    'ws://192.168.1.50:19159/v1/ws/logs?file=download.log'
  )
  assert.equal(
    buildLogSocketUrl('ds_update', '', { protocol: 'https:', host: 'rec.example.com' }),
    'wss://rec.example.com/v1/ws/logs?file=ds_update.log'
  )
  assert.equal(buildLogDownloadUrl('download', ''), '/static/download.log')

  // Cross-origin HTTP & HTTPS NEXT_PUBLIC_API_SERVER (including trailing slash)
  assert.equal(
    buildLogSocketUrl('ds_update', 'http://127.0.0.1:19159', {
      protocol: 'http:',
      host: 'localhost:3000',
    }),
    'ws://127.0.0.1:19159/v1/ws/logs?file=ds_update.log'
  )
  assert.equal(
    buildLogDownloadUrl('ds_update', 'http://127.0.0.1:19159'),
    'http://127.0.0.1:19159/static/ds_update.log'
  )

  assert.equal(
    buildLogSocketUrl('download', 'https://api.example.com/', {
      protocol: 'https:',
      host: 'console.example.com',
    }),
    'wss://api.example.com/v1/ws/logs?file=download.log'
  )
  assert.equal(
    buildLogDownloadUrl('download', 'https://api.example.com/'),
    'https://api.example.com/static/download.log'
  )
})

test('downloadLogFile sends credentials: include against API_BASE and surfaces HTTP errors cleanly', async () => {
  const calls = []
  let receivedFile = null
  let receivedText = null

  await downloadLogFile('ds_update', {
    apiBase: 'https://api.example.com/',
    fetchImpl: async (url, init) => {
      calls.push({ url, init })
      return new Response('2026-12-19 INFO started\n', {
        status: 200,
        headers: { 'Content-Type': 'text/plain' },
      })
    },
    onBlobDownload: (blob, fileName) => {
      receivedFile = fileName
      receivedText = blob.text()
    },
  })

  assert.deepEqual(calls, [
    {
      url: 'https://api.example.com/static/ds_update.log',
      init: { credentials: 'include' },
    },
  ])
  assert.equal(receivedFile, 'ds_update.log')
  assert.equal(await receivedText, '2026-12-19 INFO started\n')

  await assert.rejects(
    () =>
      downloadLogFile('download', {
        apiBase: 'http://192.168.1.50:19159',
        fetchImpl: async () => new Response('日志文件不存在', { status: 404 }),
      }),
    /日志文件不存在/
  )
})
