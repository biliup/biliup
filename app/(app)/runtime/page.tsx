'use client'
import { useSyncExternalStore } from 'react'
import { Spin, Tag, Typography } from '@douyinfe/semi-ui'
import useSWR from 'swr'
import { fetcher } from '@/app/lib/api-streamer'
import { platformDisplayName, useTools, type ToolsStatus } from '@/app/lib/tools'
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
  const { tools } = useTools()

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

        {tools ? <ToolsCapabilityCard tools={tools} /> : null}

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

function ToolsCapabilityCard({ tools }: { tools: ToolsStatus }) {
  const { Text } = Typography
  const builtinItems: Array<{ label: string; ok: boolean; note?: string }> = [
    { label: 'Mesio / StreamGears 录制', ok: tools.builtin.mesio || tools.builtin.stream_gears },
    { label: 'Danmaku 实时弹幕（7 平台）', ok: tools.builtin.danmaku },
    { label: 'DanmakuFactory（XML→ASS）', ok: tools.builtin.danmaku_factory },
    { label: 'Native VOD + 纯 Rust MP4 封装', ok: tools.builtin.native_vod && tools.builtin_muxer },
    { label: 'Quick Remux 快速剪', ok: tools.builtin.quick_remux },
    {
      label: 'YouTube / Twitch / General 原生解析',
      ok: tools.builtin.youtube_native && tools.builtin.twitch_native && tools.builtin.general_native,
    },
    {
      label: '弹幕字体（CJK + Emoji）',
      ok: tools.render_fonts.available,
      note: tools.render_fonts.available
        ? `${tools.render_fonts.count} 个字体就绪`
        : '未检测到内置字体',
    },
  ]

  const externalItems: Array<{
    name: string
    available: boolean
    detail: string
    color: 'green' | 'blue' | 'grey'
  }> = [
    {
      name: 'FFmpeg',
      available: tools.ffmpeg.available,
      detail: tools.ffmpeg.available
        ? tools.ffmpeg.version
          ? `可用 (${tools.ffmpeg.version})`
          : '可用'
        : tools.is_mobile
          ? tools.can_spawn_subprocesses
            ? '移动端未内置（基础功能走纯 Rust 引擎）'
            : '当前平台不支持（仅桌面/服务端）'
          : '未安装（精确剪/压制不可用）',
      color: tools.ffmpeg.available ? 'green' : 'grey',
    },
    {
      name: 'yt-dlp',
      available: tools.external.yt_dlp.available,
      detail: tools.external.yt_dlp.available ? '可用' : '已由内置纯 Rust 引擎替代',
      color: tools.external.yt_dlp.available ? 'green' : 'blue',
    },
    {
      name: 'ytarchive',
      available: tools.external.ytarchive.available,
      detail: tools.external.ytarchive.available ? '可用' : '已由内置 Mesio 替代',
      color: tools.external.ytarchive.available ? 'green' : 'blue',
    },
    {
      name: 'streamlink',
      available: tools.external.streamlink.available,
      detail: tools.external.streamlink.available ? '可用' : '已由内置 Mesio 替代',
      color: tools.external.streamlink.available ? 'green' : 'blue',
    },
    {
      name: 'whisper-cli',
      available: tools.external.whisper_cli.available,
      detail: tools.external.whisper_cli.available
        ? '可用'
        : tools.is_mobile
          ? '当前平台不支持（仅桌面/服务端）'
          : '未安装（可选本地转写）',
      color: tools.external.whisper_cli.available ? 'green' : 'grey',
    },
    {
      name: 'Chromium',
      available: tools.external.chromium.available,
      detail: tools.external.chromium.available
        ? '可用'
        : tools.is_mobile
          ? '当前平台不支持（仅桌面/服务端）'
          : '未安装（编辑器最终导出需要）',
      color: tools.external.chromium.available ? 'green' : 'grey',
    },
  ]

  return (
    <div className={dc.card} style={{ padding: 16, marginBottom: 16 }}>
      <div style={{ display: 'flex', alignItems: 'center', justifyContent: 'space-between', flexWrap: 'wrap', gap: 8, marginBottom: 12 }}>
        <strong style={{ fontSize: 15 }}>运行环境与组件能力</strong>
        <div style={{ display: 'flex', alignItems: 'center', gap: 6, flexWrap: 'wrap' }}>
          <Tag size="small" color="blue">
            {platformDisplayName(tools.platform)}
          </Tag>
          {tools.is_mobile ? (
            <Tag size="small" color="green">
              移动原生模式
            </Tag>
          ) : null}
          {!tools.can_spawn_subprocesses ? (
            <Tag size="small" color="grey">
              沙盒零子进程
            </Tag>
          ) : null}
        </div>
      </div>

      <div style={{ marginBottom: 12 }}>
        <Text type="tertiary" size="small" style={{ display: 'block', marginBottom: 8 }}>
          内置纯 Rust 引擎
        </Text>
        <div style={{ display: 'flex', flexWrap: 'wrap', gap: 8 }}>
          {builtinItems.map((item) => (
            <Tag key={item.label} size="small" color={item.ok ? 'green' : 'orange'}>
              {item.label} · {item.note ?? (item.ok ? '内置原生' : '不可用')}
            </Tag>
          ))}
        </div>
      </div>

      <div>
        <Text type="tertiary" size="small" style={{ display: 'block', marginBottom: 8 }}>
          外部工具状态
        </Text>
        <div style={{ display: 'flex', flexWrap: 'wrap', gap: 8 }}>
          {externalItems.map((item) => (
            <Tag key={item.name} size="small" color={item.color}>
              {item.name}：{item.detail}
            </Tag>
          ))}
        </div>
      </div>
    </div>
  )
}
