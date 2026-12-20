'use client'
import { useEffect, useState, useRef } from 'react'
import { useIsMobile } from '@/app/lib/useIsMobile'
import { Button, Spin, Typography, Tabs, TabPane, Toast } from '@douyinfe/semi-ui'
import { IconRefresh, IconClear, IconSave } from '@douyinfe/semi-icons'
import RuntimeHeader from './RuntimeHeader'
import dc from '@/app/ui/data-card.module.scss'
import { API_BASE, handleResponse, revalidateMe } from '@/app/lib/api-streamer'
import { appendLogMessage } from '@/app/lib/log-buffer'

export interface LocationLike {
  protocol: string
  host: string
}

function normalizeApiBase(apiBase: string): string {
  return apiBase.trim().replace(/\/+$/, '')
}

/**
 * 与 `use-live-rates.ts` 一致的地址推导：配置了 `NEXT_PUBLIC_API_SERVER` 时无论开发或生产跨源均优先指向它，
 * 未配置时按当前页面 `window.location` 同源推导，避免开发未配环境变量时拼出 `"undefined/v1/ws/logs"`。
 */
export function buildLogSocketUrl(
  activeTab: string,
  apiBase: string = API_BASE,
  location: LocationLike = window.location
): string {
  const query = `?file=${encodeURIComponent(activeTab)}.log`
  const base = normalizeApiBase(apiBase)
  if (base) {
    if (/^https?:\/\//i.test(base)) {
      const wsBase = base.replace(/^https?/i, (m) => (m.toLowerCase() === 'https' ? 'wss' : 'ws'))
      return `${wsBase}/v1/ws/logs${query}`
    }
    if (/^wss?:\/\//i.test(base)) {
      return `${base}/v1/ws/logs${query}`
    }
    const protocol = location.protocol === 'https:' ? 'wss:' : 'ws:'
    if (base.startsWith('//')) {
      return `${protocol}${base}/v1/ws/logs${query}`
    }
    if (base.startsWith('/')) {
      return `${protocol}//${location.host}${base}/v1/ws/logs${query}`
    }
  }
  const protocol = location.protocol === 'https:' ? 'wss:' : 'ws:'
  return `${protocol}//${location.host}/v1/ws/logs${query}`
}

export function buildLogDownloadUrl(activeTab: string, apiBase: string = API_BASE): string {
  const fileName = `${encodeURIComponent(activeTab)}.log`
  const base = normalizeApiBase(apiBase)
  return base ? `${base}/static/${fileName}` : `/static/${fileName}`
}

export async function downloadLogFile(
  activeTab: string,
  {
    apiBase = API_BASE,
    fetchImpl = fetch,
    onBlobDownload,
  }: {
    apiBase?: string
    fetchImpl?: typeof fetch
    onBlobDownload?: (blob: Blob, fileName: string) => void
  } = {}
): Promise<void> {
  const fileName = `${activeTab}.log`
  const url = buildLogDownloadUrl(activeTab, apiBase)
  const res = await fetchImpl(url, { credentials: 'include' })
  await handleResponse(res)
  const blob = await res.blob()
  if (onBlobDownload) {
    onBlobDownload(blob, fileName)
    return
  }
  const objectUrl = URL.createObjectURL(blob)
  try {
    const a = document.createElement('a')
    a.href = objectUrl
    a.download = fileName
    a.rel = 'noopener'
    document.body.appendChild(a)
    a.click()
    a.remove()
  } finally {
    setTimeout(() => URL.revokeObjectURL(objectUrl), 1000)
  }
}

// 日志内容组件
interface LogContentProps {
  logs: string[]
  isLoading: boolean
}

const LogContent = ({ logs, isLoading }: LogContentProps) => {
  // 两个 Tab 的内容都挂载着（未选中的 display: none），每个实例只管自己的容器；
  // 按 class 取第一个容器时，第二个 Tab 永远在滚那个隐藏的
  const containerRef = useRef<HTMLDivElement>(null)
  // 用户没往上翻时跟随新日志。在滚动时记下，不能等新行渲染后再量：一批到达多行就超过阈值，跟随断掉
  const followRef = useRef(true)
  const handleScroll = () => {
    const container = containerRef.current
    if (!container) return
    followRef.current = container.scrollHeight - container.scrollTop - container.clientHeight <= 50
  }

  useEffect(() => {
    // 清空 / 切换 Tab / 重连后从头跟随
    if (logs.length === 0) {
      followRef.current = true
      return
    }
    const container = containerRef.current
    if (container && followRef.current) {
      container.scrollTop = container.scrollHeight
    }
  }, [logs])

  if (isLoading) {
    return (
      <div style={{ display: 'flex', justifyContent: 'center', alignItems: 'center', height: '100%' }}>
        <Spin size="large" />
      </div>
    )
  }

  return (
    <div
      className="log-container"
      ref={containerRef}
      onScroll={handleScroll}
      style={{
        height: 'calc(100dvh - 290px)',
        minHeight: 320,
        overflow: 'auto',
        padding: 14,
        backgroundColor: 'var(--biliup-bg-canvas)',
        border: '1px solid var(--biliup-border-subtle)',
        borderRadius: 'var(--biliup-radius-md)',
        whiteSpace: 'pre-wrap',
        wordBreak: 'break-all',
        fontFamily: 'var(--biliup-font-mono)',
        fontSize: 'var(--biliup-type-caption)',
        fontVariantNumeric: 'tabular-nums',
        lineHeight: 1.7,
      }}
    >
      {logs.length > 0 ? (
        logs.map((log, index) => (
          <div key={index} style={{ marginBottom: 1, color: 'var(--semi-color-text-1)' }}>
            {log}
          </div>
        ))
      ) : (
        <div style={{ color: 'var(--semi-color-text-2)', textAlign: 'center', marginTop: 24 }}>
          暂无日志内容
        </div>
      )}
    </div>
  )
}

export default function LogViewer() {
  const [logs, setLogs] = useState<string[]>([])
  const [isConnected, setIsConnected] = useState(false)
  const [isLoading, setIsLoading] = useState(true)
  const [downloading, setDownloading] = useState(false)
  const [activeTab, setActiveTab] = useState('ds_update')
  // 每加一就重建一次 WebSocket(「刷新」按钮);切换 Tab 也会重建
  const [connectSeq, setConnectSeq] = useState(0)
  const isMobile = useIsMobile()

  // 清空旧日志并进入加载态,在触发重连的事件里同步完成,不放在 effect 里
  const resetLogs = () => {
    setIsLoading(true)
    setLogs([])
  }

  // effect 只负责订阅外部系统:建立连接、把消息写进 state、清理时关闭。
  // 上一条连接由 cleanup 关闭,不再需要用 ref 手动跟踪。
  useEffect(() => {
    const wsUrl = buildLogSocketUrl(activeTab)

    let ws: WebSocket
    try {
      ws = new WebSocket(wsUrl)
    } catch {
      let cancelled = false
      queueMicrotask(() => {
        if (cancelled) return
        setIsConnected(false)
        setIsLoading(false)
        Toast.error('连接错误，请重试')
      })
      return () => {
        cancelled = true
      }
    }

    ws.onopen = () => {
      setIsConnected(true)
      setIsLoading(false)
      Toast.success('日志连接已建立')
    }

    ws.onmessage = (event) => {
      setLogs((prev) => appendLogMessage(prev, event.data))
    }

    ws.onerror = () => {
      if (ws.readyState === WebSocket.CLOSED || ws.readyState === WebSocket.CLOSING) {
        // 连接建立前已关闭,忽略
      } else {
        Toast.error('连接错误，请重试')
      }
      setIsLoading(false)
    }

    // 切换标签、刷新、离开页面时是我们自己关的；其余的断开（含会话被收回后后端主动断开）要刷新权限点
    let closedByUs = false
    ws.onclose = () => {
      setIsConnected(false)
      if (!closedByUs) revalidateMe()
    }

    return () => {
      closedByUs = true
      ws.close()
    }
  }, [activeTab, connectSeq])

  const handleTabChange = (key: string) => {
    resetLogs()
    setActiveTab(key)
  }
  const handleRefresh = () => {
    resetLogs()
    setConnectSeq((n) => n + 1)
  }
  const handleClear = () => setLogs([])
  const handleDownload = () => {
    if (downloading) return
    setDownloading(true)
    downloadLogFile(activeTab)
      .catch((e: unknown) => {
        const msg = e instanceof Error ? e.message : String(e)
        if (msg !== 'Unauthorized') {
          Toast.error(`下载日志失败：${msg}`)
        }
      })
      .finally(() => setDownloading(false))
  }

  const actions = (
    <>
      <Button
        icon={<IconSave />}
        loading={downloading}
        onClick={handleDownload}
        type="primary"
        theme="solid"
        size="small"
      >
        {isMobile ? null : '下载'}
      </Button>
      <Button icon={<IconRefresh />} onClick={handleRefresh} theme="light" size="small">
        {isMobile ? null : '刷新'}
      </Button>
      <Button icon={<IconClear />} onClick={handleClear} theme="light" size="small">
        {isMobile ? null : '清空'}
      </Button>
      <Typography.Text type={isConnected ? 'success' : 'danger'} style={{ marginLeft: 6 }}>
        {isConnected ? '● 已连接' : '○ 未连接'}
      </Typography.Text>
    </>
  )

  return (
    <>
      <RuntimeHeader active="logs" actions={actions}/>
      <div className={dc.content}>
        <div className={dc.card} style={{ padding: 16 }}>
          <Tabs type="line" keepDOM={false} activeKey={activeTab} onChange={handleTabChange}>
            <TabPane tab="主程序运行日志" itemKey="ds_update">
              {activeTab === 'ds_update' ? <LogContent logs={logs} isLoading={isLoading} /> : null}
            </TabPane>
            <TabPane tab="biliup下载和上传日志" itemKey="download">
              {activeTab === 'download' ? <LogContent logs={logs} isLoading={isLoading} /> : null}
            </TabPane>
          </Tabs>
        </div>
      </div>
    </>
  )
}
