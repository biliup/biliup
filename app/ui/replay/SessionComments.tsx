import { useEffect, useState } from 'react'
import { apiFetch, handleResponse } from '@/app/lib/api-streamer'
import { sessionSegmentMediaPath, type SegmentView } from '@/app/lib/sessions'
import styles from './playback.module.scss'

interface Comment {
  at: number
  text: string
}

function comments(xml: string): Comment[] {
  const parse = (text: string) => new DOMParser().parseFromString(text, 'application/xml')
  const preview = parse(xml)
  const source = preview.querySelector('i > biliup-source')
  const data = source ? parse(source.textContent) : preview
  if (data.documentElement.localName !== 'i') throw new Error('弹幕 XML 格式不受支持')
  return Array.from(data.querySelectorAll('i > d[p]'), node => ({
    at: Number(node.getAttribute('p')!.split(',')[0]) * 1000,
    text: node.textContent,
  }))
    .filter(item => Number.isFinite(item.at) && item.at >= 0 && item.text)
    .sort((a, b) => a.at - b.at)
}

export default function SessionComments({
  session,
  segment,
  at,
}: {
  session: number
  segment: SegmentView
  at: number
}) {
  const [rows, setRows] = useState<Comment[]>([])
  const [error, setError] = useState('')
  const url = sessionSegmentMediaPath(session, segment, 'danmaku')
  useEffect(() => {
    const controller = new AbortController()
    async function load() {
      const response = await apiFetch(url, { signal: controller.signal })
      await handleResponse(response)
      const rows = comments(await response.text())
      if (!controller.signal.aborted) {
        setRows(rows)
        setError('')
      }
    }
    void load().catch(e => {
      if (!controller.signal.aborted) setError(String(e.message))
    })
    return () => controller.abort()
  }, [url])
  const elapsed = at - segment.start_ms
  let lo = 0,
    hi = rows.length
  while (lo < hi) {
    const mid = Math.floor((lo + hi) / 2)
    if (rows[mid].at <= elapsed) lo = mid + 1
    else hi = mid
  }
  return (
    <div className={styles.comments}>
      {error ||
        rows
          .slice(Math.max(0, lo - 4), lo)
          .filter(row => elapsed - row.at < 4500)
          .map((row, i) => <div key={i}>{row.text}</div>)}
    </div>
  )
}
