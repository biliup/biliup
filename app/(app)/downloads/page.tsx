'use client'

import { useEffect, useMemo, useRef, useState, type KeyboardEvent } from 'react'
import {
  Banner,
  Button,
  Checkbox,
  Empty,
  Input,
  Select,
  Spin,
  Toast,
} from '@douyinfe/semi-ui'
import {
  AlertCircle,
  Ban,
  CheckCircle2,
  ChevronDown,
  ChevronUp,
  ClipboardPaste,
  Clock,
  Download,
  FileText,
  FileVideo,
  Layers,
  Link2,
  Loader2,
  Lock,
  Music,
  Play,
  RotateCcw,
  Save,
  Search,
  Trash2,
  Upload,
  User,
  Video,
  X,
  XCircle,
} from 'lucide-react'
import PageHeader from '../components/PageHeader'
import CookieFilePickerButton from '@/app/ui/CookieFilePickerButton'
import { FormDialog } from '@/app/ui/shell'
import { useMe } from '@/app/lib/use-me'
import { useTools } from '@/app/lib/tools'
import { useIsMobile } from '@/app/lib/useIsMobile'
import {
  cancelVodTask,
  createVodTask,
  deleteVodTask,
  formatVodBytes,
  formatVodDuration,
  formatVodSpeed,
  formatVodTimestamp,
  getVodFileUrl,
  getVodPlatformLabel,
  getVodStageLabel,
  getVodStreamTypeLabel,
  isVodTaskActive,
  isVodTaskCanceled,
  parseVodErrorMessage,
  probeVod,
  retryVodTask,
  uploadVodTask,
  useUploadTemplates,
  useVodPlatforms,
  useVodTasks,
  type VodFormat,
  type VodInfo,
  type VodTaskId,
  type VodTaskStatus,
  type VodTaskView,
} from '@/app/lib/use-vod'
import styles from './downloads.module.scss'

type FormatFilter = 'all' | 'video' | 'audio'
type TaskFilter = 'all' | 'active' | 'completed' | 'failed'

function Thumbnail({
  src,
  alt,
  className,
  fallbackSize = 28,
}: {
  src: string | null | undefined
  alt: string
  className: string
  fallbackSize?: number
}) {
  const [failedSrc, setFailedSrc] = useState<string | null>(null)
  if (!src || failedSrc === src) {
    return <FileVideo size={fallbackSize} strokeWidth={1.5} aria-hidden="true" />
  }
  return (
    // eslint-disable-next-line @next/next/no-img-element
    <img
      src={src}
      alt={alt}
      className={className}
      referrerPolicy="no-referrer"
      onError={() => setFailedSrc(src)}
    />
  )
}

const STATUS_META: Record<string, { label: string; className: string; icon: React.ReactNode }> = {
  queued: { label: '排队中', className: styles.statusInfo, icon: <Clock size={14} strokeWidth={1.75} aria-hidden="true" /> },
  probing: { label: '解析中', className: styles.statusInfo, icon: <Loader2 size={14} strokeWidth={1.75} className={styles.spinIcon} aria-hidden="true" /> },
  downloading: { label: '下载中', className: styles.statusInfo, icon: <Loader2 size={14} strokeWidth={1.75} className={styles.spinIcon} aria-hidden="true" /> },
  muxing: { label: '合并封装', className: styles.statusWarn, icon: <Loader2 size={14} strokeWidth={1.75} className={styles.spinIcon} aria-hidden="true" /> },
  completed: { label: '已完成', className: styles.statusOk, icon: <CheckCircle2 size={14} strokeWidth={1.75} aria-hidden="true" /> },
  failed: { label: '失败', className: styles.statusDanger, icon: <AlertCircle size={14} strokeWidth={1.75} aria-hidden="true" /> },
  canceled: { label: '已取消', className: styles.statusIdle, icon: <Ban size={14} strokeWidth={1.75} aria-hidden="true" /> },
  cancelled: { label: '已取消', className: styles.statusIdle, icon: <Ban size={14} strokeWidth={1.75} aria-hidden="true" /> },
}

function getStatusMeta(status: VodTaskStatus | string, stage: string | null) {
  const meta = STATUS_META[status]
  if (meta) {
    return status === 'downloading' && stage ? { ...meta, label: getVodStageLabel(stage) } : meta
  }
  return { label: status || '未知状态', className: styles.statusIdle, icon: <Clock size={14} strokeWidth={1.75} aria-hidden="true" /> }
}

export default function DownloadsPage() {
  const { me, can } = useMe()
  const { tools } = useTools()
  const isMobile = useIsMobile()
  const canControl = can('recording.control')
  const canUpload = can('upload.submit')

  const { platforms } = useVodPlatforms()
  const { tasks, error: tasksError, isLoading: tasksLoading, mutate: mutateTasks } = useVodTasks()

  // URL 解析状态
  const urlInputRef = useRef<HTMLInputElement>(null)
  const probeSeqRef = useRef(0)
  const probeAbortRef = useRef<AbortController | null>(null)
  const lastProbedUrlRef = useRef('')
  const qualityBtnRefs = useRef<Map<string, HTMLButtonElement>>(new Map())

  const [urlInput, setUrlInput] = useState('')
  const [cookieInput, setCookieInput] = useState('')
  const [cookieFile, setCookieFile] = useState<{ name: string; content: string; summary: string } | null>(null)
  const [filenameInput, setFilenameInput] = useState('')
  const [advancedOpen, setAdvancedOpen] = useState(false)
  const [probing, setProbing] = useState(false)
  const [probeError, setProbeError] = useState<string | null>(null)
  const [probedInfo, setProbedInfo] = useState<VodInfo | null>(null)
  const [probedSourceUrl, setProbedSourceUrl] = useState('')
  const [selectedFormatId, setSelectedFormatId] = useState<string | null>(null)
  const [formatFilter, setFormatFilter] = useState<FormatFilter>('all')
  const [submitting, setSubmitting] = useState(false)

  // 任务队列状态
  const [taskFilter, setTaskFilter] = useState<TaskFilter>('all')
  const [busyTaskIds, setBusyTaskIds] = useState<Set<VodTaskId>>(() => new Set())

  // 弹窗状态
  const [previewTask, setPreviewTask] = useState<VodTaskView | null>(null)
  const [previewError, setPreviewError] = useState(false)
  const [deleteTarget, setDeleteTarget] = useState<VodTaskView | null>(null)
  const [deleteLocalFile, setDeleteLocalFile] = useState(true)
  const [deleting, setDeleting] = useState(false)

  const [uploadTarget, setUploadTarget] = useState<VodTaskView | null>(null)
  const [uploadTemplateId, setUploadTemplateId] = useState<number | null>(null)
  const [uploadTitle, setUploadTitle] = useState('')
  const [uploading, setUploading] = useState(false)

  const {
    templates: uploadTemplates,
    error: templatesError,
    isLoading: templatesLoading,
    mutate: mutateTemplates,
  } = useUploadTemplates(Boolean(uploadTarget))

  useEffect(() => {
    return () => {
      probeAbortRef.current?.abort()
    }
  }, [])

  const clearProbedState = () => {
    setProbedInfo(null)
    setProbedSourceUrl('')
    setSelectedFormatId(null)
    setFormatFilter('all')
  }

  const handleUrlInputChange = (val: string) => {
    setUrlInput(val)
    if (probeError) setProbeError(null)
    const trimmed = val.trim()
    if (probedSourceUrl && trimmed !== probedSourceUrl) {
      clearProbedState()
    }
    if (lastProbedUrlRef.current && trimmed !== lastProbedUrlRef.current) {
      setFilenameInput('')
      lastProbedUrlRef.current = ''
    }
  }

  const markTaskBusy = (id: VodTaskId, busy: boolean) => {
    setBusyTaskIds((prev) => {
      const next = new Set(prev)
      if (busy) next.add(id)
      else next.delete(id)
      return next
    })
  }

  const handleProbe = async (targetUrl?: string, page?: number) => {
    if (!canControl) return
    const cleanUrl = (targetUrl ?? urlInput).trim()
    if (!cleanUrl) {
      setProbeError('请先粘贴视频链接')
      urlInputRef.current?.focus()
      return
    }
    const isNewSourceUrl =
      Boolean(lastProbedUrlRef.current) && cleanUrl !== lastProbedUrlRef.current
    if (isNewSourceUrl) {
      setFilenameInput('')
    }
    if (probedSourceUrl && cleanUrl !== probedSourceUrl) {
      clearProbedState()
    }

    probeAbortRef.current?.abort()
    const controller = new AbortController()
    probeAbortRef.current = controller
    const seq = ++probeSeqRef.current

    setProbing(true)
    setProbeError(null)
    try {
      const effectiveCookie = cookieFile?.content ?? (cookieInput.trim() || undefined)
      const info = await probeVod(
        {
          url: cleanUrl,
          page,
          cookie: effectiveCookie,
        },
        { signal: controller.signal },
      )
      if (seq !== probeSeqRef.current) return
      setProbedInfo(info)
      setProbedSourceUrl(cleanUrl)
      lastProbedUrlRef.current = cleanUrl
      setFormatFilter('all')
      const defaultFmt = info.formats.find((f) => !f.audio_only) ?? info.formats[0]
      setSelectedFormatId(defaultFmt?.format_id ?? null)
    } catch (err) {
      if (seq !== probeSeqRef.current) return
      if (
        (err instanceof DOMException && err.name === 'AbortError') ||
        (err instanceof Error && err.name === 'AbortError')
      ) {
        return
      }
      clearProbedState()
      setProbeError(parseVodErrorMessage(err, '解析失败，请确认链接有效或尝试填写 Cookie'))
    } finally {
      if (seq === probeSeqRef.current) {
        setProbing(false)
      }
    }
  }

  const handlePaste = async () => {
    if (!canControl) return
    try {
      if (!navigator.clipboard?.readText) {
        Toast.warning({ content: '当前浏览器不支持读取剪贴板，请长按输入框粘贴或按 Ctrl/Cmd+V' })
        urlInputRef.current?.focus()
        return
      }
      const text = (await navigator.clipboard.readText()).trim()
      if (!text) {
        Toast.info({ content: '剪贴板为空' })
        return
      }
      handleUrlInputChange(text)
      Toast.success({ content: '已粘贴剪贴板链接' })
    } catch {
      Toast.warning({ content: '无法访问剪贴板，请长按输入框粘贴或按 Ctrl/Cmd+V' })
      urlInputRef.current?.focus()
    }
  }

  // 解析结果格式过滤与计数
  const formatCounts = useMemo(() => {
    const all = probedInfo?.formats ?? []
    const audio = all.filter((f) => f.audio_only).length
    const video = all.length - audio
    return { all: all.length, video, audio }
  }, [probedInfo])

  const filteredFormats = useMemo<VodFormat[]>(() => {
    const all = probedInfo?.formats ?? []
    if (formatFilter === 'video') return all.filter((f) => !f.audio_only)
    if (formatFilter === 'audio') return all.filter((f) => f.audio_only)
    return all
  }, [probedInfo, formatFilter])

  const selectedFormat = useMemo(
    () => filteredFormats.find((f) => f.format_id === selectedFormatId) ?? null,
    [filteredFormats, selectedFormatId],
  )

  const activeRadioFormatId = selectedFormat?.format_id ?? filteredFormats[0]?.format_id ?? null

  const handleStartDownload = async () => {
    if (!probedInfo || !canControl || probing || !selectedFormat) return
    const targetUrl = probedSourceUrl || urlInput.trim()
    if (!targetUrl) return
    setSubmitting(true)
    try {
      const effectiveCookie = cookieFile?.content ?? (cookieInput.trim() || undefined)
      await createVodTask({
        url: targetUrl,
        format_id: selectedFormat.format_id,
        page: probedInfo.current_page ?? undefined,
        filename: filenameInput.trim() || undefined,
        cookie: effectiveCookie,
      })
      Toast.success({ content: '已加入下载队列' })
      await mutateTasks()
    } catch (err) {
      Toast.error({ content: parseVodErrorMessage(err, '创建下载任务失败') })
    } finally {
      setSubmitting(false)
    }
  }

  const handleCancelTask = async (task: VodTaskView) => {
    if (!canControl) return
    markTaskBusy(task.id, true)
    try {
      await cancelVodTask(task.id)
      Toast.success({ content: '已请求取消下载' })
      await mutateTasks()
    } catch (err) {
      Toast.error({ content: parseVodErrorMessage(err, '取消任务失败') })
    } finally {
      markTaskBusy(task.id, false)
    }
  }

  const handleRetryTask = async (task: VodTaskView) => {
    if (!canControl) return
    markTaskBusy(task.id, true)
    try {
      await retryVodTask(task.id)
      Toast.success({ content: '已重新加入下载队列' })
      await mutateTasks()
    } catch (err) {
      Toast.error({ content: parseVodErrorMessage(err, '重试任务失败') })
    } finally {
      markTaskBusy(task.id, false)
    }
  }

  const openDeleteDialog = (task: VodTaskView) => {
    if (!canControl) return
    setDeleteTarget(task)
    setDeleteLocalFile(task.status === 'completed')
  }

  const confirmDelete = async () => {
    if (!deleteTarget || !canControl) return
    setDeleting(true)
    try {
      await deleteVodTask(deleteTarget.id, deleteLocalFile)
      Toast.success({ content: '已删除任务记录' })
      setDeleteTarget(null)
      await mutateTasks()
    } catch (err) {
      Toast.error({ content: parseVodErrorMessage(err, '删除任务失败') })
      throw err
    } finally {
      setDeleting(false)
    }
  }

  const openPreviewDialog = (task: VodTaskView) => {
    setPreviewError(false)
    setPreviewTask(task)
  }

  const openUploadDialog = (task: VodTaskView) => {
    setUploadTarget(task)
    setUploadTitle(task.title || '')
    setUploadTemplateId(null)
  }

  const handleFormatFilterChange = (nextFilter: FormatFilter) => {
    setFormatFilter(nextFilter)
    const all = probedInfo?.formats ?? []
    const nextList =
      nextFilter === 'video'
        ? all.filter((f) => !f.audio_only)
        : nextFilter === 'audio'
          ? all.filter((f) => f.audio_only)
          : all
    if (!nextList.some((f) => f.format_id === selectedFormatId)) {
      setSelectedFormatId(nextList[0]?.format_id ?? null)
    }
  }

  const handleQualityKeyDown = (event: KeyboardEvent<HTMLButtonElement>, index: number) => {
    const len = filteredFormats.length
    if (len === 0) return
    let nextIndex: number | null = null
    if (event.key === 'ArrowRight' || event.key === 'ArrowDown') {
      nextIndex = (index + 1) % len
    } else if (event.key === 'ArrowLeft' || event.key === 'ArrowUp') {
      nextIndex = (index - 1 + len) % len
    } else if (event.key === 'Home') {
      nextIndex = 0
    } else if (event.key === 'End') {
      nextIndex = len - 1
    }
    if (nextIndex === null) return
    event.preventDefault()
    const nextFmt = filteredFormats[nextIndex]
    if (!nextFmt) return
    setSelectedFormatId(nextFmt.format_id)
    qualityBtnRefs.current.get(nextFmt.format_id)?.focus()
  }

  // 任务队列过滤与计数
  const taskCounts = useMemo(() => {
    let active = 0
    let completed = 0
    let failed = 0
    for (const task of tasks) {
      if (isVodTaskActive(task.status)) active += 1
      else if (task.status === 'completed') completed += 1
      else if (task.status === 'failed' || isVodTaskCanceled(task.status)) failed += 1
    }
    return { all: tasks.length, active, completed, failed }
  }, [tasks])

  const filteredTasks = useMemo(() => {
    if (taskFilter === 'active') return tasks.filter((t) => isVodTaskActive(t.status))
    if (taskFilter === 'completed') return tasks.filter((t) => t.status === 'completed')
    if (taskFilter === 'failed') {
      return tasks.filter((t) => t.status === 'failed' || isVodTaskCanceled(t.status))
    }
    return tasks
  }, [tasks, taskFilter])

  const usableUploadTemplates = useMemo(
    () => uploadTemplates.filter((tpl) => tpl.uploader?.trim().toLowerCase() !== 'noop'),
    [uploadTemplates],
  )
  const hasOnlyNoopTemplates = uploadTemplates.length > 0 && usableUploadTemplates.length === 0
  const effectiveTemplateId =
    uploadTemplateId ?? (usableUploadTemplates.length > 0 ? usableUploadTemplates[0].id : null)

  return (
    <>
      <PageHeader
        title="视频下载"
        icon={<Download size={20} strokeWidth={1.75} aria-hidden="true" />}
      />

      <div className={styles.content}>
        {/* ===== 1. URL 解析卡片 ===== */}
        <section className={styles.card} aria-label="解析视频链接">
          <div className={styles.probeRow}>
            <div className={styles.probeInputWrap}>
              <Input
                ref={urlInputRef}
                size="large"
                value={urlInput}
                onChange={handleUrlInputChange}
                onEnterPress={() => {
                  if (canControl && !probing) handleProbe()
                }}
                placeholder="粘贴视频链接，例如 https://www.bilibili.com/video/BV..."
                prefix={<Link2 size={16} strokeWidth={1.75} aria-hidden="true" />}
                showClear
                disabled={probing || !canControl}
                aria-label="视频链接"
              />
            </div>
            <div className={styles.probeActions}>
              <Button
                size="large"
                icon={<ClipboardPaste size={16} strokeWidth={1.75} aria-hidden="true" />}
                onClick={handlePaste}
                disabled={probing || !canControl}
              >
                粘贴
              </Button>
              <Button
                size="large"
                theme="solid"
                type="primary"
                icon={<Search size={16} strokeWidth={1.75} aria-hidden="true" />}
                loading={probing}
                disabled={!canControl}
                onClick={() => handleProbe()}
              >
                解析视频
              </Button>
            </div>
          </div>

          {me && !canControl && (
            <Banner
              type="info"
              fullMode={false}
              closeIcon={null}
              description="当前账号为只读观察者（缺少「启停录制」权限），仅可查看队列、预览播放与保存已完成的文件。"
            />
          )}

          <div className={styles.advancedToggleRow}>
            <button
              type="button"
              className={styles.advancedToggle}
              onClick={() => setAdvancedOpen((open) => !open)}
              aria-expanded={advancedOpen}
            >
              {advancedOpen ? (
                <ChevronUp size={16} strokeWidth={1.75} aria-hidden="true" />
              ) : (
                <ChevronDown size={16} strokeWidth={1.75} aria-hidden="true" />
              )}
              <span>高级选项</span>
            </button>
            <span className={styles.advancedHint}>可按需填写临时 Cookie 或自定义输出文件名</span>
          </div>

          {advancedOpen && (
            <div className={styles.advancedPanel}>
              <div className={styles.fieldGroup}>
                <div className={styles.fieldHeaderRow}>
                  <label htmlFor="vod-cookie-input" className={styles.fieldLabel}>
                    临时 Cookie（可选）
                  </label>
                  <CookieFilePickerButton
                    target="vod"
                    label="从文件选择"
                    disabled={probing || !canControl}
                    onParsed={(parsed, fileName) => {
                      setCookieFile({
                        name: fileName,
                        content: parsed.value,
                        summary: parsed.summary,
                      })
                      setCookieInput('')
                      Toast.success({ content: `已加载 Cookie 文件：${fileName}` })
                    }}
                  />
                </div>
                {cookieFile ? (
                  <div className={styles.cookieFileChip}>
                    <FileText size={15} strokeWidth={1.75} aria-hidden="true" />
                    <div className={styles.cookieFileInfo}>
                      <span className={styles.cookieFileName} title={cookieFile.name}>
                        {cookieFile.name}
                      </span>
                      <span className={styles.cookieFileMeta}>{cookieFile.summary}</span>
                    </div>
                    <button
                      type="button"
                      className={styles.cookieFileClear}
                      aria-label="清除已选 Cookie 文件"
                      disabled={probing || !canControl}
                      onClick={() => setCookieFile(null)}
                    >
                      <X size={14} strokeWidth={2} aria-hidden="true" />
                    </button>
                  </div>
                ) : (
                  <Input
                    id="vod-cookie-input"
                    mode="password"
                    value={cookieInput}
                    onChange={(val) => {
                      setCookieInput(val)
                      if (cookieFile) setCookieFile(null)
                    }}
                    placeholder="粘贴 Cookie 或点右上角从文件管理选择 cookies.txt / cookies.json"
                    showClear
                    disabled={probing || !canControl}
                  />
                )}
                <span className={styles.fieldExtra}>
                  支持 Netscape cookies.txt、浏览器导出的 JSON 与 biliup cookies.json，自动按链接匹配域名；留空时使用服务端已配置凭证。
                </span>
              </div>
              <div className={styles.fieldGroup}>
                <label htmlFor="vod-filename-input" className={styles.fieldLabel}>
                  自定义文件名（可选）
                </label>
                <Input
                  id="vod-filename-input"
                  value={filenameInput}
                  onChange={setFilenameInput}
                  placeholder="留空时自动使用视频标题命名"
                  showClear
                  disabled={probing || !canControl}
                />
                <span className={styles.fieldExtra}>
                  无需填写扩展名，系统将按所选清晰度自动补全容器格式。
                </span>
              </div>
            </div>
          )}

          {probeError && (
            <Banner
              type="danger"
              fullMode={false}
              closeIcon={null}
              description={probeError}
            >
              <Button
                size={isMobile ? 'default' : 'small'}
                className={styles.bannerActionBtn}
                disabled={probing || !canControl}
                onClick={() => handleProbe()}
              >
                重试解析
              </Button>
            </Banner>
          )}

          <div className={styles.platformRow} aria-label="支持平台">
            <span className={styles.platformCaption}>支持平台：</span>
            {platforms.map((platform) => (
              <span
                key={platform.id}
                className={styles.platformTag}
                title={platform.example_urls?.[0]}
              >
                {platform.display_name}
              </span>
            ))}
            {tools?.builtin_muxer && !tools.ffmpeg.available ? (
              <span className={styles.builtinMuxerTag} title="无需 FFmpeg，已由纯 Rust 内置 MP4 封装器原生处理音视频合并">
                内置纯 Rust MP4 封装
              </span>
            ) : null}
          </div>
        </section>

        {/* ===== 2. 解析结果与清晰度选择卡片 ===== */}
        {probedInfo && (
          <section className={styles.card} aria-label="解析结果与清晰度选择">
            <div className={styles.probeResultHeader}>
              <div className={styles.coverBox}>
                <Thumbnail
                  src={probedInfo.cover_url}
                  alt={probedInfo.title}
                  className={styles.coverImg}
                  fallbackSize={36}
                />
                {probedInfo.duration_secs ? (
                  <span className={styles.durationBadge}>
                    {formatVodDuration(probedInfo.duration_secs)}
                  </span>
                ) : null}
              </div>

              <div className={styles.metaCol}>
                <h2 className={styles.videoTitle}>{probedInfo.title}</h2>
                <div className={styles.metaBadges}>
                  <span className={styles.platformTag}>
                    {getVodPlatformLabel(probedInfo.platform, platforms)}
                  </span>
                  {probedInfo.uploader ? (
                    <span className={styles.metaItem}>
                      <User size={14} strokeWidth={1.75} aria-hidden="true" />
                      <span>{probedInfo.uploader}</span>
                    </span>
                  ) : null}
                  {probedInfo.duration_secs ? (
                    <span className={styles.metaItem}>
                      <Clock size={14} strokeWidth={1.75} aria-hidden="true" />
                      <span>{formatVodDuration(probedInfo.duration_secs)}</span>
                    </span>
                  ) : null}
                </div>

                {probedInfo.description ? (
                  <p className={styles.videoDesc}>{probedInfo.description}</p>
                ) : null}

                {probedInfo.pages.length > 1 && (
                  <div className={styles.pagePickerRow}>
                    <span className={styles.pagePickerLabel}>
                      <Layers size={15} strokeWidth={1.75} aria-hidden="true" />
                      <span>分 P（共 {probedInfo.pages.length} P）</span>
                    </span>
                    <Select
                      size={isMobile ? 'large' : 'default'}
                      className={styles.pageSelect}
                      value={probedInfo.current_page ?? probedInfo.pages[0].index}
                      disabled={probing || !canControl}
                      onChange={(value) => {
                        const pageIndex = Number(value)
                        if (Number.isFinite(pageIndex)) {
                          handleProbe(probedSourceUrl || urlInput.trim(), pageIndex)
                        }
                      }}
                      optionList={probedInfo.pages.map((p) => ({
                        value: p.index,
                        label: `P${p.index} · ${p.title}${
                          p.duration_secs ? ` (${formatVodDuration(p.duration_secs)})` : ''
                        }`,
                      }))}
                      aria-label="选择分 P"
                    />
                  </div>
                )}
              </div>
            </div>

            <div className={styles.qualitySection}>
              <div className={styles.qualityHeader}>
                <span className={styles.qualityTitle}>选择清晰度</span>
                {formatCounts.audio > 0 && formatCounts.video > 0 && (
                  <div className={styles.filterPills} role="group" aria-label="清晰度筛选">
                    {(
                      [
                        { key: 'all', label: '全部', count: formatCounts.all },
                        { key: 'video', label: '视频', count: formatCounts.video },
                        { key: 'audio', label: '仅音频', count: formatCounts.audio },
                      ] as const
                    ).map((item) => (
                      <button
                        key={item.key}
                        type="button"
                        aria-pressed={formatFilter === item.key}
                        className={`${styles.filterPill} ${
                          formatFilter === item.key ? styles.filterPillActive : ''
                        }`}
                        onClick={() => handleFormatFilterChange(item.key)}
                      >
                        <span>{item.label}</span>
                        <span className={styles.pillCount}>{item.count}</span>
                      </button>
                    ))}
                  </div>
                )}
              </div>

              {filteredFormats.length === 0 ? (
                <div className={styles.emptyCard}>
                  <Empty
                    image={<Video size={36} strokeWidth={1.5} aria-hidden="true" />}
                    title="未解析到可用清晰度"
                    description="请尝试在高级选项中填写对应平台的 Cookie 后重新解析。"
                  />
                </div>
              ) : (
                <div className={styles.qualityGrid} role="radiogroup" aria-label="可选清晰度">
                  {filteredFormats.map((fmt, index) => {
                    const selected = selectedFormat?.format_id === fmt.format_id
                    const resolution =
                      fmt.width && fmt.height ? `${fmt.width}×${fmt.height}` : null
                    return (
                      <button
                        key={fmt.format_id}
                        ref={(el) => {
                          if (el) qualityBtnRefs.current.set(fmt.format_id, el)
                          else qualityBtnRefs.current.delete(fmt.format_id)
                        }}
                        type="button"
                        role="radio"
                        aria-checked={selected}
                        tabIndex={fmt.format_id === activeRadioFormatId ? 0 : -1}
                        className={`${styles.qualityCard} ${
                          selected ? styles.qualityCardSelected : ''
                        }`}
                        onClick={() => setSelectedFormatId(fmt.format_id)}
                        onKeyDown={(e) => handleQualityKeyDown(e, index)}
                      >
                        <div className={styles.qualityTopRow}>
                          <span className={styles.qualityLabel}>
                            {fmt.audio_only ? (
                              <Music size={15} strokeWidth={1.75} aria-hidden="true" />
                            ) : (
                              <Video size={15} strokeWidth={1.75} aria-hidden="true" />
                            )}
                            <span>{fmt.label}</span>
                          </span>
                          <span className={styles.radioIndicator} aria-hidden="true">
                            {selected ? <span className={styles.radioDot} /> : null}
                          </span>
                        </div>
                        <div className={styles.qualityMetaRow}>
                          <span className={styles.metaChip}>
                            {getVodStreamTypeLabel(fmt.kind)}
                          </span>
                          <span className={styles.metaChip}>{fmt.ext.toUpperCase()}</span>
                          {resolution ? (
                            <span className={styles.metaChip}>{resolution}</span>
                          ) : null}
                          {fmt.bitrate_kbps ? (
                            <span className={styles.metaChip}>{fmt.bitrate_kbps} kbps</span>
                          ) : null}
                          {fmt.filesize ? (
                            <span className={styles.metaChip}>
                              {formatVodBytes(fmt.filesize)}
                            </span>
                          ) : null}
                          {fmt.requires_login ? (
                            <span className={styles.loginChip}>
                              <Lock size={12} strokeWidth={1.75} aria-hidden="true" />
                              <span>需登录</span>
                            </span>
                          ) : null}
                        </div>
                      </button>
                    )
                  })}
                </div>
              )}
            </div>

            <div className={styles.probeSubmitBar}>
              <div className={styles.selectedSummary}>
                {selectedFormat ? (
                  <>
                    已选：{selectedFormat.label}（{selectedFormat.ext.toUpperCase()}
                    {selectedFormat.filesize
                      ? ` · 约 ${formatVodBytes(selectedFormat.filesize)}`
                      : ''}
                    ）
                  </>
                ) : (
                  '请选择一个清晰度后开始下载'
                )}
                {me && !canControl ? (
                  <span className={styles.permNote}> · 当前账号无启停录制权限，无法创建下载任务</span>
                ) : null}
              </div>
              <div className={styles.submitActions}>
                <Button
                  size="large"
                  theme="solid"
                  type="primary"
                  icon={<Download size={16} strokeWidth={1.75} aria-hidden="true" />}
                  disabled={!canControl || probing || !selectedFormat}
                  loading={submitting}
                  onClick={handleStartDownload}
                >
                  开始下载所选清晰度
                </Button>
              </div>
            </div>
          </section>
        )}

        {/* ===== 3. 下载队列与历史 ===== */}
        <section aria-label="下载队列与历史">
          <div className={styles.sectionHeader}>
            <div className={styles.sectionTitleWrap}>
              <h2 className={styles.sectionTitle}>下载队列与历史</h2>
              <span className={styles.sectionCount}>共 {taskCounts.all} 项</span>
            </div>
            <div className={styles.filterPills} role="group" aria-label="任务状态筛选">
              {(
                [
                  { key: 'all', label: '全部', count: taskCounts.all },
                  { key: 'active', label: '进行中', count: taskCounts.active },
                  { key: 'completed', label: '已完成', count: taskCounts.completed },
                  { key: 'failed', label: '失败/已取消', count: taskCounts.failed },
                ] as const
              ).map((item) => (
                <button
                  key={item.key}
                  type="button"
                  aria-pressed={taskFilter === item.key}
                  className={`${styles.filterPill} ${
                    taskFilter === item.key ? styles.filterPillActive : ''
                  }`}
                  onClick={() => setTaskFilter(item.key)}
                >
                  <span>{item.label}</span>
                  <span className={styles.pillCount}>{item.count}</span>
                </button>
              ))}
            </div>
          </div>

          <div className={styles.taskSectionBody}>
            {tasksError ? (
              <Banner
                type="danger"
                fullMode={false}
                closeIcon={null}
                description={parseVodErrorMessage(tasksError, '无法加载下载队列，请稍后重试')}
              >
                <Button
                  size={isMobile ? 'default' : 'small'}
                  className={styles.bannerActionBtn}
                  onClick={() => mutateTasks()}
                >
                  重新加载
                </Button>
              </Banner>
            ) : tasksLoading ? (
              <div className={styles.loadingWrap}>
                <Spin size="large" tip="正在加载下载任务…" />
              </div>
            ) : filteredTasks.length === 0 ? (
              <div className={styles.emptyCard}>
                <Empty
                  image={<Download size={40} strokeWidth={1.5} aria-hidden="true" />}
                  title={taskFilter === 'all' ? '暂无下载任务' : '当前筛选下没有任务'}
                  description={
                    taskFilter === 'all'
                      ? canControl
                        ? '在上方粘贴 B 站、YouTube、抖音等视频链接，解析后即可选择清晰度下载。'
                        : '当前暂无下载任务记录。'
                      : '可以切换其他状态筛选查看历史记录。'
                  }
                >
                  {taskFilter === 'all' ? (
                    canControl ? (
                      <Button
                        theme="light"
                        type="primary"
                        icon={<Link2 size={16} strokeWidth={1.75} aria-hidden="true" />}
                        onClick={() => urlInputRef.current?.focus()}
                      >
                        去解析视频链接
                      </Button>
                    ) : null
                  ) : (
                    <Button onClick={() => setTaskFilter('all')}>查看全部任务</Button>
                  )}
                </Empty>
              </div>
            ) : (
              <div className={styles.taskList}>
                {filteredTasks.map((task) => {
                  const active = isVodTaskActive(task.status)
                  const canceled = isVodTaskCanceled(task.status)
                  const statusMeta = getStatusMeta(task.status, task.stage)
                  const isBusy = busyTaskIds.has(task.id)
                  const hasActions =
                    task.status === 'completed' ||
                    (canControl && (active || task.status === 'failed' || canceled))

                  const bytePercent =
                    task.total_bytes && task.total_bytes > 0
                      ? Math.min(100, Math.round((task.downloaded_bytes / task.total_bytes) * 100))
                      : null
                  const segmentPercent =
                    task.segments_total && task.segments_total > 0 && task.segments_done !== null
                      ? Math.min(
                          100,
                          Math.round((task.segments_done / task.segments_total) * 100),
                        )
                      : null
                  const percent = bytePercent ?? segmentPercent

                  return (
                    <article key={task.id} className={styles.taskCard}>
                      <div className={styles.taskThumb}>
                        <Thumbnail
                          src={task.cover_url}
                          alt={task.title || '视频封面'}
                          className={styles.taskThumbImg}
                          fallbackSize={24}
                        />
                        {task.duration_secs ? (
                          <span className={styles.durationBadge}>
                            {formatVodDuration(task.duration_secs)}
                          </span>
                        ) : null}
                      </div>

                      <div className={styles.taskBody}>
                        <div className={styles.taskTitleRow}>
                          <span className={styles.taskTitle} title={task.title || task.url}>
                            {task.title || task.url}
                          </span>
                          <span className={`${styles.statusBadge} ${statusMeta.className}`}>
                            {statusMeta.icon}
                            <span>{statusMeta.label}</span>
                          </span>
                        </div>

                        <div className={styles.taskMetaRow}>
                          <span className={styles.platformTag}>
                            {getVodPlatformLabel(task.platform, platforms)}
                          </span>
                          {task.format_label ? (
                            <span className={styles.metaChip}>{task.format_label}</span>
                          ) : null}
                          {task.ext ? (
                            <span className={styles.metaChip}>{task.ext.toUpperCase()}</span>
                          ) : null}
                          {task.page_index ? (
                            <span className={styles.metaChip}>P{task.page_index}</span>
                          ) : null}
                          {task.status === 'completed' && task.downloaded_bytes > 0 ? (
                            <span className={styles.taskMetaText}>
                              {formatVodBytes(task.downloaded_bytes)}
                            </span>
                          ) : null}
                          <span className={styles.taskMetaText}>
                            {formatVodTimestamp(task.created_at)}
                          </span>
                        </div>

                        {active && (
                          <div className={styles.progressWrap}>
                            <div
                              className={styles.progressTrack}
                              role="progressbar"
                              aria-label={`${task.title || '下载任务'} ${statusMeta.label}`}
                              aria-valuemin={0}
                              aria-valuemax={100}
                              aria-valuenow={percent ?? undefined}
                              aria-valuetext={percent !== null ? `${percent}%` : statusMeta.label}
                            >
                              <div
                                className={`${styles.progressFill} ${
                                  task.status === 'muxing' ? styles.progressFillMuxing : ''
                                } ${percent === null ? styles.progressFillIndeterminate : ''}`}
                                style={percent !== null ? { width: `${percent}%` } : undefined}
                              />
                            </div>
                            <div className={styles.progressStats}>
                              <span>
                                {percent !== null ? `${percent}% · ` : ''}
                                {formatVodBytes(task.downloaded_bytes)}
                                {task.total_bytes ? ` / ${formatVodBytes(task.total_bytes)}` : ''}
                                {task.segments_total && task.segments_done !== null
                                  ? ` · 分片 ${task.segments_done}/${task.segments_total}`
                                  : ''}
                              </span>
                              <span>
                                {task.status === 'downloading'
                                  ? formatVodSpeed(task.speed_bytes_per_sec)
                                  : statusMeta.label}
                              </span>
                            </div>
                          </div>
                        )}

                        {task.status === 'failed' && task.error ? (
                          <div className={styles.errorText}>
                            <AlertCircle
                              size={14}
                              strokeWidth={1.75}
                              aria-hidden="true"
                              className={styles.errorIcon}
                            />
                            <span>{task.error}</span>
                          </div>
                        ) : null}
                      </div>

                      {hasActions && (
                        <div className={styles.taskActions}>
                          {active && canControl && (
                            <Button
                              type="warning"
                              theme="borderless"
                              icon={<XCircle size={16} strokeWidth={1.75} aria-hidden="true" />}
                              loading={isBusy}
                              onClick={() => handleCancelTask(task)}
                            >
                              取消
                            </Button>
                          )}

                          {(task.status === 'failed' || canceled) && canControl && (
                            <>
                              <Button
                                theme="light"
                                type="primary"
                                icon={<RotateCcw size={16} strokeWidth={1.75} aria-hidden="true" />}
                                loading={isBusy}
                                disabled={isBusy}
                                onClick={() => handleRetryTask(task)}
                              >
                                重试
                              </Button>
                              <Button
                                type="danger"
                                theme="borderless"
                                icon={<Trash2 size={16} strokeWidth={1.75} aria-hidden="true" />}
                                disabled={isBusy}
                                onClick={() => openDeleteDialog(task)}
                              >
                                删除
                              </Button>
                            </>
                          )}

                          {task.status === 'completed' && (
                            <>
                              <Button
                                theme="light"
                                type="primary"
                                icon={<Play size={16} strokeWidth={1.75} aria-hidden="true" />}
                                onClick={() => openPreviewDialog(task)}
                              >
                                预览播放
                              </Button>
                              <a
                                href={getVodFileUrl(task.id, true)}
                                download={task.file_name || undefined}
                                className={styles.downloadLinkBtn}
                              >
                                <Save size={16} strokeWidth={1.75} aria-hidden="true" />
                                <span>保存文件</span>
                              </a>
                              {canUpload && (
                                <Button
                                  icon={<Upload size={16} strokeWidth={1.75} aria-hidden="true" />}
                                  onClick={() => openUploadDialog(task)}
                                >
                                  投稿到 B 站
                                </Button>
                              )}
                              {canControl && (
                                <Button
                                  type="danger"
                                  theme="borderless"
                                  icon={<Trash2 size={16} strokeWidth={1.75} aria-hidden="true" />}
                                  disabled={isBusy}
                                  onClick={() => openDeleteDialog(task)}
                                  aria-label="删除任务"
                                >
                                  删除
                                </Button>
                              )}
                            </>
                          )}
                        </div>
                      )}
                    </article>
                  )
                })}
              </div>
            )}
          </div>
        </section>
      </div>

      {/* 预览播放弹窗（沉浸式 FormDialog） */}
      <FormDialog
        visible={Boolean(previewTask)}
        title={previewTask?.title || '预览播放'}
        immersive
        footer={null}
        onCancel={() => {
          setPreviewTask(null)
          setPreviewError(false)
        }}
      >
        {previewTask && (
          <div className={styles.previewPlayerWrap}>
            {previewError ? (
              <div className={styles.previewError} role="alert">
                <AlertCircle
                  size={28}
                  strokeWidth={1.75}
                  className={styles.previewErrorIcon}
                  aria-hidden="true"
                />
                <p className={styles.previewErrorTitle}>无法在线预览该视频</p>
                <p className={styles.previewErrorDesc}>
                  浏览器可能不支持当前视频编码格式，或本地文件已被移动/删除。你可以尝试重新加载，或直接保存文件后使用本地播放器观看。
                </p>
                <div className={styles.previewErrorActions}>
                  <Button
                    icon={<RotateCcw size={16} strokeWidth={1.75} aria-hidden="true" />}
                    onClick={() => setPreviewError(false)}
                  >
                    重试播放
                  </Button>
                  <a
                    href={getVodFileUrl(previewTask.id, true)}
                    download={previewTask.file_name || undefined}
                    className={styles.downloadLinkBtn}
                  >
                    <Save size={16} strokeWidth={1.75} aria-hidden="true" />
                    <span>保存文件</span>
                  </a>
                </div>
              </div>
            ) : (
              <video
                key={String(previewTask.id)}
                controls
                playsInline
                autoPlay
                src={getVodFileUrl(previewTask.id)}
                poster={previewTask.cover_url || undefined}
                className={styles.previewVideo}
                onError={() => setPreviewError(true)}
              />
            )}
          </div>
        )}
      </FormDialog>

      {/* 投稿到 B 站弹窗 */}
      <FormDialog
        visible={Boolean(uploadTarget)}
        title="投稿到 B 站"
        size="sm"
        okText="提交投稿"
        okIcon={<Upload size={16} strokeWidth={1.75} aria-hidden="true" />}
        closable={!uploading}
        confirmLoading={uploading}
        okDisabled={usableUploadTemplates.length === 0 || effectiveTemplateId === null}
        onCancel={() => {
          if (!uploading) setUploadTarget(null)
        }}
        onOk={async () => {
          if (uploadTemplateId === null && effectiveTemplateId !== null) {
            setUploadTemplateId(effectiveTemplateId)
          }
          if (!uploadTarget) return
          const chosenId = uploadTemplateId ?? effectiveTemplateId
          if (chosenId === null) {
            Toast.warning({ content: '请先选择一个投稿模板' })
            throw new Error('template_required')
          }
          setUploading(true)
          try {
            const res = await uploadVodTask(uploadTarget.id, {
              template_id: chosenId,
              title: uploadTitle.trim() || undefined,
            })
            if (!res.ok) throw new Error(res.message || '提交投稿失败')
            Toast.success({ content: res.message || '已提交到 B 站投稿队列' })
            setUploadTarget(null)
          } catch (err) {
            Toast.error({ content: parseVodErrorMessage(err, '提交投稿失败') })
            throw err
          } finally {
            setUploading(false)
          }
        }}
      >
        <div className={styles.dialogBody}>
          {templatesError ? (
            <Banner
              type="danger"
              fullMode={false}
              closeIcon={null}
              description="无法加载投稿模板列表，请确认网络或服务状态后重试。"
            >
              <Button
                size={isMobile ? 'default' : 'small'}
                className={styles.bannerActionBtn}
                onClick={() => mutateTemplates()}
              >
                重新加载
              </Button>
            </Banner>
          ) : templatesLoading ? (
            <div className={styles.loadingWrap}>
              <Spin tip="正在加载投稿模板…" />
            </div>
          ) : hasOnlyNoopTemplates ? (
            <Banner
              type="warning"
              fullMode={false}
              closeIcon={null}
              description="当前所有投稿模板的上传器均为「仅本地不上传 (Noop)」，请前往「投稿管理」将模板上传器改为 B 站上传后再投稿。"
            />
          ) : usableUploadTemplates.length === 0 ? (
            <Banner
              type="warning"
              fullMode={false}
              closeIcon={null}
              description="尚未创建投稿模板，请先前往「投稿管理」新建模板后再投稿。"
            />
          ) : (
            <>
              <div className={styles.fieldGroup}>
                <label htmlFor="vod-upload-template" className={styles.fieldLabel}>
                  选择投稿模板
                </label>
                <Select
                  id="vod-upload-template"
                  size={isMobile ? 'large' : 'default'}
                  className={styles.templateSelect}
                  value={effectiveTemplateId ?? undefined}
                  onChange={(value) => setUploadTemplateId(Number(value))}
                  optionList={usableUploadTemplates.map((tpl) => ({
                    value: tpl.id,
                    label: tpl.template_name || tpl.title || `模板 #${tpl.id}`,
                  }))}
                  placeholder="请选择投稿模板"
                />
                {uploadTemplates.length > usableUploadTemplates.length && (
                  <span className={styles.fieldExtra}>
                    已自动过滤「不上传 (Noop)」类型的模板。
                  </span>
                )}
              </div>
              <div className={styles.fieldGroup}>
                <label htmlFor="vod-upload-title" className={styles.fieldLabel}>
                  稿件标题
                </label>
                <Input
                  id="vod-upload-title"
                  value={uploadTitle}
                  onChange={setUploadTitle}
                  placeholder="留空时使用视频原标题"
                  showClear
                />
              </div>
            </>
          )}
        </div>
      </FormDialog>

      {/* 删除任务确认弹窗 */}
      <FormDialog
        visible={Boolean(deleteTarget)}
        title="删除下载任务"
        size="sm"
        okText="删除任务"
        okType="danger"
        closable={!deleting}
        confirmLoading={deleting}
        onCancel={() => {
          if (!deleting) setDeleteTarget(null)
        }}
        onOk={confirmDelete}
      >
        <div className={styles.dialogBody}>
          <p className={styles.dialogText}>
            确定删除任务「
            <span className={styles.deleteTargetName}>
              {deleteTarget?.title || deleteTarget?.url}
            </span>
            」吗？此操作无法撤销。
          </p>
          <Checkbox
            checked={deleteLocalFile}
            onChange={(e) => setDeleteLocalFile(Boolean(e.target.checked))}
          >
            同时删除本地视频文件
          </Checkbox>
        </div>
      </FormDialog>
    </>
  )
}
