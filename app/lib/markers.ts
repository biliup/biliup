import { mutate, type Arguments, type ScopedMutator } from 'swr'
import { apiFetch, handleResponse } from './api-streamer'

/** GET / POST /v1/sessions/{id}/markers 返回的标记 */
export interface Marker {
  id: number
  session_id: number
  /** 所属场次不变；合并工作台返回的是视图时间，更新时使用这个路由。 */
  view_session_id?: number | null
  source_session_id?: number | null
  /** 场次时间轴上的位置（毫秒） */
  at_ms: number
  label: string
  color: string | null
  /** 打标记的 Web 用户；未开 --auth 时为 null */
  created_by: number | null
  /** Unix 毫秒 */
  created_at: number
  lookback_ms: number
  lookahead_ms: number
}

export const markersUrl = (sessionId: number) => `/v1/sessions/${sessionId}/markers`

/** 相邻小旗共享一个入口，列表保留所有重合标记的鼠标和键盘访问。 */
export function markerClusters(markers: Marker[], from: number, to: number): Marker[][] {
  const clusters: Marker[][] = []
  const distance = Math.max(1, to - from) * 0.018
  for (const marker of markers.filter(marker => marker.at_ms >= from && marker.at_ms <= to).sort((a, b) => a.at_ms - b.at_ms || a.id - b.id)) {
    const previous = clusters.at(-1)
    if (previous && marker.at_ms - previous[0].at_ms < distance) previous.push(marker)
    else clusters.push([marker])
  }
  return clusters
}

/** 401 / 403：`handleResponse` 已经跳登录页或提示过，调用方不必再弹一次 */
export class ReportedError extends Error {}

async function send(url: string, init: RequestInit): Promise<Response> {
  const res = await apiFetch(url, init)
  try {
    return await handleResponse(res)
  } catch (e) {
    if (res.status === 401 || res.status === 403) {
      throw new ReportedError(e instanceof Error ? e.message : String(e))
    }
    throw e
  }
}

async function sendJson<T>(url: string, method: string, body: unknown): Promise<T> {
  const res = await send(url, {
    method,
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify(body),
  })
  return res.json()
}

/** 匹配需要随直播间状态/标记数一起刷新的 SWR 缓存键（完整列表、概览页及分页列表） */
export function isStreamerCacheKey(key?: Arguments): boolean {
  return (
    key === '/v1/streamers' ||
    key === '/v1/overview' ||
    (typeof key === 'string' && (key === '/v1/streamers/page' || key.startsWith('/v1/streamers/page?')))
  )
}

/** 统一失效 `/v1/streamers`、`/v1/overview` 与 `/v1/streamers/page*` 缓存 */
export function revalidateStreamers(mutateFn: ScopedMutator = mutate) {
  return mutateFn(isStreamerCacheKey)
}

/** 卡片、监视器、概览与分页列表上的本场标记数与回看页的标记列表，增删改后各刷新一次 */
function refreshMarkers(sessionId: number, counts = true) {
  void mutate(markersUrl(sessionId))
  if (counts) void revalidateStreamers()
}

/**
 * 按当前画面打一个标记：`pressedAt` 是按下的时刻（`Date.now()`），`latencyMs` 是播放器缓冲里还没播出的时长。
 * 服务端只用 `client_now − pressed_at` 这个差值，不要求本机时钟准。
 */
export async function createLiveMarker(
  sessionId: number,
  { pressedAt, latencyMs }: { pressedAt: number; latencyMs: number | null }
): Promise<Marker> {
  const marker = await sendJson<Marker>(markersUrl(sessionId), 'POST', {
    pressed_at: pressedAt,
    client_now: Date.now(),
    latency_ms: latencyMs,
  })
  refreshMarkers(sessionId)
  return marker
}

/** 回看时按播放器位置打标记：位置本身就是场次时间，不需要服务端换算 */
export async function createMarkerAt(sessionId: number, atMs: number): Promise<Marker> {
  const marker = await sendJson<Marker>(markersUrl(sessionId), 'POST', { at_ms: Math.max(0, Math.round(atMs)) })
  refreshMarkers(sessionId)
  return marker
}

export async function renameMarker(sessionId: number, id: number, label: string, ownerSessionId = sessionId): Promise<Marker> {
  const marker = await sendJson<Marker>(`${markersUrl(sessionId)}/${id}`, 'PATCH', { label })
  refreshMarkers(sessionId, false)
  if (ownerSessionId !== sessionId) refreshMarkers(ownerSessionId, false)
  return marker
}

export async function deleteMarker(sessionId: number, id: number, ownerSessionId = sessionId): Promise<void> {
  await send(`${markersUrl(sessionId)}/${id}`, { method: 'DELETE' })
  refreshMarkers(sessionId)
  if (ownerSessionId !== sessionId) refreshMarkers(ownerSessionId, false)
}

/**
 * 播放器的延迟：缓冲里还没播出的时长（毫秒），即屏幕上这一帧落后于服务端收到它的时间。
 * 中转时就是缓冲深度（见 live-buffer.ts）；直连时浏览器与录制各连 CDN，两边落后 CDN 的程度相近，同样按缓冲深度算。
 * 还没有画面时返回 null。
 */
export function playerLatencyMs(root: HTMLElement | null): number | null {
  const video = root?.querySelector('video')
  if (!video || !video.buffered.length) return null
  const end = video.buffered.end(video.buffered.length - 1)
  const ahead = end - video.currentTime
  return Number.isFinite(ahead) && ahead >= 0 ? Math.round(ahead * 1000) : null
}

/** 场次时间 → `1:02:03` / `2:03` */
export function formatSessionTime(ms: number): string {
  const total = Math.max(0, Math.floor(ms / 1000))
  const h = Math.floor(total / 3600)
  const m = Math.floor((total % 3600) / 60)
  const s = total % 60
  const pad = (n: number) => String(n).padStart(2, '0')
  return h > 0 ? `${h}:${pad(m)}:${pad(s)}` : `${m}:${pad(s)}`
}
