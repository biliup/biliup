'use client'
import { useEffect, useEffectEvent, useRef, useState } from 'react'
import { mpegts, destroyMpegts, type LoaderHooks } from '@/app/lib/mpegts'
import Player, {
  attachMpegtsDiagnostics,
  describeMpegtsError,
  mpegtsLiveConfig,
} from '@/app/ui/Player'
import { mediaUrl } from '@/app/lib/sessions'
import styles from './playback.module.scss'

export interface PlaybackRequest {
  from: number
  container: 'flv' | 'ts'
}

interface Props {
  session: number
  request: PlaybackRequest | null
  muted: boolean
  onPaused: () => void
  onTime: (ms: number) => void
  onEnded: (ms: number) => void
  onError: (message: string) => void
}

export default function PlaybackVideo({
  session,
  request,
  muted,
  onPaused,
  onTime,
  onEnded,
  onError,
}: Props) {
  const [video, setVideo] = useState<HTMLVideoElement | null>(null)
  const paused = useEffectEvent(onPaused)
  const stillRef = useRef<HTMLCanvasElement>(null)
  const time = useEffectEvent(onTime)
  const ended = useEffectEvent(onEnded)
  const fail = useEffectEvent(onError)

  useEffect(() => {
    const still = stillRef.current
    if (!request || !video || !still) return
    if (!mpegts.isSupported()) {
      fail('当前浏览器不支持此录像的 MSE 播放')
      return
    }
    const { from, container } = request
    let start = from
    let anchor: number | null = null
    let aligned = false
    let complete = false
    let terminal = false
    const position = () =>
      anchor === null ? from : Math.round(start + (video.currentTime - anchor) * 1000)
    const finish = () => {
      if (terminal) return
      terminal = true
      ended(position())
    }
    const error = (message: string) => {
      if (terminal) return
      terminal = true
      fail(message)
    }
    const hooks: LoaderHooks = {
      onResponse(response) {
        if (response.ok) start = Number(response.headers.get('X-Dvr-Start-Ms') ?? from)
      },
    }
    const player = mpegts.createPlayer(
      {
        type: container === 'ts' ? 'mpegts' : 'flv',
        url: mediaUrl(session, from) + '&cached_only=true',
        isLive: true,
        withCredentials: true,
      },
      { ...mpegtsLiveConfig('relay'), ...hooks }
    )
    const tick = () => {
      if (terminal || !video.buffered.length) return
      anchor ??= video.buffered.start(0)
      const end = video.buffered.end(video.buffered.length - 1)
      if (!aligned) {
        const target = anchor + Math.max(0, from - start) / 1000
        if (target > end && !complete) return
        aligned = true
        if (target > video.currentTime)
          video.currentTime = Math.min(target, Math.max(anchor, end - 0.04))
      }
      if (video.readyState >= 2) still.hidden = true
      time(Math.max(start, position()))
      if (complete && end - video.currentTime <= 0.08 && !video.paused) finish()
    }
    player.on(mpegts.Events.LOADING_COMPLETE, () => {
      complete = true
    })
    player.on(
      mpegts.Events.ERROR,
      (kind: string, detail: string, info?: { msg?: string; code?: number }) =>
        error(info?.msg || describeMpegtsError(kind, detail, info))
    )
    const detach = attachMpegtsDiagnostics(video, player, finish, error)
    video.addEventListener('timeupdate', tick)
    video.addEventListener('loadeddata', tick)
    video.addEventListener('seeked', tick)
    video.addEventListener('progress', tick)
    video.addEventListener('waiting', tick)
    const onPause = () => {
      if (!terminal && !video.ended && video.readyState >= 2) paused()
    }
    video.addEventListener('pause', onPause)
    video.addEventListener('ended', finish)
    player.attachMediaElement(video)
    player.load()
    void video.play().catch(() => {
      if (!terminal) error('无法开始播放，请点击播放重试')
    })
    return () => {
      terminal = true
      // Keep one decoded frame visible when paused; release the response and MSE buffers.
      if (aligned && video.readyState >= 2 && video.videoWidth) {
        still.width = video.videoWidth
        still.height = video.videoHeight
        still.getContext('2d')?.drawImage(video, 0, 0)
        still.hidden = false
      }
      video.removeEventListener('pause', onPause)
      detach()
      video.removeEventListener('timeupdate', tick)
      video.removeEventListener('loadeddata', tick)
      video.removeEventListener('seeked', tick)
      video.removeEventListener('progress', tick)
      video.removeEventListener('waiting', tick)
      video.removeEventListener('ended', finish)
      destroyMpegts(player)
    }
  }, [session, request, video])

  return (
    <>
      <div className={styles.video} inert>
        <Player url="dvr" sessionDvr isLive autoplay={false} muted={muted} onMedia={setVideo} />
      </div>
      <canvas ref={stillRef} hidden aria-hidden="true" className={styles.still} />
    </>
  )
}
