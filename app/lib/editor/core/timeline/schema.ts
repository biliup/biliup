// Zero-eval JSON Schema (Draft 2020-12 subset) validator for browser/WebView CSP compatibility.
// Supports every keyword used by schemas/editor/*.schema.json and builtin/custom module params
// without runtime code generation (no eval / new Function).

export interface SchemaError {
  keyword: string
  instancePath: string
  message: string
  params?: Record<string, unknown>
}

export type SchemaCheck = ((data: unknown) => boolean) & { errors: SchemaError[] | null }

type JsonSchema = boolean | SchemaObject

interface SchemaObject {
  $ref?: string
  type?: string | ReadonlyArray<string>
  const?: unknown
  enum?: ReadonlyArray<unknown>
  allOf?: ReadonlyArray<JsonSchema>
  anyOf?: ReadonlyArray<JsonSchema>
  oneOf?: ReadonlyArray<JsonSchema>
  not?: JsonSchema
  if?: JsonSchema
  then?: JsonSchema
  else?: JsonSchema
  properties?: Readonly<Record<string, JsonSchema>>
  patternProperties?: Readonly<Record<string, JsonSchema>>
  required?: ReadonlyArray<string>
  additionalProperties?: JsonSchema
  unevaluatedProperties?: JsonSchema
  propertyNames?: JsonSchema
  minProperties?: number
  maxProperties?: number
  items?: JsonSchema
  minItems?: number
  maxItems?: number
  uniqueItems?: boolean
  minLength?: number
  maxLength?: number
  pattern?: string
  minimum?: number
  maximum?: number
  exclusiveMinimum?: number
  exclusiveMaximum?: number
  multipleOf?: number
  [key: string]: unknown
}

const regexCache = new Map<string, RegExp>()

function getRegex(pattern: string): RegExp {
  let cached = regexCache.get(pattern)
  if (!cached) {
    cached = new RegExp(pattern, 'u')
    regexCache.set(pattern, cached)
  }
  return cached
}

function isObjectRecord(value: unknown): value is Record<string, unknown> {
  return value !== null && typeof value === 'object' && !Array.isArray(value)
}

function escapePointer(segment: string): string {
  return segment.replace(/~/g, '~0').replace(/\//g, '~1')
}

function joinPointer(base: string, segment: string | number): string {
  return `${base}/${escapePointer(String(segment))}`
}

function codePointLength(value: string): number {
  let length = 0
  for (let i = 0; i < value.length; i++) {
    const code = value.charCodeAt(i)
    if (code >= 0xd800 && code <= 0xdbff && i + 1 < value.length) {
      const next = value.charCodeAt(i + 1)
      if (next >= 0xdc00 && next <= 0xdfff) i++
    }
    length++
  }
  return length
}

function deepEqual(a: unknown, b: unknown): boolean {
  if (a === b) return true
  if (typeof a !== typeof b || a === null || b === null) return false
  if (Array.isArray(a) || Array.isArray(b)) {
    if (!Array.isArray(a) || !Array.isArray(b) || a.length !== b.length) return false
    for (let i = 0; i < a.length; i++) {
      if (!deepEqual(a[i], b[i])) return false
    }
    return true
  }
  if (typeof a === 'object' && typeof b === 'object') {
    const aObj = a as Record<string, unknown>
    const bObj = b as Record<string, unknown>
    const aKeys = Object.keys(aObj)
    const bKeys = Object.keys(bObj)
    if (aKeys.length !== bKeys.length) return false
    for (const key of aKeys) {
      if (!Object.hasOwn(bObj, key) || !deepEqual(aObj[key], bObj[key])) return false
    }
    return true
  }
  return false
}

function matchesType(value: unknown, expected: string): boolean {
  switch (expected) {
    case 'object':
      return isObjectRecord(value)
    case 'array':
      return Array.isArray(value)
    case 'string':
      return typeof value === 'string'
    case 'number':
      return typeof value === 'number' && Number.isFinite(value)
    case 'integer':
      return typeof value === 'number' && Number.isInteger(value)
    case 'boolean':
      return typeof value === 'boolean'
    case 'null':
      return value === null
    default:
      return false
  }
}

function resolveRef(ref: string, root: SchemaObject): JsonSchema {
  let fragment = ref
  if (typeof root.$id === 'string' && ref.startsWith(`${root.$id}#`)) {
    fragment = ref.slice(root.$id.length)
  }
  if (!fragment.startsWith('#')) {
    throw new Error(`Unsupported external JSON Schema $ref: ${ref}`)
  }
  const pointer = fragment.slice(1)
  if (!pointer) return root
  if (!pointer.startsWith('/')) {
    throw new Error(`Unsupported JSON Schema $ref pointer: ${ref}`)
  }
  let current: unknown = root
  for (const raw of pointer.slice(1).split('/')) {
    const token = decodeURIComponent(raw).replace(/~1/g, '/').replace(/~0/g, '~')
    if (Array.isArray(current)) {
      if (!/^(?:0|[1-9]\d*)$/.test(token)) throw new Error(`Invalid array pointer token "${token}" in $ref: ${ref}`)
      const index = Number(token)
      if (index >= current.length) throw new Error(`Unresolved JSON Schema $ref: ${ref}`)
      current = current[index]
    } else if (isObjectRecord(current) && Object.hasOwn(current, token)) {
      current = current[token]
    } else {
      throw new Error(`Unresolved JSON Schema $ref: ${ref}`)
    }
  }
  if (typeof current === 'boolean' || isObjectRecord(current)) {
    return current as JsonSchema
  }
  throw new Error(`JSON Schema $ref did not resolve to a schema: ${ref}`)
}

function mergeEvaluated(target: Set<string>, source: Set<string>): void {
  for (const key of source) target.add(key)
}

function pushError(
  errors: SchemaError[],
  keyword: string,
  instancePath: string,
  message: string,
  params?: Record<string, unknown>,
): void {
  errors.push(params ? { keyword, instancePath, message, params } : { keyword, instancePath, message })
}

const EMPTY_ACTIVE_REFS: ReadonlySet<JsonSchema> = new Set()

function validateNode(
  schema: JsonSchema,
  data: unknown,
  path: string,
  root: SchemaObject,
  errors: SchemaError[],
  evaluatedOut?: Set<string>,
  activeRefs: ReadonlySet<JsonSchema> = EMPTY_ACTIVE_REFS,
): boolean {
  if (typeof schema === 'boolean') {
    if (!schema) {
      pushError(errors, 'false schema', path, 'boolean schema is false')
      return false
    }
    return true
  }

  const startErrors = errors.length
  const localEvaluated = isObjectRecord(data) ? new Set<string>() : undefined

  if (schema.$ref !== undefined) {
    const target = resolveRef(schema.$ref, root)
    if (target === schema || activeRefs.has(target)) {
      pushError(errors, '$ref', path, `circular $ref "${schema.$ref}"`, { ref: schema.$ref })
      return false
    }
    const nextRefs = new Set(activeRefs)
    nextRefs.add(schema)
    nextRefs.add(target)
    const refEvaluated = localEvaluated ? new Set<string>() : undefined
    const refValid = validateNode(target, data, path, root, errors, refEvaluated, nextRefs)
    if (refValid && localEvaluated && refEvaluated) mergeEvaluated(localEvaluated, refEvaluated)
  }

  if (schema.type !== undefined) {
    const types = Array.isArray(schema.type) ? schema.type : [schema.type]
    if (!types.some((t) => matchesType(data, t))) {
      pushError(errors, 'type', path, `must be ${types.join(',')}`, { type: schema.type })
    }
  }

  if (Object.hasOwn(schema, 'const')) {
    if (!deepEqual(data, schema.const)) {
      pushError(errors, 'const', path, 'must be equal to constant', { allowedValue: schema.const })
    }
  }

  if (Array.isArray(schema.enum)) {
    if (!schema.enum.some((allowed) => deepEqual(data, allowed))) {
      pushError(errors, 'enum', path, 'must be equal to one of the allowed values', {
        allowedValues: schema.enum,
      })
    }
  }

  if (typeof data === 'string') {
    if (schema.minLength !== undefined && codePointLength(data) < schema.minLength) {
      pushError(errors, 'minLength', path, `must NOT have fewer than ${schema.minLength} characters`, {
        limit: schema.minLength,
      })
    }
    if (schema.maxLength !== undefined && codePointLength(data) > schema.maxLength) {
      pushError(errors, 'maxLength', path, `must NOT have more than ${schema.maxLength} characters`, {
        limit: schema.maxLength,
      })
    }
    if (schema.pattern !== undefined && !getRegex(schema.pattern).test(data)) {
      pushError(errors, 'pattern', path, `must match pattern "${schema.pattern}"`, {
        pattern: schema.pattern,
      })
    }
  }

  if (typeof data === 'number') {
    const finite = Number.isFinite(data)
    if (schema.minimum !== undefined && (!finite || data < schema.minimum)) {
      pushError(errors, 'minimum', path, `must be >= ${schema.minimum}`, {
        comparison: '>=',
        limit: schema.minimum,
      })
    }
    if (schema.maximum !== undefined && (!finite || data > schema.maximum)) {
      pushError(errors, 'maximum', path, `must be <= ${schema.maximum}`, {
        comparison: '<=',
        limit: schema.maximum,
      })
    }
    if (schema.exclusiveMinimum !== undefined && (!finite || data <= schema.exclusiveMinimum)) {
      pushError(errors, 'exclusiveMinimum', path, `must be > ${schema.exclusiveMinimum}`, {
        comparison: '>',
        limit: schema.exclusiveMinimum,
      })
    }
    if (schema.exclusiveMaximum !== undefined && (!finite || data >= schema.exclusiveMaximum)) {
      pushError(errors, 'exclusiveMaximum', path, `must be < ${schema.exclusiveMaximum}`, {
        comparison: '<',
        limit: schema.exclusiveMaximum,
      })
    }
    if (schema.multipleOf !== undefined) {
      const quotient = data / schema.multipleOf
      if (!Number.isFinite(quotient) || Math.abs(quotient - Math.round(quotient)) > 1e-12) {
        pushError(errors, 'multipleOf', path, `must be multiple of ${schema.multipleOf}`, {
          multipleOf: schema.multipleOf,
        })
      }
    }
  }

  if (Array.isArray(data)) {
    if (schema.minItems !== undefined && data.length < schema.minItems) {
      pushError(errors, 'minItems', path, `must NOT have fewer than ${schema.minItems} items`, {
        limit: schema.minItems,
      })
    }
    if (schema.maxItems !== undefined && data.length > schema.maxItems) {
      pushError(errors, 'maxItems', path, `must NOT have more than ${schema.maxItems} items`, {
        limit: schema.maxItems,
      })
    }
    if (schema.uniqueItems) {
      for (let i = 0; i < data.length; i++) {
        let duplicateAt = -1
        for (let j = i + 1; j < data.length; j++) {
          if (deepEqual(data[i], data[j])) {
            duplicateAt = j
            break
          }
        }
        if (duplicateAt >= 0) {
          pushError(
            errors,
            'uniqueItems',
            path,
            `must NOT have duplicate items (items ## ${duplicateAt} and ${i} are identical)`,
            { i, j: duplicateAt },
          )
          break
        }
      }
    }
    if (schema.items !== undefined) {
      for (let i = 0; i < data.length; i++) {
        validateNode(schema.items, data[i], joinPointer(path, i), root, errors, undefined, new Set())
      }
    }
  }

  if (isObjectRecord(data)) {
    const keys = Object.keys(data)
    if (schema.minProperties !== undefined && keys.length < schema.minProperties) {
      pushError(errors, 'minProperties', path, `must NOT have fewer than ${schema.minProperties} properties`, {
        limit: schema.minProperties,
      })
    }
    if (schema.maxProperties !== undefined && keys.length > schema.maxProperties) {
      pushError(errors, 'maxProperties', path, `must NOT have more than ${schema.maxProperties} properties`, {
        limit: schema.maxProperties,
      })
    }
    if (schema.required !== undefined) {
      for (const reqKey of schema.required) {
        if (!Object.hasOwn(data, reqKey) || data[reqKey] === undefined) {
          pushError(errors, 'required', path, `must have required property '${reqKey}'`, {
            missingProperty: reqKey,
          })
        }
      }
    }
    if (schema.propertyNames !== undefined) {
      for (const key of keys) {
        const nameErrors: SchemaError[] = []
        if (!validateNode(schema.propertyNames, key, path, root, nameErrors, undefined, new Set())) {
          errors.push(...nameErrors)
          pushError(errors, 'propertyNames', path, 'property name must be valid', { propertyName: key })
        }
      }
    }

    const declared = schema.properties
    const matched = new Set<string>()

    if (declared) {
      for (const key of keys) {
        if (!Object.hasOwn(declared, key)) continue
        matched.add(key)
        localEvaluated!.add(key)
        if (data[key] !== undefined) {
          validateNode(declared[key], data[key], joinPointer(path, key), root, errors, undefined, new Set())
        }
      }
    }

    if (schema.patternProperties) {
      for (const [pattern, subSchema] of Object.entries(schema.patternProperties)) {
        const regex = getRegex(pattern)
        for (const key of keys) {
          if (!regex.test(key)) continue
          matched.add(key)
          localEvaluated!.add(key)
          validateNode(subSchema, data[key], joinPointer(path, key), root, errors, undefined, new Set())
        }
      }
    }

    if (schema.additionalProperties !== undefined) {
      for (const key of keys) {
        if (matched.has(key)) continue
        localEvaluated!.add(key)
        if (schema.additionalProperties === false) {
          pushError(errors, 'additionalProperties', path, 'must NOT have additional properties', {
            additionalProperty: key,
          })
        } else if (schema.additionalProperties !== true) {
          validateNode(schema.additionalProperties, data[key], joinPointer(path, key), root, errors, undefined, new Set())
        }
      }
    }
  }

  if (Array.isArray(schema.allOf)) {
    for (const subSchema of schema.allOf) {
      const subEvaluated = localEvaluated ? new Set<string>() : undefined
      const subValid = validateNode(subSchema, data, path, root, errors, subEvaluated, activeRefs)
      if (subValid && localEvaluated && subEvaluated) mergeEvaluated(localEvaluated, subEvaluated)
    }
  }

  if (Array.isArray(schema.anyOf)) {
    const branchErrors: SchemaError[] = []
    let passed = 0
    for (const subSchema of schema.anyOf) {
      const subEvaluated = localEvaluated ? new Set<string>() : undefined
      const localBranchErrors: SchemaError[] = []
      if (validateNode(subSchema, data, path, root, localBranchErrors, subEvaluated, activeRefs)) {
        passed++
        if (localEvaluated && subEvaluated) mergeEvaluated(localEvaluated, subEvaluated)
      } else {
        branchErrors.push(...localBranchErrors)
      }
    }
    if (passed === 0) {
      errors.push(...branchErrors)
      pushError(errors, 'anyOf', path, 'must match a schema in anyOf')
    }
  }

  if (Array.isArray(schema.oneOf)) {
    const passingIndices: number[] = []
    let passingEvaluated: Set<string> | undefined
    const branchErrors: SchemaError[] = []
    for (let i = 0; i < schema.oneOf.length; i++) {
      const subEvaluated = localEvaluated ? new Set<string>() : undefined
      const localBranchErrors: SchemaError[] = []
      if (validateNode(schema.oneOf[i], data, path, root, localBranchErrors, subEvaluated, activeRefs)) {
        passingIndices.push(i)
        passingEvaluated = subEvaluated
      } else {
        branchErrors.push(...localBranchErrors)
      }
    }
    if (passingIndices.length === 1) {
      if (localEvaluated && passingEvaluated) mergeEvaluated(localEvaluated, passingEvaluated)
    } else if (passingIndices.length === 0) {
      errors.push(...branchErrors)
      pushError(errors, 'oneOf', path, 'must match exactly one schema in oneOf', {
        passingSchemas: null,
      })
    } else {
      pushError(errors, 'oneOf', path, 'must match exactly one schema in oneOf', {
        passingSchemas: passingIndices,
      })
    }
  }

  if (schema.not !== undefined) {
    if (validateNode(schema.not, data, path, root, [], undefined, activeRefs)) {
      pushError(errors, 'not', path, 'must NOT be valid')
    }
  }

  if (schema.if !== undefined) {
    const ifEvaluated = localEvaluated ? new Set<string>() : undefined
    const ifValid = validateNode(schema.if, data, path, root, [], ifEvaluated, activeRefs)
    if (ifValid) {
      if (localEvaluated && ifEvaluated) mergeEvaluated(localEvaluated, ifEvaluated)
      if (schema.then !== undefined) {
        const thenEvaluated = localEvaluated ? new Set<string>() : undefined
        const thenValid = validateNode(schema.then, data, path, root, errors, thenEvaluated, activeRefs)
        if (thenValid && localEvaluated && thenEvaluated) mergeEvaluated(localEvaluated, thenEvaluated)
      }
    } else if (schema.else !== undefined) {
      const elseEvaluated = localEvaluated ? new Set<string>() : undefined
      const elseValid = validateNode(schema.else, data, path, root, errors, elseEvaluated, activeRefs)
      if (elseValid && localEvaluated && elseEvaluated) mergeEvaluated(localEvaluated, elseEvaluated)
    }
  }

  if (isObjectRecord(data) && schema.unevaluatedProperties !== undefined) {
    for (const key of Object.keys(data)) {
      if (localEvaluated!.has(key)) continue
      localEvaluated!.add(key)
      if (schema.unevaluatedProperties === false) {
        pushError(errors, 'unevaluatedProperties', path, 'must NOT have unevaluated properties', {
          unevaluatedProperty: key,
        })
      } else if (schema.unevaluatedProperties !== true) {
        validateNode(schema.unevaluatedProperties, data[key], joinPointer(path, key), root, errors, undefined, new Set())
      }
    }
  }

  const valid = errors.length === startErrors
  if (valid && evaluatedOut && localEvaluated) mergeEvaluated(evaluatedOut, localEvaluated)
  return valid
}

export function compileSchema(schema: object | boolean, root?: object): SchemaCheck {
  const rootSchema = (root ?? (typeof schema === 'object' ? schema : {})) as SchemaObject
  const check = ((data: unknown): boolean => {
    const errors: SchemaError[] = []
    const valid = validateNode(schema as JsonSchema, data, '', rootSchema, errors)
    check.errors = valid ? null : errors
    return valid
  }) as SchemaCheck
  check.errors = null
  return check
}
