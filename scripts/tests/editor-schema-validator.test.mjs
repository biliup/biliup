import assert from 'node:assert/strict'
import { mkdtemp, rm } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { after, test } from 'node:test'
import { fileURLToPath, pathToFileURL } from 'node:url'
import { build } from 'esbuild'
import Ajv2020 from 'ajv/dist/2020.js'

const root = fileURLToPath(new URL('../../', import.meta.url))
const directory = await mkdtemp(join(tmpdir(), 'biliup-editor-schema-test-'))
const bundle = join(directory, 'editor-schema-validator.mjs')

after(async () => {
  await rm(directory, { recursive: true, force: true }).catch(() => {})
})

await build({
  absWorkingDir: root,
  stdin: {
    contents: `
      export { compileSchema } from './app/lib/editor/core/timeline/schema'
    `,
    resolveDir: root,
  },
  bundle: true,
  format: 'esm',
  platform: 'node',
  outfile: bundle,
})

const { compileSchema } = await import(pathToFileURL(bundle))

test('circular $ref at same instance position fails cleanly without stack overflow', () => {
  const direct = compileSchema({ $ref: '#' })
  assert.equal(direct({}), false)
  assert.ok(direct.errors?.some((e) => e.keyword === '$ref'))

  const mutual = compileSchema({
    $defs: {
      a: { $ref: '#/$defs/b' },
      b: { $ref: '#/$defs/a' },
    },
    $ref: '#/$defs/a',
  })
  assert.equal(mutual('hello'), false)
  assert.ok(mutual.errors?.some((e) => e.keyword === '$ref'))

  const indirect = compileSchema({
    $defs: {
      a: { allOf: [{ $ref: '#/$defs/b' }] },
      b: { anyOf: [{ $ref: '#/$defs/a' }] },
    },
    $ref: '#/$defs/a',
  })
  assert.equal(indirect(42), false)
  assert.ok(indirect.errors?.some((e) => e.keyword === '$ref'))

  const siblingReuse = compileSchema({
    $defs: {
      positiveInt: { type: 'integer', minimum: 1 },
    },
    allOf: [{ $ref: '#/$defs/positiveInt' }, { $ref: '#/$defs/positiveInt' }],
  })
  assert.equal(siblingReuse(5), true)
  assert.equal(siblingReuse(0), false)
})

test('valid recursive $ref across child properties and array items succeeds', () => {
  const treeSchema = compileSchema({
    type: 'object',
    properties: {
      name: { type: 'string' },
      child: { $ref: '#' },
      children: {
        type: 'array',
        items: { $ref: '#' },
      },
    },
    patternProperties: {
      '^extra_': { $ref: '#' },
    },
    additionalProperties: { $ref: '#' },
    required: ['name'],
  })

  assert.equal(
    treeSchema({
      name: 'root',
      child: { name: 'sub', children: [{ name: 'leaf' }] },
      extra_node: { name: 'pattern-child' },
      other: { name: 'additional-child' },
    }),
    true,
  )

  assert.equal(
    treeSchema({
      name: 'root',
      children: [{ name: 'ok' }, { name: 123 }],
    }),
    false,
  )
  assert.equal(treeSchema.errors?.[0]?.instancePath, '/children/1/name')

  const unevalTree = compileSchema({
    type: 'object',
    properties: {
      name: { type: 'string' },
    },
    required: ['name'],
    unevaluatedProperties: { $ref: '#' },
  })
  assert.equal(unevalTree({ name: 'root', branch: { name: 'leaf' } }), true)
  assert.equal(unevalTree({ name: 'root', branch: { name: 99 } }), false)
})

test('undefined property values align with Ajv2020 across properties/pattern/additional/unevaluated', () => {
  const ajv = new Ajv2020({ allErrors: true })
  const cases = [
    {
      label: 'optional declared property with undefined',
      schema: { type: 'object', properties: { a: { type: 'string' } } },
      data: { a: undefined },
      expected: true,
    },
    {
      label: 'required declared property with undefined',
      schema: { type: 'object', properties: { a: { type: 'string' } }, required: ['a'] },
      data: { a: undefined },
      expected: false,
    },
    {
      label: 'patternProperties with undefined',
      schema: { type: 'object', patternProperties: { '^a': { type: 'string' } } },
      data: { a: undefined },
      expected: false,
    },
    {
      label: 'additionalProperties subschema with undefined',
      schema: { type: 'object', additionalProperties: { type: 'string' } },
      data: { a: undefined },
      expected: false,
    },
    {
      label: 'additionalProperties false with undefined',
      schema: { type: 'object', additionalProperties: false },
      data: { a: undefined },
      expected: false,
    },
    {
      label: 'unevaluatedProperties subschema with undefined',
      schema: { type: 'object', unevaluatedProperties: { type: 'string' } },
      data: { a: undefined },
      expected: false,
    },
    {
      label: 'unevaluatedProperties false with undefined',
      schema: { type: 'object', unevaluatedProperties: false },
      data: { a: undefined },
      expected: false,
    },
  ]

  for (const tc of cases) {
    const customCheck = compileSchema(tc.schema)
    const ajvCheck = ajv.compile(tc.schema)
    const customResult = customCheck(tc.data)
    const ajvResult = Boolean(ajvCheck(tc.data))
    assert.equal(customResult, tc.expected, `${tc.label}: custom validator mismatch`)
    assert.equal(customResult, ajvResult, `${tc.label}: diverged from Ajv2020`)
  }
})

test('non-finite numbers fail numeric range keywords even without explicit type: number', () => {
  const constraints = [
    { keyword: 'minimum', schema: { minimum: 0 } },
    { keyword: 'maximum', schema: { maximum: 100 } },
    { keyword: 'exclusiveMinimum', schema: { exclusiveMinimum: 0 } },
    { keyword: 'exclusiveMaximum', schema: { exclusiveMaximum: 100 } },
    { keyword: 'multipleOf', schema: { multipleOf: 5 } },
  ]

  for (const { keyword, schema } of constraints) {
    const check = compileSchema(schema)
    for (const value of [Number.NaN, Number.POSITIVE_INFINITY, Number.NEGATIVE_INFINITY]) {
      assert.equal(check(value), false, `${keyword} must reject ${String(value)}`)
      assert.ok(
        check.errors?.some((e) => e.keyword === keyword),
        `${keyword} must report error for ${String(value)}`,
      )
    }
    assert.equal(check(50), true, `${keyword} must accept finite in-range value`)
  }
})
