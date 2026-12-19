'use client'
import React, { useRef } from 'react'
import { Banner, Form, Spin, Toast, Notification, Typography } from '@douyinfe/semi-ui'
import type { FormApi, FormFCChild } from '@douyinfe/semi-ui/lib/es/form'
import { IconPlusCircle } from '@douyinfe/semi-icons'
import { sendRequest, StudioEntity } from '../../../lib/api-streamer'
import useSWRMutation from 'swr/mutation'
import { useRouter } from 'next/navigation'
import TemplateFields, { extractTidFromFormValue } from '../../../ui/TemplateFields'
import { FormPage, usePageLabelPosition } from '@/app/ui/shell'
import { SubmissionLock } from '@/app/lib/submission-lock'
import { useTypeTree } from '@/app/lib/use-streamers'
import { errorMessage } from '@/app/lib/use-fleet'

export default function Add() {
  const { Paragraph } = Typography
  const { trigger } = useSWRMutation('/v1/upload/streamers', sendRequest)
  const router = useRouter()
  const api = useRef<FormApi>(undefined)
  const submissionLock = useRef(new SubmissionLock()).current
  const labelPosition = usePageLabelPosition()
  const { typeTree, isError: typeTreeError, isLoading: typeTreeLoading } = useTypeTree()
  const plainTid = !typeTree || typeTree.length === 0

  const handleCreate = async () => {
    if (!submissionLock.acquire()) return
    try {
      const values = await api.current?.validate()
      if (!values) return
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
        dolby: values.sound?.includes('dolby') ? 1 : 0,
        hires: values.sound?.includes('hires') ? 1 : 0,
        up_selection_reply: values.interaction?.includes('up_selection_reply') ? 1 : 0,
        up_close_reply: values.interaction?.includes('up_close_reply') ? 1 : 0,
        up_close_danmu: values.interaction?.includes('up_close_danmu') ? 1 : 0,
        charging_pay: values.charging_pay ? 1 : 0,
        no_reprint: values.no_reprint ? 1 : 0,
        is_only_self: values.is_only_self ? 1 : 0,
        mission_id: values.mission_id,
        dtime: values.isDtime ? values?.dtime : null,
        credits: values.credits,
        uploader: values.uploader,
        extra_fields: values.extra_fields ?? '',
      }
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
      title="新建投稿模板"
      description="配置投稿模板,保存后可用于上传录制文件"
      back={{ href: '/upload-manager', label: '投稿管理' }}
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
          ) : null}
          <Form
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
