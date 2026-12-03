'use client'
import { useEffect, useState } from 'react'
import { API_BASE, apiFetch } from '@/app/lib/api-streamer'
import { archiveHref } from '@/app/lib/replay'
import { WatchStage } from './WatchStage'
import { FilePlayer } from './FilePlayback'
import s from './cinema.module.css'
type Item = {
  id: number
  ordinal: number
  container: string
  state: string
  archive?: string
  part?: number
}
const readable = (item: Item) => ['finished', 'pending_delete'].includes(item.state)
export default function GuestPlayback({ id }: { id: number }) {
  const [data, setData] = useState<{ title: string; items: Item[] }>(),
    [idx, select] = useState(0),
    [error, setError] = useState(''),
    [failure, setFailure] = useState(''),
    [playing, setPlaying] = useState(false)
  useEffect(() => {
    const c = new AbortController()
    const root = `/v1/shared/${id}/`
    async function load() {
      const secret = location.hash.slice(1)
      if (secret) {
        const r = await apiFetch(root + 'open', {
          method: 'POST',
          signal: c.signal,
          headers: { 'Content-Type': 'application/json' },
          body: JSON.stringify({ secret }),
        })
        if (!r.ok) throw Error('分享链接无效或已过期')
        history.replaceState(history.state, '', location.pathname + location.search)
      }
      const r = await apiFetch(root + 'items', { signal: c.signal, cache: 'no-store' })
      if (!r.ok) throw Error('分享链接无效或已过期')
      const d = await r.json()
      if (!c.signal.aborted) {
        setData(d)
        select(Math.max(0, d.items.findIndex(readable)))
      }
    }
    void load().catch(e => {
      if (!c.signal.aborted) setError(String(e.message))
    })
    return () => c.abort()
  }, [id])
  if (!data) return <p role="status">{error || '正在打开分享…'}</p>
  const item = data.items[idx]
  function choose(index: number) {
    setFailure('')
    select(index)
  }
  const items = (close?: () => void) => (
    <div className={s.list}>
      {data.items.map((v, i) => (
        <div key={v.id} className={s.row}>
          <strong>P{v.ordinal + 1}</strong>
          <span>
            {v.archive ? '已投稿 · ' : ''}
            {readable(v) ? '本地录像' : v.state === 'deleted' ? '本地已删除' : '本地缺失'}
          </span>
          {readable(v) && (
            <button
              aria-pressed={idx === i}
              className={s.pill}
              onClick={() => {
                choose(i)
                close?.()
              }}
            >
              {idx === i ? '已选择' : '本地播放'}
            </button>
          )}
          {archiveHref(v.archive, v.part) && (
            <a target="_blank" rel="noreferrer" href={archiveHref(v.archive, v.part)!}>
              去 B 站看 ↗
            </a>
          )}
        </div>
      ))}
    </div>
  )
  const local = item && readable(item)
  return (
    <WatchStage title={data.title} playing={playing} sidebar={local ? items : undefined}>
      {local ? (
        <FilePlayer
          key={item.id}
          url={`${API_BASE}/v1/shared/${id}/media/${item.id}`}
          container={item.container}
          onPaused={v => setPlaying(!v)}
          onError={() => {
            setPlaying(false)
            setFailure('本地文件不可播放或链接已过期')
          }}
          onEnded={() => {
            setPlaying(false)
            const n = data.items.findIndex((x, i) => i > idx && readable(x))
            if (n >= 0) choose(n)
          }}
        />
      ) : (
        <div className={s.unavailable}>
          <p>本地录像不可用</p>
          {items()}
        </div>
      )}
      {failure && (
        <p role="alert" className={s.error}>
          {failure}
        </p>
      )}
    </WatchStage>
  )
}
