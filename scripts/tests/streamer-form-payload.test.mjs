import assert from 'node:assert/strict'
import { mkdtemp, rm } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { after, test } from 'node:test'
import { fileURLToPath, pathToFileURL } from 'node:url'
import { build } from 'esbuild'

const root = fileURLToPath(new URL('../../', import.meta.url))
const directory = await mkdtemp(join(tmpdir(), 'biliup-streamer-form-test-'))
const bundle = join(directory, 'streamer-form.mjs')

after(async () => {
  await rm(directory, { recursive: true, force: true })
})

await build({
  absWorkingDir: root,
  entryPoints: ['app/lib/streamer-form.ts'],
  bundle: true,
  format: 'esm',
  platform: 'node',
  outfile: bundle,
})

const { streamerFromForm } = await import(pathToFileURL(bundle))

const entity = {
  id: 1,
  url: 'https://live.bilibili.com/21623527',
  remark: 'room',
  filename_prefix: '{streamer}%Y-%m-%d',
  upload_streamers_id: 2,
  status: 'Idle',
  upload_status: 'Idle',
}

test('clearing filename_prefix in the form clears it in the saved row', () => {
  // Semi Form drops a field whose input was emptied, so the key is missing from values
  const payload = streamerFromForm(entity, { url: entity.url, remark: 'room', upload_streamers_id: 2 })
  assert.equal(payload.filename_prefix, null)
})

test('a filled filename_prefix is saved as typed', () => {
  const payload = streamerFromForm(entity, { url: entity.url, remark: 'room', filename_prefix: '{title}' })
  assert.equal(payload.filename_prefix, '{title}')
})

test('columns outside the form keep the stored values and status fields are dropped', () => {
  const payload = streamerFromForm(entity, { url: entity.url, remark: 'renamed' })
  assert.equal(payload.id, 1)
  assert.equal(payload.remark, 'renamed')
  assert.equal(payload.upload_streamers_id, 2)
  assert.equal('status' in payload, false)
  assert.equal('upload_status' in payload, false)
})

test('a new room without filename_prefix sends null', () => {
  const payload = streamerFromForm(undefined, { url: entity.url, remark: 'room' })
  assert.equal(payload.filename_prefix, null)
})
