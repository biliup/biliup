'use client'
import React, { useMemo, useState } from 'react'
import useSWR from 'swr'
import {
  Button,
  Empty,
  Popconfirm,
  Select,
  Spin,
  Tag,
  Toast,
  Tooltip,
  Typography,
} from '@douyinfe/semi-ui'
import { IconDeleteStroked, IconEdit2Stroked, IconPause, IconPlay, IconSend, IconVideo } from '@douyinfe/semi-icons'
import { useRouter } from 'next/navigation'
import { fetcher } from '@/app/lib/api-streamer'
import { platformName } from '@/app/lib/status'
import { useIsMobile } from '@/app/lib/useIsMobile'
import {
  DESIRED_STATE_SINCE,
  FLEET_REFRESH_MS,
  FLEET_ROOMS_KEY,
  stopSourceRoom,
  monitorLabel,
  type RoomIntake,
  deleteRoom,
  errorMessage,
  forceRelease,
  pauseRoom,
  quoteLabels,
  type FleetNode,
  type FleetRoom,
  type FleetRooms,
  type FleetTemplate,
  type RoomStatus,
} from '@/app/lib/use-fleet'
import AssignModal from './AssignModal'
import styles from './page.module.scss'
import labelStyles from './labels.module.scss'

const { Text } = Typography

const STATUS: Record<RoomStatus, { label: string; color: React.ComponentProps<typeof Tag>['color']; hint: string }> = {
  waiting: { label: '等待节点', color: 'grey', hint: '有余量且满足房间要求的节点会自动领取' },
  unassigned: { label: '未分派', color: 'grey', hint: '没有节点在录，分派到节点后开始监控' },
  releasing: { label: '迁移中', color: 'orange', hint: '正在迁移房间' },
  deleting: { label: '删除中', color: 'orange', hint: '已删除，等节点停录并确认释放' },
  offline: { label: '节点离线', color: 'grey', hint: '节点离线；它上线时按分派接着录，离线期间它仍按本地缓存在录' },
  outdated: {
    label: '节点协议旧',
    color: 'red',
    hint: `节点的 Fleet 协议版本低于 ${DESIRED_STATE_SINCE}，收不了房间，请先升级 biliup`,
  },
  syncing: { label: '下发中', color: 'blue', hint: '已下发，节点还没确认' },
  failed: { label: '落地失败', color: 'red', hint: '节点没能按分派录这个房间' },
  monitoring: { label: '监控中', color: 'green', hint: '节点在监控，未开播' },
  recording: { label: '录制中', color: 'red', hint: '节点正在录' },
  paused: { label: '已暂停', color: 'amber', hint: '已暂停监控' },
}

const FILTER_ALL = 'all'
const FILTER_NONE = 'none'
const FILTER_PENDING = 'pending'
const FILTER_LABELS = 'labels'

export default function RoomsPanel({
  nodes,
  templates,
  canManage,
  creating,
  onChanged,
}: {
  nodes: FleetNode[]
  templates: FleetTemplate[]
  canManage: boolean
  /** 空列表里的「新建房间」按钮（同页头那个） */
  creating: React.ReactNode
  /** 分派变了：节点卡片上的房间数跟着刷新 */
  onChanged: () => void
}) {
  /** 表格要约 640px 宽；窗口窄到侧栏展开后放不下时改用卡片 */
  const compact = useIsMobile(960)
  const { data, error, isLoading, mutate } = useSWR<FleetRooms>(FLEET_ROOMS_KEY, fetcher, {
    refreshInterval: FLEET_REFRESH_MS,
  })
  const [query, setQuery] = useState('')
  const [filter, setFilter] = useState<string>(FILTER_ALL)
  const [assigning, setAssigning] = useState<FleetRoom | null>(null)

  const nodeById = useMemo(() => new Map(nodes.map((n) => [n.id, n])), [nodes])
  const templateById = useMemo(() => new Map(templates.map((t) => [t.id, t])), [templates])
  const router = useRouter()
  const refresh = () => {
    mutate().catch(() => undefined)
    onChanged()
  }

  const rooms = useMemo(() => data?.rooms ?? [], [data])
  const counts = useMemo(() => {
    const byNode = new Map<number, number>()
    let none = 0
    let pending = 0
    let labels = 0
    for (const room of rooms) {
      if (room.node_id === null) none++
      else byNode.set(room.node_id, (byNode.get(room.node_id) ?? 0) + 1)
      if (room.releasing_node_id !== null) pending++
      if (room.labels_missing?.length) labels++
    }
    return { byNode, none, pending, labels }
  }, [rooms])

  const filtered = useMemo(() => {
    const q = query.trim().toLowerCase()
    return rooms.filter((room) => {
      const okFilter =
        filter === FILTER_ALL ||
        (filter === FILTER_NONE && room.node_id === null) ||
        (filter === FILTER_PENDING && room.releasing_node_id !== null) ||
        (filter === FILTER_LABELS && (room.labels_missing?.length ?? 0) > 0) ||
        String(room.node_id) === filter ||
        String(room.releasing_node_id) === filter
      const okQuery = !q || room.remark.toLowerCase().includes(q) || room.url.toLowerCase().includes(q)
      return okFilter && okQuery
    })
  }, [rooms, query, filter])

  const pending = data?.intake ?? []
  const sourceId = (s: number) => s || nodes.find(n => n.local)?.id || 0
  const shownPending = pending.filter(r => (filter === FILTER_ALL || filter === FILTER_PENDING || String(sourceId(r.source)) === filter) && (r.remark+' '+r.url).toLowerCase().includes(query.trim().toLowerCase()))
  const nodeName = (id: number | null) => (id === null ? null : (nodeById.get(id)?.name ?? `节点 ${id}`))

  const run = async (action: () => Promise<unknown>, ok: string) => {
    try {
      await action()
      Toast.success(ok)
    } catch (e) {
      Toast.error({ content: errorMessage(e), duration: 6 })
    }
    refresh()
  }

  const remove = async (room: FleetRoom, force: boolean) => {
    try {
      const pending = await deleteRoom(room.id, force)
      if (pending) Toast.info(`已删除，等 ${nodeName(pending.releasing_node_id) ?? '节点'} 停录后清掉`)
      else Toast.success('已删除')
    } catch (e) {
      Toast.error({ content: errorMessage(e), duration: 6 })
    }
    refresh()
  }

  const statusTag = (room: FleetRoom) => {
    const s = STATUS[room.status]
    const hint = room.status === 'releasing' && room.releasing_node_id !== null
      ? `等待「${nodeName(room.releasing_node_id)}」停录${room.node_id !== null ? `，再交给「${nodeName(room.node_id)}」` : ''}`
      : room.status === 'failed' && room.error ? `${s.hint}：${room.error}` : s.hint
    return (
      <Tooltip content={hint}>
        <Tag size="small" color={s.color}>
          {s.label}
        </Tag>
      </Tooltip>
    )
  }

  const labelsTag = (room: FleetRoom) => {
    const missing = room.labels_missing ?? []
    if (!missing.length) return null
    return (
      <Tooltip
        content={`${nodeName(room.node_id) ?? '当前节点'} 缺少房间要求的标签${quoteLabels(missing)}；${room.auto_node ? '符合条件的节点可在空闲时接手' : '固定房间需要手动迁移'}`}
      >
        <Tag size="small" color="orange">
          标签不满足
        </Tag>
      </Tooltip>
    )
  }

  const requiredTags = (room: FleetRoom) =>
    room.required_labels?.length ? (
      <span className={labelStyles.required} aria-label={`要求的标签：${room.required_labels.join('、')}`}>
        {room.required_labels.map((label) => (
          <Tag key={label} size="small" color="violet">
            {label}
          </Tag>
        ))}
      </span>
    ) : null

  const nodeTag = (name: string, online?: boolean | null) => (
    <Tag size="small" color={online ? 'green' : 'grey'}>
      <span className={styles.nodeTagName} title={online == null ? name : `${name}（${online ? '在线' : '离线'}）`}>
        {name}
      </span>
    </Tag>
  )
  const nodeCell = (room: FleetRoom) => {
    const target = nodeName(room.node_id)
    const from = nodeName(room.releasing_node_id)
    return (
      <span className={styles.roomNode}>
        <span className={styles.roomPlacement}>
          <span>{room.auto_node ? '自动' : target ? '固定' : '不分派'}</span>
          {from && nodeTag(from, room.releasing_online)}
          {from && target && <span aria-hidden="true">→</span>}
          {target && nodeTag(target, room.node_id !== null && nodeById.get(room.node_id)?.online)}
        </span>
        {from && (
          <Text type={room.releasing_online === false ? 'warning' : 'tertiary'} size="small">
            {room.releasing_online === false ? `等待「${from}」上线停录` : `等待「${from}」停录`}
          </Text>
        )}
      </span>
    )
  }

  const templateName = (room: FleetRoom) =>
    room.template_id === null ? '不投稿' : (templateById.get(room.template_id)?.template_name ?? `模板 ${room.template_id}`)

  const actions = (room: FleetRoom) => {
    if (!canManage) return null
    if (room.deleted_at !== null) {
      return (
        <Popconfirm
          title="不等节点释放，直接删掉？"
          content={`${nodeName(room.releasing_node_id)} 如果其实还在录，它会一直录到重新连上控制面`}
          okType="danger"
          onConfirm={() => remove(room, true)}
        >
          <Button size="small" type="danger" theme="borderless">
            强制删除
          </Button>
        </Popconfirm>
      )
    }
    return (
      <>
        {room.releasing_node_id !== null ? (
          <Popconfirm
            title="强制迁移？"
            content={`不等 ${nodeName(room.releasing_node_id)} 确认释放就交给 ${nodeName(room.node_id) ?? '—'}。它如果其实还在录，两边会同时录这个房间（重复录制与投稿），直到它重新连上控制面才停`}
            okType="danger"
            okText="强制迁移"
            onConfirm={() => run(() => forceRelease(room.id), '已强制迁移')}
          >
            <Button size="small" type="danger" theme="borderless">
              强制
            </Button>
          </Popconfirm>
        ) : null}
        <Button theme="borderless" type="primary" icon={<IconEdit2Stroked />} aria-label="编辑" title="编辑"
          onClick={() => router.push(`/nodes/room?id=${room.id}`)} />
        <Button
          theme="borderless"
          type="primary"
          icon={<IconSend />}
          aria-label={room.node_id !== null ? '迁移' : '分派'}
          title={room.node_id !== null ? '迁移到其他节点' : '分派到节点'}
          onClick={() => setAssigning(room)}
        />
        <Button
          theme="borderless"
          type="tertiary"
          icon={room.paused ? <IconPlay /> : <IconPause />}
          aria-label={room.paused ? '恢复' : '暂停'}
          title={room.paused ? '恢复监控' : '暂停监控'}
          onClick={() => run(() => pauseRoom(room.id, !room.paused), room.paused ? '已请求恢复' : '已请求暂停')}
        />
        <Popconfirm
          title={`删除房间「${room.remark}」？`}
          content={
            room.node_id !== null
              ? `「${nodeName(room.node_id)}」会停止录制并移除这个房间，已录的文件保留。`
              : '此操作不可逆'
          }
          okType="danger"
          onConfirm={() => remove(room, false)}
        >
          <Button theme="borderless" type="danger" icon={<IconDeleteStroked />} aria-label="删除" title="删除" />
        </Popconfirm>
      </>
    )
  }

  const unseen = nodes.filter(n => !n.local && !n.summary).map(n => `「${n.name}」`).join('、')
  const sourceNode = (r: RoomIntake) => r.source === 0 ? (data?.controller_name ?? '控制面') : (nodeById.get(r.source)?.name ?? `节点 ${r.source}`)
  const sourceStatus = (r: RoomIntake) => (
    <Tag size="small" color={r.online === false ? 'grey' : r.status === 'Working' ? 'red' : r.status === 'Pause' ? 'amber' : 'blue'}>
      {r.online === false ? '节点离线' : monitorLabel(r.status)}
    </Tag>
  )
  const sourceInfo = (r: RoomIntake) => (
    <>
      <div className={styles.roomName}>{r.remark || r.url}</div>
      <div className={styles.roomUrl}>{r.url}</div>
      <Text type="tertiary" size="small">
        {r.online === false && r.status ? `上次上报：${monitorLabel(r.status)} · ` : ''}
        {r.stop_requested && !(r.online && r.status === 'Pause') ? `等待「${sourceNode(r)}」暂停`
          : r.blocked || (r.source_only ? `仅在「${sourceNode(r)}」运行` : '正在同步')}
      </Text>
    </>
  )
  const sourceActions = (r: RoomIntake) => {
    const proto = nodeById.get(r.source)?.proto
    return (
      <>
        {r.source !== 0 && proto != null && proto < 8 ? <Text size="small" type="tertiary">请在「{sourceNode(r)}」暂停</Text> : (
          <Button type="warning" size="small" disabled={r.stop_requested || (r.online === true && r.status === 'Pause')}
            icon={<IconPause />} onClick={() => run(() => stopSourceRoom(r), '已请求暂停，请以节点上报状态为准')}>暂停</Button>
        )}
      </>
    )
  }
  let body: React.ReactNode
  if (!data && isLoading) {
    body = (
      <div className={styles.center}>
        <Spin size="large" />
      </div>
    )
  } else if (!data) {
    body = (
      <div className={styles.center}>
        <Empty title="加载失败" description={errorMessage(error) || '无法获取房间列表'} />
        <Button onClick={refresh} style={{ marginTop: 12 }}>
          重试
        </Button>
      </div>
    )
  } else if (rooms.length + pending.length === 0) {
    body = (
      <div className={styles.center}>
        <Empty
          image={<IconVideo size="extra-large" style={{ color: 'var(--semi-color-text-3)' }} />}
          title={unseen ? `等待${unseen}首次上报房间` : "还没有房间"}
          description={
            canManage
              ? '添加直播间后由节点自动领取，也可以固定到指定节点。'
              : '管理员添加房间后会显示在这里'
          }
        />
        {canManage ? <div style={{ marginTop: 12 }}>{creating}</div> : null}
      </div>
    )
  } else if (filtered.length + shownPending.length === 0) {
    body = (
      <div className={styles.center}>
        <Empty title="没有匹配的房间" description="调整搜索或筛选条件试试" />
      </div>
    )
  } else if (compact) {
    body = (
      <div className={styles.roomCards}>
        {shownPending.map(r => (
          <article key={`s:${r.source}:${r.local_id}`} className={styles.roomCard} aria-label={`${sourceNode(r)} 的房间 ${r.remark}`}>
            <div className={styles.roomCardHead}>{sourceStatus(r)}{nodeTag(sourceNode(r), r.online)}</div>
            {sourceInfo(r)}
            {canManage && <div className={styles.roomCardActions}>{sourceActions(r)}</div>}
          </article>
        ))}
        {filtered.map((room) => (
          <article key={room.id} className={styles.roomCard} aria-label={`房间 ${room.remark}`}>
            <div className={styles.roomCardHead}>
              {statusTag(room)}
              {labelsTag(room)}
              <Text strong ellipsis={{ showTooltip: true }} className={styles.roomName}>
                {room.remark}
              </Text>
            </div>
            <Text type="tertiary" size="small" className={styles.roomUrl}>
              {room.url}
            </Text>
            <div className={styles.roomCardMeta}>
              <span>节点：{nodeCell(room)}</span>
              <span>模板：{templateName(room)}</span>
              {room.required_labels?.length ? <span>要求：{requiredTags(room)}</span> : null}
            </div>
            {canManage ? <div className={styles.roomCardActions}>{actions(room)}</div> : null}
          </article>
        ))}
      </div>
    )
  } else {
    body = (
      <div className={styles.tableWrap}>
        <table className={styles.roomTable}>
          <thead>
            <tr>
              <th>状态</th>
              <th>房间</th>
              <th>节点</th>
              <th>投稿模板</th>
              {canManage ? <th style={{ textAlign: 'right' }}>操作</th> : null}
            </tr>
          </thead>
          <tbody>
            {shownPending.map(r => (
              <tr key={`s:${r.source}:${r.local_id}`} aria-label={`${sourceNode(r)} 的房间 ${r.remark}`}>
                <td>{sourceStatus(r)}</td>
                <td className={styles.roomMain}>{sourceInfo(r)}</td>
                <td>{nodeTag(sourceNode(r), r.online)}</td>
                <td>—</td>
                {canManage && <td><div className={styles.rowActions}>{sourceActions(r)}</div></td>}
              </tr>
            ))}
            {filtered.map((room) => (
              <tr key={room.id} aria-label={`房间 ${room.remark}`}>
                <td>
                  <div className={labelStyles.required}>
                    {statusTag(room)}
                    {labelsTag(room)}
                  </div>
                </td>
                <td className={styles.roomMain}>
                  <div className={styles.roomName}>
                    {room.remark} {requiredTags(room)}
                  </div>
                  <div className={styles.roomSub}>
                    <Text type="tertiary" size="small">
                      {platformName(room.url)}
                    </Text>{' '}
                    <Text type="tertiary" size="small" className={styles.roomUrl}>
                      {room.url}
                    </Text>
                  </div>
                </td>
                <td>{nodeCell(room)}</td>
                <td>
                  <Text size="small">{templateName(room)}</Text>
                </td>
                {canManage ? (
                  <td>
                    <div className={styles.rowActions}>{actions(room)}</div>
                  </td>
                ) : null}
              </tr>
            ))}
          </tbody>
        </table>
      </div>
    )
  }

  const filterOptions = [
    { value: FILTER_ALL, label: `全部节点（${rooms.length + pending.length}）` },
    { value: FILTER_NONE, label: `未分派（${counts.none}）` },
    ...(counts.pending + pending.length > 0 ? [{ value: FILTER_PENDING, label: `未同步 / 迁移中（${counts.pending + pending.length}）` }] : []),
    ...(counts.labels > 0 ? [{ value: FILTER_LABELS, label: `标签不满足（${counts.labels}）` }] : []),
    ...nodes.map((n) => ({ value: String(n.id), label: `${n.name}（${(counts.byNode.get(n.id) ?? 0) + pending.filter(r => sourceId(r.source)===n.id).length}）` })),
  ]

  return (
    <>
      {rooms.length + pending.length > 0 ? (
        <div className={styles.toolbar}>
          <label className={styles.search}>
            <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2" width="15" height="15">
              <circle cx="11" cy="11" r="7" />
              <path d="M21 21l-4.3-4.3" />
            </svg>
            <input
              type="text"
              placeholder="搜索备注 / 直播间地址"
              value={query}
              onChange={(e) => setQuery(e.target.value)}
              aria-label="搜索房间"
            />
          </label>
          <Select
            value={filter}
            onChange={(v) => setFilter(String(v))}
            optionList={filterOptions}
            className={styles.nodeFilter}
            aria-label="按节点筛选"
          />
        </div>
      ) : null}
      {unseen && (
        <div className={styles.notice} role="status">{unseen} 尚未上报。可打开{unseen}的任务平台查看或暂停录制。</div>
      )}
      {data && error ? (
        <div className={styles.notice} role="status">
          连接中断，下面是最后一次拿到的数据（{errorMessage(error)}）
        </div>
      ) : null}
      {body}
      {assigning ? (
        <AssignModal
          room={rooms.find((r) => r.id === assigning.id) ?? assigning}
          nodes={nodes}
          template={assigning.template_id !== null ? templateById.get(assigning.template_id) : undefined}
          onClose={() => setAssigning(null)}
          onDone={() => {
            setAssigning(null)
            refresh()
          }}
        />
      ) : null}
    </>
  )
}

/** 新建房间使用与本机相同的完整流程编辑页。 */
export function CreateRoomButton({ children }: { children: React.ReactElement<{ onClick?: () => void }> }) {
  const router = useRouter()
  return React.cloneElement(children, { onClick: () => router.push('/nodes/room') })
}
