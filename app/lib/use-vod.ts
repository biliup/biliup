import useSWR from 'swr'
import { API_BASE, apiFetch, fetcher, handleResponse, type StudioEntity } from './api-streamer'

/* ============ VOD 后端 REST API 契约类型（与 crates/biliup/src/downloader/vod/types.rs 一一对应） ============ */

export interface VodPlatformMeta {
  id: string
  name: string
  display_name: string
  example_urls: string[]
  supports_quality_selection: boolean
  supports_multi_page: boolean
}

export interface VodPage {
  /** 1-based 分 P 序号 */
  index: number
  title: string
  duration_secs: number | null
  url: string | null
}

export type VodStreamKind =
  | {
      type: 'progressive'
      url: string
      backup_urls?: string[]
    }
  | {
      type: 'dash'
      video_url: string
      video_backup_urls?: string[]
      audio_url: string | null
      audio_backup_urls?: string[]
    }
  | {
      type: 'hls'
      manifest_url: string
      audio_manifest_url: string | null
    }

export interface VodFormat {
  format_id: string
  label: string
  quality_rank: number
  width: number | null
  height: number | null
  fps: number | null
  vcodec: string | null
  acodec: string | null
  bitrate_kbps: number | null
  filesize: number | null
  ext: string
  kind: VodStreamKind
  requires_login: boolean
  audio_only: boolean
}

export interface VodInfo {
  platform: string
  id: string
  title: string
  uploader: string | null
  duration_secs: number | null
  cover_url: string | null
  webpage_url: string
  description: string | null
  current_page: number | null
  pages: VodPage[]
  formats: VodFormat[]
}

export type VodTaskId = number | string

export type VodTaskStatus =
  | 'queued'
  | 'probing'
  | 'downloading'
  | 'muxing'
  | 'completed'
  | 'failed'
  | 'canceled'
  | 'cancelled'

export interface VodTaskView {
  id: VodTaskId
  url: string
  platform: string
  title: string
  uploader: string | null
  cover_url: string | null
  duration_secs: number | null
  page_index: number | null
  format_id: string | null
  format_label: string | null
  ext: string | null
  status: VodTaskStatus
  stage: string | null
  downloaded_bytes: number
  total_bytes: number | null
  speed_bytes_per_sec: number
  segments_done: number | null
  segments_total: number | null
  file_name: string | null
  output_path: string | null
  error: string | null
  created_at: string | number
  updated_at: string | number
  completed_at: string | number | null
}

export interface VodProbeRequest {
  url: string
  page?: number
  cookie?: string
}

export interface VodCreateTaskRequest {
  url: string
  format_id?: string
  quality?: string
  page?: number
  filename?: string
  cookie?: string
}

export interface VodUploadRequest {
  template_id: number
  title?: string
}

export interface VodUploadResponse {
  ok: boolean
  message: string
}

/* ============ 默认平台回退列表（接口加载中或暂不可用时显示） ============ */

export const DEFAULT_VOD_PLATFORMS: VodPlatformMeta[] = [
  {
    id: 'bilibili',
    name: 'bilibili',
    display_name: 'B 站',
    example_urls: ['https://www.bilibili.com/video/BV1xx411c7mD'],
    supports_quality_selection: true,
    supports_multi_page: true,
  },
  {
    id: 'youtube',
    name: 'youtube',
    display_name: 'YouTube',
    example_urls: ['https://www.youtube.com/watch?v=dQw4w9WgXcQ'],
    supports_quality_selection: true,
    supports_multi_page: false,
  },
  {
    id: 'douyin',
    name: 'douyin',
    display_name: '抖音',
    example_urls: ['https://www.douyin.com/video/7000000000000000000'],
    supports_quality_selection: true,
    supports_multi_page: false,
  },
  {
    id: 'tiktok',
    name: 'tiktok',
    display_name: 'TikTok',
    example_urls: ['https://www.tiktok.com/@user/video/7000000000000000000'],
    supports_quality_selection: true,
    supports_multi_page: false,
  },
  {
    id: 'twitter',
    name: 'twitter',
    display_name: 'X (Twitter)',
    example_urls: ['https://x.com/user/status/1000000000000000000'],
    supports_quality_selection: true,
    supports_multi_page: false,
  },
  {
    id: 'twitch',
    name: 'twitch',
    display_name: 'Twitch',
    example_urls: ['https://www.twitch.tv/videos/1000000000'],
    supports_quality_selection: true,
    supports_multi_page: false,
  },
  {
    id: 'acfun',
    name: 'AcFun',
    display_name: 'AcFun',
    example_urls: ['https://www.acfun.cn/v/ac12345678'],
    supports_quality_selection: true,
    supports_multi_page: true,
  },
  {
    id: 'kuaishou',
    name: 'kuaishou',
    display_name: '快手',
    example_urls: ['https://www.kuaishou.com/short-video/xxxx'],
    supports_quality_selection: false,
    supports_multi_page: false,
  },
  {
    id: 'xiaohongshu',
    name: 'xiaohongshu',
    display_name: '小红书',
    example_urls: ['https://www.xiaohongshu.com/explore/xxxx'],
    supports_quality_selection: false,
    supports_multi_page: false,
  },
  {
    id: 'weibo',
    name: 'weibo',
    display_name: '微博',
    example_urls: ['https://weibo.com/tv/show/1034:xxxx'],
    supports_quality_selection: true,
    supports_multi_page: false,
  },
  {
    id: 'vimeo',
    name: 'Vimeo',
    display_name: 'Vimeo',
    example_urls: ['https://vimeo.com/76979871'],
    supports_quality_selection: true,
    supports_multi_page: false,
  },
  {
    id: 'direct',
    name: 'Direct',
    display_name: '直链 / HLS / 通用网页',
    example_urls: ['https://example.com/video.mp4'],
    supports_quality_selection: true,
    supports_multi_page: false,
  },
]

/* ============ SWR Hooks ============ */

export const VOD_PLATFORMS_KEY = '/v1/vod/platforms'
export const VOD_TASKS_KEY = '/v1/vod/tasks'
export const UPLOAD_TEMPLATES_KEY = '/v1/upload/streamers'

export const ACTIVE_POLL_MS = 1000
export const IDLE_POLL_MS = 8000

export function isVodTaskActive(status: VodTaskStatus | string): boolean {
  return (
    status === 'queued' ||
    status === 'probing' ||
    status === 'downloading' ||
    status === 'muxing'
  )
}

export function isVodTaskCanceled(status: VodTaskStatus | string): boolean {
  return status === 'canceled' || status === 'cancelled'
}

export function useVodPlatforms() {
  const { data, error, isLoading } = useSWR<VodPlatformMeta[]>(VOD_PLATFORMS_KEY, fetcher, {
    revalidateOnFocus: false,
    dedupingInterval: 60_000,
    shouldRetryOnError: false,
  })
  return {
    platforms: data && data.length > 0 ? data : DEFAULT_VOD_PLATFORMS,
    isFallback: !data || data.length === 0,
    error,
    isLoading,
  }
}

export function useVodTasks() {
  const { data, error, isLoading, isValidating, mutate } = useSWR<VodTaskView[]>(
    VOD_TASKS_KEY,
    fetcher,
    {
      refreshInterval: (latest) =>
        latest?.some((task) => isVodTaskActive(task.status)) ? ACTIVE_POLL_MS : IDLE_POLL_MS,
      revalidateOnFocus: true,
    },
  )
  return {
    tasks: data ?? [],
    error,
    isLoading,
    isValidating,
    mutate,
  }
}

export function useUploadTemplates(enabled: boolean) {
  const { data, error, isLoading, mutate } = useSWR<StudioEntity[]>(
    enabled ? UPLOAD_TEMPLATES_KEY : null,
    fetcher,
    {
      revalidateOnFocus: false,
      dedupingInterval: 15_000,
    },
  )
  return {
    templates: data ?? [],
    error,
    isLoading,
    mutate,
  }
}

/* ============ API 请求方法 ============ */

export async function probeVod(
  body: VodProbeRequest,
  options?: { signal?: AbortSignal },
): Promise<VodInfo> {
  const res = await apiFetch('/v1/vod/probe', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify(body),
    signal: options?.signal,
  })
  await handleResponse(res)
  return res.json()
}

export async function createVodTask(body: VodCreateTaskRequest): Promise<VodTaskView> {
  const res = await apiFetch('/v1/vod/tasks', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify(body),
  })
  await handleResponse(res)
  return res.json()
}

export async function cancelVodTask(id: VodTaskId): Promise<VodTaskView> {
  const res = await apiFetch(`/v1/vod/tasks/${encodeURIComponent(String(id))}/cancel`, {
    method: 'POST',
  })
  await handleResponse(res)
  return res.json()
}

export async function retryVodTask(id: VodTaskId): Promise<VodTaskView> {
  const res = await apiFetch(`/v1/vod/tasks/${encodeURIComponent(String(id))}/retry`, {
    method: 'POST',
  })
  await handleResponse(res)
  return res.json()
}

export async function deleteVodTask(id: VodTaskId, deleteFile: boolean): Promise<void> {
  const res = await apiFetch(
    `/v1/vod/tasks/${encodeURIComponent(String(id))}?delete_file=${deleteFile ? 'true' : 'false'}`,
    { method: 'DELETE' },
  )
  await handleResponse(res)
}

export async function uploadVodTask(
  id: VodTaskId,
  body: VodUploadRequest,
): Promise<VodUploadResponse> {
  const res = await apiFetch(`/v1/vod/tasks/${encodeURIComponent(String(id))}/upload`, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify(body),
  })
  await handleResponse(res)
  return res.json()
}

export function getVodFileUrl(id: VodTaskId, download = false): string {
  const base = `${API_BASE}/v1/vod/tasks/${encodeURIComponent(String(id))}/file`
  return download ? `${base}?download=1` : base
}

/* ============ 格式化辅助工具 ============ */

export function parseVodErrorMessage(err: unknown, fallback = '操作失败，请稍后重试'): string {
  const raw = err instanceof Error ? err.message : typeof err === 'string' ? err : ''
  const trimmed = raw.trim()
  if (!trimmed) return fallback
  try {
    const parsed: unknown = JSON.parse(trimmed)
    if (parsed && typeof parsed === 'object') {
      const record = parsed as { message?: unknown; error?: unknown }
      if (typeof record.message === 'string' && record.message.trim()) return record.message.trim()
      if (typeof record.error === 'string' && record.error.trim()) return record.error.trim()
    }
  } catch {
    // 非 JSON 文本直接返回
  }
  return trimmed
}

export function formatVodDuration(secs?: number | null): string {
  if (secs === null || secs === undefined || !Number.isFinite(secs) || secs < 0) return '—'
  const total = Math.floor(secs)
  const h = Math.floor(total / 3600)
  const m = Math.floor((total % 3600) / 60)
  const s = total % 60
  const pad = (n: number) => String(n).padStart(2, '0')
  return h > 0 ? `${h}:${pad(m)}:${pad(s)}` : `${pad(m)}:${pad(s)}`
}

export function formatVodBytes(bytes?: number | null): string {
  if (bytes === null || bytes === undefined || !Number.isFinite(bytes) || bytes < 0) return '—'
  if (bytes < 1000) return `${Math.round(bytes)} B`
  if (bytes < 1_000_000) return `${(bytes / 1000).toFixed(1)} KB`
  if (bytes < 1_000_000_000) return `${(bytes / 1_000_000).toFixed(1)} MB`
  return `${(bytes / 1_000_000_000).toFixed(2)} GB`
}

export function formatVodSpeed(bytesPerSec?: number | null): string {
  if (
    bytesPerSec === null ||
    bytesPerSec === undefined ||
    !Number.isFinite(bytesPerSec) ||
    bytesPerSec <= 0
  ) {
    return '0 KB/s'
  }
  if (bytesPerSec < 1_000_000) {
    return `${(bytesPerSec / 1000).toFixed(0)} KB/s`
  }
  return `${(bytesPerSec / 1_000_000).toFixed(2)} MB/s`
}

export function formatVodTimestamp(ts?: string | number | null): string {
  if (ts === null || ts === undefined || ts === '') return '—'
  let date: Date
  if (typeof ts === 'number') {
    // 兼容秒级和毫秒级 Unix 时间戳
    date = new Date(ts > 1e12 ? ts : ts * 1000)
  } else {
    date = new Date(ts)
  }
  if (Number.isNaN(date.getTime())) return String(ts)
  const pad = (n: number) => String(n).padStart(2, '0')
  return `${date.getMonth() + 1}/${date.getDate()} ${pad(date.getHours())}:${pad(date.getMinutes())}`
}

export function getVodStreamTypeLabel(kind?: VodStreamKind | null): string {
  if (!kind) return '视频'
  if (kind.type === 'dash') return 'DASH'
  if (kind.type === 'hls') return 'HLS'
  return '直连'
}

export function getVodStageLabel(stage?: string | null): string {
  switch (stage) {
    case 'probing':
      return '正在解析地址'
    case 'downloading_video':
      return '正在下载视频轨'
    case 'downloading_audio':
      return '正在下载音频轨'
    case 'downloading_segments':
      return '正在下载分片'
    case 'muxing':
      return '正在合并封装'
    case 'completed':
      return '已完成'
    default:
      return stage ? stage : ''
  }
}

export function getVodPlatformLabel(platform: string, platforms: VodPlatformMeta[]): string {
  const lower = platform.trim().toLowerCase()
  const matched = platforms.find(
    (item) => item.id.toLowerCase() === lower || item.name.toLowerCase() === lower,
  )
  if (matched) return matched.display_name
  if (lower === 'bilibili') return 'B 站'
  if (lower === 'twitter' || lower === 'x') return 'X (Twitter)'
  if (lower === 'acfun') return 'AcFun'
  if (lower === 'vimeo') return 'Vimeo'
  if (lower === 'direct') return '直链 / HLS / 通用网页'
  return platform || '未知平台'
}
