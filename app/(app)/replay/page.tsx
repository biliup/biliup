'use client'
import { Suspense } from 'react'
import dynamic from 'next/dynamic'
import Link from 'next/link'
import { useSearchParams } from 'next/navigation'
import { parseWorkbenchNumber as number } from '@/app/lib/workbench'
import s from '@/app/ui/replay/cinema.module.css'
const Session = dynamic(() => import('@/app/ui/replay/SessionPlayback'))
const Guest = dynamic(() => import('@/app/ui/replay/GuestPlayback'))
const Live = dynamic(() => import('@/app/ui/replay/LivePlayback'))
const Output = dynamic(() => import('@/app/ui/replay/OutputPlayback'))
function Watch() {
  const q = useSearchParams(),
    session = number(q.get('session'), 1),
    share = number(q.get('share'), 1),
    at = number(q.get('t')) ?? 0,
    output = /^(render|clip|editor)-([1-9]\d*)$/.exec(q.get('output') ?? '')
  const live = q.has('streamer') || q.get('view') === 'live'
  return (
    <div data-member-player={share ? undefined : true} className={`${s.cinema} semi-always-dark`} theme-mode="dark">
      <div className={live ? s.wrap : undefined}>
        {q.has('share') ? (
          share ? (
            <Guest key={share} id={share} />
          ) : (
            <p role="alert">无效的分享链接</p>
          )
        ) : live ? (
          <Live />
        ) : output ? (
          <Output key={output[0]} kind={output[1]} id={Number(output[2])} />
        ) : session ? (
          <Session
            key={`${session}:${at}`}
            session={session}
            initial={at}
            playOnOpen={q.get('play') === '1'}
          />
        ) : (
          <p>
            请选择要观看的录像。 <Link href="/sessions">打开媒体库</Link>
          </p>
        )}
      </div>
    </div>
  )
}
export default function Page() {
  return (
    <Suspense>
      <Watch />
    </Suspense>
  )
}
