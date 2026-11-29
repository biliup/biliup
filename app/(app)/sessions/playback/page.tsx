'use client'
import { Suspense, useEffect, useEffectEvent, useRef, useState } from 'react'
import dynamic from 'next/dynamic'
import Link from 'next/link'
import { useSearchParams } from 'next/navigation'
import useSWR from 'swr'
import { IconFlag, IconPause, IconPlay } from '@douyinfe/semi-icons'
import { Button, Spin, Tag, Toast, Tooltip } from '@douyinfe/semi-ui'
import { MessageSquare, Play, Volume2, VolumeX } from 'lucide-react'
import PageHeader from '@/app/(app)/components/PageHeader'
import { fetcher } from '@/app/lib/api-streamer'
import { createMarkerAt, markersUrl, ReportedError, type Marker } from '@/app/lib/markers'
import { formatPrecise, isReadable, segmentEnd, sessionUrl, type SegmentView, type SessionDetail } from '@/app/lib/sessions'
import { parseWorkbenchNumber } from '@/app/lib/workbench'
import { useMe } from '@/app/lib/use-me'
import { isTyping, showMarkerToast } from '@/app/ui/MarkerControls'
import type { PlaybackRequest } from './PlaybackVideo'
import SessionComments from './SessionComments'
import styles from './playback.module.scss'

const Video = dynamic(() => import('./PlaybackVideo'), { ssr: false })
const playable = (s: SegmentView) => isReadable(s) && ['flv', 'ts'].includes(s.container) && segmentEnd(s) > s.start_ms
const JUMP_MS = 10_000

function Kbd({ children }: { children: string }) {
  return <kbd className={styles.kbd} aria-hidden="true">{children}</kbd>
}

function Playback({ session, initial }: { session: number; initial: number }) {
  const { can } = useMe()
  const canPlay = can('preview.view')
  const [waitingAfter, setWaitingAfter] = useState<number | null>(null)
  const { data, error } = useSWR<SessionDetail>(sessionUrl(session) + '?cached_only=true', fetcher, {
    refreshInterval: current => current?.recording ? 5000 : 0, shouldRetryOnError: false,
    onSuccess(detail) {
      if (waitingAfter === null) return
      const index = detail.segments.findIndex(s => s.id === waitingAfter)
      const next = index >= 0 && detail.segments.slice(index + 1).find(playable)
      if (next) { setNotice(''); start(next, next.start_ms) }
      else if (!detail.recording) { setWaitingAfter(null); setNotice('回看结束') }
    },
  })
  const { data: markerList, error: markerError } = useSWR<{ markers: Marker[] }>(markersUrl(session), fetcher, {
    refreshInterval: data?.recording ? 5000 : 0, shouldRetryOnError: false,
  })
  const [position, setPosition] = useState(initial)
  const [request, setRequest] = useState<(PlaybackRequest & { id: number }) | null>(null)
  const [notice, setNotice] = useState('')
  const [muted, setMuted] = useState(true)
  const [chat, setChat] = useState(true)
  const marking = useRef(false)
  const [savingMarker, setSavingMarker] = useState(false)
  const onKey = useEffectEvent((event: KeyboardEvent) => {
    if (!data || event.defaultPrevented || event.isComposing || event.repeat ||
        event.altKey || event.ctrlKey || event.metaKey ||
        !(event.target instanceof HTMLElement)) return
    const target = event.target
    if ((isTyping(target) && !(target instanceof HTMLInputElement && target.type === 'range')) ||
        target.closest('[role="dialog"], [role="menu"], [role="listbox"]')) return
    const key = event.key.toLowerCase()
    if (key === 'm') {
      event.preventDefault()
      void mark()
      return
    }
    if (!canPlay || !hasMedia) return
    if (key === 'j' && at > 0) seek(at - JUMP_MS)
    else if (key === 'l' && at < duration) seek(at + JUMP_MS)
    else if (key === 'k' || (key === ' ' && !target.closest('button, a, [role="button"]'))) togglePlay()
    else return
    event.preventDefault()
  })
  useEffect(() => {
    const listener = (event: KeyboardEvent) => onKey(event)
    window.addEventListener('keydown', listener)
    return () => window.removeEventListener('keydown', listener)
  }, [])
  if (!data) return error ? <p role="alert">{error.message}</p> : <Spin/>
  const { segments, gaps, duration_ms: duration } = data
  const markers = markerList?.markers
  const at = Math.min(position, duration)
  const current = segments.find(s => s.start_ms <= at && at < segmentEnd(s))
  function start(s: SegmentView, from: number) {
    setWaitingAfter(null)
    setPosition(from)
    setRequest({ id: s.id, from, container: s.container === 'ts' ? 'ts' : 'flv' })
  }
  const seek = (ms: number) => {
    setWaitingAfter(null)
    if (!canPlay) { setNotice('回看需要观看预览权限'); return }
    const target = Math.max(0, Math.min(ms, duration))
    const s = segments.find(s => playable(s) && segmentEnd(s) > target)
    if (!s) { setRequest(null); setPosition(target); setNotice('此处之后没有可回看的画面'); return }
    const from = Math.max(target, s.start_ms)
    setNotice(from === target ? '' : '已跳过无画面区间，定位到下一可用分段')
    start(s, from)
  }
  const advance = () => {
    const index = segments.findIndex(s => s.id === request?.id)
    if (index < 0) { setRequest(null); return }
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
  const pause = () => { setRequest(null); setWaitingAfter(null); setNotice('已暂停') }
  const pct = (ms: number) => `${100 * ms / Math.max(1, duration)}%`
  const playing = request !== null || waitingAfter !== null
  const hasMedia = segments.some(playable)
  const markDisabled = !can('clip.edit') ? '需要管理标记权限' :
    (!canPlay || !current || !playable(current)) ? '请先定位到可回看的画面' : ''
  const togglePlay = () => playing ? pause() : seek(at >= duration ? 0 : at)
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
  return <>
    <PageHeader breadcrumbs={[{ href: '/sessions', label: '媒体库' }]}
      title={data.title || data.streamer_name}
      description={`${data.streamer_name} · ${data.recording ? '录制中' : '已结束'} · ${segments.length} 段`}/>
    <div className={styles.page}>
      <section className={styles.player} aria-label="场次回看">
        <div className={styles.screen}>
          <Video session={session} request={request} muted={muted} onTime={setPosition} onEnded={advance}
            onError={message => { setRequest(null); setNotice(message) }}/>
          {chat && current?.has_danmaku && <SessionComments key={current.id} session={session} segment={current} at={at}/>}
          {!playing && !notice && canPlay && hasMedia && <button type="button" className={styles.start}
            aria-label="开始回看" onClick={togglePlay}><IconPlay aria-hidden="true" size="extra-large"/></button>}
        </div>
        <div className={styles.transport}>
          <div className={styles.timeline}>
            <div className={styles.track} aria-hidden="true">
              {segments.map(s => <i key={s.id} data-playable={playable(s)}
                style={{ left: pct(s.start_ms), width: pct(Math.max(0, segmentEnd(s) - s.start_ms)) }}/>)}
              {markers?.map(m => <b key={m.id} style={{ left: pct(m.at_ms) }}/>)}
            </div>
            <input className={styles.seek} type="range" aria-label="跳转到场次时间" min={0} max={duration} step={100}
              disabled={!canPlay || !hasMedia} value={at} aria-valuetext={formatPrecise(at)}
              onChange={e => { setWaitingAfter(null); setRequest(null); setPosition(Number(e.target.value)) }}
              onPointerUp={e => seek(Number(e.currentTarget.value))}
              onKeyUp={e => { if (['ArrowLeft','ArrowRight','ArrowUp','ArrowDown','PageUp','PageDown','Home','End'].includes(e.key)) seek(Number(e.currentTarget.value)) }}/>
          </div>
          <div className={styles.controls} role="group" aria-label="播放控制">
            <div className={styles.actions}>
              <Button theme="borderless" aria-keyshortcuts="J" disabled={!canPlay || !hasMedia || at <= 0}
                onClick={() => seek(at - JUMP_MS)}>后退 10 秒 <Kbd>J</Kbd></Button>
              <Button theme="light" icon={playing ? <IconPause aria-hidden="true"/> : <IconPlay aria-hidden="true"/>}
                aria-keyshortcuts="Space K"
                disabled={!canPlay || !hasMedia} onClick={togglePlay}>
                {playing ? '暂停' : '播放'} <Kbd>空格</Kbd>
              </Button>
              <Button theme="borderless" aria-keyshortcuts="L" disabled={!canPlay || !hasMedia || at >= duration}
                onClick={() => seek(at + JUMP_MS)}>前进 10 秒 <Kbd>L</Kbd></Button>
              <Tooltip content={markDisabled || '在当前位置添加标记（M）'}>
                <span className={styles.markAction}>
                  <Button theme="borderless" icon={<IconFlag aria-hidden="true"/>} loading={savingMarker}
                    disabled={!!markDisabled} aria-keyshortcuts="M" onClick={mark}>标记 <Kbd>M</Kbd></Button>
                </span>
              </Tooltip>
            </div>
            <div className={styles.toggles}>
              <span className={styles.clock}>{formatPrecise(at)} <small>/ {formatPrecise(duration)}</small></span>
              <Button theme={muted ? 'borderless' : 'light'} icon={muted ? <VolumeX size={16}/> : <Volume2 size={16}/>}
                aria-label="声音" aria-pressed={!muted} title={muted ? '开启声音' : '关闭声音'} onClick={() => setMuted(!muted)}/>
              <Button theme={chat ? 'light' : 'borderless'} icon={<MessageSquare size={16}/>}
                aria-pressed={chat} onClick={() => setChat(!chat)}>弹幕</Button>
            </div>
          </div>
          <div className={styles.status} role="status">{!canPlay ? '回看需要观看预览权限' : notice || (!hasMedia ? '暂无可播放的分段' : '')}</div>
        </div>
      </section>
      <div className={styles.details}>
        <section className={styles.panel} aria-labelledby="playback-segments">
          <h2 id="playback-segments">录制分段</h2>
          {segments.length === 0 && <p className={styles.empty}>暂无录制分段</p>}
          <ul className={styles.rows}>
            {segments.map(s => <li key={s.id} className={styles.row} data-current={s.id === current?.id}>
              <div className={styles.file}>
                <span>{s.file_name}</span>
                <small>{formatPrecise(s.start_ms)} – {formatPrecise(segmentEnd(s))}
                  {s.source_session_id && data.kind === 'group' ? ` · 来源 #${s.source_session_id}` : ''}</small>
              </div>
              {playable(s) ? <Button size="small" theme="borderless" icon={<Play size={15}/>}
                aria-label={`播放 ${s.file_name}`} disabled={!canPlay} onClick={() => seek(s.start_ms)}/> :
                <Tag color="orange">{s.state === 'missing' ? '文件缺失' : s.state === 'deleted' ? '已删除' :
                  !['flv','ts'].includes(s.container) ? '封装不支持' : '暂无可播画面'}</Tag>}
            </li>)}
          </ul>
        </section>
        <section className={styles.panel} aria-labelledby="playback-events">
          <h2 id="playback-events">断流与标记</h2>
          {!gaps.length && !markers?.length && !markerError && <p className={styles.empty}>暂无断流或标记</p>}
          {markerError && <p className={styles.empty} role="alert">标记加载失败</p>}
          <ul className={styles.rows}>
            {gaps.map(g => <li key={`gap-${g.from_ms}-${g.to_ms}`} className={styles.row}>
              <Tag color="grey">缺口</Tag>
              <span className={styles.interval}>{formatPrecise(g.from_ms)} – {formatPrecise(g.to_ms)}</span>
            </li>)}
            {markers?.map(m => <li key={m.id} className={styles.row}>
              <Button size="small" theme="borderless" icon={<IconFlag aria-hidden="true"/>} disabled={!canPlay || !hasMedia}
                onClick={() => seek(m.at_ms)}>{formatPrecise(m.at_ms)}</Button>
              <span className={styles.file}>{m.label || '标记'}</span>
            </li>)}
          </ul>
        </section>
      </div>
    </div>
  </>
}

function Route() {
  const params = useSearchParams()
  const session = parseWorkbenchNumber(params.get('session'), 1)
  const at = parseWorkbenchNumber(params.get('t')) ?? 0
  return session ? <Playback key={session + ':' + at} session={session} initial={at}/>
    : <p>无效的场次编号 · <Link href="/sessions">返回媒体库</Link></p>
}
export default function PlaybackPage() { return <Suspense><Route/></Suspense> }
