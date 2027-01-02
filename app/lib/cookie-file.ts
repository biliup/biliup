/**
 * Pure cookie-file parsing, validation, and platform-specific extraction.
 * Zero DOM/React dependencies so Node unit tests can import directly.
 *
 * Security invariants:
 * - Caps file size at 1 MiB to prevent OOM when a user picks a large media file on mobile.
 * - Rejects binary files containing NUL bytes.
 * - Never echoes raw cookie secrets in error messages or warnings.
 */

export const MAX_COOKIE_FILE_BYTES = 1024 * 1024

export type CookieFileFormat =
  | 'biliup-login-json'
  | 'json-array'
  | 'json-object'
  | 'netscape'
  | 'raw-header'
  | 'raw-token'

export interface CookieEntry {
  name: string
  value: string
  domain?: string
  path?: string
  secure?: boolean
  expires?: number
  httpOnly?: boolean
}

export type CookieTarget =
  | 'vod'
  | 'bilibili-login'
  | 'bilibili-header'
  | 'douyin-header'
  | 'douyu-cookie'
  | 'kuaishou-header'
  | 'twitch-token'
  | 'twitcasting-header'
  | 'youtube-netscape'

export interface CookieParseResult {
  value: string
  format: CookieFileFormat
  entryCount: number
  summary: string
  warning?: string
  mid?: number
}

const DOUYIN_KEYS = ['__ac_nonce', '__ac_signature', 'sessionid'] as const
const KUAISHOU_KEYS = [
  'client_key',
  'kuaishou.live.bfb1s',
  'kuaishou.live.web_st',
  'kuaishou.live.web_ph',
  'userId',
] as const

const HOST_ALIASES: Record<string, string> = {
  'b23.tv': 'www.bilibili.com',
  'youtu.be': 'www.youtube.com',
  'v.douyin.com': 'www.douyin.com',
  'iesdouyin.com': 'www.douyin.com',
  'vm.tiktok.com': 'www.tiktok.com',
  'vt.tiktok.com': 'www.tiktok.com',
  'xhslink.com': 'www.xiaohongshu.com',
  'x.com': 'twitter.com',
  'twitter.com': 'x.com',
  'v.kuaishou.com': 'www.kuaishou.com',
}

function cleanDomain(raw: string): string {
  return raw.trim().replace(/^\.+/, '').replace(/\.+$/, '').toLowerCase()
}

export function cookieDomainMatches(host: string, cookieDomain: string): boolean {
  const domain = cleanDomain(cookieDomain)
  if (!domain) return false
  const normalizedHost = cleanDomain(host)
  if (!normalizedHost) return false
  const matches = (h: string) => h === domain || h.endsWith(`.${domain}`)
  if (matches(normalizedHost)) return true
  for (const [aliasHost, target] of Object.entries(HOST_ALIASES)) {
    if (normalizedHost === aliasHost || normalizedHost.endsWith(`.${aliasHost}`)) {
      if (matches(target)) return true
    }
  }
  return false
}

function matchesAnyDomain(entryDomain: string | undefined, allowedHosts: string[]): boolean {
  if (!entryDomain || !entryDomain.trim()) return true
  return allowedHosts.some((host) => cookieDomainMatches(host, entryDomain))
}

function stripBom(raw: string): string {
  return raw.replace(/^\uFEFF/, '')
}

function hasInvalidHeaderChars(text: string): boolean {
  for (let i = 0; i < text.length; i++) {
    const code = text.charCodeAt(i)
    if (code < 0x20 || code === 0x7f) return true
  }
  return false
}

function isValidCookieName(name: string): boolean {
  return name.length > 0 && /^[!#$%&'*+\-.^_`|~0-9A-Za-z]+$/.test(name)
}

function isValidCookieValue(value: string): boolean {
  if (value.includes(';')) return false
  return !hasInvalidHeaderChars(value)
}

function dedupeEntries(entries: CookieEntry[]): CookieEntry[] {
  const map = new Map<string, CookieEntry>()
  for (const entry of entries) {
    const name = entry.name.trim()
    const value = entry.value.trim()
    if (!name || !isValidCookieName(name) || !isValidCookieValue(value)) continue
    map.set(name, { ...entry, name, value })
  }
  return [...map.values()]
}

function formatHeader(entries: CookieEntry[]): string {
  return dedupeEntries(entries)
    .map((e) => `${e.name}=${e.value}`)
    .join('; ')
}

function parseNetscapeLines(text: string): CookieEntry[] | null {
  const lines = text.split(/\r?\n/)
  let sawNetscapeRow = false
  const entries: CookieEntry[] = []

  for (const rawLine of lines) {
    const trimmed = rawLine.trim()
    if (!trimmed) continue
    let httpOnly = false
    let line = trimmed
    if (line.startsWith('#HttpOnly_')) {
      httpOnly = true
      line = line.slice('#HttpOnly_'.length)
    } else if (line.startsWith('#')) {
      continue
    }
    const cols = line.split('\t')
    if (cols.length < 7) continue
    sawNetscapeRow = true
    const domain = cols[0].trim()
    const path = cols[2].trim() || '/'
    const secure = cols[3].trim().toUpperCase() === 'TRUE'
    const expiresNum = Number(cols[4].trim())
    const expires = Number.isFinite(expiresNum) && expiresNum >= 0 ? Math.floor(expiresNum) : 0
    const name = cols[5].trim()
    const value = cols.slice(6).join('\t').trim()
    if (!name) continue
    entries.push({ name, value, domain, path, secure, expires, httpOnly })
  }

  return sawNetscapeRow ? entries : null
}

function parseRawHeaderPairs(text: string): CookieEntry[] | null {
  const stripped = text
    .trim()
    .replace(/^cookie\s*:\s*/i, '')
    .trim()
  if (!stripped || stripped.includes('\n') || stripped.includes('\r') || stripped.includes('\t')) {
    return null
  }
  if (stripped.startsWith('{') || stripped.startsWith('[')) return null
  if (!stripped.includes('=')) return null

  const entries: CookieEntry[] = []
  for (const part of stripped.split(';')) {
    const piece = part.trim()
    if (!piece) continue
    const eq = piece.indexOf('=')
    if (eq <= 0) return null
    const name = piece.slice(0, eq).trim()
    const value = piece.slice(eq + 1).trim()
    if (!isValidCookieName(name) || !isValidCookieValue(value)) return null
    entries.push({ name, value })
  }
  return entries.length > 0 ? entries : null
}

interface DetectedCookieDocument {
  format: CookieFileFormat
  entries: CookieEntry[]
  cleanedText: string
  mid?: number
}

function extractBiliupLoginInfo(parsed: unknown): { entries: CookieEntry[]; mid: number } | null {
  if (!parsed || typeof parsed !== 'object' || Array.isArray(parsed)) return null
  const obj = parsed as Record<string, unknown>
  const cookieInfo = obj.cookie_info
  const tokenInfo = obj.token_info
  if (!cookieInfo || typeof cookieInfo !== 'object' || Array.isArray(cookieInfo)) return null
  if (!tokenInfo || typeof tokenInfo !== 'object' || Array.isArray(tokenInfo)) return null

  const cookies = (cookieInfo as Record<string, unknown>).cookies
  const mid = Number((tokenInfo as Record<string, unknown>).mid)
  const accessToken = (tokenInfo as Record<string, unknown>).access_token
  const refreshToken = (tokenInfo as Record<string, unknown>).refresh_token
  if (
    !Array.isArray(cookies) ||
    cookies.length === 0 ||
    !Number.isSafeInteger(mid) ||
    mid <= 0 ||
    typeof accessToken !== 'string' ||
    !accessToken.trim() ||
    typeof refreshToken !== 'string' ||
    !refreshToken.trim()
  ) {
    return null
  }

  const entries: CookieEntry[] = []
  for (const item of cookies) {
    if (!item || typeof item !== 'object') continue
    const rec = item as Record<string, unknown>
    if (typeof rec.name === 'string' && typeof rec.value === 'string' && rec.name.trim()) {
      entries.push({
        name: rec.name.trim(),
        value: rec.value.trim(),
        domain: typeof rec.domain === 'string' ? rec.domain : '.bilibili.com',
      })
    }
  }
  if (entries.length === 0) return null
  return { entries, mid }
}

function parseJsonArrayEntries(items: unknown[]): CookieEntry[] {
  const entries: CookieEntry[] = []
  for (const item of items) {
    if (!item || typeof item !== 'object' || Array.isArray(item)) continue
    const rec = item as Record<string, unknown>
    if (typeof rec.name !== 'string' || typeof rec.value !== 'string') continue
    const name = rec.name.trim()
    const value = rec.value.trim()
    if (!name) continue
    const rawExp = rec.expirationDate ?? rec.expires ?? rec.expiry
    const expNum = typeof rawExp === 'number' && Number.isFinite(rawExp) ? Math.floor(rawExp) : 0
    entries.push({
      name,
      value,
      domain: typeof rec.domain === 'string' ? rec.domain.trim() : undefined,
      path: typeof rec.path === 'string' ? rec.path.trim() || '/' : '/',
      secure: Boolean(rec.secure),
      httpOnly: Boolean(rec.httpOnly),
      expires: expNum > 0 ? expNum : 0,
    })
  }
  return entries
}

function detectCookieDocument(raw: string): DetectedCookieDocument | null {
  const cleanedText = stripBom(raw).trim()
  if (!cleanedText) return null

  if (cleanedText.startsWith('{') || cleanedText.startsWith('[')) {
    let parsed: unknown
    try {
      parsed = JSON.parse(cleanedText)
    } catch {
      return null
    }

    const biliLogin = extractBiliupLoginInfo(parsed)
    if (biliLogin) {
      return {
        format: 'biliup-login-json',
        entries: biliLogin.entries,
        cleanedText,
        mid: biliLogin.mid,
      }
    }

    if (Array.isArray(parsed)) {
      const entries = parseJsonArrayEntries(parsed)
      if (entries.length === 0) return null
      return { format: 'json-array', entries, cleanedText }
    }

    if (parsed && typeof parsed === 'object') {
      const rec = parsed as Record<string, unknown>
      if (Array.isArray(rec.cookies)) {
        const entries = parseJsonArrayEntries(rec.cookies)
        if (entries.length > 0) {
          return { format: 'json-array', entries, cleanedText: JSON.stringify(entries) }
        }
      }
      const entries: CookieEntry[] = []
      const keys = Object.keys(rec)
      if (keys.length === 0) return null
      for (const k of keys) {
        const v = rec[k]
        if (typeof v !== 'string' && typeof v !== 'number' && typeof v !== 'boolean') {
          return null
        }
        const name = k.trim()
        const value = String(v).trim()
        if (!isValidCookieName(name) || !isValidCookieValue(value)) return null
        entries.push({ name, value })
      }
      return entries.length > 0 ? { format: 'json-object', entries, cleanedText } : null
    }
    return null
  }

  const netscapeEntries = parseNetscapeLines(cleanedText)
  if (netscapeEntries && netscapeEntries.length > 0) {
    return { format: 'netscape', entries: netscapeEntries, cleanedText }
  }

  const rawPairs = parseRawHeaderPairs(cleanedText)
  if (rawPairs && rawPairs.length > 0) {
    return { format: 'raw-header', entries: rawPairs, cleanedText }
  }

  // Single-line bare token (e.g. Twitch auth-token saved directly in a .txt file)
  if (
    !cleanedText.includes('\n') &&
    !cleanedText.includes('\r') &&
    !cleanedText.includes('\t') &&
    !cleanedText.includes(' ') &&
    !cleanedText.includes('=') &&
    !cleanedText.includes(';') &&
    !hasInvalidHeaderChars(cleanedText) &&
    cleanedText.length >= 6 &&
    cleanedText.length <= 512
  ) {
    return {
      format: 'raw-token',
      entries: [{ name: 'token', value: cleanedText }],
      cleanedText,
    }
  }

  return null
}

/**
 * Converts CookieEntry rows to a standard 7-column Netscape cookies.txt string.
 */
export function cookieEntriesToNetscape(entries: CookieEntry[], defaultDomain = '.youtube.com'): string {
  const lines = ['# Netscape HTTP Cookie File']
  for (const entry of entries) {
    const name = entry.name.trim()
    const value = entry.value.trim()
    if (!name || hasInvalidHeaderChars(name) || hasInvalidHeaderChars(value)) continue
    const rawDomain = (entry.domain && entry.domain.trim()) || defaultDomain
    const domain = rawDomain.startsWith('.') ? rawDomain : `.${rawDomain}`
    const includeSubdomains = domain.startsWith('.') ? 'TRUE' : 'FALSE'
    const path = (entry.path && entry.path.trim()) || '/'
    const secure = entry.secure ? 'TRUE' : 'FALSE'
    const expires = entry.expires && entry.expires > 0 ? String(Math.floor(entry.expires)) : '0'
    const prefix = entry.httpOnly ? '#HttpOnly_' : ''
    lines.push(`${prefix}${domain}\t${includeSubdomains}\t${path}\t${secure}\t${expires}\t${name}\t${value}`)
  }
  return `${lines.join('\n')}\n`
}

export function validateBiliLoginJson(raw: string): { mid: number; cleaned: string; entryCount: number } {
  const cleaned = stripBom(raw).trim()
  if (!cleaned) {
    throw new Error('所选文件为空，请选择有效的 B 站 cookies.json 凭据文件')
  }
  if (cleaned.includes('\0')) {
    throw new Error('所选文件似乎是二进制文件，请选择文本格式的 cookies.json')
  }
  let parsed: unknown
  try {
    parsed = JSON.parse(cleaned)
  } catch {
    throw new Error(
      '该文件不是 biliup 登录凭据（cookies.json）。B 站投稿账号需要由 biliup login 或扫码登录生成的 JSON 文件（包含 cookie_info 与 token_info）；如仅用于录播或下载，请在「视频下载」或「空间配置 → 哔哩哔哩 Cookie 文本」中导入。',
    )
  }
  const login = extractBiliupLoginInfo(parsed)
  if (!login) {
    throw new Error(
      '该文件缺少 B 站投稿所需的 token_info 或 cookie_info。请导入由 biliup login 或扫码登录生成的 cookies.json 文件。',
    )
  }
  return { mid: login.mid, cleaned, entryCount: login.entries.length }
}

function formatSummary(doc: DetectedCookieDocument): string {
  switch (doc.format) {
    case 'biliup-login-json':
      return `B 站凭据 JSON${doc.mid ? ` (UID ${doc.mid})` : ''} · ${doc.entries.length} 条`
    case 'netscape':
      return `Netscape cookies.txt · ${doc.entries.length} 条`
    case 'json-array':
      return `Cookie JSON 数组 · ${doc.entries.length} 条`
    case 'json-object':
      return `Cookie JSON · ${doc.entries.length} 条`
    case 'raw-header':
      return `Cookie 文本 · ${doc.entries.length} 项`
    case 'raw-token':
      return 'Token 文本'
  }
}

function extractPreferredKeys(
  entries: CookieEntry[],
  allowedHosts: string[],
  preferredKeys: readonly string[],
  platformLabel: string,
): { header: string; count: number; warning?: string } {
  const domainMatched = entries.filter((e) => matchesAnyDomain(e.domain, allowedHosts))
  const pool = domainMatched.length > 0 ? domainMatched : entries
  const byName = new Map<string, CookieEntry>()
  for (const e of dedupeEntries(pool)) {
    byName.set(e.name, e)
  }
  const preferred = preferredKeys
    .map((key) => byName.get(key))
    .filter((entry): entry is CookieEntry => Boolean(entry))

  if (preferred.length > 0) {
    return {
      header: `${preferred.map((e) => `${e.name}=${e.value}`).join(';')};`,
      count: preferred.length,
    }
  }

  if (domainMatched.length === 0) {
    throw new Error(`文件中未找到 ${platformLabel} 相关的 Cookie 字段`)
  }
  const fallback = dedupeEntries(domainMatched)
  if (fallback.length === 0) {
    throw new Error(`文件中未找到有效的 ${platformLabel} Cookie`)
  }
  return {
    header: formatHeader(fallback),
    count: fallback.length,
    warning: `未检测到 ${platformLabel} 推荐的核心字段，已导入该域名下全部 ${fallback.length} 条 Cookie`,
  }
}

/**
 * Parses raw cookie file text according to the destination UI surface (`target`).
 */
export function parseCookieFileContent(raw: string, target: CookieTarget): CookieParseResult {
  if (raw.includes('\0')) {
    throw new Error('所选文件包含二进制内容，请选择文本或 JSON 格式的 Cookie 文件')
  }
  const cleaned = stripBom(raw).trim()
  if (!cleaned) {
    throw new Error('所选文件为空，请选择包含有效 Cookie 的文件')
  }

  if (target === 'bilibili-login') {
    const info = validateBiliLoginJson(cleaned)
    return {
      value: info.cleaned,
      format: 'biliup-login-json',
      entryCount: info.entryCount,
      mid: info.mid,
      summary: `B 站凭据 JSON (UID ${info.mid})`,
    }
  }

  const doc = detectCookieDocument(cleaned)
  if (!doc) {
    throw new Error('无法识别的 Cookie 文件格式，支持 Netscape cookies.txt、浏览器导出的 Cookie JSON 或 name=value 文本')
  }

  if (target === 'vod') {
    if (doc.format === 'raw-token') {
      throw new Error('无法识别为有效 Cookie，请选择包含 name=value、Netscape cookies.txt 或 Cookie JSON 的文件')
    }
    const value = doc.format === 'json-object' ? formatHeader(doc.entries) : doc.cleanedText
    return {
      value,
      format: doc.format,
      entryCount: doc.entries.length,
      summary: formatSummary(doc),
      mid: doc.mid,
    }
  }

  if (target === 'bilibili-header') {
    if (doc.format === 'raw-token') {
      throw new Error('文件中未找到 B 站 Cookie 键值对')
    }
    const matched = doc.entries.filter((e) => matchesAnyDomain(e.domain, ['www.bilibili.com', 'live.bilibili.com']))
    if (matched.length === 0) {
      throw new Error('文件中未找到 B 站（bilibili.com）相关的 Cookie')
    }
    const header = formatHeader(matched)
    if (!header) throw new Error('文件中未找到有效的 B 站 Cookie')
    return {
      value: header,
      format: doc.format,
      entryCount: dedupeEntries(matched).length,
      summary: `已导入 ${dedupeEntries(matched).length} 条 B 站 Cookie`,
      mid: doc.mid,
    }
  }

  if (target === 'douyin-header') {
    if (doc.format === 'raw-token') {
      throw new Error('文件中未找到抖音 Cookie 键值对')
    }
    const res = extractPreferredKeys(
      doc.entries,
      ['www.douyin.com', 'live.douyin.com', 'iesdouyin.com'],
      DOUYIN_KEYS,
      '抖音',
    )
    return {
      value: res.header,
      format: doc.format,
      entryCount: res.count,
      summary: `已导入 ${res.count} 条抖音 Cookie`,
      warning: res.warning,
    }
  }

  if (target === 'kuaishou-header') {
    if (doc.format === 'raw-token') {
      throw new Error('文件中未找到快手 Cookie 键值对')
    }
    const res = extractPreferredKeys(
      doc.entries,
      ['www.kuaishou.com', 'live.kuaishou.com'],
      KUAISHOU_KEYS,
      '快手',
    )
    return {
      value: res.header,
      format: doc.format,
      entryCount: res.count,
      summary: `已导入 ${res.count} 条快手 Cookie`,
      warning: res.warning,
    }
  }

  if (target === 'douyu-cookie') {
    if (doc.format === 'raw-token') {
      throw new Error('文件中未找到斗鱼 Cookie 键值对')
    }
    if (doc.format === 'raw-header' || doc.format === 'json-object') {
      const header = formatHeader(doc.entries)
      if (!header) throw new Error('文件中未找到有效的斗鱼 Cookie')
      return {
        value: header,
        format: doc.format,
        entryCount: dedupeEntries(doc.entries).length,
        summary: `已导入 ${dedupeEntries(doc.entries).length} 条斗鱼 Cookie`,
      }
    }
    // Preserve JSON array structure (or convert Netscape with passport.douyu.com to JSON array)
    // so DouyuCookieKeeper automatically extracts LTP0 and dy_did for auto-refresh!
    const douyuEntries = doc.entries.filter((e) => {
      if (!e.domain) return true
      const d = cleanDomain(e.domain)
      return d === 'douyu.com' || d === 'www.douyu.com' || d === 'passport.douyu.com'
    })
    if (douyuEntries.length === 0) {
      throw new Error('文件中未找到斗鱼（douyu.com）相关的 Cookie')
    }
    const hasPassport = douyuEntries.some((e) => e.domain && cleanDomain(e.domain) === 'passport.douyu.com')
    if (doc.format === 'json-array' || hasPassport) {
      const compact = douyuEntries
        .filter((e) => isValidCookieName(e.name) && isValidCookieValue(e.value))
        .map((e) => (e.domain ? { name: e.name, value: e.value, domain: e.domain } : { name: e.name, value: e.value }))
      if (compact.length === 0) throw new Error('文件中未找到有效的斗鱼 Cookie')
      return {
        value: JSON.stringify(compact),
        format: doc.format,
        entryCount: compact.length,
        summary: hasPassport
          ? `已导入 ${compact.length} 条斗鱼 Cookie（含自动续期凭据）`
          : `已导入 ${compact.length} 条斗鱼 Cookie`,
      }
    }
    const header = formatHeader(douyuEntries)
    if (!header) throw new Error('文件中未找到有效的斗鱼 Cookie')
    return {
      value: header,
      format: doc.format,
      entryCount: dedupeEntries(douyuEntries).length,
      summary: `已导入 ${dedupeEntries(douyuEntries).length} 条斗鱼 Cookie`,
    }
  }

  if (target === 'twitch-token') {
    if (doc.format === 'raw-token') {
      return {
        value: doc.cleanedText,
        format: 'raw-token',
        entryCount: 1,
        summary: '已导入 Twitch auth-token',
      }
    }
    const twitchEntries = doc.entries.filter((e) => matchesAnyDomain(e.domain, ['www.twitch.tv', 'twitch.tv']))
    const tokenEntry =
      twitchEntries.find((e) => e.name.toLowerCase() === 'auth-token') ??
      doc.entries.find((e) => e.name.toLowerCase() === 'auth-token')
    if (!tokenEntry || !tokenEntry.value.trim()) {
      throw new Error('文件中未找到 Twitch 的 auth-token 字段，请确认已登录 twitch.tv 后导出')
    }
    return {
      value: tokenEntry.value.trim(),
      format: doc.format,
      entryCount: 1,
      summary: '已提取 Twitch auth-token',
    }
  }

  if (target === 'twitcasting-header') {
    if (doc.format === 'raw-token') {
      throw new Error('文件中未找到 TwitCasting Cookie 键值对')
    }
    const matched = doc.entries.filter((e) => matchesAnyDomain(e.domain, ['twitcasting.tv']))
    if (matched.length === 0) {
      throw new Error('文件中未找到 TwitCasting（twitcasting.tv）相关的 Cookie')
    }
    const header = formatHeader(matched)
    if (!header) throw new Error('文件中未找到有效的 TwitCasting Cookie')
    return {
      value: header,
      format: doc.format,
      entryCount: dedupeEntries(matched).length,
      summary: `已导入 ${dedupeEntries(matched).length} 条 TwitCasting Cookie`,
    }
  }

  // target === 'youtube-netscape'
  if (doc.format === 'raw-token') {
    throw new Error('YouTube Cookie 需要 Netscape cookies.txt 或浏览器导出的 Cookie JSON 文件')
  }
  if (doc.format === 'netscape') {
    return {
      value: doc.cleanedText.endsWith('\n') ? doc.cleanedText : `${doc.cleanedText}\n`,
      format: 'netscape',
      entryCount: doc.entries.length,
      summary: `Netscape cookies.txt · ${doc.entries.length} 条`,
    }
  }
  if (doc.format === 'biliup-login-json') {
    throw new Error('这是 B 站登录凭据文件，不能用于 YouTube，请选择 YouTube 的 cookies.txt 或 JSON 文件')
  }
  const ytEntries = doc.entries.filter((e) =>
    matchesAnyDomain(e.domain, ['www.youtube.com', 'youtube.com', 'google.com', 'accounts.google.com']),
  )
  const chosen = ytEntries.length > 0 ? ytEntries : doc.entries
  const netscape = cookieEntriesToNetscape(chosen, '.youtube.com')
  return {
    value: netscape,
    format: doc.format,
    entryCount: chosen.length,
    summary: `已转换为 Netscape 格式 · ${chosen.length} 条`,
    warning:
      doc.format === 'raw-header'
        ? '已将文本 Cookie 转换为 Netscape cookies.txt，如登录态不完整建议使用浏览器插件导出标准 cookies.txt'
        : undefined,
  }
}

function readBlobText(file: Blob): Promise<string> {
  if (typeof file.text === 'function') {
    return file.text()
  }
  return new Promise((resolve, reject) => {
    const reader = new FileReader()
    reader.onload = () => resolve(typeof reader.result === 'string' ? reader.result : '')
    reader.onerror = () => reject(new Error('无法读取所选文件'))
    reader.readAsText(file, 'utf-8')
  })
}

export async function readCookieFile(file: File, target: CookieTarget): Promise<CookieParseResult> {
  if (file.size === 0) {
    throw new Error('所选文件为空，请选择包含 Cookie 的文件')
  }
  if (file.size > MAX_COOKIE_FILE_BYTES) {
    throw new Error('文件过大（超过 1 MB），请确认选择的是 Cookie 文本或 JSON 文件')
  }
  const raw = await readBlobText(file)
  return parseCookieFileContent(raw, target)
}
