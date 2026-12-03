'use client'
import { Form, useFormState } from '@douyinfe/semi-ui'
import { missingLabels, quoteLabels, type FleetNode } from '@/app/lib/use-fleet'
const AUTO_NODE = -1

/** 新建房间的「分派到节点」：缺少所填标签的节点标出来、不能选 */
export default function TargetNodeField({ nodes }: { nodes: FleetNode[] }) {
  const { values } = useFormState()
  const required: string[] = Array.isArray(values?.required_labels) ? values.required_labels : []
  const nodeOptions = [
    { value: AUTO_NODE, label: '自动分派' },
    { value: 0, label: '暂不分派' },
    ...[...nodes]
      .sort((a, b) => Number(b.online) - Number(a.online) || a.id - b.id)
      .map((n) => {
        const missing = missingLabels(n.labels, required)
        return {
          value: n.id,
          disabled: missing.length > 0,
          label: `固定到 ${n.name}${n.online ? '' : '（离线）'}${missing.length ? `（缺少标签${quoteLabels(missing)}）` : ''}`,
        }
      }),
  ]
  return (
    <Form.Select
      field="node_id"
      label={{ text: '分派到节点', optional: true }}
      style={{ width: 'min(320px, 100%)' }}
      optionList={nodeOptions}
      initValue={AUTO_NODE}
      extraText="默认由有余量的节点领取并检测开播，不会迁移正在录制的场次。需要指定机器时再固定节点。"
    />
  )
}
