'use client'
import { useRef, useState } from 'react'
import { Share2, X } from 'lucide-react'
import { apiFetch, handleResponse } from '@/app/lib/api-streamer'
import { useMe } from '@/app/lib/use-me'
import { sessionPlaybackHref } from '@/app/lib/sessions'
import s from './cinema.module.css'
import watch from './watch.module.css'
export default function ShareRecording({
  session,
  at = 0,
  iconOnly = false,
}: {
  session: number
  at?: number
  iconOnly?: boolean
}) {
  const { can, me } = useMe(),
    dialog = useRef<HTMLDialogElement>(null),
    field = useRef<HTMLInputElement>(null)
  const [link, setLink] = useState(''),
    [message, setMessage] = useState(''),
    [busy, setBusy] = useState(false)
  async function generate() {
    setBusy(true)
    setMessage('')
    try {
      const response = await apiFetch(`/v1/sessions/${session}/share`, {
        method: 'POST',
      })
      await handleResponse(response)
      const { secret } = await response.json()
      setLink(`${location.origin}/replay?share=${session}#${secret}`)
      setMessage('访客链接已生成，请复制。')
    } catch (e) {
      setMessage(e instanceof Error ? e.message : '操作失败')
    } finally {
      setBusy(false)
    }
  }
  return (
    <>
      <button
        type="button"
        className={iconOnly ? watch.icon : s.pill}
        aria-label="分享"
        title="分享"
        onClick={() => {
          setMessage('')
          setLink(location.origin + sessionPlaybackHref(session, at))
          dialog.current?.showModal()
        }}
      >
        <Share2 size={15} />
        {!iconOnly && '分享'}
      </button>
      <dialog ref={dialog} className={s.dialog} aria-label="分享录像">
        <div className={s.dialogHeader}>
          <h2>分享这场录像</h2>
          <button
            type="button"
            className={watch.icon}
            aria-label="关闭分享窗口"
            title="关闭"
            onClick={() => dialog.current?.close()}
          >
            <X aria-hidden="true" />
          </button>
        </div>
        <p>
          {link.includes('#')
            ? '拿到此链接的人可以免登录观看这一场录像。'
            : me?.auth_enabled
              ? '接收者需要本站观看权限，打开后定位到分享时的位置。'
              : '此服务器未启用登录保护，能访问服务器的人均可观看。'}
        </p>
        <label>
          观看地址
          <input readOnly ref={field} value={link} onFocus={e => e.target.select()} />
        </label>
        <button
          className={s.pill}
          disabled={!link}
          onClick={async () => {
            try {
              await navigator.clipboard.writeText(link)
              setMessage('链接已复制')
            } catch {
              field.current?.focus()
              field.current?.select()
              setMessage('请复制已选中的链接')
            }
          }}
        >
          复制链接
        </button>
        {can('config.edit') && (
          <>
            <hr />
            <h3>免登录访客链接</h3>
            <p>
              {me?.auth_enabled
                ? '仅分享当前已结束的分段，不含弹幕或管理功能。链接 7 天有效。'
                : '服务器尚未启用登录保护，不生成访客链接。'}
            </p>
            {me?.auth_enabled && (
              <button className={s.pill} disabled={busy} onClick={generate}>
                生成访客链接
              </button>
            )}
          </>
        )}
        <p className={s.feedback} role="status">
          {message}
        </p>
      </dialog>
    </>
  )
}
