'use client'
import { useSyncExternalStore } from 'react'
import { Spin, Typography } from '@douyinfe/semi-ui'
import useSWR from 'swr'
import { fetcher } from '@/app/lib/api-streamer'
import { JSONTree } from 'react-json-tree'
import RuntimeHeader from '@/app/ui/runtime/RuntimeHeader'
import dc from '@/app/ui/data-card.module.scss'

const JSON_TREE_LIGHT = {
  scheme: 'biliup-light',
  author: 'biliup',
  base00: '#ffffff',
  base01: '#f5f5f7',
  base02: '#ebebf0',
  base03: '#6e6e73',
  base04: '#515154',
  base05: '#1d1d1f',
  base06: '#1d1d1f',
  base07: '#1d1d1f',
  base08: '#c41d1d',
  base09: '#9a5b00',
  base0A: '#9a5b00',
  base0B: '#1e7e34',
  base0C: '#0066cc',
  base0D: '#0071e3',
  base0E: '#7c3aed',
  base0F: '#9a5b00',
}

const JSON_TREE_DARK = {
  scheme: 'biliup-dark',
  author: 'biliup',
  base00: '#1c1c1e',
  base01: '#252528',
  base02: '#2c2c2e',
  base03: '#8e8e93',
  base04: '#b0b0b6',
  base05: '#f5f5f7',
  base06: '#f5f5f7',
  base07: '#f5f5f7',
  base08: '#ff6961',
  base09: '#ffd60a',
  base0A: '#ffd60a',
  base0B: '#30d158',
  base0C: '#64d2ff',
  base0D: '#2997ff',
  base0E: '#bf5af2',
  base0F: '#ff9f0a',
}

const subscribeThemeMode = (onChange: () => void) => {
  if (typeof document === 'undefined') return () => undefined
  const observer = new MutationObserver(onChange)
  observer.observe(document.documentElement, {
    attributes: true,
    attributeFilter: ['theme-mode'],
  })
  return () => observer.disconnect()
}

const getIsDarkTheme = () =>
  typeof document !== 'undefined' && document.documentElement.getAttribute('theme-mode') === 'dark'

const getServerIsDarkTheme = () => false

interface StatusPayload {
  version?: string
  rooms?: unknown[]
  download_semaphore?: number
  update_semaphore?: number
}

export default function Status() {
  const { Text } = Typography
  const isDark = useSyncExternalStore(subscribeThemeMode, getIsDarkTheme, getServerIsDarkTheme)
  const { data, error, isLoading } = useSWR<StatusPayload>('/v1/status', fetcher)

  if (isLoading) {
    return (
      <>
        <RuntimeHeader active="status"/>
        <div style={{ padding: '80px 0', textAlign: 'center' }}>
          <Spin size="large" />
        </div>
      </>
    )
  }

  const rooms = data?.rooms?.length ?? 0

  return (
    <>
      <RuntimeHeader active="status"/>
      <div className={dc.content}>
        {/* 概览 */}
        <div className={dc.kpiStrip}>
          <span className={dc.kpiItem}>
            版本 <b>{data?.version ?? '—'}</b>
          </span>
          <span className={dc.kpiItem}>
            监控房间 <b>{rooms}</b>
          </span>
          <span className={dc.kpiItem}>
            下载信号量 <b>{data?.download_semaphore ?? '—'}</b>
          </span>
          <span className={dc.kpiItem}>
            上传任务 <b>{data?.update_semaphore ?? '—'}</b>
          </span>
          {error ? (
            <Text type="danger">状态获取失败,请检查后端连接</Text>
          ) : null}
        </div>

        {/* 原始状态(调试) */}
        <div className={dc.card} style={{ padding: 16 }}>
          <div style={{ overflow: 'auto', fontSize: 12, fontFamily: 'var(--biliup-font-mono)' }}>
            <JSONTree
              data={data}
              theme={isDark ? JSON_TREE_DARK : JSON_TREE_LIGHT}
              invertTheme={false}
            />
          </div>
        </div>
      </div>
    </>
  )
}
