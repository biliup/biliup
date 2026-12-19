'use client'
import { Suspense, useState } from 'react'
import {useSearchParams} from 'next/navigation'
import Link from 'next/link'
import useSWR from 'swr'
import { Button, Spin } from '@douyinfe/semi-ui'
import { IconCloudStroked } from '@douyinfe/semi-icons'
import PageHeader from '../components/PageHeader'
import { useMe } from '@/app/lib/use-me'
import {
  fetchUploadQueue, fetchUploadQueueTask, formatUploadSpeed, uploadSourceLabels, type UploadQueueSummary,
} from '@/app/lib/upload-queue'
import {
  UploadTaskList,
  uploadQueuePollInterval,
  uploadTaskPollInterval,
} from '@/app/ui/upload-queue/UploadTaskList'
import styles from '@/app/ui/upload-queue/upload-queue.module.scss'
import dc from '@/app/ui/data-card.module.scss'

const PAGE_SIZE = 25

export default function UploadQueuePage() {
  return <Suspense><UploadQueueContent/></Suspense>
}
function UploadQueueContent() {
  const params=useSearchParams(),focusedTask=params.get('task')
  const { can } = useMe()
  const canView = can('file.view')
  const [source, setSource] = useState('')
  const [state, setState] = useState('')
  const [offset, setOffset] = useState(0)
  const [queuePollMs, setQueuePollMs] = useState(0)
  const [focusPollMs, setFocusPollMs] = useState(0)
  const queue = useSWR(canView && !focusedTask ? ['upload-queue', source, state, offset] as const : null,
    ([, source, state, offset]) => fetchUploadQueue({ source, state, limit: PAGE_SIZE, offset }),
    { refreshInterval: queuePollMs, refreshWhenHidden: false, dedupingInterval: 800 })
  const focus = useSWR(canView && focusedTask ? ['upload-task', focusedTask] as const : null,
    ([, id]) => fetchUploadQueueTask(id),
    { refreshInterval: focusPollMs, refreshWhenHidden: false, dedupingInterval: 800 })
  const wantedQueuePollMs = uploadQueuePollInterval(queue.data, queue.error)
  if (wantedQueuePollMs !== queuePollMs) setQueuePollMs(wantedQueuePollMs)
  const wantedFocusPollMs = uploadTaskPollInterval(focus.data, focus.error)
  if (wantedFocusPollMs !== focusPollMs) setFocusPollMs(wantedFocusPollMs)
  const { error: connectionError, isLoading: loading, mutate } = focusedTask ? focus : queue
  const data = focusedTask ? focus.data : queue.data
  const changeSource = (value: string) => { setSource(value); setOffset(0) }
  const changeState = (value: string) => { setState(value); setOffset(0) }
  const tasks = focusedTask ? (focus.data ? [focus.data] : []) : queue.data?.tasks ?? []
  const total = focusedTask ? tasks.length : queue.data?.total ?? 0
  const maxOffset = Math.max(0, Math.ceil(total / PAGE_SIZE) - 1) * PAGE_SIZE
  if (!focusedTask && queue.data && offset > maxOffset) setOffset(maxOffset)

  return <>
    <PageHeader icon={<IconCloudStroked size="large" />} title="上传队列" />
    <div className={dc.content}>
      {!canView ? <div className={styles.notice}>需要“文件查看”权限才能查看上传队列。</div> : <>
        {!focusedTask && <QueueOverview summary={queue.data?.summary} />}

        {connectionError && <div className={`${styles.notice} ${styles.connectionNotice}`} role="status">
          <strong>队列连接中断</strong><span>{String(connectionError instanceof Error ? connectionError.message : connectionError)}。页面会继续重试。</span>
          <Button size="small" onClick={() => void mutate()}>立即重试</Button>
        </div>}
        {!focusedTask && queue.data?.error && <div className={`${styles.notice} ${styles.persistenceNotice}`} role="status">
          <strong>监控记录异常</strong><span>{queue.data.error}</span>
        </div>}

        <section className={styles.panel}>
          <div className={styles.toolbar}>
            {focusedTask?<Link href="/upload-queue">全部上传任务</Link>:<><label>来源<select value={source} onChange={event => changeSource(event.target.value)}>
              <option value="">全部来源</option>
              {Object.entries(uploadSourceLabels).map(([value, label]) => <option key={value} value={value}>{label}</option>)}
            </select></label>
            <label>状态<select value={state} onChange={event => changeState(event.target.value)}>
              <option value="">全部状态</option><option value="queued">等待中</option><option value="running">运行中</option>
              <option value="retrying">重试中</option><option value="submitting">提交稿件</option><option value="succeeded">成功</option>
              <option value="partial">部分成功</option><option value="failed">失败</option><option value="interrupted">已中断</option>
              <option value="unknown">结果未知</option><option value="cancelled">已取消</option><option value="paused">已暂停</option>
              <option value="skipped">未投稿</option>
            </select></label>
            </>}<span className={styles.polling}>{connectionError ? '等待重新连接' : '自动更新'}</span>
          </div>

          {!data && loading ? <div className={styles.loading}><Spin /><span>正在读取上传队列…</span></div>
            : tasks.length > 0 ? <UploadTaskList tasks={tasks} />
              : data ? <div className={styles.empty}><strong>当前没有上传任务</strong><span>调整来源或状态筛选，或等待新投稿任务进入队列。</span></div>
                : connectionError ? <div className={styles.empty}>暂时无法读取上传队列。</div>
                  : <div className={styles.loading}><Spin /></div>}

          {!focusedTask&&<footer className={styles.pager}>
            <span>共 {total} 项 · {tasks.length ? `${offset + 1}–${Math.min(offset + tasks.length, total)}` : '0'}</span>
            <div><Button size="small" disabled={offset === 0} onClick={() => setOffset(Math.max(0, offset - PAGE_SIZE))}>上一页</Button>
              <Button size="small" disabled={offset + PAGE_SIZE >= total} onClick={() => setOffset(offset + PAGE_SIZE)}>下一页</Button></div>
          </footer>}
        </section>
      </>}
    </div>
  </>
}

const overviewMetrics = [
  ['uploading', '上传中'], ['working', '处理与提交'], ['queued', '排队中'],
  ['waiting', '等待恢复'], ['attention', '需要关注'],
] as const

function QueueOverview({ summary }: { summary?: UploadQueueSummary }) {
  return <section className={styles.summary} aria-label="全局队列概览">
    <header className={styles.overviewHeader}>
      <h2>全局队列概览</h2>
      <span>总上传速度 <strong>{summary ? formatUploadSpeed(summary.speed_bytes_per_sec) : '—'}</strong></span>
    </header>
    <div className={styles.overviewBand} aria-hidden="true">
      {overviewMetrics.map(([key]) => (summary?.[key] ?? 0) > 0 &&
        <span key={key} data-metric={key} style={{ flexGrow: summary![key] }} />)}
    </div>
    <dl className={styles.overviewLegend}>
      {overviewMetrics.map(([key, label]) => <div key={key} data-metric={key}>
        <dt>{label}</dt><dd>{summary?.[key] ?? '—'}</dd>
      </div>)}
    </dl>
  </section>
}
