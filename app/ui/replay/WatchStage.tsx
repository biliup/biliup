'use client'
import Link from 'next/link'
import {
  useCallback,
  useEffect,
  useId,
  useRef,
  useState,
  type ButtonHTMLAttributes,
  type CSSProperties,
  type ReactNode,
  type Ref,
} from 'react'
import {
  ArrowLeft,
  ListVideo,
  PanelBottomClose,
  PanelBottomOpen,
  PanelRightClose,
  PanelRightOpen,
  X,
} from 'lucide-react'
import { useIsMobile } from '@/app/lib/useIsMobile'
import s from './watch.module.css'

export function IconButton({
  label,
  children,
  ...props
}: ButtonHTMLAttributes<HTMLButtonElement> & { label: string }) {
  return (
    <button type="button" className={s.icon} title={label} aria-label={label} {...props}>
      {children}
    </button>
  )
}

export function WatchStage({
  title,
  back,
  tools,
  sidebar,
  footer,
  children,
  transport,
  playing = false,
  stageRef,
}: {
  title: string
  back?: string
  tools?: ReactNode
  sidebar?: (close?: () => void) => ReactNode
  footer?: (close?: () => void) => ReactNode
  children: ReactNode
  transport?: ReactNode
  playing?: boolean
  stageRef?: Ref<HTMLDivElement>
}) {
  const picture = useRef<HTMLDivElement>(null)
  const [ratio, setRatio] = useState(16 / 9)
  useEffect(() => {
    const root = picture.current
    if (!root) return
    // Artplayer creates the video element. Its intrinsic size can change again at a segment boundary.
    const dimensions = () => {
      const video = root.querySelector('video')
      const poster = root.querySelector<HTMLImageElement>('img[data-watch-poster]')
      if (video?.videoWidth && video.videoHeight) setRatio(video.videoWidth / video.videoHeight)
      else if (poster?.naturalWidth && poster.naturalHeight)
        setRatio(poster.naturalWidth / poster.naturalHeight)
    }
    dimensions()
    for (const event of ['load', 'loadedmetadata', 'resize'])
      root.addEventListener(event, dimensions, true)
    return () => {
      for (const event of ['load', 'loadedmetadata', 'resize'])
        root.removeEventListener(event, dimensions, true)
    }
  }, [])
  const mobile = useIsMobile(767)
  const [fullscreen, setFullscreen] = useState(false)
  useEffect(() => {
    const changed = () => setFullscreen(!!document.fullscreenElement)
    document.addEventListener('fullscreenchange', changed)
    return () => document.removeEventListener('fullscreenchange', changed)
  }, [])
  const docked = !mobile && !fullscreen
  const [railOpen, setRailOpen] = useState(true)
  const [dockOpen, setDockOpen] = useState(true)
  const railId = useId()
  const dockId = useId()
  const [idle, setIdle] = useState(false)
  const timer = useRef<ReturnType<typeof setTimeout> | undefined>(undefined)
  const scheduleHide = useCallback(() => {
    clearTimeout(timer.current)
    if (playing) timer.current = setTimeout(() => setIdle(true), 2800)
  }, [playing])
  const reveal = () => {
    setIdle(false)
    scheduleHide()
  }
  useEffect(() => {
    scheduleHide()
    return () => clearTimeout(timer.current)
  }, [scheduleHide])
  return (
    <div className={s.viewer} data-rail={docked && !!sidebar && railOpen}>
      <div className={s.watchColumn} style={{ '--watch-ratio': ratio } as CSSProperties}>
        <div className={s.frameSlot}>
          <div
            ref={stageRef}
            className={s.stage}
            data-idle={playing && idle}
            onPointerMove={reveal}
            onPointerDownCapture={reveal}
            onFocusCapture={reveal}
            onKeyDownCapture={reveal}
          >
            <div ref={picture} className={s.picture}>
              {children}
            </div>
            <header className={s.top}>
              {back && (
                <Link
                  className={s.icon}
                  href={back}
                  prefetch={false}
                  title="返回"
                  aria-label="返回"
                >
                  <ArrowLeft />
                </Link>
              )}
              <h1 title={title}>{title}</h1>
              <div className={s.tools}>
                {tools}
                {docked && footer && (
                  <IconButton
                    label={dockOpen ? '收起断流与标记底栏' : '展开断流与标记底栏'}
                    aria-expanded={dockOpen}
                    aria-controls={dockId}
                    onClick={() => setDockOpen(open => !open)}
                  >
                    {dockOpen ? <PanelBottomClose /> : <PanelBottomOpen />}
                  </IconButton>
                )}
                {docked && sidebar && (
                  <IconButton
                    label={railOpen ? '收起录制分段侧栏' : '展开录制分段侧栏'}
                    aria-expanded={railOpen}
                    aria-controls={railId}
                    onClick={() => setRailOpen(open => !open)}
                  >
                    {railOpen ? <PanelRightClose /> : <PanelRightOpen />}
                  </IconButton>
                )}
                {!docked && (sidebar || footer) && (
                  <SegmentDrawer>
                    {close => (
                      <>
                        {sidebar?.(close)}
                        {footer?.(close)}
                      </>
                    )}
                  </SegmentDrawer>
                )}
              </div>
            </header>
            {transport && <div className={s.bottom}>{transport}</div>}
          </div>
        </div>
        {docked && footer && (
          <div id={dockId} className={s.eventDock} hidden={!dockOpen}>
            {footer()}
          </div>
        )}
      </div>
      {docked && sidebar && (
        <aside id={railId} className={s.rail} aria-label="录制分段" hidden={!railOpen}>
          {sidebar()}
        </aside>
      )}
    </div>
  )
}

function SegmentDrawer({ children }: { children: (close: () => void) => ReactNode }) {
  const [dialog, setDialog] = useState<HTMLDialogElement | null>(null)
  const [open, setOpen] = useState(false)
  const close = useCallback(() => dialog?.close(), [dialog])
  return (
    <>
      <IconButton
        label="分段与播放选项"
        aria-haspopup="dialog"
        onClick={() => {
          setOpen(true)
          dialog?.showModal()
        }}
      >
        <ListVideo />
      </IconButton>
      <dialog
        ref={setDialog}
        className={s.drawer}
        aria-label="分段与播放选项"
        onClose={() => setOpen(false)}
        onClick={e => {
          if (
            e.target === e.currentTarget &&
            e.clientX < e.currentTarget.getBoundingClientRect().left
          )
            close()
        }}
      >
        <div className={s.drawerHeader}>
          <h2>播放选项</h2>
          <IconButton label="关闭" onClick={close}>
            <X />
          </IconButton>
        </div>
        {open && children(close)}
      </dialog>
    </>
  )
}
