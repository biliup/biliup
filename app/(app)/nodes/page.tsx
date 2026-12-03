'use client'
import { Suspense, useState } from 'react'
import { usePathname, useRouter, useSearchParams } from 'next/navigation'
import useSWR, { mutate as revalidate } from 'swr'
import { Button, Empty, Popconfirm, Select, Spin, TabPane, Tabs, Tag, Toast, Typography } from '@douyinfe/semi-ui'
import { IconPlusCircle, IconServer, IconSetting } from '@douyinfe/semi-icons'
import TaskPlatformHeader from '../status/TaskPlatformHeader'
import dc from '@/app/ui/data-card.module.scss'
import { fetcher } from '@/app/lib/api-streamer'
import { useMe } from '@/app/lib/use-me'
import { useIsMobile } from '@/app/lib/useIsMobile'
import { humDate } from '@/app/lib/utils'
import {
  FLEET_NODES_KEY,
  FLEET_REFRESH_MS,
  FLEET_ROOMS_KEY,
  FLEET_TEMPLATES_KEY,
  FLEET_TOKENS_KEY,
  disableLocalNode,
  knownLabels,
  monitorLabel, stopPendingOnNode, trustNodeSettings, type SourceMonitor,
  revokeAndReassign,
  revokeNode,
  voidToken,
  type FleetNode,
  type FleetNodes,
  type FleetRooms,
  type FleetTemplate,
  type JoinTokens,
} from '@/app/lib/use-fleet'
import NodeCard from './NodeCard'
import LocalNodeOffer from './LocalNodeOffer'
import JoinDialog from './JoinDialog'
import RoomsPanel, { CreateRoomButton } from './RoomsPanel'
import TemplatesPanel from './TemplatesPanel'
import { NodeOverrideSheet } from './FleetConfigEditor'
import RemovalNotices from './RemovalNotices'
import NodeLabels from './NodeLabels'
import AlertsPanel, { NodeAlertBadge } from './AlertsPanel'
import { useFleetAlerts } from '@/app/lib/fleet-alerts'
import { FLEET_HA_KEY, type FleetHa } from '@/app/lib/fleet-ha'
import ControllerHa from './ha/ControllerHa'
import NodeHa from './ha/NodeHa'
import PairDialog, { PairEntry } from './ha/PairDialog'
import styles from './page.module.scss'
import labelStyles from './labels.module.scss'

const { Text } = Typography

type Tab = 'nodes' | 'rooms' | 'templates' | 'alerts' | 'ha'

const TABS: Tab[] = ['nodes', 'rooms', 'templates', 'alerts', 'ha']

function NodePendingRooms() {
  const { can, me } = useMe()
  const name = me?.fleet_node?.name
  const { data, error, mutate } = useSWR<SourceMonitor[]>('/v1/node/pending', fetcher, { refreshInterval: FLEET_REFRESH_MS })
  if (error) return <div role="alert" className={styles.notice}>无法读取本机运行房间：{String(error.message || error)}</div>
  if (!data?.length) return null
  const pause = async (room: SourceMonitor) => {
    try { await stopPendingOnNode(room); Toast.success(`「${name}」已暂停`) }
    catch (e) { Toast.error((e as Error).message) }
    await mutate()
  }
  return (
    <section className={styles.roomCards} aria-label={`${name}的房间`}>
      {data.map(r => (
        <article className={styles.roomCard} key={r.local_id} aria-label={`${name} 的房间 ${r.remark}`}>
          <div className={styles.roomCardHead}><strong>{r.remark || r.url}</strong> · {monitorLabel(r.status)}</div>
          <Text size="small" type="tertiary" className={styles.roomUrl}>{r.url} · {name}</Text>
          {can('node.manage') && <div className={styles.roomCardActions}>
            <Button size="small" disabled={r.status === 'Pause'} onClick={() => pause(r)}>暂停</Button>
          </div>}
        </article>
      ))}
    </section>
  )
}

function NotController() {
  const { me } = useMe()
  const node = me?.fleet_node
  return (
    <div className={styles.center}>
      <Empty
        image={<IconServer size="extra-large" style={{ color: 'var(--semi-color-text-3)' }} />}
        title={node ? `录制节点：${node.name}` : "未连接控制面"}
        description={node ? `全部房间请到控制面「${node.controller}」的任务平台查看。` : undefined}
      />
    </div>
  )
}

function PendingTokens({ canManage }: { canManage: boolean }) {
  const { data, mutate } = useSWR<JoinTokens>(canManage ? FLEET_TOKENS_KEY : null, fetcher, {
    refreshInterval: 30_000,
  })
  const active = data?.tokens.filter((t) => t.state === 'active') ?? []
  if (!canManage || active.length === 0) return null
  const remove = async (id: string) => {
    try {
      await voidToken(id)
      Toast.success('票据已作废')
    } catch (e) {
      Toast.error((e as Error).message)
    }
    mutate().catch(() => undefined)
  }
  return (
    <section className={styles.tokens} aria-label="尚未使用的加入票据">
      <div className={styles.tokensHead}>尚未使用的加入票据</div>
      {active.map((t) => (
        <div key={t.id} className={styles.tokenRow}>
          <Tag size="small" color="blue" className={styles.tokenId}>
            {t.id}
          </Tag>
          <Text type="tertiary" size="small" className={styles.tokenTime}>
            {humDate(Math.floor(t.created_at / 1000))} 生成 · {humDate(Math.floor(t.expires_at / 1000))} 过期
          </Text>
          <Popconfirm title="作废这张票据？" content="作废后用它加入会被拒绝" onConfirm={() => remove(t.id)}>
            <Button size="small" theme="borderless" type="danger">
              作废
            </Button>
          </Popconfirm>
        </div>
      ))}
    </section>
  )
}

function Nodes() {
  const { me, can } = useMe()
  const isMobile = useIsMobile()
  const router = useRouter()
  const pathname = usePathname()
  const searchParams = useSearchParams()
  const requested = searchParams.get('tab')
  const nodeParam = Number(searchParams.get('node'))
  const alertNode = Number.isInteger(nodeParam) && nodeParam > 0 ? nodeParam : null
  // 节点覆盖是节点的附属内容：在本页以抽屉打开，地址带 ?override=N，关掉即去掉
  const overrideParam = Number(searchParams.get('override'))
  const overrideId = Number.isInteger(overrideParam) && overrideParam > 0 ? overrideParam : null
  const controller = me?.fleet_controller === true
  const canManage = can('node.manage')
  const { data, error, isLoading, mutate } = useSWR<FleetNodes>(controller ? FLEET_NODES_KEY : null, fetcher, {
    refreshInterval: FLEET_REFRESH_MS,
  })
  const {
    data: templates,
    error: templatesError,
    isLoading: templatesLoading,
    mutate: mutateTemplates,
  } = useSWR<FleetTemplate[]>(controller ? FLEET_TEMPLATES_KEY : null, fetcher)
  const { data: roomList } = useSWR<FleetRooms>(controller ? FLEET_ROOMS_KEY : null, fetcher, {
    refreshInterval: FLEET_REFRESH_MS,
  })
  const { data: alertList } = useFleetAlerts(controller)
  const { data: ha, mutate: mutateHa } = useSWR<FleetHa>(controller ? FLEET_HA_KEY : null, fetcher, {
    refreshInterval: FLEET_REFRESH_MS,
  })
  const showHa = !!ha && (ha.pair !== null || Object.keys(ha.handback ?? {}).length > 0)
  const hasFleet = me?.fleet_mode === true
  const tab: Tab = hasFleet ? TABS.find((t) => t === requested && (t !== 'ha' || showHa)) ?? 'nodes' : 'nodes'
  const [labelFilter, setLabelFilter] = useState<string[]>([])
  const [joining, setJoining] = useState(false)
  const [pairing, setPairing] = useState(false)
  const canViewConfig = can('config.view')

  const refresh = () => {
    mutate().catch(() => undefined)
  }
  const refreshRooms = () => {
    revalidate(FLEET_ROOMS_KEY).catch(() => undefined)
    refresh()
  }
  const refreshTemplates = () => {
    mutateTemplates().catch(() => undefined)
    refreshRooms()
  }
  const refreshHa = () => {
    mutateHa().catch(() => undefined)
    refreshTemplates()
  }
  const switchTab = (key: string) => {
    router.replace(key === 'nodes' ? pathname : `${pathname}?tab=${key}`, { scroll: false })
  }
  const openAlerts = (nodeId: number | null) => {
    router.replace(`${pathname}?tab=alerts${nodeId === null ? '' : `&node=${nodeId}`}`, { scroll: false })
  }

  const revoke = async (node: FleetNode, reassign: boolean) => {
    try {
      if (node.local) {
        const removal = await disableLocalNode(node.id, reassign)
        if (removal.state === 'removing') {
          Toast.info({
            content: `正在让本机交出 ${removal.rooms.length} 个房间，它停录、确认释放后关闭`,
            duration: 5,
          })
        } else {
          Toast.success('已关闭「本机」节点')
        }
      } else if (!reassign) {
        await revokeNode(node.id)
        Toast.success(`已移除 ${node.name}`)
      } else {
        const removal = await revokeAndReassign(node.id)
        if (removal.state === 'removing') {
          Toast.info({
            content: `正在把 ${node.name} 的 ${removal.rooms.length} 个房间迁到其他节点，它确认释放后移除`,
            duration: 5,
          })
        } else {
          Toast.success(`已移除 ${node.name}`)
        }
      }
    } catch (e) {
      Toast.error((e as Error).message)
    }
    refreshRooms()
  }

  const nodes = (data?.nodes ?? []).map(n => n.local && roomList?.controller_name ? { ...n, name: roomList.controller_name } : n)
  const rooms = roomList?.rooms ?? []
  const roomCount = rooms.length + (roomList?.intake?.length ?? 0)
  const online = nodes.filter((n) => n.online)
  const recording = online.reduce((sum, n) => sum + (n.summary?.recording ?? 0), 0)
  const unassigned = rooms.filter((r) => r.node_id === null && r.deleted_at === null).length
  const labels = knownLabels(nodes)
  const activeLabels = labelFilter.filter((label) => labels.includes(label))
  const shownNodes = nodes.filter((n) => activeLabels.every((label) => n.labels.includes(label)))
  const alerts = alertList?.alerts ?? []
  const openAlertCount = alerts.filter((a) => a.resolved_at === null).length

  const createRoom = (
    <CreateRoomButton>
      <Button icon={<IconPlusCircle />} theme="solid">
        {isMobile ? '添加' : '新建房间'}
      </Button>
    </CreateRoomButton>
  )
  const createTemplate = (
    <Button icon={<IconPlusCircle />} theme="solid" onClick={() => router.push('/nodes/template')}>
      {isMobile ? '添加' : '新建模板'}
    </Button>
  )
  const addNode = (
    <Button icon={<IconPlusCircle />} theme="solid" onClick={() => setJoining(true)}>
      {isMobile ? '添加' : '添加节点'}
    </Button>
  )
  const nodeActions = (
    <>
      {canViewConfig && hasFleet ? (
        <Button icon={<IconSetting />} onClick={() => router.push('/nodes/config')}>
          {isMobile ? '配置' : 'Fleet 配置'}
        </Button>
      ) : null}
      {canManage ? addNode : null}
    </>
  )

  let nodesBody
  if (!data && (isLoading || !me)) {
    nodesBody = (
      <div className={styles.center}>
        <Spin size="large" />
      </div>
    )
  } else if (!data) {
    nodesBody = (
      <div className={styles.center}>
        <Empty title="加载失败" description={(error as Error | undefined)?.message || '无法获取节点列表'} />
        <Button onClick={refresh} style={{ marginTop: 12 }}>
          重试
        </Button>
      </div>
    )
  } else if (nodes.length === 0) {
    nodesBody = (
      <div className={styles.center}>
        <Empty
          image={<IconServer size="extra-large" style={{ color: 'var(--semi-color-text-3)' }} />}
          title={hasFleet ? "暂无录制节点" : "当前仅本机运行"}
          description={hasFleet ? "房间仍由任务平台管理，节点加入后继续分派。" :
            canManage
              ? '直播间仍在本机录制和投稿。添加其他节点后，可在这里分派房间、管理配置和查看告警。'
              : '直播间仍在本机录制和投稿，暂时没有其他节点加入。'
          }
        />
        {canManage ? (
          <Button theme="solid" icon={<IconPlusCircle />} onClick={() => setJoining(true)} style={{ marginTop: 12 }}>
            添加节点
          </Button>
        ) : null}
      </div>
    )
  } else {
    nodesBody = (
      <>
        {labels.length > 0 ? (
          <div className={labelStyles.filterBar}>
            <Select
              multiple
              filter
              showClear
              maxTagCount={3}
              value={activeLabels}
              onChange={(v) => setLabelFilter((v as string[]) ?? [])}
              optionList={labels.map((label) => ({
                value: label,
                label: `${label}（${nodes.filter((n) => n.labels.includes(label)).length}）`,
              }))}
              placeholder="按标签筛选节点"
              className={labelStyles.filter}
              aria-label="按标签筛选节点"
            />
            {activeLabels.length > 0 ? (
              <span className={labelStyles.filterCount}>
                {shownNodes.length} / {nodes.length} 台带有全部所选标签
              </span>
            ) : null}
          </div>
        ) : null}
        {shownNodes.length === 0 ? (
          <div className={styles.center}>
            <Empty title="没有带这些标签的节点" description="换几个标签或清空筛选试试" />
            <Button onClick={() => setLabelFilter([])} style={{ marginTop: 12 }}>
              清空筛选
            </Button>
          </div>
        ) : (
          <div className={styles.grid}>
            {[...shownNodes]
              .sort((a, b) => Number(b.local) - Number(a.local) || Number(b.online) - Number(a.online) || a.id - b.id)
              .map((node) => (
                <NodeCard
                  key={node.id}
                  node={node}
                  canManage={canManage}
                  onRevoke={revoke}
                  onTrustSettings={canManage && can('streamer.hooks') && !node.local && !node.trust_room_settings && roomList?.intake?.some(r => r.source === node.id && r.source_only) ? async () => {
                    try { await trustNodeSettings(node.id); refreshRooms() }
                    catch (e) { Toast.error((e as Error).message) }
                  } : undefined}
                  controllerVersion={data.controller_version}
                  onEditConfig={
                    canViewConfig
                      ? (n) => router.replace(`${pathname}?override=${n.id}`, { scroll: false })
                      : undefined
                  }
                  badge={
                    <NodeAlertBadge
                      alerts={alerts.filter((a) => a.node_id === node.id)}
                      onOpen={() => openAlerts(node.id)}
                    />
                  }
                >
                  <NodeLabels node={node} known={labels} canManage={canManage} onSaved={refreshRooms} />
                </NodeCard>
              ))}
          </div>
        )}
      </>
    )
  }

  const actions =
    !controller
      ? null
      : tab === 'nodes'
        ? canViewConfig || canManage
          ? nodeActions
          : null
        : !canManage || tab === 'alerts' || tab === 'ha'
          ? null
          : tab === 'rooms'
            ? createRoom
            : createTemplate

  if (me && !controller && me.fleet_node?.pair) return <><NodeHa /><NodePendingRooms /></>

  return (
    <>
      <TaskPlatformHeader
        active="nodes"
        actions={actions}
      />
      <div className={dc.content}>
        {me && !controller ? (
          <><NotController />{me.fleet_mode && <NodePendingRooms />}</>
        ) : (
          <>
            {data && error ? (
              <div className={styles.notice} role="status">
                连接中断，下面是最后一次拿到的数据（{(error as Error).message}）
              </div>
            ) : null}
            {nodes.length > 0 || roomCount > 0 ? (
              <div className={dc.kpiStrip}>
                <span className={dc.kpiItem}>
                  节点 <b>{nodes.length}</b>
                </span>
                <span className={dc.kpiItem}>
                  在线 <b>{online.length}</b>
                </span>
                <span className={dc.kpiItem}>
                  录制中 <b>{recording}</b>
                </span>
                <span className={dc.kpiItem}>
                  房间 <b>{roomCount}</b>
                </span>
                {unassigned > 0 ? (
                  <span className={dc.kpiItem}>
                    未分派 <b>{unassigned}</b>
                  </span>
                ) : null}
                {alerts.length > 0 ? (
                  <span className={dc.kpiItem}>
                    告警 <b style={openAlertCount ? { color: 'var(--semi-color-danger)' } : undefined}>{alerts.length}</b>
                  </span>
                ) : null}
              </div>
            ) : null}
            <Tabs type="line" activeKey={tab} onChange={switchTab} className={styles.tabs} tabBarStyle={hasFleet ? undefined : { display: 'none' }} lazyRender>
              <TabPane tab="节点" itemKey="nodes">
                {data?.removals?.length ? (
                  <RemovalNotices removals={data.removals} rooms={rooms} nodes={nodes} />
                ) : null}
                {canManage && data && data.local_node === null ? <LocalNodeOffer onEnabled={refresh} /> : null}
                {canManage && data && ha && !showHa && nodes.some((n) => !n.local) ? (
                  <PairEntry onOpen={() => setPairing(true)} />
                ) : null}
                {nodesBody}
                {controller ? <PendingTokens canManage={canManage} /> : null}
              </TabPane>
              {hasFleet && <TabPane tab={`房间${roomCount ? ` ${roomCount}` : ''}`} itemKey="rooms">
                {controller ? (
                  <RoomsPanel
                    nodes={nodes}
                    templates={templates ?? []}
                    canManage={canManage}
                    creating={createRoom}
                    onChanged={refresh}
                  />
                ) : null}
              </TabPane>}
              {hasFleet && <TabPane tab={`投稿模板${templates?.length ? ` ${templates.length}` : ''}`} itemKey="templates">
                {controller ? (
                  <TemplatesPanel
                    templates={templates}
                    rooms={rooms}
                    nodes={nodes}
                    loading={templatesLoading}
                    error={templatesError}
                    canManage={canManage}
                    creating={createTemplate}
                    onEdit={(template) => router.push(`/nodes/template?id=${template.id}`)}
                    onChanged={refreshTemplates}
                  />
                ) : null}
              </TabPane>}
              {hasFleet && <TabPane tab={`告警${alerts.length ? ` ${alerts.length}` : ''}`} itemKey="alerts">
                {controller ? (
                  <AlertsPanel nodes={nodes} canManage={canManage} nodeFilter={alertNode} onNodeFilter={openAlerts} />
                ) : null}
              </TabPane>}
              {showHa && ha ? (
                <TabPane tab="一主一备" itemKey="ha">
                  <ControllerHa
                    ha={ha}
                    nodes={nodes}
                    rooms={rooms}
                    templates={templates ?? []}
                    alerts={alerts}
                    alertsNow={alertList?.now ?? 0}
                    canManage={canManage}
                    canSubmit={can('upload.submit')}
                    onChanged={refreshHa}
                  />
                </TabPane>
              ) : null}
            </Tabs>
          </>
        )}
      </div>
      {pairing && data ? (
        <PairDialog
          nodes={nodes}
          localNode={data.local_node}
          onPaired={refreshHa}
          onClose={(paired) => {
            setPairing(false)
            if (paired) switchTab('ha')
          }}
        />
      ) : null}
      {overrideId !== null && canViewConfig && data ? (
        <NodeOverrideSheet
          key={overrideId}
          node={nodes.find((n) => n.id === overrideId)}
          canManage={canManage}
          onClose={() => router.replace(pathname, { scroll: false })}
        />
      ) : null}
      {joining ? (
        <JoinDialog
          onClose={() => {
            setJoining(false)
            refresh()
            revalidate(FLEET_TOKENS_KEY).catch(() => undefined)
          }}
        />
      ) : null}
    </>
  )
}

export default function NodesPage() {
  return (
    <Suspense
      fallback={
        <div className={styles.center}>
          <Spin size="large" />
        </div>
      }
    >
      <Nodes />
    </Suspense>
  )
}
