'use client'

import React, { Suspense, useRef } from 'react'
import { Banner, Button, Empty, Form, Spin, Toast, Notification, Typography } from '@douyinfe/semi-ui'
import type { FormApi, FormFCChild } from '@douyinfe/semi-ui/lib/es/form'
import { IconPlusCircle } from '@douyinfe/semi-icons'
import { fetcher, sendRequest, StudioEntity, User } from '../../../lib/api-streamer'
import useSWRMutation from 'swr/mutation'
import { useRouter, useSearchParams } from 'next/navigation'
import useSWR, { mutate as revalidate } from 'swr'
import TemplateFields, {
  buildTemplatePayload,
  copyTemplateFormValues,
  parseTemplateEditId,
  resolveTemplateTidField,
} from '../../../ui/TemplateFields'
import { FormPage, usePageLabelPosition } from '@/app/ui/shell'
import { SubmissionLock } from '@/app/lib/submission-lock'
import { useTypeTree } from '@/app/lib/use-streamers'
import { useMe } from '@/app/lib/use-me'
import { errorMessage } from '@/app/lib/use-fleet'

const BACK = { href: '/upload-manager', label: '投稿管理' }

function Add() {
  const { Paragraph } = Typography
  const { trigger } = useSWRMutation('/v1/upload/streamers', sendRequest)
  const router = useRouter()
  const rawCopyId = useSearchParams().get('copyFrom')
  const isCopy = rawCopyId !== null
  const copyId = parseTemplateEditId(rawCopyId)
  const { me, can, error: meError } = useMe()
  const managed = copyId !== null && Boolean(me?.fleet_node?.templates.includes(copyId))
  const canLoadSource = Boolean(me && can('template.edit') && isCopy && copyId !== null && !managed)
  const source = useSWR<StudioEntity>(
    canLoadSource ? `/v1/upload/streamers/${copyId}` : null,
    fetcher,
  )
  // 使用已登记账号的原始选择值（不等 B 站昵称请求）；复制不允许沿用已删除或仅能用于编辑的账号。
  const registry = useSWR<User[]>(canLoadSource ? '/v1/users' : null, fetcher)
  const api = useRef<FormApi>(undefined)
  const submissionLock = useRef(new SubmissionLock()).current
  const labelPosition = usePageLabelPosition()
  const { typeTree, isError: typeTreeError, isLoading: typeTreeLoading } = useTypeTree()

  if (isCopy) {
    if (copyId === null) {
      return (
        <FormPage title="复制投稿模板" back={BACK}>
          <Empty title="无效的模板编号" description="请从投稿管理页选择要复制的模板">
            <Button onClick={() => router.push(BACK.href)}>返回投稿管理</Button>
          </Empty>
        </FormPage>
      )
    }
    if (meError) {
      return (
        <FormPage title="复制投稿模板" back={BACK}>
          <Empty title="加载失败" description={errorMessage(meError) || '无法读取当前账户信息'}>
            <Button onClick={() => revalidate('/v1/me')}>重试</Button>
          </Empty>
        </FormPage>
      )
    }
    if (me && !can('template.edit')) {
      return (
        <FormPage title="复制投稿模板" back={BACK}>
          <Empty title="没有编辑投稿模板的权限" />
        </FormPage>
      )
    }
    if (managed) {
      return (
        <FormPage title="复制投稿模板" back={BACK}>
          <Empty title="这个投稿模板由控制面托管" description="请前往控制面管理投稿模板">
            <Button onClick={() => router.push(BACK.href)}>返回投稿管理</Button>
          </Empty>
        </FormPage>
      )
    }
    if (source.error || registry.error) {
      const error = source.error || registry.error
      return (
        <FormPage title="复制投稿模板" back={BACK}>
          <Empty
            title={source.error ? '模板加载失败' : '投稿账号列表加载失败'}
            description={errorMessage(error) || '请稍后重试'}
          >
            <Button onClick={() => source.error ? source.mutate() : registry.mutate()}>重试</Button>
          </Empty>
        </FormPage>
      )
    }
    if (!me || source.isLoading || registry.isLoading || !source.data || !registry.data) {
      return (
        <FormPage title="复制投稿模板" back={BACK}>
          <div style={{ padding: '64px 0', textAlign: 'center' }}>
            <Spin size="large" />
          </div>
        </FormPage>
      )
    }
  }

  const template = isCopy ? source.data : undefined
  const { plainTid, tidValue, missingParent } = resolveTemplateTidField(template?.tid, typeTree)
  const registeredAccounts = (registry.data ?? []).map(user => user.value)
  const initValues = template ? copyTemplateFormValues(template, tidValue, registeredAccounts) : undefined

  const handleCreate = async () => {
    if (!submissionLock.acquire()) return
    try {
      const values = await api.current?.validate()
      if (!values) return
      if (isCopy && !registeredAccounts.includes(values.user_cookie)) {
        Notification.error({ title: '创建失败', content: '请选择已登记的 B 站账号' })
        return
      }
      // 复制也走新建接口；不能提交源模板的 ID，否则后端将更新原模板。
      const studioEntity = buildTemplatePayload(values)
      try {
        await trigger(studioEntity)
        Toast.success('创建成功')
        router.push('/upload-manager')
      } catch (e: unknown) {
        Notification.error({
          title: '创建失败',
          content: <Paragraph style={{ maxWidth: 450 }}>{errorMessage(e) || '创建失败'}</Paragraph>,
          style: { width: 'min-content' },
        })
        throw e
      }
    } finally {
      submissionLock.release()
    }
  }

  return (
    <FormPage
      title={template ? `复制投稿模板「${template.template_name}」` : '新建投稿模板'}
      description={template ? '沿用原模板配置，可调整后创建独立模板，不会修改原模板' : '配置投稿模板,保存后可用于上传录制文件'}
      back={BACK}
      okText="创建模板"
      okIcon={<IconPlusCircle />}
      onOk={typeTreeLoading ? undefined : handleCreate}
    >
      {typeTreeLoading ? (
        <div style={{ padding: '64px 0', textAlign: 'center' }}>
          <Spin size="large" />
        </div>
      ) : (
        <>
          {typeTreeError ? (
            <Banner
              type="warning"
              fullMode={false}
              closeIcon={null}
              style={{ marginBottom: 16 }}
              description={`分区列表加载失败（${errorMessage(typeTreeError) || '需要至少一个可用的 B 站账号'}），已切换为直接填写分区 ID 模式`}
            />
          ) : missingParent ? (
            <Banner
              type="info"
              fullMode={false}
              closeIcon={null}
              style={{ marginBottom: 16 }}
              description={`当前模板分区 ID (${template?.tid}) 不在最新分区树中，已切换为直接填写分区 ID 模式`}
            />
          ) : null}
          {template && !initValues?.user_cookie ? (
            <Banner
              type="warning"
              fullMode={false}
              closeIcon={null}
              style={{ marginBottom: 16 }}
              description="原模板账号无法沿用，请为新模板选择已登记的 B 站账号"
            />
          ) : null}
          <Form
            key={copyId ?? 'new'}
            initValues={initValues}
            autoScrollToError
            render={(props: FormFCChild<any>) => <TemplateFields {...props} plainTid={plainTid} />}
            getFormApi={(formApi) => (api.current = formApi)}
            labelWidth="140px"
            labelPosition={labelPosition}
          />
        </>
      )}
    </FormPage>
  )
}

export default function AddTemplate() {
  return (
    <Suspense>
      <Add />
    </Suspense>
  )
}
