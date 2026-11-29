'use client'
import { Suspense, useState } from 'react'
import dynamic from 'next/dynamic'
import Link from 'next/link'
import { useSearchParams } from 'next/navigation'
import useSWR from 'swr'
import { Button, Spin } from '@douyinfe/semi-ui'
import { fetcher } from '@/app/lib/api-streamer'
import { markersUrl, type Marker } from '@/app/lib/markers'
import { formatPrecise, isReadable, segmentEnd, sessionUrl, type SegmentView, type SessionDetail } from '@/app/lib/sessions'
import { parseWorkbenchNumber } from '@/app/lib/workbench'
import { useMe } from '@/app/lib/use-me'
import type { PlaybackRequest } from './PlaybackVideo'
import SessionComments from './SessionComments'
import styles from './playback.module.scss'

const Video = dynamic(() => import('./PlaybackVideo'), { ssr: false })
const playable = (s: SegmentView) => isReadable(s) && ['flv', 'ts'].includes(s.container) && segmentEnd(s) > s.start_ms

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
  return <main className={styles.page}>
    <Link href="/sessions">返回媒体库</Link>
    <header><h1>{data.title || data.streamer_name}</h1>
      <p>{data.streamer_name} · {data.recording ? '录制中' : '已结束'} · {formatPrecise(duration)} · {segments.length} 段</p></header>
    <div className={styles.screen}>
      <Video session={session} request={request} muted={muted} onTime={setPosition} onEnded={advance}
        onError={message => { setRequest(null); setNotice(message) }}/>
      {chat && current?.has_danmaku && <SessionComments key={current.id} session={session} segment={current} at={at}/>}
    </div>
    <div className={styles.controls}>
      <Button theme="solid" disabled={!canPlay || !segments.some(playable)} onClick={() => request || waitingAfter !== null ? pause() : seek(at >= duration ? 0 : at)}>
        {request || waitingAfter !== null ? '暂停' : '播放'}</Button>
      <output>{formatPrecise(at)} / {formatPrecise(duration)}</output>
      <Button size="small" disabled={!canPlay || at <= 0} onClick={() => seek(at - 5000)}>后退 5 秒</Button>
      <Button size="small" disabled={!canPlay || at >= duration} onClick={() => seek(at + 5000)}>前进 5 秒</Button>
      <label><input type="checkbox" checked={!muted} onChange={() => setMuted(!muted)}/>声音</label>
      <label><input type="checkbox" checked={chat} onChange={() => setChat(!chat)}/>弹幕</label>
      <span role="status">{canPlay ? notice : '回看需要观看预览权限'}</span>
    </div>
    <section aria-label="整场时间轴"><h2>场次时间轴</h2>
      <div className={styles.track}>
        {segments.map(s => <i key={s.id} data-playable={playable(s)}
          style={{ left: pct(s.start_ms), width: pct(segmentEnd(s) - s.start_ms) }}/>)}
        {markers?.map(m => <b key={m.id} style={{ left: pct(m.at_ms) }} title={m.label}/>)}
        <em style={{ left: pct(at) }}/>
      </div>
      <input className={styles.seek} type="range" aria-label="跳转到场次时间" min={0} max={duration} step={100}
        value={at} aria-valuetext={formatPrecise(at)} onChange={e => { setWaitingAfter(null); setRequest(null); setPosition(Number(e.target.value)) }}
        onPointerUp={e => seek(Number(e.currentTarget.value))}
        onKeyUp={e => { if (['ArrowLeft','ArrowRight','ArrowUp','ArrowDown','PageUp','PageDown','Home','End'].includes(e.key)) seek(Number(e.currentTarget.value)) }}/>
    </section>
    <div className={styles.lists}><section><h2>录制分段</h2>
      <ol>{segments.map(s => <li key={s.id}><button disabled={!playable(s)} onClick={() => seek(s.start_ms)}>
        {formatPrecise(s.start_ms)} – {formatPrecise(segmentEnd(s))}</button> {s.file_name}
        {s.source_session_id && data.kind === 'group' && <small> · 来源 #{s.source_session_id}</small>}
        {!playable(s) && <strong> · {s.state === 'missing' ? '文件缺失' : s.state === 'deleted' ? '已删除' :
          !['flv','ts'].includes(s.container) ? '该封装暂不支持 DVR' : '暂无可播画面'}</strong>}
      </li>)}</ol></section>
      <section><h2>断流与标记</h2>
        {!gaps.length && !markers?.length && !markerError && <p>暂无断流或标记</p>}
        {markerError && <p role="alert">标记加载失败</p>}
        <ul>{gaps.map(g => {
          const before = segments.filter(s => playable(s) && segmentEnd(s) <= g.from_ms).at(-1)
          const after = segments.find(s => playable(s) && s.start_ms >= g.to_ms)
          return <li key={g.to_ms}>缺口 {formatPrecise(g.from_ms)} – {formatPrecise(g.to_ms)}{' '}
            <button disabled={!before} onClick={() => before && seek(Math.max(before.start_ms, segmentEnd(before) - 1000))}>断流前</button>{' '}
            <button disabled={!after} onClick={() => after && seek(after.start_ms)}>恢复后</button></li>
        })}
        {markers?.map(m => <li key={m.id}><button onClick={() => seek(m.at_ms)}>{formatPrecise(m.at_ms)}</button> {m.label || '标记'}</li>)}</ul>
      </section></div>
  </main>
}

function Route() {
  const params = useSearchParams()
  const session = parseWorkbenchNumber(params.get('session'), 1)
  const at = parseWorkbenchNumber(params.get('t')) ?? 0
  return session ? <Playback key={session + ':' + at} session={session} initial={at}/>
    : <p>无效的场次编号 · <Link href="/sessions">返回媒体库</Link></p>
}
export default function PlaybackPage() { return <Suspense><Route/></Suspense> }
