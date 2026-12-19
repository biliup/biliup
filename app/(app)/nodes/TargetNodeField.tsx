'use client'
import useSWR from 'swr'
import { Form, useFormState } from '@douyinfe/semi-ui'
import { fetcher } from '@/app/lib/api-streamer'
import {
  FLEET_TEMPLATES_KEY,
  placementIssue,
  type FleetNode,
  type FleetTemplate,
  type RoomSpec,
} from '@/app/lib/use-fleet'

export const AUTO_NODE = -1
export const UNASSIGNED_NODE = 0

const PROCESSOR_STAGES = [
  'preprocessor',
  'segment_processor',
  'downloaded_processor',
  'postprocessor',
] as const

function normalizeDraftSteps(rawSteps: unknown): unknown[] | null {
  if (!Array.isArray(rawSteps)) return null
  return rawSteps.map((step) => {
    if (step && typeof step === 'object') {
      const record = step as Record<string, unknown>
      if ('run' in record || record.cmd === 'run') {
        return { run: String(record.run ?? record.value ?? '') }
      }
      if (typeof record.cmd === 'string') {
        return record.cmd === 'rm' ? 'rm' : { [record.cmd]: record.value ?? '' }
      }
    }
    return step
  })
}

/**
 * 将 `StreamerEditor` 实时表单草稿安全映射为 `placementIssue` 所需的 `RoomSpec`：
 * 同时兼容 `processing_flow` 表单态 `{ cmd: 'run', value }` 与已序列化的 `{ run }`，
 * 且不会对编辑中的半成品 `render` JSON 调用 `JSON.parse` 抛错。
 */
export function draftRoomSpecFromFormValues(
  values?: Record<string, unknown>
): RoomSpec & { required_labels: string[] } {
  const flow =
    values?.processing_flow && typeof values.processing_flow === 'object'
      ? (values.processing_flow as Record<string, unknown>)
      : undefined

  const stages: Partial<Record<(typeof PROCESSOR_STAGES)[number], unknown[] | null>> = {}
  for (const stage of PROCESSOR_STAGES) {
    const raw = flow && stage in flow ? flow[stage] : values?.[stage]
    stages[stage] = normalizeDraftSteps(raw)
  }

  const rawOptArgs = values?.opt_args
  const opt_args =
    Array.isArray(rawOptArgs) && rawOptArgs.length > 0
      ? rawOptArgs.map((arg) => (typeof arg === 'string' ? arg : ''))
      : null

  const required_labels = Array.isArray(values?.required_labels)
    ? values.required_labels.filter((label): label is string => typeof label === 'string')
    : []

  return {
    url: typeof values?.url === 'string' ? values.url : '',
    remark: typeof values?.remark === 'string' ? values.remark : '',
    ...stages,
    opt_args,
    required_labels,
  }
}

/** 与 `AssignModal` / `use-fleet.ts::placementIssue` 及后端 `check_target` 对齐的节点硬约束判定 */
export function nodeEligibilityIssue(
  node: FleetNode,
  values?: Record<string, unknown>,
  templates?: readonly FleetTemplate[]
): string | null {
  if (node.removing) return '正在移除，不再接收房间'
  const templateId = values?.upload_streamers_id
  const template =
    typeof templateId === 'number' ? templates?.find((item) => item.id === templateId) : undefined
  return placementIssue(node, draftRoomSpecFromFormValues(values), template)
}

export function targetNodeIssue(
  nodeId: unknown,
  nodes: readonly FleetNode[],
  values?: Record<string, unknown>,
  templates?: readonly FleetTemplate[]
): string | null {
  if (typeof nodeId !== 'number' || nodeId <= 0) return null
  const chosen = nodes.find((node) => node.id === nodeId)
  if (!chosen) return '所选节点不存在或已被移除'
  return nodeEligibilityIssue(chosen, values, templates)
}

export function buildTargetNodeOptions(
  nodes: readonly FleetNode[],
  values?: Record<string, unknown>,
  templates?: readonly FleetTemplate[]
) {
  return [
    { value: AUTO_NODE, label: '自动分派' },
    { value: UNASSIGNED_NODE, label: '暂不分派' },
    ...[...nodes]
      .sort((a, b) => Number(b.online) - Number(a.online) || a.id - b.id)
      .map((node) => {
        const issue = nodeEligibilityIssue(node, values, templates)
        return {
          value: node.id,
          disabled: issue !== null,
          label: `固定到 ${node.name}${node.online ? '' : '（离线）'}${issue ? `（${issue}）` : ''}`,
        }
      }),
  ]
}

/** 新建房间的「分派到节点」：综合协议版本、钩子权限、B站账号与标签硬约束禁用不兼容节点 */
export default function TargetNodeField({
  nodes,
  templates: templatesProp,
}: {
  nodes: FleetNode[]
  templates?: FleetTemplate[]
}) {
  const { values } = useFormState()
  const { data: swrTemplates } = useSWR<FleetTemplate[]>(
    templatesProp ? null : FLEET_TEMPLATES_KEY,
    fetcher
  )
  const templates = templatesProp ?? swrTemplates
  const formValues = (values ?? undefined) as Record<string, unknown> | undefined
  const nodeOptions = buildTargetNodeOptions(nodes, formValues, templates)

  return (
    <Form.Select
      field="node_id"
      label={{ text: '分派到节点', optional: true }}
      style={{ width: 'min(320px, 100%)' }}
      optionList={nodeOptions}
      initValue={AUTO_NODE}
      validator={(fieldValue, allValues) =>
        targetNodeIssue(fieldValue, nodes, allValues as Record<string, unknown>, templates) ?? ''
      }
      extraText="默认由有余量的节点领取并检测开播，不会迁移正在录制的场次。需要指定机器时再固定节点。"
    />
  )
}
