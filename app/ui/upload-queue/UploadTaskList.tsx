'use client'
import { useId, useState } from 'react'
import Link from 'next/link'
import { usePolledKey } from '@/app/lib/clips'
import { Activity, ListOrdered, Hourglass, Clock3, TriangleAlert, History, CircleHelp, Radio, LayoutTemplate, Clapperboard, ExternalLink, FileVideo, ArrowRight, Route, Gauge, ChevronDown, Workflow, CircleCheck, CircleX, RotateCcw, Timer, Layers, Trash2 } from 'lucide-react'
import { useSWRConfig } from 'swr'
import { Tag } from '@douyinfe/semi-ui'
import { FormDialog } from '@/app/ui/shell'
import { recordingEditorHref } from '@/app/lib/workbench'
import { formatSpan } from '@/app/lib/sessions'
import {
  fetchUploadQueueTask, deleteUploadQueueRecord, averageFileSpeed, formatUploadBytes, formatUploadSpeed, laneLabels, uploadPercent, uploadPhaseLabels, uploadPhaseLabel,
  uploadSourceCards, uploadSourceLabels, uploadStateLabel, uploadStateMeta,
  type QueueLane, type UploadQueueFile, type UploadQueuePage, type UploadQueueSummary, type UploadQueueTask, type UploadSource,
} from '@/app/lib/upload-queue'
import styles from './upload-queue.module.scss'

const ACTIVE_UPLOAD_STATES = new Set(['queued', 'running', 'retrying', 'submitting'])

export function isUploadTaskActive(
  task: Pick<UploadQueueTask, 'state' | 'processing' | 'next_retry_at'> | null | undefined
): boolean {
  if (!task) return false
  return (
    ACTIVE_UPLOAD_STATES.has(task.state) ||
    task.processing?.state === 'running' ||
    task.next_retry_at != null
  )
}

export function isUploadSummaryActive(summary: UploadQueueSummary | null | undefined): boolean {
  if (!summary) return false
  return (
    summary.uploading > 0 ||
    (summary.working ?? 0) > 0 ||
    (summary.waiting ?? 0) > 0 ||
    summary.queued > 0
  )
}

export function uploadQueuePollInterval(page: UploadQueuePage | undefined, error?: unknown): number {
  if (error || !page) return 0
  return page.tasks.some(isUploadTaskActive) || isUploadSummaryActive(page.summary) ? 1000 : 0
}

export function uploadTaskPollInterval(task: UploadQueueTask | undefined, error?: unknown): number {
  if (error || !task) return 0
  return isUploadTaskActive(task) ? 1000 : 0
}

export function expandedTaskFilesPollInterval(
  expanded: boolean,
  parentTask: UploadQueueTask,
  detailTask: UploadQueueTask | undefined,
  error?: unknown
): number {
  if (!expanded || parentTask.files != null || error) return 0
  return isUploadTaskActive(detailTask ?? parentTask) ? 1000 : 0
}

const lineModeLabels = { auto: '自动选线', manual: '手动指定', fallback: '默认回退' } as const
const sourceTones = { automatic: 'blue', manual: 'violet', clip: 'orange', sync: 'teal', ha: 'indigo', ha_append: 'pink', ha_resume: 'amber' } as const satisfies Record<UploadSource, string>
const families: Record<UploadSource, string> = { automatic: 'recording', manual: 'batch', clip: 'clip', sync: 'live', ha: 'ha', ha_append: 'append', ha_resume: 'recovery' }
const laneIcons = { active: Activity, fifo: ListOrdered, unranked: Hourglass, waiting: Clock3, attention: TriangleAlert, history: History, other: CircleHelp }
// HA tasks can use either pool. Only omit a scheduler name when the source already identifies it.
const impliedScheduler: Partial<Record<UploadSource, string>> = { automatic: 'automatic-pool', manual: 'manual', clip: 'clip-publish', sync: 'sync' }
const dateTime = (value: number) => new Date(value).toLocaleString('zh-CN', { hour12: false })

function rowStatus(task: UploadQueueTask, lane: QueueLane) {
  if (task.state === 'queued' && (lane === 'fifo' || lane === 'unranked')) return null
  if (task.state === 'running') {
    const phase = task.processing?.state === 'running' ? task.processing.operation : task.phase
    return phase ? uploadPhaseLabels[phase] ?? phase : null
  }
  const label = uploadStateLabel(task.state)
  return label === laneLabels[lane] ? null : label
}

function Bytes({ confirmed, total, showBar = false }: { confirmed: number; total: number | null; showBar?: boolean }) {
  const percent = uploadPercent(confirmed, total)
  return <span className={styles.bytes}>
    {percent != null && showBar && <><progress value={percent} max={100} aria-label="上传进度" data-complete={confirmed === total} /><b>{Math.round(percent)}%</b></>}
    <span>{formatUploadBytes(confirmed)}{confirmed !== total && <span className={styles.muted}> / {total == null ? '总量未知' : formatUploadBytes(total)}</span>}</span>
  </span>
}

function TransferMeter({ task }: { task: UploadQueueTask }) {
  const speed = averageFileSpeed(task.file_rate_basis)
  const hasVolume = task.total_bytes != null || task.bytes_confirmed > 0
  const percent = uploadPercent(task.bytes_confirmed, task.total_bytes)
  if (!hasVolume && speed == null) return null
  return <div className={styles.transferNumbers}>
    <div className={styles.meterValues}>
      {hasVolume && <span className={styles.meterAmount}><Bytes confirmed={task.bytes_confirmed} total={task.total_bytes} />{percent != null && <small>{Math.round(percent)}%</small>}</span>}
      {speed != null && <span className={styles.speed} title={`文件均速：${task.file_rate_basis?.name}`}><Gauge size={14} aria-hidden="true" /><span className={styles.srOnly}>文件均速 </span>{formatUploadSpeed(speed)}</span>}
    </div>
    {percent != null && <div className={styles.meterTrack}>
      <progress value={percent} max={100} aria-label="上传进度" data-complete={task.bytes_confirmed === task.total_bytes} />
    </div>}
  </div>
}

function FileDetailsButton({ task, expanded, controls, onToggle }: {
  task: UploadQueueTask; expanded: boolean; controls: string; onToggle: () => void
}) {
  const { state, files_succeeded: succeeded, files_failed: failed } = task
  const result = isFileResult(state) ? uploadStateLabel(state) : null
  // A task can fail during submission even if every file uploaded successfully.
  // Merge identical labels, but never infer the task outcome from the file counters.
  const sharesResult = (state === 'succeeded' && succeeded > 0 && !failed) || (state === 'failed' && failed > 0 && !succeeded)
  const hasCounts = succeeded > 0 || failed > 0
  const mixed = state === 'partial' && succeeded > 0 && failed > 0
  const action = expanded ? '收起文件明细' : '展开文件明细'
  const accessible = [action, result && `任务${result}`, succeeded > 0 && `${succeeded} 个文件成功`, failed > 0 && `${failed} 个文件失败`].filter(Boolean).join('，')
  return <button type="button" className={styles.detailToggle} onClick={onToggle} aria-expanded={expanded} aria-controls={controls} aria-label={accessible} title={action}>
    {result && !sharesResult && <span className={styles.taskResult} data-state={state}>{state !== 'partial' && hasCounts ? `任务${result}` : result}</span>}
    {!result && !hasCounts && '文件明细'}
    {succeeded > 0 && <span className={styles.count} title="成功文件数"><CircleCheck size={13} aria-hidden="true" />{!mixed && (sharesResult ? '成功' : '文件成功')}<b>{succeeded}</b></span>}
    {failed > 0 && <span className={`${styles.count} ${styles.failure}`} title="失败文件数"><CircleX size={13} aria-hidden="true" />{!mixed && (sharesResult ? '失败' : '文件失败')}<b>{failed}</b></span>}
    <ChevronDown className={styles.detailChevron} size={13} aria-hidden="true" />
  </button>
}

function isFileResult(state: string) {
  return state === 'succeeded' || state === 'failed' || state === 'partial'
}

function SessionLink({ id }: { id: number }) {
  return <Link href={recordingEditorHref(id)}><Clapperboard />场次 #{id}</Link>
}
function PublicationLink({ bvid }: { bvid: string }) {
  return <a href={`https://www.bilibili.com/video/${encodeURIComponent(bvid)}`} rel="noreferrer" target="_blank"><ExternalLink />{bvid}</a>
}
function StreamContext({ task }: { task: UploadQueueTask }) {
  return <>
    {task.streamer_name && <span title="直播间"><Radio /><span className={styles.srOnly}>直播间：</span>{task.streamer_name}</span>}
    {task.template_name && <span title="投稿模板"><LayoutTemplate /><span className={styles.srOnly}>模板：</span>{task.template_name}</span>}
  </>
}
function CreatedAt({ task }: { task: UploadQueueTask }) {
  return Number.isFinite(task.created_at) && <time title="创建时间" dateTime={new Date(task.created_at).toISOString()}><Clock3 /><span className={styles.srOnly}>创建于 </span>{dateTime(task.created_at)}</time>
}
function LineInfo({ line }: { line: UploadQueueTask['upload_line'] }) {
  return line
    ? <span className={styles.route} aria-label="上传线路"><Tag size="small" color={line.mode === 'fallback' ? 'orange' : 'grey'}>{line.name ?? '线路未知'}</Tag><span>{lineModeLabels[line.mode]}</span></span>
    : <span className={styles.route}><Route size={13} aria-hidden="true" />待选线</span>
}
function TaskLinks({ task, session, publication }: { task: UploadQueueTask; session: boolean; publication: boolean }) {
  const id = session ? task.session_id : null
  const bvid = publication ? task.bvid : null
  if (id == null && !bvid) return null
  return <div className={styles.destination}>
    {id != null && <SessionLink id={id} />}
    {id != null && bvid && <ArrowRight aria-hidden="true" />}
    {bvid && <PublicationLink bvid={bvid} />}
  </div>
}

function isQueueLane(lane: QueueLane) { return lane === 'fifo' || lane === 'unranked' }

function FileRows({ task, files }: { task: UploadQueueTask; files: UploadQueueFile[] }) {
  const speedFile = averageFileSpeed(task.file_rate_basis) != null ? task.file_rate_basis?.name : null
  const processing = task.processing
  const manifest = task.source === 'manual'
  const withNotes = files.some(file => file.retries > 0 || file.error)
  const rows = <ol className={styles.files} aria-label="文件清单">
    {[...files].sort((a, b) => a.order - b.order || a.id.localeCompare(b.id)).map(file => {
      const current = file.name === task.current_file
      return <li key={file.id}>
        <span className={styles.fileNumber}>#{file.order}</span>
        <span className={styles.fileEntry}><span className={styles.fileName}><FileVideo size={14} aria-hidden="true" />{file.name}</span>
          {current && <span className={styles.fileRole}>当前文件</span>}
          {processing?.file === file.name && <span className={styles.fileRole}>后处理文件</span>}
          {speedFile === file.name && <span className={styles.fileRole} title="文件均速取自此文件"><Gauge size={12} aria-hidden="true" />测速文件</span>}
        </span>
        <span className={styles.fileState} data-state={file.state}>{uploadStateLabel(file.state)}</span>
        <span className={styles.fileVolume}><Bytes confirmed={file.bytes_confirmed} total={file.total_bytes} showBar /></span>
        {(file.retries > 0 || file.error) && <span className={styles.fileNote}>
          {file.retries > 0 && <span>文件重试 {file.retries} 次</span>}{file.error && <span className={styles.failure}>{file.error}</span>}
        </span>}
      </li>
    })}
  </ol>
  if (!manifest) return rows
  return <div className={styles.manifest} data-has-notes={withNotes}>
    <div className={styles.manifestHead} aria-hidden="true">
      <span>文件明细</span><span>状态</span><span>上传进度</span>{withNotes && <span>重试与错误</span>}
    </div>
    {rows}
  </div>
}

function TaskRow({ task, lane, expanded, onToggle, onDeleted }: { task: UploadQueueTask; lane: QueueLane; expanded: boolean; onToggle: () => void; onDeleted?: (id: string) => void }) {
  const detailsId = useId()
  const [deleting, setDeleting] = useState(false)
  const [deleteVisible, setDeleteVisible] = useState(false)
  const [deleteError, setDeleteError] = useState<string | null>(null)
  const { mutate } = useSWRConfig()
  const detail = usePolledKey(expanded && task.files == null ? ['upload-task', task.id] as const : null,
    ([, id]) => fetchUploadQueueTask(id),
    (latest, err) => expandedTaskFilesPollInterval(expanded, task, latest, err),
    {
      refreshWhenHidden: false,
      revalidateOnFocus: isUploadTaskActive(task),
      dedupingInterval: 800,
    })
  const files = expanded ? task.files ?? detail.data?.files : undefined
  const featureSession = task.source === 'clip' || task.source === 'ha_resume'
  const featurePublication = task.source === 'clip' || task.source === 'ha_append'
  const label = rowStatus(task, lane)
  const step = task.processing
  const listedNames = new Set(files?.map(file => file.name))
  const speed = averageFileSpeed(task.file_rate_basis)
  const rateFile = speed == null ? null : task.file_rate_basis?.name
  const hasVolume = task.total_bytes != null || task.bytes_confirmed > 0
  const line = task.upload_line
  // Name each file once, even if it is being uploaded, processed and measured.
  const names = new Map<string, string[]>()
  for (const [name, role] of [[task.current_file, '当前文件'], [step?.file, '后处理文件'], [rateFile, '测速文件']] as const) {
    if (name && !listedNames.has(name)) names.set(name, [...(names.get(name) ?? []), role])
  }
  const problem = task.error || (task.state === 'unknown' ? '请核对稿件列表确认提交结果。' : task.state === 'interrupted' ? '服务重启时任务尚未完成。' : null)
  const showProblem = problem && !files?.some(f => f.error === problem)
  const manual = task.source === 'manual'
  const stackResult = lane === 'attention'
  const detailsButton = <FileDetailsButton task={task} expanded={expanded} controls={detailsId} onToggle={onToggle} />
  const canDelete = ['failed', 'partial', 'interrupted', 'unknown', 'paused', 'cancelled', 'skipped'].includes(task.state) && !task.bvid
  async function deleteRecord() {
    setDeleting(true)
    setDeleteError(null)
    try {
      await deleteUploadQueueRecord(task.id)
      setDeleteVisible(false)
      await mutate(['upload-task', task.id] as const, undefined, { revalidate: false })
      onDeleted?.(task.id)
      await mutate((key) => Array.isArray(key) && key[0] === 'upload-queue', undefined, { revalidate: true })
    } catch (error) {
      setDeleteError(error instanceof Error ? error.message : String(error))
    } finally {
      setDeleting(false)
    }
  }
  const deleteButton = canDelete && <button type="button" className={`${styles.detailToggle} ${styles.deleteToggle}`} disabled={deleting} onClick={() => setDeleteVisible(true)} title="删除该任务记录">
    <Trash2 size={13} aria-hidden="true" />删除记录
  </button>
  const deleteModal = canDelete && <FormDialog
    title="删除任务记录"
    visible={deleteVisible}
    size="sm"
    closable={!deleting}
    okText="删除"
    okType="danger"
    confirmLoading={deleting}
    onOk={deleteRecord}
    onCancel={() => { if (!deleting) { setDeleteVisible(false); setDeleteError(null) } }}
  >
    <p style={{ margin: '0 0 8px' }}>将从上传队列中删除该任务的记录（含文件明细）。<strong>不会删除已生成的录像文件</strong>，已投稿的稿件也不受影响。</p>
    {deleteError && <p style={{ margin: 0, color: 'var(--semi-color-danger)' }} role="alert">{deleteError}</p>}
  </FormDialog>
  const notes = (task.retries > 0 || task.next_retry_at != null || showProblem) && <div className={styles.note}>
    {showProblem && <span><TriangleAlert size={13} aria-hidden="true" />{problem}</span>}
    {task.next_retry_at != null && <span><Timer size={13} aria-hidden="true" />下次重试 <time dateTime={new Date(task.next_retry_at).toISOString()}>{dateTime(task.next_retry_at)}</time></span>}
    {task.retries > 0 && <span><RotateCcw size={13} aria-hidden="true" />已重试 {task.retries} 次</span>}
  </div>
  const queued = isQueueLane(lane)
  const clip = task.source === 'clip'
  const live = task.source === 'sync'
  const showLine = !queued && !live && (!!line || task.phase === 'initializing')
  const hasTransfer = names.size > 0 || showLine || hasVolume || speed != null || !!step
  const phaseTag = label && !isFileResult(task.state) && <Tag size="small" color={uploadStateMeta[task.state]?.tone ?? 'grey'}>{label}</Tag>
  const links = <TaskLinks task={task} session={featureSession} publication={featurePublication} />
  const fileNames = [...names].map(([name, roles]) => <span className={styles.fileName} key={name} title={roles.join('、')}><FileVideo size={14} aria-hidden="true" />
        {name !== task.current_file && <span className={styles.fileRole}>{roles[0]}</span>}{name}</span>)
  const processing = step && <div className={styles.processing}><Link href={`/outputs?task=${encodeURIComponent(task.id)}`}><Layers size={13} aria-hidden="true" />{step.state === 'running' && label === uploadPhaseLabel(step.operation) ? '处理记录' : `${uploadPhaseLabel(step.operation)}记录`}</Link>
      {step.total_ms != null && step.total_ms > 0 && <progress max={step.total_ms} value={step.processed_ms} aria-label="后处理进度" />}
      <span>{formatSpan(step.processed_ms)} / {step.total_ms == null ? '时长未知' : formatSpan(step.total_ms)}</span>
    </div>
  const transfer = hasTransfer && <div className={styles.transfer}>
    {(showLine || names.size > 0) && <div className={styles.transferMeta}>{fileNames}{showLine && <LineInfo line={line} />}</div>}
    <TransferMeter task={task} />
    {processing}
  </div>
  return <article className={styles.task} data-lane={lane}>
    {queued ? <>
      <div className={styles.identity}>
        {lane === 'fifo' && <span className={styles.queuePosition} aria-label={`组内排队第 ${task.queue_position} 位`}>{task.queue_position}</span>}
        <div className={styles.nameBlock}>
          <div className={styles.titleLine}><strong>{task.title || '未命名任务'}</strong></div>
          {(task.streamer_name || task.template_name) && <div className={styles.context}><StreamContext task={task} /></div>}
        </div>
      </div>
      <div className={styles.queueRefs}><TaskLinks task={task} session publication /></div>
      <div className={styles.queueRoute}><LineInfo line={line} /></div>
      <div className={styles.queueTime}><CreatedAt task={task} /></div>
    </> : <div className={styles.taskMain}>
      <div className={styles.identity}>
        <div className={styles.nameBlock}>
          <div className={styles.titleLine}><strong>{task.title || '未命名任务'}</strong>{!live && phaseTag}</div>
          {!clip && links}
          <div className={styles.context}>
            <StreamContext task={task} />
            {!featureSession && task.session_id != null && <SessionLink id={task.session_id} />}
            {!featurePublication && task.bvid && <PublicationLink bvid={task.bvid} />}
            <CreatedAt task={task} />
          </div>
          {!manual && !stackResult && notes}
        </div>
      </div>
      {clip ? <div className={styles.clipFlow}>{links}{transfer}</div>
        : live ? <>
          <div className={styles.liveSegment}>{phaseTag}{fileNames}{processing}</div>
          <div className={styles.liveTransmission}>
            {(line || task.phase === 'initializing') && <LineInfo line={line} />}
            <TransferMeter task={task} />
          </div>
        </> : transfer}
      {manual && !stackResult && notes && <div className={styles.actionInfo}>{notes}</div>}
    </div>}
    {stackResult ? <div className={styles.resultStack}>
      {detailsButton}
      {deleteButton}
      {notes && <div className={styles.actionInfo}>{notes}</div>}
    </div> : <>{detailsButton}{deleteButton && <div className={styles.taskActions}>{deleteButton}</div>}</>}
    {queued && (transfer || notes) && <div className={styles.queueExtra}>{transfer}{notes}</div>}
    <div id={detailsId} className={styles.fileDetails} hidden={!expanded}>
      {expanded && <>
        {detail.error && !task.files && <div className={styles.detailMessage} role="status">明细读取失败：{detail.error instanceof Error ? detail.error.message : String(detail.error)}<button type="button" onClick={() => void detail.mutate()}>重试</button></div>}
        {files ? (files.length ? <FileRows files={files} task={task} /> : <p className={styles.detailMessage}>此任务暂无文件明细。</p>)
          : !detail.error && <p className={styles.detailMessage} role="status">正在读取文件明细…</p>}
      </>}
    </div>
    {deleteModal}
  </article>
}

export function UploadTaskList({ tasks, onDeleted }: { tasks: UploadQueueTask[]; onDeleted?: (id: string) => void }) {
  const [openTasks, setOpenTasks] = useState<Set<string>>(() => new Set())
  function toggle(id: string) {
    setOpenTasks(current => {
      const next = new Set(current)
      if (next.has(id)) next.delete(id)
      else next.add(id)
      return next
    })
  }
  return <div className={styles.groups}>
    {uploadSourceCards(tasks).map(({ source, count, schedulers }) => <section className={styles.sourceGroup} data-family={families[source as UploadSource]} key={source}>
      <header className={styles.cardHeader}>
        <div className={styles.sourceName}><h2><Tag size="large" color={sourceTones[source as UploadSource] ?? 'grey'}>{uploadSourceLabels[source] ?? '其他来源'}</Tag></h2><span>{count} 项</span></div>
      </header>
      {schedulers.map(group => <section key={group.key} className={styles.scheduler} aria-label={`调度池：${group.label}`}>
        {impliedScheduler[source as UploadSource] !== group.key && <div className={styles.poolCaption}><Workflow size={13} aria-hidden="true" />{group.label}</div>}
        {group.lanes.map(({ lane, tasks: rows }) => {
          const Icon = laneIcons[lane]
          return <section key={lane} className={styles.laneCard} data-lane={lane} aria-label={laneLabels[lane]}>
            <div className={styles.laneHeading}>
              <h3 className={styles.laneHeader} data-lane={lane}><Icon size={15} aria-hidden="true" />{laneLabels[lane]}<small>{rows.length}</small></h3>
              {isQueueLane(lane) ? <><span>场次 / 稿件</span><span>投稿线路</span><span>创建时间</span></>
                : source === 'clip' ? <small className={styles.columnHint}>来源场次 / 目标稿件</small>
                : source === 'sync' ? <><small className={styles.columnHint}>分段动态</small><small className={styles.columnHint}>线路与传输</small></>
                : source === 'manual' ? <><small className={styles.transferHeading}>文件 / 传输</small><small className={styles.issueHeading}>{lane === 'attention' ? '结果 / 异常' : '重试 / 异常'}</small></> : null}
            </div>
            {rows.map(task => <TaskRow key={task.id} task={task} lane={lane} expanded={openTasks.has(task.id)} onToggle={() => toggle(task.id)} onDeleted={onDeleted} />)}
          </section>
        })}
      </section>)}
    </section>)}
  </div>
}
