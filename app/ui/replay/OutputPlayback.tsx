'use client'
import { useState } from 'react'
import useSWR from 'swr'
import { fetcher } from '@/app/lib/api-streamer'
import { displayOutput, outputArchive, type OutputEntry } from '@/app/lib/outputs'
import { apiResourceUrl } from '@/app/lib/renders'
import { archiveHref } from '@/app/lib/replay'
import { ExternalLink } from 'lucide-react'
import { WatchStage } from './WatchStage'
import watch from './watch.module.css'
import { FilePlayer } from './FilePlayback'
import s from './cinema.module.css'
export default function OutputPlayback({ kind, id }: { kind: string; id: number }) {
  const { data, error } = useSWR<{ jobs: OutputEntry[] }>(
      `/v1/outputs?kind=${kind}&id=${id}`,
      fetcher
    ),
    [failure, setFailure] = useState(''),
    [playing, setPlaying] = useState(false)
  const row = data?.jobs[0]
  if (!row)
    return (
      <WatchStage title="" back="/outputs">
        <div className={s.unavailable} role="status">
          {error ? '读取成片失败' : data ? '没有这份成片' : '正在载入成片…'}
        </div>
      </WatchStage>
    )
  const item = displayOutput(row),
    url = archiveHref(outputArchive(row))
  const local = item.url && row.local_available !== false
  return (
    <WatchStage
      title={item.title}
      back="/outputs"
      playing={playing}
      tools={
        local &&
        url && (
          <a
            className={watch.icon}
            href={url}
            target="_blank"
            rel="noreferrer"
            aria-label="去 B 站看"
            title="去 B 站看"
          >
            <ExternalLink />
          </a>
        )
      }
    >
      {local && item.url ? (
        <FilePlayer
          url={apiResourceUrl(item.url)}
          onPaused={v => setPlaying(!v)}
          onEnded={() => setPlaying(false)}
          onError={message => {
            setPlaying(false)
            setFailure(message)
          }}
        />
      ) : (
        <div className={s.unavailable}>
          <p>本地成片不可用</p>
          {url && (
            <a href={url} target="_blank" rel="noreferrer">
              去 B 站看 ↗
            </a>
          )}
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
