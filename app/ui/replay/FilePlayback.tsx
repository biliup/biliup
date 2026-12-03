'use client'
import dynamic from 'next/dynamic'
import { useEffect, useRef } from 'react'
import { API_BASE } from '@/app/lib/api-streamer'
import { sessionSegmentMediaPath, type SegmentView } from '@/app/lib/sessions'
const Art = dynamic(() => import('@/app/ui/Player'), { ssr: false })
interface Props {
  url: string
  container?: string
  initial?: number
  muted?: boolean
  autoplay?: boolean
  height?: string
  onMedia?: (v: HTMLVideoElement) => void
  onPaused?: (paused: boolean) => void
  onTime?: (seconds: number) => void
  onEnded?: () => void
  onError?: (message: string) => void
}
/** Native formats and remuxed FLV/TS have the same Artplayer controls. Times here are file-relative seconds. */
export function FilePlayer(props: Props) {
  const latest = useRef(props)
  useEffect(() => {
    latest.current = props
  })
  return (
    <Art
      credentialed
      url={props.url}
      type={props.container === 'flv' ? 'flv' : props.container === 'ts' ? 'mpegts' : undefined}
      height={props.height ?? '100%'}
      autoplay={props.autoplay ?? true}
      muted={props.muted}
      onError={m => latest.current.onError?.(m)}
      onMedia={v => {
        latest.current.onMedia?.(v)
        const from = latest.current.initial ?? 0
        if (from > 0)
          v.addEventListener(
            'loadedmetadata',
            () => {
              v.currentTime = from
            },
            { once: true }
          )
        if (latest.current.onPaused) {
          v.addEventListener('pause', () => {
            if (v.isConnected && !v.ended) latest.current.onPaused?.(true)
          })
          v.addEventListener('playing', () => latest.current.onPaused?.(false))
        }
        if (latest.current.onTime)
          v.addEventListener('timeupdate', () => latest.current.onTime?.(v.currentTime))
        v.addEventListener('ended', () => latest.current.onEnded?.())
      }}
    />
  )
}
export default function FilePlayback({
  onMedia,
  onPaused,
  segment,
  session,
  from,
  onTime,
  onEnded,
  onError,
  muted,
}: {
  onMedia: (v: HTMLVideoElement) => void
  onPaused: (value: boolean) => void
  segment: SegmentView
  session: number
  from: number
  muted: boolean
  onTime: (ms: number) => void
  onEnded: () => void
  onError: (msg: string) => void
}) {
  return (
    <FilePlayer
      onMedia={onMedia}
      onPaused={onPaused}
      url={API_BASE + sessionSegmentMediaPath(session, segment, 'file')}
      container={segment.container}
      muted={muted}
      initial={(from - segment.start_ms) / 1000}
      onTime={t => onTime(segment.start_ms + Math.round(t * 1000))}
      onEnded={onEnded}
      onError={onError}
    />
  )
}
