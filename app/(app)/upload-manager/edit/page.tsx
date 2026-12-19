'use client'

import React, { Suspense, useRef } from 'react'
import { Banner, Button, Empty, Form, Notification, Spin, Toast, Typography } from '@douyinfe/semi-ui'
import { fetcher, sendRequest, StudioEntity } from '@/app/lib/api-streamer'
import TemplateFields, {
  extractTidFromFormValue,
  parseTemplateEditId,
  resolveTemplateTidField,
} from '@/app/ui/TemplateFields'
import useSWRMutation from 'swr/mutation'
import { useRouter, useSearchParams } from 'next/navigation'
import type { FormApi, FormFCChild } from '@douyinfe/semi-ui/lib/es/form'
import useSWR, { mutate as revalidate } from 'swr'
import { useTypeTree } from '@/app/lib/use-streamers'
import { FormPage, usePageLabelPosition } from '@/app/ui/shell'
import { SubmissionLock } from '@/app/lib/submission-lock'
import { useMe } from '@/app/lib/use-me'
import { errorMessage } from '@/app/lib/use-fleet'

const BACK = { href: '/upload-manager', label: '投稿管理' }

const Edit = () => {
  const { Paragraph } = Typography
  const searchParams = useSearchParams()
  const rawId = searchParams.get('id')
  const templateId = parseTemplateEditId(rawId)
  const router = useRouter()
  const { me, can, error: meError } = useMe()
  const allowed = can('template.edit')
  const managed = templateId !== null && Boolean(me?.fleet_node?.templates.includes(templateId))

  const { trigger } = useSWRMutation('/v1/upload/streamers', sendRequest)
  const { data, error, isLoading, mutate } = useSWR<StudioEntity>(
    me && allowed && !managed && templateId !== null ? `/v1/upload/streamers/${templateId}` : null,
    fetcher,
  )
  const { typeTree, isError: typeTreeError, isLoading: typeTreeLoading } = useTypeTree()
  const api = useRef<FormApi>(undefined)
  const submissionLock = useRef(new SubmissionLock()).current
  const labelPosition = usePageLabelPosition()

  if (templateId === null) {
    return (
      <FormPage title="编辑投稿模板" back={BACK}>
        <Empty title="无效的模板编号" description="缺少或无效的模板 ID，请从投稿管理页选择要编辑的模板">
          <Button onClick={() => router.push(BACK.href)}>返回投稿管理</Button>
        </Empty>
      </FormPage>
    )
  }

  if (meError) {
    return (
      <FormPage title="编辑投稿模板" back={BACK}>
        <Empty title="加载失败" description={errorMessage(meError) || '无法读取当前账户信息'}>
          <Button onClick={() => revalidate('/v1/me')}>重试</Button>
        </Empty>
      </FormPage>
    )
  }

  if (!me) {
    return (
      <FormPage title="编辑投稿模板" back={BACK}>
        <div style={{ padding: '64px 0', textAlign: 'center' }}>
          <Spin size="large" />
        </div>
      </FormPage>
    )
  }

  if (!allowed) {
    return (
      <FormPage title="编辑投稿模板" back={BACK}>
        <Empty title="没有编辑投稿模板的权限" />
      </FormPage>
    )
  }

  if (managed && me.fleet_node) {
    return (
      <FormPage title="编辑投稿模板" back={BACK}>
        <Empty
          title="这个投稿模板由控制面托管"
          description={
            me.fleet_node.local
              ? '这是 Fleet 投稿模板，请前往「任务平台 › 节点管理 › 投稿模板」编辑。'
              : `由控制面 ${me.fleet_node.controller} 管理，请前往控制面编辑。`
          }
        />
      </FormPage>
    )
  }

  if (error) {
    return (
      <FormPage title="编辑投稿模板" back={BACK}>
        <Empty title="模板加载失败" description={errorMessage(error) || '未知错误'}>
          <Button onClick={() => mutate()}>重试</Button>
        </Empty>
      </FormPage>
    )
  }

  if (isLoading || !data || typeTreeLoading) {
    return (
      <FormPage title="编辑投稿模板" back={BACK}>
        <div style={{ padding: '64px 0', textAlign: 'center' }}>
          <Spin size="large" />
        </div>
      </FormPage>
    )
  }

  // 本机模板接口回来的这三个互动开关是布尔值（后端 UploadStreamer 里是 Option<bool>），
  // 其余开关是 0 / 1。只认 1 时打开过的开关回显成关，一保存就被写成 0
  const flagOn = (flag: unknown) => flag === 1 || flag === true
  const { plainTid, tidValue, missingParent } = resolveTemplateTidField(data.tid, typeTree)

  const uploadStreamers = {
    ...data,
    tid: tidValue,
    sound: (data.dolby === 1 ? ['dolby'] : []).concat(data.hires === 1 ? ['hires'] : []),
    interaction: (flagOn(data.up_close_danmu) ? ['up_close_danmu'] : [])
      .concat(flagOn(data.up_close_reply) ? ['up_close_reply'] : [])
      .concat(flagOn(data.up_selection_reply) ? ['up_selection_reply'] : []),
    charging_pay: data.charging_pay === 1,
    no_reprint: data.no_reprint === 1,
    is_only_self: data.is_only_self === 1,
    isDtime: Boolean(data.dtime),
  }

  const handleSave = async () => {
    if (!submissionLock.acquire()) return
    try {
      const values = await api.current?.validate()
      if (!values) return
      const sound: string[] = Array.isArray(values.sound) ? values.sound : []
      const interaction: string[] = Array.isArray(values.interaction) ? values.interaction : []
      const studioEntity: StudioEntity = {
        template_name: values.template_name,
        user_cookie: values.user_cookie,
        copyright: values.copyright,
        id: values.id,
        copyright_source: values.copyright_source ?? '',
        tid: extractTidFromFormValue(values.tid),
        tid_v2: values.tid_v2 ?? null,
        cover_path: values.cover_path ?? '',
        title: values.title ?? '',
        description: values.description ?? '',
        dynamic: values.dynamic ?? '',
        tags: values.tags ?? [],
        dolby: sound.includes('dolby') ? 1 : 0,
        hires: sound.includes('hires') ? 1 : 0,
        up_selection_reply: interaction.includes('up_selection_reply') ? 1 : 0,
        up_close_reply: interaction.includes('up_close_reply') ? 1 : 0,
        up_close_danmu: interaction.includes('up_close_danmu') ? 1 : 0,
        charging_pay: values.charging_pay ? 1 : 0,
        no_reprint: values.no_reprint ? 1 : 0,
        is_only_self: values.is_only_self ? 1 : 0,
        mission_id: values.mission_id,
        dtime: values.isDtime ? values.dtime : null,
        credits: values.credits ?? null,
        uploader: values.uploader ?? null,
        extra_fields: values.extra_fields ?? '',
      }
      try {
        const result = await trigger(studioEntity)
        await mutate(result)
        Toast.success('更新成功')
        router.push('/upload-manager')
      } catch (e: unknown) {
        Notification.error({
          title: '保存失败',
          content: <Paragraph style={{ maxWidth: 450 }}>{errorMessage(e) || '保存失败'}</Paragraph>,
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
      title={`编辑投稿模板「${data.template_name}」`}
      description="修改模板信息并保存"
      back={BACK}
      okText="保存模板"
      onOk={handleSave}
    >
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
          description={`当前模板分区 ID (${data.tid}) 不在最新分区树中，已切换为直接填写分区 ID 模式`}
        />
      ) : null}
      <Form
        initValues={uploadStreamers}
        autoScrollToError
        render={(props: FormFCChild<any>) => <TemplateFields {...props} plainTid={plainTid} />}
        getFormApi={(formApi) => (api.current = formApi)}
        labelWidth="140px"
        labelPosition={labelPosition}
      />
    </FormPage>
  )
}

const EditTemplate: React.FC = () => {
  return (
    <Suspense>
      <Edit />
    </Suspense>
  )
}

export default EditTemplate
