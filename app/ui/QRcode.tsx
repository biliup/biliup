import React, { useCallback, useEffect, useRef, useState } from 'react'
import { fetcher, proxy } from '@/app/lib/api-streamer'
import { QRCodeSVG } from 'qrcode.react'
import { Button, Notification, Spin, Typography } from '@douyinfe/semi-ui'
import { IconRefresh } from '@douyinfe/semi-icons'

type QrcodeProps = {
  onSuccess: (e: string) => void
}

export function formatQrError(e: unknown): string {
  const raw = e instanceof Error ? e.message : typeof e === 'string' ? e : ''
  const trimmed = raw.trim()
  if (!trimmed) return '未知错误'
  try {
    const parsed = JSON.parse(trimmed)
    if (parsed && typeof parsed === 'object') {
      if (typeof parsed.error === 'string' && parsed.error.trim()) return parsed.error.trim()
      if (typeof parsed.message === 'string' && parsed.message.trim()) return parsed.message.trim()
    }
  } catch {
    // 非 JSON 纯文本错误信息
  }
  return trimmed
}

export function deriveQrViewState(state: { url: string; error: string }): 'error' | 'qrcode' | 'loading' {
  if (state.error) return 'error'
  if (state.url) return 'qrcode'
  return 'loading'
}

export async function executeQrLoginAttempt(deps: {
  signal: AbortSignal
  getQrcode: (init: RequestInit) => Promise<any>
  loginByQrcode: (qrData: any, init: RequestInit) => Promise<{ filename?: string }>
  onUrl: (url: string) => void
  onError: (message: string) => void
  onSuccess: (filename: string) => void
  onNotifyError?: (detail: string) => void
}): Promise<void> {
  try {
    const qrData = await deps.getQrcode({ signal: deps.signal })
    if (deps.signal.aborted) return
    const qrUrl: string | undefined = qrData?.['data']?.['url']
    if (!qrUrl) {
      const dump = JSON.stringify(qrData ?? {}).slice(0, 200)
      deps.onUrl('')
      deps.onError(`二维码获取失败：响应中缺少 url 字段 · ${dump}`)
      return
    }
    deps.onError('')
    deps.onUrl(qrUrl)
    const data = await deps.loginByQrcode(qrData, { signal: deps.signal })
    if (deps.signal.aborted) return
    deps.onSuccess(data?.['filename'] ?? '')
  } catch (e: unknown) {
    if (deps.signal.aborted) return
    const detail = formatQrError(e)
    // 超时或轮询异常时必须清空旧二维码 URL，避免失效二维码继续遮蔽错误态
    deps.onUrl('')
    deps.onError(`二维码已过期或获取失败：${detail}`)
    deps.onNotifyError?.(detail)
  }
}

/**
 * 扫码登录:拉取二维码 → 挂起等待扫码 → 回调 onSuccess。
 * 健壮性保障:
 *  - 响应字段安全取值(data.url 缺失时显示错误而非崩溃)
 *  - 组件卸载或点击刷新触发的 Abort 静默忽略
 *  - 轮询超时/报错时清除失效二维码 URL 并提供一键刷新重试按钮
 */
const Qrcode: React.FC<QrcodeProps> = ({ onSuccess }) => {
  const [url, setUrl] = useState('')
  const [error, setError] = useState('')
  const [refreshKey, setRefreshKey] = useState(0)
  const onSuccessRef = useRef(onSuccess)
  useEffect(() => {
    onSuccessRef.current = onSuccess
  }, [onSuccess])

  const handleRefresh = useCallback(() => {
    setUrl('')
    setError('')
    setRefreshKey((key) => key + 1)
  }, [])

  useEffect(() => {
    const controller = new AbortController()
    const { signal } = controller

    void executeQrLoginAttempt({
      signal,
      getQrcode: (init) => fetcher('/v1/get_qrcode', init),
      loginByQrcode: async (qrData, init) => {
        const res = await proxy('/v1/login_by_qrcode', {
          method: 'POST',
          headers: {
            'Content-Type': 'application/json',
          },
          body: JSON.stringify(qrData),
          signal: init.signal,
        })
        return res.json()
      },
      onUrl: setUrl,
      onError: setError,
      onSuccess: (filename) => onSuccessRef.current(filename),
      onNotifyError: (detail) => {
        Notification.error({
          title: 'QRcode',
          content: (
            <Typography.Paragraph style={{ maxWidth: 450 }}>{detail}</Typography.Paragraph>
          ),
          style: { width: 'min-content' },
        })
      },
    })

    return () => {
      controller.abort()
    }
  }, [refreshKey])

  const view = deriveQrViewState({ url, error })

  if (view === 'error') {
    return (
      <div style={{ marginTop: 24, textAlign: 'center' }}>
        <div>
          <Typography.Text type="danger">{error}</Typography.Text>
        </div>
        <div style={{ marginTop: 12 }}>
          <Button icon={<IconRefresh />} theme="light" onClick={handleRefresh}>
            重新获取二维码
          </Button>
        </div>
      </div>
    )
  }

  if (view === 'qrcode') {
    return (
      <div
        style={{
          marginTop: 30,
          marginLeft: 'auto',
          marginRight: 'auto',
          width: 'max-content',
          textAlign: 'center',
        }}
      >
        <div
          style={{
            background: '#ffffff',
            padding: 12,
            borderRadius: 12,
            display: 'inline-block',
            lineHeight: 0,
            boxShadow: 'var(--biliup-shadow-sm)',
          }}
        >
          <QRCodeSVG value={url} />
        </div>
        <div style={{ marginTop: 8 }}>
          <Button size="small" theme="borderless" icon={<IconRefresh />} onClick={handleRefresh}>
            刷新二维码
          </Button>
        </div>
      </div>
    )
  }

  return (
    <div style={{ marginTop: 30, textAlign: 'center' }}>
      <Spin />
      <div style={{ marginTop: 10, fontSize: 12, color: 'var(--semi-color-text-2)' }}>
        正在获取二维码…
      </div>
    </div>
  )
}

export default Qrcode
