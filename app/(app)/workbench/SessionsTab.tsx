'use client'
import { Banner, Button, Pagination, Popconfirm, Spin, Table, Tag, Toast, Tooltip, Typography } from '@douyinfe/semi-ui'
import { IconDeleteStroked } from '@douyinfe/semi-icons'
import Link from 'next/link'
import useSWR from 'swr'
import { API_BASE, fetcher, type StreamerInfo } from '@/app/lib/api-streamer'
import {
  isReadable, isPlayableSegment, replayHref, sessionPlaybackHref, sessionSegmentMediaPath, type SegmentView, type SessionDetail, type SessionSummary, type SessionPage, type SessionMergeCandidate,
  sessionUrl, deleteSession, mergeCandidatesUrl, dismissSessionMerge, mergeProblem, formatSpan, formatPrecise, segmentEnd,
} from '@/app/lib/sessions'
import { formatSize } from '@/app/lib/use-dashboard'
import { humDate } from '@/app/lib/utils'
import { type AutoClipAvailability, useAutoClip, useSessionJob } from '@/app/lib/auto-clip'
import { JobCell } from '@/app/ui/auto-clip/AutoClipJob'
import { useMe } from '@/app/lib/use-me'
import { ReportedError } from '@/app/lib/markers'
import { useEffect, useRef, useState } from 'react'
import Filter from './Filter'
import { useIsMobile } from '../../lib/useIsMobile'
import dc from '@/app/ui/data-card.module.scss'
import styles from './sessions.module.scss'
import SessionMergeDialog from './SessionMergeDialog'
import {GlobalDialog} from '@/app/ui/editor/controls/GlobalDialog'
import { X, Film, Play, Scissors, Search, LayoutGrid, List, ListChecks, LibraryBig } from 'lucide-react'
import { useEnumPref } from '@/app/lib/use-local-pref'
import { RecordingLinks, SegmentPoster, SessionCard, SessionSpotlight } from './LibraryGallery'
import library from './library.module.scss'
import ShareRecording from '@/app/ui/replay/ShareRecording'
import { archiveHref } from '@/app/lib/replay'

/** 媒体库和管理列表共用分页、选择状态、场次详情和写操作。 */
export default function SessionsTab({streamerId=null}:{streamerId?:number|null}={}) {
  const isMobile = useIsMobile()
  const { Text } = Typography
  const autoClip = useAutoClip()
  const { can } = useMe()
  const canEdit = can('clip.edit')
  const [page, setPage] = useState(1)
  const [pageSize, setPageSize] = useState(20)
  const [view, setView] = useEnumPref('biliup.sessions.view', ['gallery', 'table'] as const, 'gallery')
  const [managing, setManaging] = useState(false)
  const [search, setSearch] = useState('')
  const [query, setQuery] = useState('')
  const [opened, setOpened] = useState<SessionSummary | null>(null)
  const opener = useRef<HTMLElement | null>(null)
  const detailHeading = useRef<HTMLHeadingElement>(null)
  const spotlight = useRef<HTMLDivElement>(null)
  const openFiles = (record: SessionSummary) => {
    opener.current = document.activeElement instanceof HTMLElement ? document.activeElement : null
    setOpened(record)
  }
  useEffect(() => {
    if (opened) {
      spotlight.current?.scrollIntoView({ block: 'start' })
      detailHeading.current?.focus({ preventScroll: true })
    }
  }, [opened])
  const closeFiles = () => {
    const id = opener.current?.id
    setOpened(null)
    requestAnimationFrame(() => { if (id) document.getElementById(id)?.focus() })
  }
  const applySearch = (value: string) => { setQuery(value.trim()); setPage(1) }
  const clearSearch = () => { setSearch(''); applySearch('') }
  const { data, error, isLoading, mutate } = useSWR<SessionPage>(`/v1/sessions?page=${page}&page_size=${pageSize}${streamerId?`&streamer_id=${streamerId}`:''}${query ? `&q=${encodeURIComponent(query)}` : ''}`, fetcher, { keepPreviousData: true, refreshInterval: 10_000 })
  const { data: candidateData, error: candidatesError, mutate: reloadCandidates } = useSWR<{ items: SessionMergeCandidate[] }>(canEdit ? mergeCandidatesUrl : null, fetcher, { refreshInterval: 10_000 })
  const [selected, setSelected] = useState<SessionSummary[]>([])
  const [merge, setMerge] = useState<{ ids: number[]; candidate?: SessionMergeCandidate } | null>(null)
  const [dismissing, setDismissing] = useState<number | null>(null)
  const [deleting, setDeleting] = useState<number | null>(null)
  const [legacyOpen, setLegacyOpen] = useState(false)

  const removeSession = async (record: Pick<SessionSummary, 'id'>) => {
    setDeleting(record.id)
    try {
      await deleteSession(record.id)
      await mutate()
      if (page > 1 && data?.items.length === 1) setPage(page - 1)
      setSelected(previous => previous.filter(source => source.id !== record.id))
      Toast.success({ content: '已删除场次历史', duration: 2 })
    } catch (error) {
      if (!(error instanceof ReportedError)) {
        Toast.error({ content: `删除失败：${error instanceof Error ? error.message : String(error)}`, duration: 4 })
      }
    } finally {
      setDeleting(null)
    }
  }

  const dismiss = async (candidate: SessionMergeCandidate) => {
    setDismissing(candidate.id)
    try {
      await dismissSessionMerge(candidate.id)
      await reloadCandidates()
      Toast.info('已忽略这次续接建议')
    } catch (error) {
      if (!(error instanceof ReportedError)) Toast.error(`忽略失败：${error instanceof Error ? error.message : String(error)}`)
    } finally { setDismissing(null) }
  }

  if (isLoading && !data && !query) {
    return (
      <div style={{ padding: '80px 0', textAlign: 'center' }}>
        <Spin size="large" />
      </div>
    )
  }

  const items = data?.items ?? []
  const detail = opened && (items.find(item => item.id === opened.id) ?? opened)
  const pagination = { currentPage: page, pageSize, total: data?.total ?? 0, showSizeChanger: true, pageSizeOpts: [10, 20, 50, 100],
    onPageChange: setPage, onPageSizeChange: (size: number) => { setPageSize(size); setPage(1) } }
  const deleteButton = (record: SessionSummary) => canEdit ? (
    <Popconfirm
      title="删除这场直播历史？"
      content={record.kind === 'group'
        ? '删除合并场次及其新建工作台记录，原始场次、录像和旧工作台记录保留。正在录制或有未完成任务时无法删除。'
        : '会删除回看时间轴、标记和切片记录；原始录像、切片与合成文件保留在磁盘。正在录制或有未完成任务时无法删除。'}
      okText="删除历史"
      okType="danger"
      onConfirm={() => removeSession(record)}
    >
      <Button
        size="small"
        theme="borderless"
        type="danger"
        icon={<IconDeleteStroked />}
        aria-label={`删除 ${record.streamer_name} 的场次历史`}
        loading={deleting === record.id}
        disabled={deleting !== null}
      />
    </Popconfirm>
  ) : null

  const columns = [
    {
      title: '名称',
      dataIndex: 'streamer_name',
      onFilter: (value: any, record?: SessionSummary) => record?.streamer_name.includes(value) ?? false,
      renderFilterDropdown: Filter,
    },
    {
      title: '标题',
      dataIndex: 'title',
      render: (text: string, record: SessionSummary) => (
        <div className={styles.sessionTitle}>
          <Text strong ellipsis={{ showTooltip: true }} style={{ maxWidth: 340 }}>{text || '无标题'}</Text>
          {record.kind === 'group' ? <Tag size="small" color="blue">合并 · {record.source_session_ids?.length ?? 0} 场</Tag> : null}
        </div>
      ),
      onFilter: (value: any, record: any) => record.title.includes(value),
      renderFilterDropdown: Filter,
    },
    ...(autoClip.visible
      ? [
          {
            title: '自动切片',
            dataIndex: 'auto_clip',
            render: (_: unknown, record: SessionSummary) => (
              <AutoClipCell record={record} availability={autoClip} />
            ),
          },
        ]
      : []),
    ...(isMobile
      ? []
      : [
          {
            title: '时长 / 分段',
            dataIndex: 'duration_ms',
            render: (_: unknown, record: SessionSummary) => `${formatSpan(record.duration_ms)} · ${record.segment_count} 段`,
          },
          {
            title: '录像大小',
            dataIndex: 'bytes',
            render: (bytes: number) => formatSize(bytes),
          },
        ]),
    {
      title: '开播时间',
      dataIndex: 'started_at',
      render: (time: number) => new Date(time).toLocaleString(),
    },
    {
      title: '状态',
      dataIndex: 'recording',
      render: (recording: boolean) => <Tag size="small" color={recording ? 'red' : 'grey'}>{recording ? '录制中' : '已结束'}</Tag>,
    },
    {
      title: '',
      dataIndex: 'replay',
      fixed: 'right' as const,
      width: canEdit ? 220 : 148,
      render: (_: unknown, record: SessionSummary) =>
        <div className={styles.actions}>
          <RecordingLinks record={record} canPlay={can('preview.view')} className={styles.replayLink}/>
          {canEdit && (record.segment_count > 0 || record.kind === 'group') ? (
            <Link href={replayHref(record.id)} className={styles.replayLink}>
              剪辑
            </Link>
          ) : null}
          {deleteButton(record)}
        </div>,
    },
  ]

  return (
    <div className={`${styles.sessionPage} ${library.collection}`}>
      {view === 'gallery' && (detail || items.length > 0) && <div ref={spotlight} className={library.featureAnchor}>
        <SessionSpotlight records={items} detail={detail} canEdit={canEdit} canPlay={can('preview.view')} onOpen={openFiles} onBack={closeFiles}/>
      </div>}

      {candidateData?.items.length ? <div className={dc.card}>
        <div className={styles.mergeToolbar}><strong>场次续接建议</strong></div>
        <div className={styles.candidates}>
          {candidateData.items.map(candidate => <div key={candidate.id} className={styles.candidate}>
            <div className={styles.candidateBody}>
              <strong>{candidate.streamer_name} · 停录 {formatSpan(candidate.gap_ms)}</strong>
              <span>{candidate.previous_title || '无标题'} → {candidate.source_title || '无标题'}</span>
              <Text type="tertiary" size="small">{new Date(candidate.previous_started_at).toLocaleString()} → {new Date(candidate.source_started_at).toLocaleString()}{candidate.recipe_diff ? ' · 压制配方不同' : ''}</Text>
            </div>
            <Button size="small" theme="solid" onClick={() => setMerge({ ids: [candidate.group_session_id ?? candidate.previous_session_id, candidate.source_session_id], candidate })}>查看并合并</Button>
            <Button size="small" theme="borderless" type="tertiary" disabled={dismissing !== null} loading={dismissing === candidate.id} onClick={() => dismiss(candidate)}>忽略</Button>
          </div>)}
        </div>
      </div> : null}
      {candidatesError ? <Banner type="warning" description="续接建议加载失败，稍后会自动重试" /> : null}
      {detail && view === 'gallery' ? <>
        <div className={library.sectionHead}><div>
          <h2 ref={detailHeading} tabIndex={-1} className={library.fileHeading}>录制分段 <small>{detail.segment_count} 个文件</small></h2></div>
          <div className={library.detailsMeta}>{detail.recording ? '录制中' : '已结束'} · {new Date(detail.started_at).toLocaleString()} · {formatSize(detail.bytes)}</div>
        </div>
        {autoClip.visible && <div className={library.cardJob}>自动切片 <AutoClipCell record={detail} availability={autoClip}/></div>}
        <FileLists key={detail.id} record={detail} libraryView/>
      </> : <>
      <div className={library.sectionHead}>
        <div><h2>{query ? '搜索结果' : streamerId ? '主播录像' : '全部录像'} <small>{data?.total ?? 0} 场</small></h2></div>
        <div className={library.tools}>
          <form className={library.search} role="search" onSubmit={event => { event.preventDefault(); applySearch(search) }}>
            <button type="submit" aria-label="搜索录像"><Search/></button><input value={search} maxLength={256} aria-label="搜索主播或标题" placeholder="搜索主播或标题" onChange={event => { setSearch(event.target.value); if (!event.target.value) applySearch('') }}/>
            {(search || query) && <button type="button" onClick={clearSearch} aria-label="清除搜索"><X/></button>}
          </form>
          {canEdit && view === 'gallery' && <button type="button" className={library.toolButton} aria-pressed={managing} onClick={() => setManaging(!managing)}><ListChecks/>{managing ? '完成管理' : '批量管理'}</button>}
          <div className={library.switch} role="group" aria-label="馆藏视图">
            <button type="button" title="封面视图" aria-label="封面视图" aria-pressed={view === 'gallery'} onClick={() => setView('gallery')}><LayoutGrid/></button>
            <button type="button" title="列表视图" aria-label="列表视图" aria-pressed={view === 'table'} onClick={() => setView('table')}><List/></button>
          </div>
        </div>
      </div>
      {error && !!items.length && <Banner type="warning" description="场次刷新失败，当前显示上次加载的录像"/>}
      {canEdit && (view === 'table' || managing) ? <div className={dc.card}>
        <div className={styles.mergeToolbar}>
        <Text type="tertiary">已选择 {selected.length} 场</Text>
        <Tooltip content={mergeProblem(selected) ?? '预览顺序、停录缺口和压制配方后合并'}>
          <span><Button size="small" disabled={!!mergeProblem(selected)} onClick={() => setMerge({ ids: selected.map(source => source.id) })}>合并所选场次</Button></span>
        </Tooltip>
        {selected.length ? <Button size="small" theme="borderless" type="tertiary" onClick={() => setSelected([])}>清空选择</Button> : null}
        </div>
      </div> : null}
      {view === 'table' ? <div className={dc.card}>
      <Table
        size="small"
        rowKey="id"
        scroll={{ x: 'max-content' }}
        columns={columns}
        dataSource={items}
        rowSelection={canEdit ? {
          selectedRowKeys: selected.map(source => source.id),
          getCheckboxProps: (record: SessionSummary) => ({ disabled: record.kind === 'group' || record.group_session_id != null }),
          onChange: (keys, rows) => {
            const byId = new Map([...selected, ...rows as SessionSummary[]].map(source => [source.id, source]))
            setSelected((keys ?? []).map(id => byId.get(Number(id))).filter((source): source is SessionSummary => !!source))
          },
        } : undefined}
        pagination={pagination}
        expandedRowRender={expandRowRender}
        empty={error ? '加载失败，请检查后端连接' : '暂无数据'}
      />
      </div> : <>
        {items.length ? <div className={library.grid}>{items.map(record => <SessionCard key={record.id} record={record} onOpen={openFiles}
          selecting={canEdit && managing} selected={selected.some(source => source.id === record.id)}
          onSelect={() => setSelected(previous => previous.some(source => source.id === record.id) ? previous.filter(source => source.id !== record.id) : [...previous, record])}
          actions={deleteButton(record)} job={autoClip.visible ? <AutoClipCell record={record} availability={autoClip}/> : null}/>)}</div>
        : <div className={library.empty} role="status"><LibraryBig size={32}/><p>{isLoading ? '正在加载录像…' : error ? '加载失败，请检查后端连接' : query ? '没有找到匹配的录像' : '暂无录制场次'}</p>
          {error ? <Button onClick={() => void mutate()}>重新加载</Button> : query && <Button onClick={clearSearch}>清除搜索</Button>}</div>}
        {!!data?.total && <Pagination className={library.pagination} {...pagination}/>}
      </>}
      </>}
      <details className={styles.legacyHistory} onToggle={event => setLegacyOpen(event.currentTarget.open)}>
        <summary>无时间轴的场次历史</summary>
        {legacyOpen ? <LegacySessions deleting={deleting} canEdit={canEdit} onDelete={removeSession} /> : null}
      </details>
      {merge ? <SessionMergeDialog key={`${merge.ids.join(',')}:${merge.candidate?.id ?? 'manual'}`} sourceIds={merge.ids} candidate={merge.candidate} canReadRecipe={can('file.view')}
        onClose={() => setMerge(null)} onMerged={id => {
          setMerge(null); setSelected([]); void mutate(); void reloadCandidates()
          Toast.success({ content: <span>已合并场次 · <Link href={replayHref(id)} className={styles.replayLink}>打开剪辑</Link></span>, duration: 5 })
        }} /> : null}
    </div>
  )
}

/** 保留升级前的场次和文件入口；这类记录不能进入虚拟时间轴。 */
function LegacySessions({ canEdit, deleting, onDelete }: {
  canEdit: boolean; deleting: number | null; onDelete: (record: Pick<SessionSummary, 'id'>) => Promise<void>
}) {
  const { data, isLoading, error, mutate } = useSWR<StreamerInfo[]>('/v1/streamer-info', fetcher)
  return <div className={styles.legacyTable}>
    <Typography.Text type="tertiary" size="small">这些场次没有回看时间轴，可展开查找原始录制文件；写出时间轴后会显示在上方列表。</Typography.Text>
    <Table size="small" rowKey="id" loading={isLoading} dataSource={data?.filter(record => !record.has_timeline) ?? []}
      columns={[
        { title: '名称', dataIndex: 'name' },
        { title: '标题', dataIndex: 'title' },
        { title: '日期', dataIndex: 'date', render: (date: number) => humDate(date) },
        { title: '', dataIndex: 'actions', render: (_: unknown, record: StreamerInfo) => canEdit ? <Popconfirm
          title="删除这场直播历史？" content="原始录像文件保留在磁盘。" okText="删除历史" okType="danger"
          onConfirm={async () => { await onDelete(record); await mutate() }}>
          <Button size="small" theme="borderless" type="danger" icon={<IconDeleteStroked />} disabled={deleting !== null} loading={deleting === record.id} aria-label={`删除 ${record.name} 的旧场次历史`} />
        </Popconfirm> : null },
      ]}
      expandedRowRender={record => record ? <LegacyFiles sessionId={record.id} /> : null}
      empty={error ? '读取场次历史失败' : '没有无时间轴的场次'} />
  </div>
}

function LegacyFiles({ sessionId }: { sessionId: number }) {
  const { data, isLoading, error } = useSWR<{ id: number; file: string }[]>(`/v1/streamer-info/files/${sessionId}`, fetcher)
  return <div className={styles.legacyFiles}>{isLoading ? '正在读取文件…' : error ? '文件列表读取失败' : data?.length ? data.map(file => <div key={file.id}>{file.file}</div>) : '暂无文件'}</div>
}

/** 只在当前页渲染，当前页各行的任务合成一个请求；没有时间轴的场次不能生成 */
function AutoClipCell({ record, availability }: { record: SessionSummary; availability: AutoClipAvailability }) {
  const { data, isLoading } = useSessionJob(record.kind !== 'group' && record.segment_count > 0 ? record.id : null)
  if (record.kind === 'group') {
    return <TextForGroup />
  }
  if (record.segment_count === 0) {
    return (
      <Tooltip content="这一场在升级前录制，没有时间轴，不能生成候选">
        <Typography.Text type="tertiary" className={styles.replayOff}>
          —
        </Typography.Text>
      </Tooltip>
    )
  }
  return <JobCell sessionId={record.id} job={data ?? null} availability={availability} loading={isLoading} />
}

const baseName = (path: string) => path.split(/[\\/]/).pop() ?? path

function TextForGroup() {
  return <Tooltip content="在完整工作台查看各来源候选；生成任务按原场次运行"><Typography.Text type="tertiary">来源候选</Typography.Text></Tooltip>
}

// 展开子行:该次直播的录制文件列表；有时间轴的场次，能回看的文件可以直接定位到这一段
const FileLists = ({ record, libraryView = false }: { record: SessionSummary; libraryView?: boolean }) => {
  const {can}=useMe()
  const [preview,setPreview]=useState<SegmentView>()
  const closePreview = () => setPreview(undefined)
  const { data: detail, isLoading } = useSWR<SessionDetail>(
    sessionUrl(record.id),
    fetcher,
    {
      revalidateOnFocus: false,
      shouldRetryOnError: false,
    }
  )

  if (isLoading) return <div className={styles.fileListStatus}><Spin size="small"/></div>
  if (!detail) return <div className={styles.fileListStatus} role="alert">读取场次详情失败</div>

  return (
    <div className={`${styles.recordingFiles} ${libraryView ? library.filePanel : ''}`}>
      {!libraryView && detail.playback.local && can('preview.view') && <ShareRecording session={record.id}/>}
      {detail.kind === 'group' ? <div className={styles.members}>
        <strong>来源场次</strong>
        {detail.members?.map(member => {
          const files = detail.segments.filter(s => s.source_session_id === member.source_session_id)
          const local = can('preview.view') && files.some(isPlayableSegment)
          const receipt = files.find(s => archiveHref(s.archive, s.part))
          const href = receipt && archiveHref(receipt.archive, receipt.part)
          const label = `原场次 #${member.source_session_id}`
          return <div key={member.source_session_id}>
            {local ? <Link href={sessionPlaybackHref(member.source_session_id)} className={styles.replayLink}>{label}</Link> : <span>{label}</span>}
            {href && <a href={href} className={styles.replayLink} target="_blank" rel="noreferrer">去 B 站看 ↗</a>}
            <span>{member.title || '无标题'} · 合并位置 {formatPrecise(member.offset_ms)}{member.gap_before_ms > 0 ? ` · 前有 ${formatSpan(member.gap_before_ms)} 缺口` : ''}</span>
          </div>
        })}
      </div> : null}
      {detail.segments.map((segment, index) => {
        const start = isPlayableSegment(segment) ? segment.start_ms : undefined
        const duration = segmentEnd(segment)-segment.start_ms
        const showDanmaku = segment.has_danmaku && segment.state !== 'deleted'
        return (
          <div key={segment.id} className={`${styles.recordingFile} ${libraryView ? library.segmentRow : ''}`}>
            {libraryView ? <SegmentPoster sessionId={record.id} at={start !== undefined && duration > 0 ? start + Math.min(1000, duration - 1) : undefined} index={index}/> : <div className={styles.fileIcon}><Film size={21}/></div>}
            <div className={styles.fileInfo}><strong>{baseName(segment.file_name)}</strong><div className={styles.fileMeta}><span className={styles.fileFormat}>{segment.container.toUpperCase()}</span>{duration>0&&<span>{formatSpan(duration)}</span>}{segment.bytes!==null&&<span>{formatSize(segment.bytes)}</span>}{segment.archive&&<span>已投稿</span>}{segment.state==='recording'&&<span className={styles.fileRecording}>录制中</span>}{!isReadable(segment)&&<span className={styles.fileUnavailable}>{segment.state==='missing'?'文件缺失':'已删除'}</span>}</div></div>
            {(start !== undefined || showDanmaku || segment.archive) && <div className={styles.fileActions}>
              {start !== undefined && can('preview.view') && <Link href={sessionPlaybackHref(record.id,start)+'&play=1'} className={styles.fileAction}><Play size={15}/>本地播放</Link>}
              {showDanmaku && <button type="button" className={styles.fileAction} onClick={() => setPreview(segment)}>
                <svg width="15" height="15" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2" strokeLinecap="round" strokeLinejoin="round" aria-hidden="true">
                  <path d="M3 5.75h10.5m3.75 0h3.25M6.5 12h15M2.5 18.25h5m4 0h7.25"/>
                </svg>
                弹幕
              </button>}
              {archiveHref(segment.archive,segment.part) && <a className={styles.fileAction} href={archiveHref(segment.archive,segment.part)!} target="_blank" rel="noreferrer">去 B 站看 ↗</a>}
              {start !== undefined && can('clip.edit') && <Link href={replayHref(record.id,start)} className={styles.fileAction}><Scissors size={15}/>剪辑</Link>}
            </div>}
          </div>
        )
      })}
      {!detail.segments.length&&<div className={styles.fileListStatus}>暂无录制文件</div>}
      {preview && <FilePreview sessionId={record.id} segment={preview} onClose={closePreview}/>}
    </div>
  )
}

function FilePreview({ sessionId, segment, onClose }: {
  sessionId: number
  segment: SessionDetail['segments'][number]
  onClose: () => void
}) {
  const url = API_BASE + sessionSegmentMediaPath(sessionId, segment, 'danmaku')
  const frame = useRef<HTMLIFrameElement>(null)
  useEffect(() => {
    const closeOnEscape = (event: MessageEvent) => {
      const previewWindow = frame.current?.contentWindow
      if (previewWindow && event.source === previewWindow && event.data === 'biliup:close-danmaku-preview') onClose()
    }
    window.addEventListener('message', closeOnEscape)
    return () => window.removeEventListener('message', closeOnEscape)
  }, [onClose])
  return <GlobalDialog label="弹幕预览" onClose={onClose}>
    <section className="modal workspace-output">
      <header><strong>{baseName(segment.file_name)}</strong><button className="icon-btn" aria-label="关闭" onClick={onClose}><X/></button></header>
      <iframe ref={frame} className={styles.danmakuPreview} title="弹幕预览" src={url} sandbox="allow-scripts"/>
    </section>
  </GlobalDialog>
}

const expandRowRender = (record: any) => {
  return <FileLists record={record} />
}
