'use client'
import { flushSync } from 'react-dom'
import { API_BASE, handleResponse } from './api-streamer'

/**
 * Fleet 分层配置（只有控制面有这些接口）：全局配置 ⊕ 节点覆盖 ⊕ 节点本地密钥。
 * 控制面只存、只下发白名单里的键；Cookie、密码留在各节点本机。
 */

/**
 * 能随 Fleet 下发的键，与后端 `redact::VISIBLE_CONFIG_KEYS` 同序。
 * 后端测试 `frontend_key_lists_match` 会读这个文件核对，两边增删必须同步。
 */
export const DELIVERABLE_KEYS = [
  'downloader',
  'recording_dir',
  'sync_save_dir',
  'ffmpeg_path',
  'render_fonts_dir',
  'file_size',
  'segment_time',
  'filtering_threshold',
  'filename_prefix',
  'segment_processor_parallel',
  'uploader',
  'submit_api',
  'lines',
  'threads',
  'max_upload_limit',
  'max_rate_limit_retries',
  'delay',
  'event_loop_interval',
  'checker_sleep',
  'pool1_size',
  'pool2_size',
  'live_merge_minutes',
  'retention_hours',
  'min_free_space',
  'preview_transport',
  'preview_max_minutes',
  'use_live_cover',
  'douyu_cdn',
  'douyu_force_hs',
  'douyu_danmaku',
  'douyu_rate',
  'douyu_codec',
  'douyu_disable_interactive_game',
  'huya_cdn',
  'huya_cdn_fallback',
  'huya_danmaku',
  'huya_max_ratio',
  'huya_protocol',
  'huya_imgplus',
  'huya_mobile_api',
  'huya_codec',
  'douyin_danmaku',
  'douyin_quality',
  'douyin_protocol',
  'douyin_double_screen',
  'douyin_true_origin',
  'cc_protocol',
  'kila_protocol',
  'bilibili_danmaku',
  'bilibili_danmaku_detail',
  'bilibili_danmaku_raw',
  'bilibili_danmaku_preview',
  'bili_protocol',
  'bili_cdn',
  'bili_force_source',
  'bili_liveapi',
  'bili_fallback_api',
  'bili_cdn_fallback',
  'bili_hls_transcode_timeout',
  'bili_replace_cn01',
  'bili_qn',
  'bili_anonymous_origin',
  'youtube_prefer_vcodec',
  'youtube_prefer_acodec',
  'youtube_max_resolution',
  'youtube_max_videosize',
  'youtube_after_date',
  'youtube_before_date',
  'youtube_enable_download_live',
  'youtube_enable_download_playback',
  'youtube_danmaku',
  'ytb_danmaku',
  'twitch_danmaku',
  'twitch_disable_ads',
  'twitcasting_danmaku',
  'twitcasting_quality',
  'loggers_level',
]

/** 跟机器走的键，与后端 `layers::PER_NODE_KEYS` 同序：全局配置不管，只能写进节点覆盖 */
export const PER_NODE_KEYS = [
  'pool1_size',
  'pool2_size',
  'ffmpeg_path',
  'render_fonts_dir',
  'recording_dir',
  'sync_save_dir',
  'min_free_space',
  'loggers_level',
]

export const isPerNode = (key: string) => PER_NODE_KEYS.includes(key)
export const SHARED_KEYS = DELIVERABLE_KEYS.filter((key) => !isPerNode(key))

/** 空间配置页里只在本机填写、不随 Fleet 下发的字段（x-field-id） */
export const LOCAL_SECRET_FIELDS = [
  'user.bili_cookie',
  'user.bili_cookie_file',
  'user.douyin_cookie',
  'user.twitch_cookie',
  'user.youtube_cookie',
  'user.twitcasting_cookie',
  'user.afreecatv_username',
  'user.afreecatv_password',
  'user.niconico-email',
  'user.niconico-password',
  'user.niconico-user-session',
  'user.niconico-purge-credentials',
  'kuaishou_cookie',
  'douyu_cookie',
  'douyu_ltp0',
  'douyu_refresh_device_id',
  'douyu_auto_refresh',
  'douyu_deviceId',
  'twitcasting_password',
]

export type ConfigValues = Record<string, unknown>

/** `GET /v1/fleet/configuration`；条件 `PUT` 的响应多了 `changed` 与 `ignored` */
export interface FleetConfig {
  /** 还没保存过为 0 */
  version: number
  saved: boolean
  updated_at: number | null
  updated_by: number | null
  /** 全部共享键；还没保存过时是默认值，此时节点不收全局配置 */
  config: ConfigValues
  per_node_keys: string[]
  changed?: boolean
  ignored?: string[]
}

export interface ConfigVersion {
  version: number
  config: ConfigValues
  updated_at: number
  updated_by: number | null
}

export interface ConfigHistory {
  keep: number
  /** 新的在前 */
  versions: ConfigVersion[]
}

/** 与后端 `NodeConfigState` 一致 */
export interface NodeConfigState {
  /** 离线为 null；`unsupported` 是节点的 Fleet 协议版本低于 `CONFIG_SINCE`，只收房间不收配置 */
  /** `local`：「本机」节点，用控制面自己的「空间配置」，不收 Fleet 配置 */
  sync: 'unsupported' | 'pending' | 'applied' | 'failed' | 'local' | null
  error: string | null
  /** 节点的 biliup 版本或协议次版本比控制面旧 */
  outdated: boolean
  override_keys: string[]
}

/** `GET /v1/fleet/nodes/{id}/config` */
export interface NodeConfig {
  node_id: number
  override: ConfigValues
  /** 节点应收到的：全局共享键 ⊕ 覆盖 */
  delivered: ConfigValues
  global: FleetConfig
  state: NodeConfigState
}

export const FLEET_CONFIG_KEY = '/v1/fleet/configuration'
export const FLEET_CONFIG_HISTORY_KEY = '/v1/fleet/configuration/history'
export const nodeConfigKey = (id: number) => `/v1/fleet/nodes/${id}/config`

async function putJson<T>(path: string, body: unknown): Promise<T> {
  const res = await fetch(API_BASE + path, {
    method: 'PUT',
    credentials: 'include',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify(body),
  })
  if (res.status === 409) {
    const payload = await res.json().catch(() => ({}))
    throw new FleetConfigConflictError(
      typeof payload.message === 'string' ? payload.message : '配置已被其他管理员更新',
      payload.current,
    )
  }
  await handleResponse(res)
  return res.json()
}

export class FleetConfigConflictError extends Error {
  constructor(message: string, readonly current: unknown) {
    super(message)
    this.name = 'FleetConfigConflictError'
  }
}

export function saveFleetConfig(expectedVersion: number, config: ConfigValues) {
  return putJson<FleetConfig>(FLEET_CONFIG_KEY, { expected_version: expectedVersion, config })
}

export function saveNodeOverride(
  id: number,
  expectedOverride: ConfigValues,
  expectedGlobalVersion: number,
  override: ConfigValues,
) {
  return putJson<{ node_id: number; override: ConfigValues; ignored: string[] }>(nodeConfigKey(id), {
    expected_override: expectedOverride,
    expected_global_version: expectedGlobalVersion,
    override,
  })
}

/** 表单清空后的值：Semi 清空输入框会给 undefined 或空串，接口里一律是 null */
const blank = (value: unknown) => (value === undefined || value === '' ? null : value)
const same = (a: unknown, b: unknown) => JSON.stringify(blank(a)) === JSON.stringify(blank(b))

/** Keep only fields the user changed while rebasing a draft on a freshly loaded form. */
export function mergeConfigDraft(
  latest: ConfigValues,
  previousInitial: ConfigValues,
  draft: ConfigValues,
  exactKeys: string[] = [],
): ConfigValues {
  const merged = { ...latest }
  for (const key of new Set([...Object.keys(previousInitial), ...Object.keys(draft)])) {
    const unchanged = exactKeys.includes(key)
      ? JSON.stringify(draft[key]) === JSON.stringify(previousInitial[key])
      : same(draft[key], previousInitial[key])
    if (!unchanged) merged[key] = draft[key]
  }
  return merged
}

/**
 * 全局配置的请求体：键集合永远是上次保存的那一份（共享键全集），键数不随表单变。
 * 表单里没动过的字段（与挂载后的快照相同）原样回传保存值，避免字段自带的 initValue 或格式换算造成「没改也变」。
 */
export function globalPayload(saved: ConfigValues, initial: ConfigValues, values: ConfigValues): ConfigValues {
  const body: ConfigValues = {}
  for (const key of Object.keys(saved)) {
    body[key] = same(values[key], initial[key]) ? saved[key] : blank(values[key])
  }
  return body
}

/**
 * 节点覆盖的请求体：只含这台节点与全局不同的键。
 * 没动过的字段保留原有覆盖；改动后清空的字段、改成与全局相同的共享字段都撤掉覆盖。
 * 分段大小 / 时长的显式 null 表示关闭这个限制，须保留；undefined / 空串仍表示撤掉覆盖。
 * `global` 为 null 表示还没保存过全局配置（节点不收共享键），这时填了什么就覆盖什么。
 */
export function overridePayload(
  current: ConfigValues,
  initial: ConfigValues,
  values: ConfigValues,
  global: ConfigValues | null,
): ConfigValues {
  const body: ConfigValues = {}
  for (const key of DELIVERABLE_KEYS) {
    const clearable = key === 'file_size' || key === 'segment_time'
    const unchanged = clearable && (values[key] === null || initial[key] === null)
      ? values[key] === initial[key]
      : same(values[key], initial[key])
    if (unchanged) {
      if (key in current) body[key] = current[key]
      continue
    }
    if (clearable && values[key] === null) {
      body[key] = null
      continue
    }
    const value = blank(values[key])
    if (value === null) continue
    if (global && !isPerNode(key) && same(value, global[key])) continue
    body[key] = value
  }
  return body
}

/**
 * 受控节点保存本机密钥的请求体：以服务端当前配置为底，只换掉改动过的密钥字段。
 * 其余字段原样回传，白名单投影不变，本机的只读拦截（409）不会误伤。
 */
export function secretsPayload(entity: ConfigValues, initial: ConfigValues, values: ConfigValues): ConfigValues {
  const body: ConfigValues = { ...entity }
  const user: ConfigValues = { ...((entity.user as ConfigValues | null) ?? {}) }
  let userChanged = false
  const pick = (source: ConfigValues, path: string[]) =>
    path.length === 1 ? source[path[0]] : ((source.user as ConfigValues | undefined) ?? {})[path[1]]
  for (const field of LOCAL_SECRET_FIELDS) {
    const path = field.startsWith('user.') ? ['user', field.slice('user.'.length)] : [field]
    const value = pick(values, path)
    if (same(value, pick(initial, path))) continue
    if (path.length === 1) {
      body[field] = blank(value)
    } else {
      user[path[1]] = blank(value)
      userChanged = true
    }
  }
  if (userChanged) body.user = user
  return body
}

const BADGE_TONES = {
  primary: ['var(--semi-color-primary-light-default)', 'var(--semi-color-primary)'],
  grey: ['var(--semi-color-fill-1)', 'var(--semi-color-text-2)'],
} as const

export interface FieldMarks {
  /** 只显示这些字段（其余带 x-field-id 的字段隐藏，Form.Slot 之类的非字段元素不受影响） */
  show: string[]
  /** 显示但不能改 */
  lock?: string[]
  badges?: { keys: string[]; text: string; tone: keyof typeof BADGE_TONES }[]
}

const fieldSelector = (keys: string[]) => keys.map((key) => `[x-field-id="${key}"]`).join(',')

/**
 * 复用空间配置的表单组件时，按字段 id 生成限定在 `[data-field-scope=scope]` 里的样式：
 * 隐藏不相关的字段、锁住或给字段标签加标记。组件本身不用改。
 */
export function fieldMarksCss(scope: string, marks: FieldMarks): string {
  const root = `[data-field-scope="${scope}"] .semi-form-field`
  const visibleKeys = marks.show.filter(Boolean)
  const rules = [
    visibleKeys.length
      ? `${root}[x-field-id]:not(${fieldSelector(visibleKeys)}){display:none}`
      : `${root}[x-field-id]{display:none}`,
  ]
  const lockedKeys = marks.lock?.filter(Boolean) ?? []
  if (lockedKeys.length) {
    rules.push(`${root}:is(${fieldSelector(lockedKeys)}){opacity:.55;pointer-events:none}`)
  }
  for (const badge of marks.badges ?? []) {
    const badgeKeys = badge.keys.filter(Boolean)
    if (!badgeKeys.length) continue
    const [background, color] = BADGE_TONES[badge.tone]
    rules.push(
      `${root}:is(${fieldSelector(badgeKeys)}) .semi-form-field-label-text::after{content:'${badge.text}';` +
        `display:inline-block;margin-left:6px;padding:0 6px;border-radius:4px;font-size:11px;font-weight:500;` +
        `line-height:18px;vertical-align:1px;background:${background};color:${color}}`,
    )
  }
  return rules.join('\n')
}

/** Semi 把校验错误按字段路径存成嵌套对象或数组（如 { user: { bili_cookie: '…' }, excluded_keywords: ['…'] }），拍平成 x-field-id 形式 */
export function errorFieldPaths(errors: unknown, prefix = ''): string[] {
  if (errors === undefined || errors === null || errors === false || errors === '') {
    return []
  }
  if (typeof errors !== 'object' || '$$typeof' in errors) {
    return prefix ? [prefix] : []
  }
  if (Array.isArray(errors)) {
    return errors.flatMap((item, index) =>
      errorFieldPaths(item, prefix ? `${prefix}[${index}]` : `[${index}]`),
    )
  }
  return Object.entries(errors as Record<string, unknown>).flatMap(([key, value]) =>
    errorFieldPaths(value, prefix ? `${prefix}.${key}` : key),
  )
}

export interface InvalidFieldElement {
  path: string
  el: HTMLElement
}

/** 在指定表单容器内按文档顺序查找校验未通过的字段节点，避免同页抽屉/底页同 x-field-id 串位 */
export function findInvalidFieldElements(
  errors: unknown,
  root?: ParentNode | null,
): { paths: string[]; fields: InvalidFieldElement[] } {
  const paths = errorFieldPaths(errors)
  const container = root ?? (typeof document !== 'undefined' ? document : null)
  if (!container || !paths.length) {
    return { paths, fields: [] }
  }
  const byFieldId = new Map<string, HTMLElement>()
  for (const node of Array.from(container.querySelectorAll<HTMLElement>('.semi-form-field[x-field-id]'))) {
    const id = node.getAttribute('x-field-id')
    if (id && !byFieldId.has(id)) {
      byFieldId.set(id, node)
    }
  }
  const seen = new Set<HTMLElement>()
  const matched: InvalidFieldElement[] = []
  for (const path of paths) {
    const direct = byFieldId.get(path)
    const fallbackPath = !direct ? path.replace(/\[\d+\]$/, '') : path
    const el = direct ?? (fallbackPath !== path ? byFieldId.get(fallbackPath) : undefined)
    if (el && !seen.has(el)) {
      seen.add(el)
      matched.push({ path: direct ? path : fallbackPath, el })
    }
  }
  matched.sort((a, b) => {
    if (typeof a.el.compareDocumentPosition !== 'function') return 0
    return a.el.compareDocumentPosition(b.el) & 4 /* Node.DOCUMENT_POSITION_FOLLOWING */ ? -1 : 1
  })
  return { paths, fields: matched }
}

/** 切换到第一个校验失败字段所在的 Tab / 平台面板，滚动并聚焦首个错误输入控件 */
export function focusFirstInvalidField(
  errors: unknown,
  root?: ParentNode | null,
  options?: {
    onTab?: (tab: string) => void
    onPlatform?: (platform: string) => void
    notify?: (message: string) => void
  },
): { count: number; tab?: string; platform?: string; fieldPath?: string } | null {
  const { paths, fields } = findInvalidFieldElements(errors, root)
  const first = fields[0]
  if (!first && !paths.length) return null
  const count = first ? Math.max(fields.length, paths.length) : paths.length
  const tab = first?.el.closest<HTMLElement>('[data-tab]')?.dataset?.tab
  const platform = first?.el.closest<HTMLElement>('[data-platform]')?.dataset?.platform
  if (first && (tab || platform) && (options?.onTab || options?.onPlatform)) {
    flushSync(() => {
      if (tab) options?.onTab?.(tab)
      if (platform) options?.onPlatform?.(platform)
    })
  }
  if (first) {
    first.el.scrollIntoView?.({ block: 'center', behavior: 'smooth' })
    first.el
      .querySelector<HTMLElement>('input, textarea, [tabindex]:not([tabindex="-1"])')
      ?.focus?.({ preventScroll: true })
  }
  options?.notify?.(
    first
      ? `有 ${count} 项未通过校验，已定位到第一项`
      : `有 ${count} 项未通过校验，请检查标红的字段`,
  )
  return { count, tab, platform, fieldPath: first?.path ?? paths[0] }
}

/** 提取可读的错误文案，避免对 Error 实例直接 JSON.stringify 输出 `error {}` */
export function formatDashboardError(error: unknown): string {
  const parseMessage = (raw: string): string => {
    const trimmed = raw.trim()
    if (!trimmed) return ''
    try {
      const parsed = JSON.parse(trimmed)
      if (parsed && typeof parsed.message === 'string' && parsed.message.trim()) {
        return parsed.message.trim()
      }
    } catch {
      // 纯文本
    }
    return trimmed
  }
  if (error instanceof Error) {
    return parseMessage(error.message) || '加载失败'
  }
  if (typeof error === 'string') {
    return parseMessage(error) || '加载失败'
  }
  if (error && typeof error === 'object' && 'message' in error) {
    const msg = (error as { message?: unknown }).message
    if (typeof msg === 'string') {
      return parseMessage(msg) || '加载失败'
    }
  }
  return '加载失败'
}

/** 相邻两版之间取值不同的键，按白名单顺序 */
export function changedKeys(a: ConfigValues, b: ConfigValues): string[] {
  return DELIVERABLE_KEYS.filter((key) => (key in a || key in b) && !same(a[key], b[key]))
}
