'use client'
import { memo, useCallback, useEffect, useEffectEvent, useMemo, useRef, useState } from 'react'
import dynamic from 'next/dynamic'
import useSWR from 'swr'
import { Button, Spin, Tag, Toast } from '@douyinfe/semi-ui'
import {
  Captions,
  Flag,
  Unplug,
  Maximize,
  Pause,
  Play,
  RotateCcw,
  RotateCw,
  Volume2,
  VolumeX,
} from 'lucide-react'
import Link from 'next/link'
import Image from 'next/image'
import { IconButton, WatchStage } from './WatchStage'
import { fetcher } from '@/app/lib/api-streamer'
import { usePolled } from '@/app/lib/clips'
import { createMarkerAt, markersUrl, ReportedError, type Marker } from '@/app/lib/markers'
import {
  formatPrecise,
  isPlayableSegment as playable,
  segmentEnd,
  sessionUrl,
  type SegmentView,
  type SessionDetail,
} from '@/app/lib/sessions'
import { archiveHref } from '@/app/lib/replay'
import { thumbUrl } from '@/app/lib/publish'
import ShareRecording from './ShareRecording'
import FilePlayback from './FilePlayback'
import { useMe } from '@/app/lib/use-me'
import { isTyping, showMarkerToast } from '@/app/ui/MarkerControls'
import type { PlaybackRequest } from './PlaybackVideo'
import SessionComments from './SessionComments'
import styles from './playback.module.scss'

const Video = dynamic(() => import('./PlaybackVideo'), { ssr: false })
const JUMP_MS = 10_000

function clock(ms: number) {
  const seconds = Math.floor(Math.max(0, ms) / 1000),
    minutes = Math.floor(seconds / 60)
  return `${minutes >= 60 ? Math.floor(minutes / 60) + ':' : ''}${String(minutes % 60).padStart(minutes >= 60 ? 2 : 1, '0')}:${String(seconds % 60).padStart(2, '0')}`
}

export default function SessionPlayback({
  session,
  initial,
  playOnOpen,
}: {
  session: number
  initial: number
  playOnOpen: boolean
}) {
  const { can } = useMe()
  const canPlay = can('preview.view') && can('file.view')
  const [waitingAfter, setWaitingAfter] = useState<number | null>(null)
  const { data, error } = usePolled<SessionDetail>(
    sessionUrl(session) + '?cached_only=true',
    (current, err) => (!err && current?.recording ? 5000 : 0),
    {
      shouldRetryOnError: false,
      onSuccess(detail) {
        if (waitingAfter === null) return
        const index = detail.segments.findIndex(s => s.id === waitingAfter)
        const next = index >= 0 && detail.segments.slice(index + 1).find(playable)
        if (next) {
          setNotice('')
          start(next, next.start_ms)
        } else if (!detail.recording) {
          setWaitingAfter(null)
          setNotice('回看结束')
        }
      },
    }
  )
  const { data: markerList, error: markerError } = useSWR<{ markers: Marker[] }>(
    markersUrl(session),
    fetcher,
    {
      refreshInterval: data?.recording ? 5000 : 0,
      shouldRetryOnError: false,
    }
  )
  const [position, setPosition] = useState(initial)
  const [request, setRequest] = useState<(PlaybackRequest & { id: number }) | null>(null)
  const [scrub, setScrub] = useState<number | null>(null)
  const fileVideo = useRef<HTMLVideoElement | null>(null)
  const [filePaused, setFilePaused] = useState(false)
  const [useFile, setUseFile] = useState(false)
  const [notice, setNotice] = useState('')
  const [muted, setMuted] = useState(true)
  const [chat, setChat] = useState(true)
  const viewport = useRef<HTMLDivElement>(null)
  const [seen, setSeen] = useState(false)
  const marking = useRef(false)
  const [savingMarker, setSavingMarker] = useState(false)
  const onKey = useEffectEvent((event: KeyboardEvent) => {
    if (
      !data ||
      event.defaultPrevented ||
      event.isComposing ||
      event.repeat ||
      event.altKey ||
      event.ctrlKey ||
      event.metaKey ||
      !(event.target instanceof HTMLElement)
    )
      return
    const target = event.target
    if (
      (isTyping(target) && !(target instanceof HTMLInputElement && target.type === 'range')) ||
      target.closest('dialog, [role="dialog"], [role="menu"], [role="listbox"]')
    )
      return
    const key = event.key.toLowerCase()
    if (key === 'm') {
      event.preventDefault()
      void mark()
      return
    }
    if (!canPlay || !hasMedia) return
    if (key === 'j' && at > 0) seek(at - JUMP_MS)
    else if (key === 'l' && at < duration) seek(at + JUMP_MS)
    else if (key === 'k' || (key === ' ' && !target.closest('button, a, [role="button"]')))
      togglePlay()
    else return
    event.preventDefault()
  })
  useEffect(() => {
    const listener = (event: KeyboardEvent) => onKey(event)
    window.addEventListener('keydown', listener)
    return () => window.removeEventListener('keydown', listener)
  }, [])
  const start = useCallback((s: SegmentView, from: number) => {
    setWaitingAfter(null)
    setPosition(from)
    setSeen(true)
    setFilePaused(false)
    setUseFile(!['flv', 'ts'].includes(s.container))
    setRequest({ id: s.id, from, container: s.container === 'ts' ? 'ts' : 'flv' })
  }, [])
  const seek = useCallback(
    (ms: number) => {
      if (!data) return
      const { duration_ms: duration, segments } = data
      setWaitingAfter(null)
      if (!canPlay) {
        setNotice('回看需要观看预览权限')
        return
      }
      const target = Math.max(0, Math.min(ms, duration))
      const s = segments.find(s => playable(s) && segmentEnd(s) > target)
      if (!s) {
        setRequest(null)
        setPosition(target)
        setNotice('此处之后没有可回看的画面')
        return
      }
      const from = Math.max(target, s.start_ms)
      setNotice(from === target ? '' : '已跳过无画面区间，定位到下一可用分段')
      start(s, from)
    },
    [data, canPlay, start]
  )
  const opened = useRef(false)
  useEffect(() => {
    if (!opened.current && playOnOpen && canPlay && data) {
      opened.current = true
      seek(initial)
    }
  }, [playOnOpen, canPlay, data, initial, seek])
  const { hasMedia, hasDanmaku } = useMemo(
    () => ({
      hasMedia: data?.segments.some(playable) ?? false,
      hasDanmaku: data?.segments.some(s => s.has_danmaku) ?? false,
    }),
    [data?.segments]
  )
  if (!data)
    return (
      <div className={styles.emptyState}>
        <Link href="/sessions">返回</Link>
        {error ? <p role="alert">{error.message}</p> : <Spin />}
      </div>
    )
  const { segments, duration_ms: duration } = data
  const markers = markerList?.markers
  const at = Math.min(position, duration)
  const current = segments.find(s => s.start_ms <= at && at < segmentEnd(s))
  const advance = () => {
    const index = segments.findIndex(s => s.id === request?.id)
    if (index < 0) {
      setRequest(null)
      return
    }
    const next = segments.slice(index + 1).find(playable)
    if (next) {
      setNotice(next.start_ms > segmentEnd(segments[index]) ? '已跳过无画面区间' : '')
      start(next, next.start_ms)
    } else {
      setRequest(null)
      if (data.recording) setWaitingAfter(segments[index].id)
      else setPosition(duration)
      setNotice(data.recording ? '正在等待下一分段' : '回看结束')
    }
  }
  const pause = () => {
    setRequest(null)
    setWaitingAfter(null)
    setNotice('')
  }

  const playing = (request !== null && !(useFile && filePaused)) || waitingAfter !== null
  const markDisabled = !can('clip.edit')
    ? '需要管理标记权限'
    : !canPlay || !current || !playable(current)
      ? '请先定位到可回看的画面'
      : ''
  const togglePlay = () => {
    const file = fileVideo.current
    if (useFile && request && file?.isConnected) {
      if (file.paused) void file.play().catch(() => setNotice('请点击播放器重试'))
      else file.pause()
    } else if (playing) pause()
    else seek(at >= duration ? 0 : at)
  }
  async function mark() {
    if (markDisabled || marking.current) return
    marking.current = true
    setSavingMarker(true)
    try {
      showMarkerToast(await createMarkerAt(session, at))
    } catch (error) {
      if (!(error instanceof ReportedError)) {
        Toast.error(`标记失败：${error instanceof Error ? error.message : String(error)}`)
      }
    } finally {
      marking.current = false
      setSavingMarker(false)
    }
  }
  const source = request ? segments.find(s => s.id === request.id) : null
  const title = data.title || data.streamer_name
  const segmentList = (onSelect?: () => void) => (
    <SegmentList
      data={data}
      active={current?.id}
      canPlay={canPlay}
      seek={seek}
      onSelect={onSelect}
    />
  )
  const events = (onSelect?: () => void) => (
    <section className={styles.events} aria-labelledby="playback-events">
      <div className={styles.eventsHeader}>
        <h2 id="playback-events">断流与标记</h2>
        {can('clip.edit') && (
          <button
            type="button"
            className={styles.addMark}
            disabled={!!markDisabled || savingMarker}
            title={markDisabled || '在当前位置添加标记（M）'}
            onClick={mark}
          >
            <Flag size={15} /> 添加标记 <small>{clock(at)}</small>
          </button>
        )}
      </div>
      {markerError && (
        <p className={styles.empty} role="alert">
          标记加载失败
        </p>
      )}
      <EventList
        gaps={data.gaps}
        markers={markers}
        loading={!markerList && !markerError}
        canPlay={canPlay && hasMedia}
        seek={seek}
        onSelect={onSelect}
      />
    </section>
  )
  const displayTime = scrub ?? at
  const fullscreen = async () => {
    try {
      if (document.fullscreenElement) await document.exitFullscreen()
      else if (viewport.current?.requestFullscreen) await viewport.current.requestFullscreen()
      else {
        const v = viewport.current?.querySelector('video') as
          (HTMLVideoElement & { webkitEnterFullscreen?: () => void }) | null
        if (v?.webkitEnterFullscreen) v.webkitEnterFullscreen()
        else setNotice('当前浏览器不支持全屏')
      }
    } catch {
      setNotice('当前浏览器不支持全屏')
    }
  }
  return (
    <WatchStage
      title={title}
      back="/sessions"
      playing={playing}
      stageRef={viewport}
      tools={<ShareRecording iconOnly session={session} at={at} />}
      sidebar={hasMedia || data.recording ? segmentList : undefined}
      footer={hasMedia || data.recording ? events : undefined}
      transport={
        (hasMedia || data.recording) && (
          <>
            <div className={styles.timeline}>
              <Track segments={segments} markers={markers} duration={duration} />
              <div
                className={styles.elapsed}
                style={{ transform: `scaleX(${displayTime / Math.max(1, duration)})` }}
              />
              <input
                className={styles.seek}
                type="range"
                aria-label="跳转到场次时间"
                min={0}
                max={duration}
                step={100}
                disabled={!canPlay || !hasMedia}
                value={displayTime}
                aria-valuetext={clock(displayTime)}
                onChange={e => setScrub(Number(e.target.value))}
                onPointerUp={e => {
                  seek(Number(e.currentTarget.value))
                  setScrub(null)
                }}
                onPointerCancel={() => setScrub(null)}
                onBlur={() => setScrub(null)}
                onKeyUp={e => {
                  if (
                    [
                      'ArrowLeft',
                      'ArrowRight',
                      'ArrowDown',
                      'ArrowUp',
                      'PageUp',
                      'PageDown',
                      'Home',
                      'End',
                    ].includes(e.key)
                  ) {
                    seek(Number(e.currentTarget.value))
                    setScrub(null)
                  }
                }}
              />
            </div>
            <div className={styles.controls} role="group" aria-label="播放控制">
              <IconButton
                label={playing ? '暂停' : '播放'}
                aria-keyshortcuts="Space K"
                disabled={!canPlay || !hasMedia}
                onClick={togglePlay}
              >
                {playing ? <Pause fill="currentColor" /> : <Play fill="currentColor" />}
              </IconButton>
              <IconButton
                label="后退 10 秒"
                aria-keyshortcuts="J"
                disabled={!canPlay || !hasMedia || at <= 0}
                onClick={() => seek(at - JUMP_MS)}
              >
                <span className={styles.jump}>
                  <RotateCcw />
                  <b>10</b>
                </span>
              </IconButton>
              <IconButton
                label="前进 10 秒"
                aria-keyshortcuts="L"
                disabled={!canPlay || !hasMedia || at >= duration}
                onClick={() => seek(at + JUMP_MS)}
              >
                <span className={styles.jump}>
                  <RotateCw />
                  <b>10</b>
                </span>
              </IconButton>
              <span className={styles.clock}>
                {clock(displayTime)} <small>/ {clock(duration)}</small>
              </span>
              <span className={styles.spacer} />
              <IconButton label={muted ? '开启声音' : '静音'} onClick={() => setMuted(!muted)}>
                {muted ? <VolumeX /> : <Volume2 />}
              </IconButton>
              {hasDanmaku && (
                <IconButton label="弹幕" aria-pressed={chat} onClick={() => setChat(!chat)}>
                  <Captions />
                </IconButton>
              )}
              <IconButton label="全屏" onClick={fullscreen}>
                <Maximize />
              </IconButton>
            </div>
          </>
        )
      }
    >
      {!hasMedia && !data.recording ? (
        <div className={styles.unavailable}>
          <p>本地录像不可用</p>
          {segmentList()}
        </div>
      ) : (
        <div className={styles.screen}>
          {useFile && source && request ? (
            <div className={styles.video} inert>
              <FilePlayback
                onMedia={v => {
                  fileVideo.current = v
                }}
                onPaused={setFilePaused}
                muted={muted}
                key={source.id + ':' + request.from}
                segment={source}
                session={session}
                from={request.from}
                onTime={setPosition}
                onEnded={() => advance()}
                onError={message => {
                  setRequest(null)
                  setNotice(message)
                }}
              />
            </div>
          ) : (
            <Video
              onPaused={() => {
                if (request) pause()
              }}
              session={session}
              request={request}
              muted={muted}
              onTime={setPosition}
              onEnded={advance}
              onError={message => {
                if (source && source.state !== 'recording') {
                  setUseFile(true)
                  setNotice('正在直接播放本地文件')
                } else {
                  setRequest(null)
                  setNotice(message)
                }
              }}
            />
          )}
          {!seen && data.poster_ms != null && (
            <Image
              fill
              unoptimized
              data-watch-poster
              className={styles.poster}
              src={thumbUrl(session, data.poster_ms, 960)}
              alt=""
              onError={e => {
                e.currentTarget.hidden = true
              }}
            />
          )}
          {chat && current?.has_danmaku && (
            <SessionComments key={current.id} session={session} segment={current} at={at} />
          )}
          <div
            className={styles.touchSurface}
            aria-hidden="true"
            onClick={e => {
              if (e.detail === 1 && matchMedia('(hover:hover)').matches && canPlay && hasMedia)
                togglePlay()
            }}
          />
          {!playing && canPlay && hasMedia && (
            <button
              type="button"
              className={styles.start}
              aria-label={seen ? '继续回看' : '开始回看'}
              onClick={togglePlay}
            >
              <Play fill="currentColor" size={32} />
            </button>
          )}
          <div className={styles.notice} role="status">
            {!canPlay ? '回看需要观看预览权限' : notice || (!hasMedia ? '等待可播放的录像' : '')}
          </div>
        </div>
      )}
    </WatchStage>
  )
}

// A clock tick must not rebuild the episode list and every marker.
const SegmentList = memo(function SegmentList({
  data,
  active,
  canPlay,
  seek,
  onSelect,
}: {
  data: SessionDetail
  active?: number
  canPlay: boolean
  seek: (ms: number) => void
  onSelect?: () => void
}) {
  const { segments } = data
  const select = (ms: number) => {
    seek(ms)
    onSelect?.()
  }
  return (
    <section className={styles.panel} aria-labelledby="playback-segments">
      <h2 id="playback-segments">录制分段</h2>
      {segments.length === 0 && <p className={styles.empty}>暂无录制分段</p>}
      <ul className={styles.rows}>
        {segments.map(s => (
          <li key={s.id} className={styles.row} data-current={s.id === active}>
            <div className={styles.file}>
              <span>{s.file_name}</span>
              {s.archive && <small>已投稿</small>}
              <small>
                {formatPrecise(s.start_ms)} – {formatPrecise(segmentEnd(s))}
                {s.source_session_id && data.kind === 'group'
                  ? ` · 来源 #${s.source_session_id}`
                  : ''}
              </small>
            </div>
            {playable(s) ? (
              <Button
                size="small"
                theme="borderless"
                icon={<Play size={15} />}
                aria-label={`播放 ${s.file_name}`}
                disabled={!canPlay}
                onClick={() => select(s.start_ms)}
              />
            ) : (
              <Tag color="orange">
                {s.state === 'missing'
                  ? '文件缺失'
                  : s.state === 'deleted'
                    ? '已删除'
                    : '暂无可播画面'}
              </Tag>
            )}
            {archiveHref(s.archive, s.part) && (
              <a
                className={styles.external}
                target="_blank"
                rel="noreferrer"
                href={archiveHref(s.archive, s.part)!}
              >
                去 B 站看 ↗
              </a>
            )}
          </li>
        ))}
      </ul>
    </section>
  )
})

const EventList = memo(function EventList({
  gaps,
  markers,
  loading,
  canPlay,
  seek,
  onSelect,
}: {
  gaps: SessionDetail['gaps']
  markers?: Marker[]
  loading: boolean
  canPlay: boolean
  seek: (ms: number) => void
  onSelect?: () => void
}) {
  const entries = [
    ...gaps.map(g => ({ at: g.from_ms, gap: g }) as const),
    ...(markers ?? []).map(m => ({ at: m.at_ms, marker: m }) as const),
  ].sort((a, b) => a.at - b.at)
  if (!entries.length)
    return <p className={styles.empty}>{loading ? '正在载入…' : '暂无断流与标记'}</p>
  return (
    <ul className={styles.eventList}>
      {entries.map(e =>
        'gap' in e ? (
          <li key={`gap-${e.at}`} className={styles.gapEvent}>
            <Unplug size={15} aria-hidden="true" /> 缺口{' '}
            <time>
              {formatPrecise(e.at)} – {formatPrecise(e.gap.to_ms)}
            </time>
          </li>
        ) : (
          <li key={`mark-${e.marker.id}`}>
            <button
              type="button"
              disabled={!canPlay}
              onClick={() => {
                seek(e.at)
                onSelect?.()
              }}
            >
              <Flag size={15} aria-hidden="true" />
              <time>{formatPrecise(e.at)}</time>
              <span>{e.marker.label || '标记'}</span>
            </button>
          </li>
        )
      )}
    </ul>
  )
})

const Track = memo(function Track({
  segments,
  markers,
  duration,
}: {
  segments: SegmentView[]
  markers?: Marker[]
  duration: number
}) {
  const pct = (ms: number) => `${(100 * ms) / Math.max(1, duration)}%`
  return (
    <div className={styles.track} aria-hidden="true">
      {segments.map(s => (
        <i
          key={s.id}
          data-playable={playable(s)}
          style={{
            left: pct(s.start_ms),
            width: pct(Math.max(0, segmentEnd(s) - s.start_ms)),
          }}
        />
      ))}
      {markers?.map(m => (
        <b key={m.id} style={{ left: pct(m.at_ms) }} />
      ))}
    </div>
  )
})
