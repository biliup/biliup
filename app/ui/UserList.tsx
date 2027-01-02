import React, { useCallback, useRef, useState } from 'react'
import { extractErrorMessage as errorText, requestDelete, sendRequest } from '../lib/api-streamer'
import { Button, Divider, Empty, Form, List, Notification, Radio, RadioGroup, Spin, Toast, Typography } from '@douyinfe/semi-ui'
import AvatarCard from './AvatarCard'
import CookieFilePickerButton from './CookieFilePickerButton'
import { IconPlusCircle } from '@douyinfe/semi-icons'
import { FormApi } from '@douyinfe/semi-ui/lib/es/form'
import { mutate } from 'swr'
import useSWRMutation from 'swr/mutation'
import { useBiliUsers } from '../lib/use-streamers'
import { useIsMobile } from '../lib/useIsMobile'
import QRcode from '@/app/ui/QRcode'
import PairAccountsHint from './PairAccountsHint'
import { FormDialog, FormSheet } from './shell'

type UserListProps = {
  onCancel?: () => void
  visible?: boolean
}

type Method = 'cookie' | 'qrcode'

/**
 * 添加 B 站账号：内容少，用居中小弹窗（从账号抽屉里打开，最多叠这一层）。
 * 默认「Cookie 文件」：改造前的第一项、内容最少（一个输入框），打开时也不会先去 B 站拉二维码
 */
function AddAccountDialog({
  onClose,
  onAdd,
  onImportContent,
}: {
  onClose: () => void
  onAdd: (value: string) => Promise<boolean>
  onImportContent: (content: string) => Promise<boolean>
}) {
  const [method, setMethod] = useState<Method>('cookie')
  const isMobile = useIsMobile()
  const api = useRef<FormApi>(undefined)
  const busy = useRef(false)
  const [adding, setAdding] = useState(false)
  const [importing, setImporting] = useState(false)
  // 点「添加」和在输入框里回车都走表单提交，校验通过才到这里；连按只发一次。
  // 失败原因 onAdd 已经提示过，弹窗留着让人改路径，这里不再抛错
  const add = async (value: string) => {
    if (busy.current) return
    busy.current = true
    setAdding(true)
    try {
      await onAdd(value.trim())
    } finally {
      busy.current = false
      setAdding(false)
    }
  }
  const importContent = async (content: string) => {
    if (busy.current) return
    busy.current = true
    setImporting(true)
    try {
      await onImportContent(content)
    } finally {
      busy.current = false
      setImporting(false)
    }
  }
  return (
    <FormDialog
      title="添加 B 站账号"
      size="sm"
      onCancel={onClose}
      okText={method === 'cookie' ? '按路径添加' : undefined}
      onOk={() => api.current?.submitForm()}
      confirmLoading={adding}
      okDisabled={importing}
      footerExtra={method === 'qrcode' ? '在 B 站 App 里扫码确认后自动添加' : undefined}
    >
      <RadioGroup type="button" value={method} onChange={(e) => setMethod(e.target.value as Method)} aria-label="添加方式">
        <Radio value="cookie">Cookie 文件</Radio>
        <Radio value="qrcode">扫码登录</Radio>
      </RadioGroup>
      {method === 'cookie' ? (
        <div style={{ marginTop: 14 }}>
          <div style={{ display: 'flex', flexDirection: 'column', gap: 6 }}>
            <CookieFilePickerButton
              target="bilibili-login"
              accept=".json,.txt,application/json,text/plain"
              label="从文件管理选择 cookies.json"
              theme={isMobile ? 'solid' : 'light'}
              size={isMobile ? 'large' : 'default'}
              block
              loading={importing}
              disabled={adding}
              onParsed={async (parsed) => {
                await importContent(parsed.value)
              }}
            />
            <Typography.Text type="tertiary" size="small">
              选择手机或电脑上由 <code>biliup login</code> / 扫码登录导出的 <code>cookies.json</code>，将加密权限保存至应用目录并自动注册。
            </Typography.Text>
          </div>
          <Divider margin="14px" align="center">
            <Typography.Text type="tertiary" size="small">
              或填写本机已有路径
            </Typography.Text>
          </Divider>
          <Form
            getFormApi={(formApi) => (api.current = formApi)}
            onSubmit={(values) => add(String(values.value ?? ''))}
          >
            <Form.Input
              field="value"
              label="Cookie 文件路径"
              placeholder="cookies.json"
              trigger="blur"
              rules={[{ required: true, message: '填写 biliup 所在机器上的凭据文件路径' }]}
              extraText="biliup login 生成的凭据文件；相对路径从 biliup 的工作目录算起"
            />
          </Form>
        </div>
      ) : (
        <QRcode onSuccess={onAdd} />
      )}
    </FormDialog>
  )
}

/** 投稿管理页的「B 站账号」：可增删的账号列表用抽屉（背后留着投稿模板），「+ 添加账号」在底栏 */
const UserList: React.FC<UserListProps> = ({ onCancel, visible }) => {
  const { trigger } = useSWRMutation('/v1/users', sendRequest)
  const { trigger: importUser } = useSWRMutation('/v1/users/import', sendRequest)
  const { trigger: deleteUser } = useSWRMutation('/v1/users', requestDelete)
  const { biliUsers: list, isLoading } = useBiliUsers()
  const [adding, setAdding] = useState(false)

  /** 成功返回 true；失败已弹出原因 */
  const addUser = useCallback(
    async (value: string) => {
      try {
        await trigger({ value })
        setAdding(false)
        Toast.success('账号已添加')
        return true
      } catch (e: any) {
        Notification.error({
          title: '添加失败',
          content: <Typography.Paragraph style={{ maxWidth: 450 }}>{errorText(e)}</Typography.Paragraph>,
          style: { width: 'min-content' },
        })
        return false
      }
    },
    [trigger],
  )

  const importCookieContent = useCallback(
    async (content: string) => {
      try {
        await importUser({ content })
        await mutate('/v1/users')
        setAdding(false)
        Toast.success('账号已导入并添加')
        return true
      } catch (e: any) {
        Notification.error({
          title: '导入失败',
          content: <Typography.Paragraph style={{ maxWidth: 450 }}>{errorText(e)}</Typography.Paragraph>,
          style: { width: 'min-content' },
        })
        return false
      }
    },
    [importUser],
  )

  const remove = async (id: number) => {
    try {
      await deleteUser(id)
      Toast.success('已删除')
    } catch (e: any) {
      Notification.error({
        title: '删除失败',
        content: <Typography.Paragraph style={{ maxWidth: 450 }}>{errorText(e)}</Typography.Paragraph>,
        style: { width: 'min-content' },
      })
    }
  }

  const close = () => {
    setAdding(false)
    onCancel?.()
  }

  return (
    <>
      <FormSheet
        size="sm"
        visible={visible}
        title="B 站账号"
        onCancel={close}
        cancelText={null}
        okText={list.length > 0 ? '添加账号' : undefined}
        okIcon={<IconPlusCircle />}
        okTheme="light"
        onOk={() => setAdding(true)}
      >
        <PairAccountsHint visible={visible} />
        {isLoading ? (
          <div style={{ padding: '48px 0', textAlign: 'center' }}>
            <Spin />
          </div>
        ) : list.length === 0 ? (
          <Empty title="还没有 B 站账号" description="投稿模板要选一个账号才能投稿" style={{ padding: '48px 0' }}>
            <Button icon={<IconPlusCircle />} theme="solid" onClick={() => setAdding(true)}>
              添加账号
            </Button>
          </Empty>
        ) : (
          <List
            dataSource={list}
            split={false}
            size="small"
            renderItem={(item) => (
              <AvatarCard
                url={item.face}
                abbr={item.name}
                label={item.name}
                value={item.value}
                onRemove={async () => await remove(item.id)}
              />
            )}
          />
        )}
      </FormSheet>
      {visible && adding ? (
        <AddAccountDialog onClose={() => setAdding(false)} onAdd={addUser} onImportContent={importCookieContent} />
      ) : null}
    </>
  )
}

export default UserList
