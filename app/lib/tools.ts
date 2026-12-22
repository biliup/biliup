import useSWR from 'swr'
import { extractErrorMessage as errorText, fetcher } from './api-streamer'

export interface FfmpegToolStatus {
  available: boolean
  path?: string | null
  source?: string | null
  version?: string | null
  license?: string | null
  error?: string | null
}

export interface BuiltinEnginesStatus {
  mesio: boolean
  stream_gears: boolean
  danmaku: boolean
  danmaku_factory: boolean
  native_vod: boolean
  quick_remux: boolean
  youtube_native: boolean
  twitch_native: boolean
  general_native: boolean
}

export interface RenderFontsStatus {
  available: boolean
  cjk: boolean
  emoji: boolean
  count: number
}

export interface ExternalToolProbe {
  available: boolean
  fallback?: string | null
}

export interface ExternalToolsStatus {
  yt_dlp: ExternalToolProbe
  ytarchive: ExternalToolProbe
  streamlink: ExternalToolProbe
  whisper_cli: ExternalToolProbe
  chromium: ExternalToolProbe
}

export interface RuntimeCapabilities {
  live_recording: boolean
  live_danmaku: boolean
  danmaku_preview: boolean
  vod_download: boolean
  quick_clip: boolean
  precise_clip: boolean
  mp4_remux: boolean
  video_render: boolean
  mosaic_masking: boolean
  auto_clip: boolean
  editor_export: boolean
  shell_hooks: boolean
  sync_downloader: boolean
}

export interface RawToolsResponse {
  platform?: string
  is_mobile?: boolean
  can_spawn_subprocesses?: boolean
  builtin_muxer?: boolean
  ffmpeg?: FfmpegToolStatus
  builtin?: Partial<BuiltinEnginesStatus>
  render_fonts?: Partial<RenderFontsStatus>
  external?: Partial<ExternalToolsStatus>
  capabilities?: Partial<RuntimeCapabilities>
}

export interface ToolsStatus {
  platform: string
  is_mobile: boolean
  can_spawn_subprocesses: boolean
  builtin_muxer: boolean
  ffmpeg: FfmpegToolStatus
  builtin: BuiltinEnginesStatus
  render_fonts: RenderFontsStatus
  external: ExternalToolsStatus
  capabilities: RuntimeCapabilities
}

export function normalizeToolsStatus(raw?: RawToolsResponse | null): ToolsStatus {
  const platform = raw?.platform || 'unknown'
  const is_mobile = raw?.is_mobile ?? (platform === 'android' || platform === 'ios')
  const can_spawn_subprocesses = raw?.can_spawn_subprocesses ?? platform !== 'ios'
  const ffmpegAvailable = Boolean(raw?.ffmpeg?.available)
  const builtin_muxer = raw?.builtin_muxer ?? true

  const builtin: BuiltinEnginesStatus = {
    mesio: raw?.builtin?.mesio ?? true,
    stream_gears: raw?.builtin?.stream_gears ?? true,
    danmaku: raw?.builtin?.danmaku ?? true,
    danmaku_factory: raw?.builtin?.danmaku_factory ?? true,
    native_vod: raw?.builtin?.native_vod ?? true,
    quick_remux: raw?.builtin?.quick_remux ?? true,
    youtube_native: raw?.builtin?.youtube_native ?? true,
    twitch_native: raw?.builtin?.twitch_native ?? true,
    general_native: raw?.builtin?.general_native ?? true,
  }

  const render_fonts: RenderFontsStatus = {
    available: raw?.render_fonts?.available ?? false,
    cjk: raw?.render_fonts?.cjk ?? false,
    emoji: raw?.render_fonts?.emoji ?? false,
    count: raw?.render_fonts?.count ?? 0,
  }

  const external: ExternalToolsStatus = {
    yt_dlp: raw?.external?.yt_dlp ?? { available: false, fallback: 'native_vod' },
    ytarchive: raw?.external?.ytarchive ?? { available: false, fallback: 'mesio' },
    streamlink: raw?.external?.streamlink ?? { available: false, fallback: 'mesio' },
    whisper_cli: raw?.external?.whisper_cli ?? { available: false, fallback: null },
    chromium: raw?.external?.chromium ?? { available: false, fallback: null },
  }

  const capabilities: RuntimeCapabilities = {
    live_recording: raw?.capabilities?.live_recording ?? true,
    live_danmaku: raw?.capabilities?.live_danmaku ?? true,
    danmaku_preview: raw?.capabilities?.danmaku_preview ?? true,
    vod_download: raw?.capabilities?.vod_download ?? true,
    quick_clip: raw?.capabilities?.quick_clip ?? true,
    precise_clip: raw?.capabilities?.precise_clip ?? ffmpegAvailable,
    mp4_remux: raw?.capabilities?.mp4_remux ?? ffmpegAvailable,
    video_render: raw?.capabilities?.video_render ?? ffmpegAvailable,
    mosaic_masking: raw?.capabilities?.mosaic_masking ?? ffmpegAvailable,
    auto_clip: raw?.capabilities?.auto_clip ?? ffmpegAvailable,
    editor_export: raw?.capabilities?.editor_export ?? (ffmpegAvailable && external.chromium.available),
    shell_hooks: raw?.capabilities?.shell_hooks ?? can_spawn_subprocesses,
    sync_downloader: raw?.capabilities?.sync_downloader ?? ffmpegAvailable,
  }

  return {
    platform,
    is_mobile,
    can_spawn_subprocesses,
    builtin_muxer,
    ffmpeg: {
      available: ffmpegAvailable,
      path: raw?.ffmpeg?.path ?? null,
      source: raw?.ffmpeg?.source ?? null,
      version: raw?.ffmpeg?.version ?? null,
      license: raw?.ffmpeg?.license ?? null,
      error: raw?.ffmpeg?.error ?? null,
    },
    builtin,
    render_fonts,
    external,
    capabilities,
  }
}

export function platformDisplayName(platform: string): string {
  switch (platform) {
    case 'android':
      return 'Android'
    case 'ios':
      return 'iOS'
    case 'macos':
      return 'macOS'
    case 'windows':
      return 'Windows'
    case 'linux':
      return 'Linux'
    default:
      return platform || '未知平台'
  }
}

export function formatFfmpegUnavailableReason(tools: ToolsStatus): string {
  if (!tools.can_spawn_subprocesses) {
    return (
      tools.ffmpeg.error ||
      '当前运行环境不支持启动外部 FFmpeg 子进程，精确剪与转码不可用；基础录制、弹幕、VOD 封装与快速剪均已由内置纯 Rust 引擎原生支持'
    )
  }
  const detail = tools.ffmpeg.error ? `：${tools.ffmpeg.error}` : ''
  return `当前运行环境未检测到可用的 FFmpeg${detail}。精确剪（转码）和转封装 MP4 需要安装 FFmpeg 或配置 ffmpeg_path 后刷新页面；基础录制、弹幕、VOD 封装与快速剪均已由内置纯 Rust 引擎原生支持`
}

export function downloaderAvailability(
  downloader: string,
  tools?: ToolsStatus | null,
): { disabled: boolean; suffix: string } {
  if (!tools) return { disabled: false, suffix: '' }
  if (downloader === 'mesio' || downloader === 'stream-gears') {
    return { disabled: false, suffix: '' }
  }
  if (downloader === 'streamlink') {
    if (!tools.can_spawn_subprocesses) {
      return { disabled: true, suffix: '（当前环境不支持外部子进程，将自动使用内置 Mesio）' }
    }
    if (!tools.external.streamlink.available) {
      return { disabled: false, suffix: '（未安装，将自动使用内置 Mesio）' }
    }
    return { disabled: false, suffix: '' }
  }
  if (downloader === 'ytarchive') {
    if (!tools.can_spawn_subprocesses) {
      return { disabled: true, suffix: '（当前环境不支持外部子进程，将自动使用内置 Mesio）' }
    }
    if (!tools.external.ytarchive.available) {
      return { disabled: false, suffix: '（未安装，将自动使用内置 Mesio）' }
    }
    return { disabled: false, suffix: '' }
  }
  if (downloader === 'yt-dlp') {
    if (!tools.can_spawn_subprocesses) {
      return { disabled: true, suffix: '（当前环境不支持外部子进程，将自动使用内置纯 Rust 引擎）' }
    }
    if (!tools.external.yt_dlp.available) {
      return { disabled: false, suffix: '（未安装，将自动使用内置纯 Rust 引擎）' }
    }
    return { disabled: false, suffix: '' }
  }
  if (
    downloader === 'ffmpeg' ||
    downloader === 'ffmpeg-internal' ||
    downloader === 'ffmpeg-external' ||
    downloader === 'sync-downloader'
  ) {
    if (!tools.can_spawn_subprocesses) {
      return { disabled: true, suffix: '（当前环境不支持外部子进程）' }
    }
    if (!tools.ffmpeg.available) {
      return { disabled: false, suffix: '（当前无 FFmpeg）' }
    }
  }
  return { disabled: false, suffix: '' }
}

export function useTools() {
  const { data, error, isLoading } = useSWR<RawToolsResponse>('/v1/tools', fetcher, {
    revalidateOnFocus: false,
    dedupingInterval: 30_000,
    shouldRetryOnError: false,
  })
  return {
    tools: data ? normalizeToolsStatus(data) : null,
    raw: data ?? null,
    error,
    errorMessage: error ? errorText(error) : null,
    isLoading,
  }
}
