import React, { useEffect, useRef } from 'react'
import Artplayer from 'artplayer'
import artplayerPluginDanmuku from 'artplayer-plugin-danmuku'
import mpegts from 'mpegts.js'
import { API_BASE } from '@/app/lib/api-streamer'
import {AbortableFetchLoader,destroyMpegts} from '@/app/lib/mpegts'
import type { DanmakuFeed, DanmakuFrame } from '@/app/lib/danmaku-feed'
import { attachLiveBufferControl, type LiveBufferPolicy, RELAY_PROFILES, type StallInfo } from '@/app/lib/live-buffer'
import type { PreviewLease } from '@/app/lib/preview-lease'

type VideoPlayer = Artplayer | null

/** mpegts.js 能直接解封装的两种容器；其它扩展名交给浏览器原生 <video> */
export type MpegtsType = 'flv' | 'mpegts'
/**
 * 直播预览支持的容器：flv / mpegts 走 mpegts.js，fmp4 直接 MediaSource 追加，
 * hls（m3u8，浏览器直连 CDN 时的 HLS 直链）走 hls.js（按需加载，只在用到时下载那 ~120 KB）
 */
export type LiveType = MpegtsType | 'fmp4' | 'hls'

interface PlayerConfig {
  url: string
  height?: string
  width?: string
  /**
   * 容器类型。不传时按 url 扩展名判断（`.flv` → flv，`.ts/.m2ts/.mts` → mpegts，`.m3u8` → hls，其余原生）。
   * 直播预览的地址没有扩展名，由调用方按后端给的 `preview.format`（与响应 Content-Type 一致）传入；
   * 直播且未传时，先用一次 GET 探测响应的 Content-Type 再起播。
   */
  type?: LiveType
  /** fmp4 的 RFC 6381 编码串（后端从 init segment 解出，如 `avc1.64001f,mp4a.40.2`） */
  codecs?: string | null
  /** 直播：隐藏进度条、开启追帧，播放器随分块到达持续解码 */
  isLive?: boolean
  /**
   * 直播的取流方式：`relay`（经 biliup 中转，缓冲深度由 `buffer` 决定，见 `live-buffer.ts`）
   * 或 `direct`（浏览器直连 CDN，沿用 mpegts.js 的低延迟追帧）。不传按中转处理。
   */
  transport?: LiveTransport
  /** 中转流的缓冲策略；不传用「流畅」档。播放中途换档不重建播放器，下一次 tick 生效 */
  buffer?: LiveBufferPolicy
  /** External session timeline owns MSE, seeking and the transport controls. */
  sessionDvr?: boolean
  credentialed?: boolean
  muted?: boolean
  autoplay?: boolean
  /** 直播流结束 / 被服务端断开（如客户端掉队、录制换直链）时回调，调用方决定是否重连 */
  onEnded?: () => void
  /** mpegts.js 或探测阶段报错（网络 / 解码），附一句可展示的说明 */
  onError?: (message: string) => void
  onConnecting?: () => void
  /** Attach file-clock listeners without owning another media element. */
  onMedia?: (video: HTMLVideoElement) => void
  /** 媒体元素真正开始播放时通知调用方，初始化期间继续显示加载状态 */
  onPlaying?: () => void
  /** 中转流稳态期间缓冲耗尽一次（waiting → playing），调用方据此决定要不要换更深的档 */
  onStall?: (info: StallInfo) => void
  /**
   * 实时弹幕：`feed` 是页面持有的共享连接（见 `DanmakuFeed`），`id` 是本路直播间；
   * `feed` 为 null 时弹幕层隐藏。传了这个 prop 就装 artplayer-plugin-danmuku，开关切换只
   * 订阅 / 退订与显示 / 隐藏，不重建播放器。
   */
  danmaku?: { id: number; feed: DanmakuFeed | null; fontSize?: number }
  /**
   * 中转预览的租约（`preview-lease.ts`）：每建一次播放器就拿一个连接号拼进地址，销毁时立即释放，
   * 不等服务端从 TCP 断开或租约到期里察觉
   */
  lease?: PreviewLease
}

type DanmukuPlugin = ReturnType<ReturnType<typeof artplayerPluginDanmuku>>

/** 把后端的 RGB 整数转成 CSS 颜色 */
function rgbInt(color: number): string {
  return `#${(color & 0xffffff).toString(16).padStart(6, '0')}`
}

/** 一条弹幕送进弹幕层：普通弹幕滚动，礼物 / 醒目留言 / 上舰置顶并描边。 */
function emitFrame(plugin: DanmukuPlugin, frame: DanmakuFrame) {
  plugin.emit({
    text: frame.text,
    color: rgbInt(frame.color),
    mode: frame.kind === 'danmaku' ? 0 : 1,
    border: frame.kind !== 'danmaku',
  })
}

/** 按响应头判断直播流容器：`video/x-flv` → flv，`video/mp2t` → mpegts，`video/mp4` → fmp4，HLS 清单 → hls。 */
export function liveTypeFromContentType(contentType: string | null | undefined): LiveType | null {
  const ct = (contentType ?? '').toLowerCase()
  if (ct.includes('flv')) return 'flv'
  if (ct.includes('mpegurl') || ct.includes('m3u8')) return 'hls'
  if (ct.includes('mp2t') || ct.includes('mpegts') || ct.includes('mpeg2-ts')) return 'mpegts'
  if (ct.includes('mp4')) return 'fmp4'
  return null
}

/**
 * 按 URL 路径后缀推断媒体容器（大小写不敏感，自动剥离查询串 `?` 与片段 `#`，并忽略域名后缀）：
 * `.flv` → `'flv'`，`.ts`/`.m2ts`/`.mts` → `'mpegts'`，`.m3u8` → `'hls'`，其余交给原生 `<video>`（`null`）。
 */
export function mediaTypeFromUrl(url: string | null | undefined): LiveType | null {
  const raw = (url ?? '').trim()
  if (!raw) return null
  let pathname = raw
  try {
    pathname = new URL(raw, 'http://localhost').pathname
  } catch {
    pathname = raw.replace(/[?#].*$/, '').replace(/^[a-z][a-z0-9+.-]*:\/\/[^/]*/i, '')
  }
  const segment = pathname.slice(pathname.lastIndexOf('/') + 1)
  if (!segment) return null
  let decoded = segment
  try {
    decoded = decodeURIComponent(segment)
  } catch {
    // 保留原始片段继续做后缀匹配
  }
  if (/\.flv$/i.test(decoded)) return 'flv'
  if (/\.(?:ts|m2ts|mts)$/i.test(decoded)) return 'mpegts'
  if (/\.m3u8$/i.test(decoded)) return 'hls'
  return null
}

export interface CredentialScopeOptions {
  credentialed?: boolean
  transport?: LiveTransport
  apiBase?: string
  currentOrigin?: string | null
}

/**
 * 判断媒体流请求是否应附带跨源会话凭据（Cookie）：
 * - 直连第三方 CDN（`transport === 'direct'`）或显式 `credentialed === false` 一律不带凭据；
 * - 仅当目标地址属于当前页面同源或配置的 `API_BASE`（`NEXT_PUBLIC_API_SERVER`）中转源时返回 true，
 *   绝不向任意第三方外部 CDN 泄露 Cookie，同时避免触发 CDN `Access-Control-Allow-Origin: *` CORS 拒收。
 */
export function shouldUseCredentials(url: string | null | undefined, options: CredentialScopeOptions = {}): boolean {
  if (options.transport === 'direct' || options.credentialed === false) return false
  const raw = (url ?? '').trim()
  if (!raw) return false
  const pageOrigin =
    options.currentOrigin !== undefined
      ? options.currentOrigin
      : typeof window !== 'undefined' && window.location?.origin && window.location.origin !== 'null'
        ? window.location.origin
        : null
  const baseForRelative = pageOrigin ?? 'http://localhost'
  let target: URL
  try {
    target = new URL(raw, baseForRelative)
  } catch {
    return false
  }
  if (target.protocol !== 'http:' && target.protocol !== 'https:') return false

  const isRelativePath = !/^[a-z][a-z0-9+.-]*:/i.test(raw) && !raw.startsWith('//')
  if (pageOrigin && target.origin === pageOrigin) return true
  if (!pageOrigin && isRelativePath) return true

  const configuredApi = (options.apiBase ?? API_BASE).trim()
  if (!configuredApi) return false
  try {
    const apiUrl = new URL(configuredApi, baseForRelative)
    if (target.origin !== apiUrl.origin) return false
    const prefix = apiUrl.pathname.replace(/\/+$/, '')
    if (!prefix) return true
    return target.pathname === prefix || target.pathname.startsWith(`${prefix}/`)
  } catch {
    return false
  }
}

/**
 * 中转预览 429 的提示：服务端正文写明是「该直播间」还是「进程内」的路数满了，原样显示。
 * 只有自动重连会拿到 429（手动打开 / 重试会接替最早的一路），所以提示用户点重试。
 */
export function tooManyPreviewsMessage(body: string | null | undefined): string {
  const text = (body ?? '').trim()
  return `${/上限/.test(text) ? text : '预览连接数已达上限'}，点「重试」会接替最早打开的一路`
}

export interface ProbeLiveOptions extends CredentialScopeOptions {
  signal?: AbortSignal
}

/**
 * 用一次 GET 读到响应头就中止，只为拿 Content-Type。
 * 非 2xx 时把服务端的说明（415 / 429 / 503 的正文）原样抛出。
 */
export async function probeLiveType(url: string, options: ProbeLiveOptions = {}): Promise<LiveType> {
  const controller = new AbortController()
  const onAbort = () => controller.abort()
  if (options.signal) {
    if (options.signal.aborted) controller.abort()
    else options.signal.addEventListener('abort', onAbort, { once: true })
  }
  const useCredentials = shouldUseCredentials(url, options)
  try {
    const res = await fetch(url, {
      signal: controller.signal,
      cache: 'no-store',
      credentials: useCredentials ? 'include' : 'omit',
    })
    if (!res.ok) {
      const text = await res.text().catch(() => '')
      if (res.status === 429) throw new Error(tooManyPreviewsMessage(text))
      throw new Error(text || `HTTP ${res.status}`)
    }
    const contentType = res.headers.get('content-type')
    const type = liveTypeFromContentType(contentType)
    if (!type) throw new Error(`无法识别的流类型: ${contentType ?? '未知'}`)
    return type
  } finally {
    options.signal?.removeEventListener('abort', onAbort)
    controller.abort()
  }
}

/** fmp4 预览要求的 MIME；`codecs` 为空时返回 null（Chrome 的 addSourceBuffer 必须带 codecs） */
export function fmp4MimeType(codecs: string | null | undefined): string | null {
  const c = (codecs ?? '').trim()
  return c ? `video/mp4; codecs="${c}"` : null
}

/** 当前浏览器能否用 MSE 播这组 fmp4 编码；SSR / 无 MediaSource 环境返回 false */
export function canPlayFmp4(codecs: string | null | undefined): boolean {
  const mime = fmp4MimeType(codecs)
  if (!mime || typeof window === 'undefined' || typeof MediaSource === 'undefined') return false
  try {
    return MediaSource.isTypeSupported(mime)
  } catch {
    return false
  }
}

/** 直播预览的取流方式：决定播放器维持多深的缓冲 */
export type LiveTransport = 'relay' | 'direct'

/**
 * 直连 CDN 的流沿用 mpegts.js 自己的追帧参数：落后超过 3 s 就跳到末尾前 0.5 s
 * （CDN 自带 GOP 缓存，ForgQi 实测异地直连不卡）。中转流的缓冲策略在 `live-buffer.ts`。
 */
const DIRECT_MAX_LATENCY_S = 3
const DIRECT_TARGET_REMAIN_S = 0.5
/** 早于当前播放位置这么多秒的缓冲定期清掉，长时间观看不涨内存 */
const FMP4_KEEP_BACKWARD_S = 30

export interface Fmp4Options extends CredentialScopeOptions {
  codecs: string | null | undefined
  autoplay: boolean
  buffer: () => LiveBufferPolicy
  onEnded?: () => void
  onError?: (message: string) => void
  onStall?: (info: StallInfo) => void
}

export interface HlsOptions extends CredentialScopeOptions {
  autoplay: boolean
  isLive?: boolean
  onEnded?: () => void
  onError?: (message: string) => void
}

type HlsInstance = import('hls.js').default

/**
 * Artplayer customType：HLS 清单（直连 CDN 或同源 / API_BASE 中转的 m3u8）交给 hls.js。
 * hls.js 用动态 import，不进首屏包。
 * 凭据按请求目标地址动态判定：同源 / API_BASE 中转地址带 cookie，第三方 CDN 直链不带凭据。
 * 致命错误（清单 / 分片 404、CORS、解码）报给上层，由 LivePreviewPlayer 重取直链或回落中转。
 */
export async function playWithHls(
  video: HTMLVideoElement,
  url: string,
  art: Artplayer,
  { autoplay, isLive = true, credentialed, transport, apiBase, currentOrigin, onEnded, onError }: HlsOptions
) {
  if (art.isDestroy) return
  const artWithHls = art as Artplayer & { hls?: HlsInstance | null }
  artWithHls.hls?.destroy()
  artWithHls.hls = null
  const { default: Hls } = await import('hls.js')
  if (art.isDestroy) return
  const scope: CredentialScopeOptions = { credentialed, transport, apiBase, currentOrigin }
  if (!Hls.isSupported()) {
    // Safari 等原生支持 HLS 的浏览器直接交给 <video>
    if (video.canPlayType('application/vnd.apple.mpegurl')) {
      if (shouldUseCredentials(url, scope)) video.crossOrigin = 'use-credentials'
      else video.removeAttribute?.('crossorigin')
      video.src = url
      if (autoplay) video.play().catch(() => {})
      return
    }
    onError?.('当前浏览器不支持 MSE，无法播放 HLS')
    return
  }
  const hls = new Hls({
    ...(isLive ? { liveSyncDurationCount: 3, liveMaxLatencyDurationCount: 6 } : {}),
    backBufferLength: 30,
    maxBufferLength: 30,
    enableWorker: true,
    xhrSetup: (xhr, xhrUrl) => {
      xhr.withCredentials = shouldUseCredentials(xhrUrl || url, scope)
    },
  })
  artWithHls.hls = hls
  art.on('destroy', () => {
    if (artWithHls.hls) {
      artWithHls.hls.destroy()
      artWithHls.hls = null
    }
  })
  hls.on(Hls.Events.ERROR, (_event, data) => {
    if (!data.fatal) return
    const status = data.response?.code
    const detail =
      data.type === Hls.ErrorTypes.NETWORK_ERROR
        ? status
          ? `连接失败（HTTP ${status}）`
          : `网络错误：${data.details}`
        : data.type === Hls.ErrorTypes.MEDIA_ERROR
          ? `浏览器解码失败：${data.details}`
          : `播放失败：${data.details}`
    onError?.(detail)
  })
  if (isLive) {
    // 直播清单不再更新（主播下播 / 直链失效但清单还在）→ 当作断开让上层处理
    hls.on(Hls.Events.LEVEL_UPDATED, (_event, data) => {
      if (data.details.live === false) onEnded?.()
    })
  }
  hls.on(Hls.Events.MANIFEST_PARSED, () => {
    if (autoplay) {
      video.play().catch(() => {
        if (art.isDestroy || artWithHls.hls !== hls) return
        video.muted = true
        video.play().catch(() => {})
      })
    }
  })
  hls.loadSource(url)
  hls.attachMedia(video)
}

/**
 * Artplayer customType：fMP4 直接交给 MediaSource。
 * 服务端先发 init segment（ftyp + moov）再按 moof + mdat 分片广播，正是 MSE 的原生输入，不需要转封装：
 * fetch 的 ReadableStream 按到达顺序进 appendBuffer 队列（`updateend` 串行），
 * 播放位置的对齐与追帧交给 `attachLiveBufferControl`（与 FLV 中转流同一套），并定期 remove 旧缓冲。
 */
export function playWithMediaSource(
  video: HTMLVideoElement,
  url: string,
  art: Artplayer,
  { codecs, autoplay, buffer, credentialed, transport, apiBase, currentOrigin, onEnded, onError, onStall }: Fmp4Options
) {
  // 同 playWithMpegts：Artplayer 出错后的自动重连会在实例销毁后仍重设 url，忽略
  if (art.isDestroy) return
  const artWithMse = art as Artplayer & { fmp4Dispose?: (() => void) | null }
  artWithMse.fmp4Dispose?.()
  artWithMse.fmp4Dispose = null
  const mime = fmp4MimeType(codecs)
  if (!mime) {
    // 轮询可能先看到 fMP4 格式、后看到 init segment 解出的编码参数。
    // 保持加载遮罩，待 codecs 更新后播放器 effect 会重新创建。
    return
  }
  if (typeof MediaSource === 'undefined' || !MediaSource.isTypeSupported(mime)) {
    onError?.(`浏览器不支持该编码（${codecs}），无法在页面内播放`)
    return
  }

  const controller = new AbortController()
  const mediaSource = new MediaSource()
  const objectUrl = URL.createObjectURL(mediaSource)
  const queue: Uint8Array[] = []
  const useCredentials = shouldUseCredentials(url, { credentialed, transport, apiBase, currentOrigin })
  let sourceBuffer: SourceBuffer | null = null
  let streamEnded = false
  let disposed = false
  let detachBufferControl: (() => void) | null = null

  const onVideoError = () => {
    fail(describeVideoError(video.error, codecs))
  }

  const dispose = () => {
    if (disposed) return
    disposed = true
    queue.length = 0
    controller.abort()
    video.removeEventListener('error', onVideoError)
    detachBufferControl?.()
    detachBufferControl = null
    try {
      if (mediaSource.readyState === 'open' && (!sourceBuffer || !sourceBuffer.updating)) {
        mediaSource.endOfStream()
      }
    } catch {
      /* ignore */
    }
    URL.revokeObjectURL(objectUrl)
  }

  const fail = (message: string) => {
    if (disposed) return
    dispose()
    onError?.(message)
  }

  const pump = () => {
    if (disposed || !sourceBuffer || sourceBuffer.updating || mediaSource.readyState !== 'open') return
    const next = queue.shift()
    if (next) {
      try {
        sourceBuffer.appendBuffer(next as BufferSource)
      } catch (error) {
        // 配额满：先清掉早于当前位置的缓冲再重试这一块
        if ((error as DOMException)?.name === 'QuotaExceededError' && video.buffered.length) {
          queue.unshift(next)
          const cut = Math.max(video.buffered.start(0), video.currentTime - 5)
          if (cut > video.buffered.start(0)) sourceBuffer.remove(video.buffered.start(0), cut)
          else fail('播放缓冲已满')
        } else {
          fail(`MSE 追加失败: ${(error as Error)?.message ?? error}`)
        }
      }
    } else if (streamEnded) {
      try {
        mediaSource.endOfStream()
      } catch {
        /* 已经结束 */
      }
    }
  }
  const trim = () => {
    if (!sourceBuffer || sourceBuffer.updating || !video.buffered.length) return
    const start = video.buffered.start(0)
    const cut = video.currentTime - FMP4_KEEP_BACKWARD_S
    if (cut - start > 5) sourceBuffer.remove(start, cut)
  }

  artWithMse.fmp4Dispose = dispose
  art.on('destroy', dispose)
  video.addEventListener('error', onVideoError)

  mediaSource.addEventListener('sourceopen', () => {
    if (disposed) return
    try {
      sourceBuffer = mediaSource.addSourceBuffer(mime)
    } catch (error) {
      fail(`浏览器拒绝该编码（${codecs}）: ${(error as Error)?.message ?? error}`)
      return
    }
    sourceBuffer.mode = 'segments'
    sourceBuffer.addEventListener('updateend', () => {
      trim()
      pump()
    })
    sourceBuffer.addEventListener('error', () => fail('MSE 解码失败'))
    // fMP4 只在中转路径上出现（直连的 HLS 走 hls.js），缓冲策略按中转流来；
    // 直播分片的时间戳从一个很大的值起步，控制器的首次对齐会把播放位置跳进缓冲区，之后才真正播起来
    detachBufferControl = attachLiveBufferControl(video, buffer, { onStall })
    if (autoplay) {
      video.play().catch(() => {
        if (disposed) return
        video.muted = true
        video.play().catch(() => {})
      })
    }

    fetch(url, {
      signal: controller.signal,
      cache: 'no-store',
      credentials: useCredentials ? 'include' : 'omit',
    })
      .then(async (res) => {
        if (!res.ok) {
          const text = await res.text().catch(() => '')
          if (res.status === 429) throw new Error(tooManyPreviewsMessage(text))
          throw new Error(text || `连接失败（HTTP ${res.status}）`)
        }
        if (!res.body) throw new Error('浏览器不支持流式读取响应')
        const reader = res.body.getReader()
        for (;;) {
          const { done, value } = await reader.read()
          if (disposed) {
            void reader.cancel().catch(() => {})
            return
          }
          if (done) break
          if (value) {
            queue.push(value)
            pump()
          }
        }
        streamEnded = true
        pump()
        // 服务端结束了响应（掉队断开 / 换直链 / 录制结束）
        onEnded?.()
      })
      .catch((error: unknown) => {
        if (disposed || (error as Error)?.name === 'AbortError') return
        fail(error instanceof Error ? error.message : String(error))
      })
  })
  video.src = objectUrl
}

export function describeMpegtsError(errorType: string, detail: string, info?: { code?: number; msg?: string }): string {
  if (errorType === mpegts.ErrorTypes.NETWORK_ERROR) {
    if (detail === mpegts.ErrorDetails.NETWORK_STATUS_CODE_INVALID) {
      const code = info?.code
      if (code === 415) return info?.msg?.trim() || '当前下载器 / 容器不支持预览'
      if (code === 429) return tooManyPreviewsMessage(info?.msg)
      if (code === 503) return '录制尚未开始拉流或正在重连'
      return `连接失败（HTTP ${code ?? '?'}）`
    }
    return `网络错误: ${info?.msg ?? detail}`
  }
  if (errorType === mpegts.ErrorTypes.MEDIA_ERROR) {
    if (detail === mpegts.ErrorDetails.MEDIA_CODEC_UNSUPPORTED) return `播放器无法处理该编码${info?.msg ? `：${info.msg}` : ''}`
    if (detail === mpegts.ErrorDetails.MEDIA_MSE_ERROR) {
      return `浏览器媒体缓冲或解码失败${info?.msg ? `：${info.msg}` : '，请检查编码与封装参数'}`
    }
    return `解码错误: ${info?.msg ?? detail}`
  }
  return `播放错误: ${info?.msg ?? detail}`
}

export function describeVideoError(error: MediaError | null, codecs?: string | null): string {
  const encoding = codecs ? `（${codecs}）` : ''
  if (error?.code === 2) return `网络错误：${error.message || '媒体连接已中断'}`
  if (error?.code === 3) return `浏览器解码失败${encoding}${error.message ? `：${error.message}` : ''}`
  if (error?.code === 4) return `浏览器无法播放该媒体${encoding}${error.message ? `：${error.message}` : ''}`
  return `媒体播放失败${error?.message ? `：${error.message}` : ''}`
}

/** 直播与 DVR 共用实际解复用后的编码变化检测；变化后重开 MSE，避免复用旧 SourceBuffer。 */
export function attachMpegtsDiagnostics(
  video: HTMLVideoElement,
  player: mpegts.Player,
  onCodecChange: () => void,
  onError: (message: string) => void,
): () => void {
  let previousVideoCodec: string | null = null
  let codecs: string | null = null
  let terminal = false
  const onMediaInfo = (info: { videoCodec?: string | null; audioCodec?: string | null }) => {
    if (terminal) return
    codecs = [info.videoCodec, info.audioCodec].filter(Boolean).join(',') || null
    if (previousVideoCodec && info.videoCodec && previousVideoCodec !== info.videoCodec) {
      terminal = true
      onCodecChange()
    }
    previousVideoCodec = info.videoCodec ?? previousVideoCodec
  }
  const onVideoError = () => {
    if (terminal) return
    terminal = true
    onError(describeVideoError(video.error, codecs))
  }
  player.on(mpegts.Events.MEDIA_INFO, onMediaInfo)
  video.addEventListener('error', onVideoError)
  return () => {
    terminal = true
    player.off(mpegts.Events.MEDIA_INFO, onMediaInfo)
    video.removeEventListener('error', onVideoError)
  }
}

export interface MpegtsOptions extends CredentialScopeOptions {
  type: MpegtsType
  isLive: boolean
  transport: LiveTransport
  buffer: () => LiveBufferPolicy
  autoplay: boolean
  onEnded?: () => void
  onError?: (message: string) => void
  onStall?: (info: StallInfo) => void
}

/**
 * mpegts.js 的直播缓冲参数。
 * 中转：mpegts.js 自己的追帧 / liveSync 关掉，缓冲深度由 `attachLiveBufferControl` 按档位维持
 * （跟 fMP4 中转流同一套，档位能在播放中途改）；直连：沿用原来的追帧参数。
 */
export function mpegtsLiveConfig(transport: LiveTransport): mpegts.Config {
  const common = {
    enableStashBuffer: false,
    customLoader: AbortableFetchLoader,
    autoCleanupSourceBuffer: true,
    autoCleanupMaxBackwardDuration: 30,
    autoCleanupMinBackwardDuration: 10,
  }
  if (transport === 'relay') {
    return { ...common, liveBufferLatencyChasing: false, liveSync: false }
  }
  return {
    ...common,
    liveBufferLatencyChasing: true,
    liveBufferLatencyMaxLatency: DIRECT_MAX_LATENCY_S,
    liveBufferLatencyMinRemain: DIRECT_TARGET_REMAIN_S,
  }
}

/** Artplayer customType：用 mpegts.js 解封装 FLV / MPEG-TS 后喂给 MSE。 */
export function playWithMpegts(
  video: HTMLVideoElement,
  url: string,
  art: Artplayer,
  { type, isLive, transport, buffer, autoplay, onEnded, onError, onStall, credentialed, apiBase, currentOrigin }: MpegtsOptions
) {
  if (!mpegts.isSupported()) {
    art.notice.show = `当前浏览器不支持 MSE，无法播放 ${type}`
    onError?.('当前浏览器不支持 MSE')
    return
  }
  // Artplayer 在 video:error 后会隔 1 s 重设 art.url 最多 5 次（RECONNECT_TIME_MAX），
  // 而且不看自己是否已被 destroy——那会在弹层关闭后凭空再拉一路流、占着服务端许可。
  // 重连由 LivePreviewPlayer 自己管，这里对已销毁的实例直接不理。
  if (art.isDestroy) return
  const artWithMpegts = art as Artplayer & { mpegts?: mpegts.Player | null; detachBuffer?: (() => void) | null }
  if (artWithMpegts.mpegts) {
    destroyMpegts(artWithMpegts.mpegts)
    artWithMpegts.mpegts = null
  }
  artWithMpegts.detachBuffer?.()
  artWithMpegts.detachBuffer = null

  const useCredentials = shouldUseCredentials(url, { credentialed, transport, apiBase, currentOrigin })
  const player = mpegts.createPlayer(
    // 直连 CDN 时是跨域请求：cors 模式、不带 cookie（这些 CDN 的 ACAO 是 *，带凭据反而会被拒）；
    // 同源或 API_BASE 中转地址携带凭据（见 AbortableFetchLoader）
    { type, url, isLive, cors: true, withCredentials: useCredentials },
    // 直播：不攒 IO 缓冲、源缓冲区用完即清理（长时间观看不涨内存），缓冲深度按取流方式定
    isLive ? mpegtsLiveConfig(transport) : { customLoader: AbortableFetchLoader, accurateSeek: true }
  )
  artWithMpegts.mpegts = player
  const detachDiagnostics = attachMpegtsDiagnostics(video, player, () => onEnded?.(), (message) => onError?.(message))
  if (isLive && transport === 'relay') {
    artWithMpegts.detachBuffer = attachLiveBufferControl(video, buffer, { onStall })
  }
  art.on('destroy', () => {
    detachDiagnostics()
    artWithMpegts.detachBuffer?.()
    artWithMpegts.detachBuffer = null
    if (artWithMpegts.mpegts) {
      destroyMpegts(artWithMpegts.mpegts)
      artWithMpegts.mpegts = null
    }
  })
  player.on(mpegts.Events.ERROR, (errorType: string, detail: string, info?: { code?: number; msg?: string }) => {
    const message = describeMpegtsError(errorType, detail, info)
    art.notice.show = message
    onError?.(message)
  })
  if (isLive) {
    // 服务端结束响应（掉队断开 / 换直链）时 mpegts.js 会把 MSE 收尾成 ended
    video.addEventListener('ended', () => onEnded?.(), { once: true })
  }

  player.attachMediaElement(video)
  player.load()
  if (autoplay) {
    const playing = player.play()
    if (playing && typeof (playing as Promise<void>).catch === 'function') {
      ;(playing as Promise<void>).catch(() => {
        // 自动播放被浏览器拦下时静音重试，直播预览宁可无声也不要卡住；
        // play() 被打断也可能是实例已被销毁（弹层关闭），那就不要再碰它
        if (art.isDestroy || artWithMpegts.mpegts !== player) return
        video.muted = true
        player.play()
      })
    }
  }
}

export interface DanmakuPollHandle {
  /** 播放器初始化完成或探测失败时调用：若弹幕插件已就绪则立即挂载，否则立即清理 300ms 轮询定时器 */
  settle(): void
  /** 组件卸载或依赖变更时调用：清理轮询定时器并退订弹幕流 */
  dispose(): void
}

export function attachDanmakuWithPolling(options: {
  id: number
  feed: DanmakuFeed
  getPlugin: () => DanmukuPlugin | undefined
  isSettled: () => boolean
  intervalMs?: number
}): DanmakuPollHandle {
  const { id, feed, getPlugin, isSettled, intervalMs = 300 } = options
  let unsubscribe: (() => void) | null = null
  let timer: ReturnType<typeof setInterval> | null = null
  let cancelled = false
  let attached = false

  const stopTimer = () => {
    if (timer !== null) {
      clearInterval(timer)
      timer = null
    }
  }

  const tryAttach = (): boolean => {
    if (cancelled || attached) return true
    const plugin = getPlugin()
    if (!plugin) return false
    attached = true
    stopTimer()
    plugin.show()
    unsubscribe = feed.subscribe(id, (frame) => emitFrame(plugin, frame))
    return true
  }

  if (!tryAttach() && !isSettled()) {
    timer = setInterval(() => {
      if (tryAttach() || isSettled()) {
        stopTimer()
      }
    }, intervalMs)
  }

  return {
    settle() {
      if (!tryAttach()) {
        stopTimer()
      }
    },
    dispose() {
      cancelled = true
      stopTimer()
      unsubscribe?.()
      unsubscribe = null
    },
  }
}

const Players: React.FC<PlayerConfig> = ({
  url,
  height = '100%',
  width = '100%',
  type,
  codecs,
  isLive = false,
  transport = 'relay',
  buffer,
  sessionDvr = false,
  credentialed,
  muted = false,
  autoplay = isLive,
  onEnded,
  onError,
  onConnecting,
  onPlaying,
  onMedia,
  onStall,
  danmaku,
  lease,
}) => {
  const containerRef = useRef<HTMLDivElement>(null)
  const playerRef = useRef<VideoPlayer>(null)
  const initSettledRef = useRef(false)
  const danmakuHandleRef = useRef<DanmakuPollHandle | null>(null)
  const danmakuCapable = !!danmaku
  const danmakuId = danmaku?.id
  const danmakuFeed = danmaku?.feed ?? null
  const danmakuFontSize = danmaku?.fontSize ?? 22
  // 回调与缓冲策略放进 ref：父组件每次渲染传入的新函数 / 中途换档都不应重建播放器
  const mutedRef = useRef(muted)
  useEffect(() => {
    mutedRef.current = muted
    if (playerRef.current) playerRef.current.muted = muted
  }, [muted])
  const callbacksRef = useRef({ onEnded, onError, onConnecting, onPlaying, onMedia, onStall })
  const bufferRef = useRef<LiveBufferPolicy>(buffer ?? RELAY_PROFILES.smooth)
  useEffect(() => {
    callbacksRef.current = { onEnded, onError, onConnecting, onPlaying, onMedia, onStall }
    bufferRef.current = buffer ?? RELAY_PROFILES.smooth
  })

  useEffect(() => {
    if (!containerRef.current) return
    const container = containerRef.current
    let cancelled = false
    initSettledRef.current = false
    const probeController = new AbortController()
    const leased = isLive && lease ? lease.attach(url) : null
    const playUrl = leased?.url ?? url
    const useCredentials = shouldUseCredentials(playUrl, { credentialed, transport })
    const styledCredentialed = !!credentialed

    const create = (mediaType: LiveType | null) => {
      if (cancelled || !container.isConnected) return
      callbacksRef.current.onConnecting?.()
      if (playerRef.current) {
        playerRef.current.destroy()
        playerRef.current = null
      }
      const base = {
        container,
        url: playUrl,
        ...(useCredentials ? { moreVideoAttr: { crossOrigin: 'use-credentials' } } : {}),
        autoSize: !isLive && !styledCredentialed,
        fullscreen: !sessionDvr,
        fullscreenWeb: !sessionDvr,
        autoOrientation: true,
        isLive,
        ...(isLive ? { mutex: false } : {}),
        ...(isLive || styledCredentialed ? { theme: '#6adcc2', backdrop: false } : {}),
        muted: mutedRef.current,
        autoplay,
        plugins: danmakuCapable
          ? [
              artplayerPluginDanmuku({
                danmuku: [],
                speed: 7,
                fontSize: danmakuFontSize,
                opacity: 0.9,
                antiOverlap: true,
                synchronousPlayback: false,
                emitter: false,
                visible: true,
                margin: [10, '25%'],
              }),
            ]
          : [],
      }
      const onEndedCb = () => { if (!cancelled) callbacksRef.current.onEnded?.() }
      const onErrorCb = (message: string) => { if (!cancelled) callbacksRef.current.onError?.(message) }
      const onPlayingCb = () => { if (!cancelled) callbacksRef.current.onPlaying?.() }
      const onStallCb = (info: StallInfo) => callbacksRef.current.onStall?.(info)
      const bufferPolicy = () => bufferRef.current
      try {
        if (sessionDvr) {
          playerRef.current = new Artplayer({ ...base, type: 'dvr', hotkey: false, customType: { dvr: () => {} } })
        } else if (mediaType === 'hls') {
          const options: HlsOptions = {
            autoplay,
            isLive,
            credentialed,
            transport,
            onEnded: onEndedCb,
            onError: onErrorCb,
          }
          playerRef.current = new Artplayer({
            ...base,
            type: 'hls',
            customType: {
              hls: (video: HTMLVideoElement, src: string, art: Artplayer) => {
                playWithHls(video, src, art, options).catch((e: unknown) =>
                  onErrorCb(`加载 hls.js 失败：${e instanceof Error ? e.message : String(e)}`)
                )
              },
            },
          })
        } else if (mediaType === 'fmp4') {
          const options: Fmp4Options = {
            codecs,
            autoplay,
            buffer: bufferPolicy,
            credentialed,
            transport,
            onEnded: onEndedCb,
            onError: onErrorCb,
            onStall: onStallCb,
          }
          playerRef.current = new Artplayer({
            ...base,
            type: 'fmp4',
            customType: {
              fmp4: (video: HTMLVideoElement, src: string, art: Artplayer) =>
                playWithMediaSource(video, src, art, options),
            },
          })
        } else if (mediaType) {
          const options: MpegtsOptions = {
            credentialed,
            type: mediaType,
            isLive,
            transport,
            buffer: bufferPolicy,
            autoplay,
            onEnded: onEndedCb,
            onError: onErrorCb,
            onStall: onStallCb,
          }
          playerRef.current = new Artplayer({
            ...base,
            type: mediaType,
            customType: {
              [mediaType]: (video: HTMLVideoElement, src: string, art: Artplayer) =>
                playWithMpegts(video, src, art, options),
            },
          })
        } else {
          playerRef.current = new Artplayer(base)
        }
        callbacksRef.current.onMedia?.(playerRef.current.video)
        container.querySelector('video')?.addEventListener('playing', onPlayingCb, { once: true })
        if (!sessionDvr && mediaType !== 'flv' && mediaType !== 'mpegts' && mediaType !== 'fmp4') {
          container.querySelector('video')?.addEventListener('error', () => {
            const video = container.querySelector('video')
            onErrorCb(describeVideoError(video?.error ?? null, codecs))
          }, { once: true })
        }
      } catch (error) {
        console.error('播放器初始化失败:', error)
        callbacksRef.current.onError?.('播放器初始化失败')
      } finally {
        initSettledRef.current = true
        danmakuHandleRef.current?.settle()
      }
    }

    const declared: LiveType | null = type ?? mediaTypeFromUrl(url)
    if (sessionDvr || declared || !isLive) {
      create(declared)
    } else {
      probeLiveType(playUrl, { credentialed, transport, signal: probeController.signal }).then(create, (error: unknown) => {
        if (cancelled) return
        initSettledRef.current = true
        danmakuHandleRef.current?.settle()
        callbacksRef.current.onError?.(error instanceof Error ? error.message : String(error))
      })
    }

    return () => {
      cancelled = true
      probeController.abort()
      if (playerRef.current) {
        playerRef.current.destroy()
        playerRef.current = null
      }
      leased?.release()
    }
  }, [url, height, width, type, codecs, isLive, transport, sessionDvr, credentialed, autoplay, danmakuCapable, danmakuFontSize, lease])

  // 弹幕开关：有 feed → 订阅本路、显示弹幕层；没有 → 退订、隐藏。不重建播放器。
  // 播放器可能还在探测 Content-Type（异步创建），所以轮询等到实例出现再挂；探测失败或卸载时立即清理轮询定时器。
  useEffect(() => {
    if (danmakuId === undefined || !danmakuFeed) {
      const plugin = playerRef.current?.plugins?.artplayerPluginDanmuku as DanmukuPlugin | undefined
      plugin?.hide()
      return
    }
    const handle = attachDanmakuWithPolling({
      id: danmakuId,
      feed: danmakuFeed,
      getPlugin: () => playerRef.current?.plugins?.artplayerPluginDanmuku as DanmukuPlugin | undefined,
      isSettled: () => initSettledRef.current,
    })
    danmakuHandleRef.current = handle
    return () => {
      if (danmakuHandleRef.current === handle) danmakuHandleRef.current = null
      handle.dispose()
    }
  }, [
    danmakuId,
    danmakuFeed,
    url,
    height,
    width,
    type,
    codecs,
    isLive,
    transport,
    credentialed,
    autoplay,
    danmakuCapable,
    danmakuFontSize,
    lease,
  ])

  return <div ref={containerRef} style={{ width, height }} />
}

export default Players
