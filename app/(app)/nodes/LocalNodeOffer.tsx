'use client'
import { useState } from 'react'
import { Button, Checkbox, Toast, Typography } from '@douyinfe/semi-ui'
import { IconServer } from '@douyinfe/semi-icons'
import { enableLocalNode, errorMessage } from '@/app/lib/use-fleet'
import { FormDialog } from '@/app/ui/shell'
import styles from './page.module.scss'

const { Text } = Typography

function LocalNodeDialog({ onClose, onEnabled }: { onClose: () => void; onEnabled: () => void }) {
  const [allowHooks, setAllowHooks] = useState(false)
  const [busy, setBusy] = useState(false)
  const enable = async () => {
    if (busy) return
    setBusy(true)
    try {
      await enableLocalNode(allowHooks)
      Toast.success({ id: 'fleet-local-node', content: '已启用「本机」节点，连上后出现在列表里' })
      onEnabled()
    } catch (e) {
      Toast.error({ id: 'fleet-local-node', content: errorMessage(e) })
      setBusy(false)
    }
  }
  return (
    <FormDialog
      title="启用「本机」节点"
      size="sm"
      closable={!busy}
      onCancel={onClose}
      okText="启用"
      onOk={enable}
      confirmLoading={busy}
    >
      <ul className={styles.localList}>
        <li>节点列表里多一台「本机」：房间可以手动分派给它，自动选节点时它也是候选。</li>
        <li>
          录制用这台机器自己的「空间配置」。只有本机节点且没有 Fleet 房间时，仍用「直播管理」。
        </li>
        <li>组网后统一在「任务平台 → 房间」管理；本机可以直接认领正在录制的房间，不必重开录制。</li>
        <li>关闭时先交出房间、等它停录确认后再关，不留暂停的直播间。</li>
      </ul>
      <Checkbox checked={allowHooks} onChange={(e) => setAllowHooks(Boolean(e.target.checked))}>
        允许钩子
      </Checkbox>
      <Text type="tertiary" size="small" className={styles.localHint}>
        与 <code>biliup node join --allow-hooks</code> 相同：处理器里带 run 命令（能执行任意命令）或设了 ffmpeg 参数（能写任意文件）的房间才能派到这台机器
      </Text>
    </FormDialog>
  )
}

/** 控制面还没启用「本机」节点时，节点页顶部的入口 */
export default function LocalNodeOffer({ onEnabled }: { onEnabled: () => void }) {
  const [open, setOpen] = useState(false)
  return (
    <section className={styles.localOffer} aria-label="本机节点">
      <IconServer className={styles.localIcon} />
      <div className={styles.localText}>
        <Text strong>让控制面这台机器也录 Fleet 房间</Text>
        <Text type="tertiary" size="small">
          只启用本机不会切换模式。组网后，本机和其他节点一样可以认领房间。
        </Text>
      </div>
      <Button onClick={() => setOpen(true)}>启用本机节点</Button>
      {open ? (
        <LocalNodeDialog
          onClose={() => setOpen(false)}
          onEnabled={() => {
            setOpen(false)
            onEnabled()
          }}
        />
      ) : null}
    </section>
  )
}
