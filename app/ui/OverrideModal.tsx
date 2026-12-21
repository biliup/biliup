import {
  Form,
  Notification,
  Collapse,
  Select,
  Avatar,
  useFormApi,
} from '@douyinfe/semi-ui'
import { FormApi } from '@douyinfe/semi-ui/lib/es/form'
import React, { useEffect, useMemo, useRef, useState } from 'react'
import { LiveStreamerEntity } from '../lib/api-streamer'
import { SupportedPlatforms } from '@/app/ui/plugins'
import { downloaderAvailability, useTools } from '@/app/lib/tools'
import { useBiliUsers } from '../lib/use-streamers'
import { FileSizeField } from './FileSizeInput'
import { FormSheet } from './shell'
import { MosaicPanel } from './MosaicPanel'
import { MediaProxyField, validateMediaProxy } from './MediaProxyField'
import { SegmentTimeField } from './SegmentTimeField'
import { updateSegmentTimeOverride, validateSegmentTime } from '../lib/segment-time'
import { parseOverrideText, validateMosaicConfig } from '../lib/mosaic-config'

type PluginProps = {
  entity?: LiveStreamerEntity
  list?: { value: number; label: React.ReactNode }[]
  initValues?: any
}

type TemplateModalProps = {
  visible?: boolean
  entity?: LiveStreamerEntity
  children?: React.ReactNode
  initialPanel?: 'plugin' | 'mosaic'
  onOk: (e: any) => Promise<void>
  onCancel?: () => void
}

export const STREAMER_ENTITY_FIELDS = new Set([
  'id',
  'url',
  'remark',
  'filename',
  'filename_prefix',
  'split_time',
  'split_size',
  'upload_id',
  'upload_streamers_id',
  'status',
  'upload_status',
  'live_bytes_per_sec',
  'live_streamer_name',
  'live_cover_url',
  'live_avatar_url',
  'preview',
  'session_id',
  'marker_count',
  'auto_clip_after_live',
  'statusTag',
  'format',
  'time_range',
  'excluded_keywords',
  'preprocessor',
  'segment_processor',
  'downloaded_processor',
  'postprocessor',
  'opt_args',
  'override',
])

const isPlainRecord = (value: unknown): value is Record<string, any> =>
  value !== null && typeof value === 'object' && !Array.isArray(value)

const removeCircularReferences = (obj: any, seen = new WeakSet()): any => {
  // 处理 null 或非对象类型
  if (obj === null || typeof obj !== 'object') return obj

  // 检测循环引用
  if (seen.has(obj)) return '[Circular Reference]'
  seen.add(obj)

  if (Array.isArray(obj)) {
    return obj.map((item: any) => removeCircularReferences(item, seen))
  }

  const result: Record<string, any> = {}
  for (const [key, value] of Object.entries(obj)) {
    // 跳过 React 相关的属性
    if (key === '_context' || key === 'Provider' || key === 'Consumer') continue
    result[key] = removeCircularReferences(value, seen)
  }
  return result
}

const valuesEqual = (a: unknown, b: unknown): boolean => {
  if (Object.is(a, b)) return true
  if (a === undefined || b === undefined || a === null || b === null) return false
  if (typeof a !== 'object' || typeof b !== 'object') return false
  return JSON.stringify(a) === JSON.stringify(b)
}

export function cloneFormSnapshot(values: Record<string, any> | undefined): Record<string, any> {
  if (!isPlainRecord(values)) return {}
  const snapshot: Record<string, any> = {}
  for (const [key, value] of Object.entries(values)) {
    if (key === 'override_text' || STREAMER_ENTITY_FIELDS.has(key)) continue
    if (value === undefined) continue
    snapshot[key] =
      value !== null && typeof value === 'object' ? JSON.parse(JSON.stringify(value)) : value
  }
  return snapshot
}

/**
 * 覆写弹窗的初始表单值：即使当前主播平台不在 `SupportedPlatforms` 中（如快手、通用流），
 * 下载插件、分段大小、碎片过滤、媒体代理、分段时长等字段也能直接从 `entity.override` 回显。
 */
export function buildOverrideFormInitValues(entity?: LiveStreamerEntity): Record<string, any> {
  const override = isPlainRecord(entity?.override)
    ? (JSON.parse(JSON.stringify(entity.override)) as Record<string, any>)
    : {}
  const initValues: Record<string, any> = {}
  for (const [key, value] of Object.entries(override)) {
    if (!STREAMER_ENTITY_FIELDS.has(key)) {
      initValues[key] = value
    }
  }
  initValues.override_text = isPlainRecord(entity?.override)
    ? JSON.stringify(entity.override, null, 2)
    : ''
  return initValues
}

export function applyFieldValueToOverride(
  target: Record<string, any>,
  key: string,
  value: unknown
): void {
  if (key === 'segment_time') {
    const updated = updateSegmentTimeOverride(
      target,
      value as string | null | undefined
    )
    if ('segment_time' in updated) target.segment_time = updated.segment_time
    else delete target.segment_time
    return
  }
  if (key === 'file_size') {
    if (value === undefined || value === '') delete target.file_size
    else if (value === null) target.file_size = null
    else target.file_size = value
    return
  }
  if (key === 'mesio_media_proxy') {
    if (value === undefined) delete target.mesio_media_proxy
    else if (value === null) target.mesio_media_proxy = null
    else target.mesio_media_proxy = value
    return
  }
  if (key === 'douyu_cookie') {
    if (value === undefined || value === null) delete target.douyu_cookie
    else target.douyu_cookie = value
    return
  }
  if (key === 'mosaic_config') {
    if (value === undefined || value === null) delete target.mosaic_config
    else target.mosaic_config = value
    return
  }
  if (key === 'user') {
    if (!isPlainRecord(value)) {
      delete target.user
      return
    }
    const nextUser: Record<string, any> = {}
    for (const [subKey, subVal] of Object.entries(value)) {
      if (subVal !== undefined && subVal !== null && subVal !== '') {
        nextUser[subKey] = subVal
      }
    }
    if (Object.keys(nextUser).length > 0) target.user = nextUser
    else delete target.user
    return
  }
  if (
    value === undefined ||
    value === null ||
    value === '' ||
    (Array.isArray(value) && value.length === 0)
  ) {
    delete target[key]
  } else {
    target[key] = value
  }
}

/**
 * 以 `override_text` 解析出的 JSON 为权威底本，只叠加用户在表单控件上相对 `baseline` 实际改动过的字段。
 * 这样在 JSON 框中直接修改或删除字段后点击保存，不会被未触碰表单控件里的旧值反向覆盖，
 * 也不会把未显式配置的平台开关默认值写进 `entity.override`。
 */
export function mergeOverrideValues(
  overrideText: string | undefined,
  baseline: Record<string, any>,
  values: Record<string, any>
): Record<string, any> {
  const baseOverride =
    typeof overrideText === 'string'
      ? parseOverrideText(overrideText)
      : isPlainRecord(values.override)
        ? (JSON.parse(JSON.stringify(values.override)) as Record<string, any>)
        : {}
  const overrideConfig: Record<string, any> = { ...baseOverride }

  const keys = new Set([...Object.keys(baseline), ...Object.keys(values)])
  for (const key of keys) {
    if (key === 'override_text' || STREAMER_ENTITY_FIELDS.has(key)) continue
    if (key === 'user') {
      const baseUser = isPlainRecord(baseline.user) ? baseline.user : {}
      const currUser = isPlainRecord(values.user) ? values.user : {}
      const subKeys = new Set([...Object.keys(baseUser), ...Object.keys(currUser)])
      const mergedUser: Record<string, any> = isPlainRecord(overrideConfig.user)
        ? { ...overrideConfig.user }
        : {}
      let userChanged = false
      for (const subKey of subKeys) {
        if (!valuesEqual(currUser[subKey], baseUser[subKey])) {
          userChanged = true
          const nextVal = currUser[subKey]
          if (nextVal === undefined || nextVal === null || nextVal === '') {
            delete mergedUser[subKey]
          } else {
            mergedUser[subKey] = nextVal
          }
        }
      }
      if (userChanged) {
        if (Object.keys(mergedUser).length > 0) overrideConfig.user = mergedUser
        else delete overrideConfig.user
      }
      continue
    }
    if (!valuesEqual(values[key], baseline[key])) {
      applyFieldValueToOverride(overrideConfig, key, values[key])
    }
  }
  return overrideConfig
}

/**
 * 当用户在 `override_text` 中输入合法 JSON 时，把增删改同步到表单各控件并刷新 `baseline`。
 */
export function syncFormFieldsFromOverride(
  formApi: Pick<FormApi, 'getValues' | 'setValue'> | undefined,
  baseline: Record<string, any>,
  override: Record<string, any>
): Record<string, any> {
  if (!formApi) {
    return cloneFormSnapshot(override)
  }
  const currentValues = formApi.getValues() ?? {}
  const keys = new Set([
    ...Object.keys(currentValues),
    ...Object.keys(baseline),
    ...Object.keys(override),
  ])
  for (const key of keys) {
    if (key === 'override_text' || key === 'user' || STREAMER_ENTITY_FIELDS.has(key)) continue
    const hasKey = Object.prototype.hasOwnProperty.call(override, key)
    const nextVal =
      key === 'douyu_cookie'
        ? hasKey
          ? (override.douyu_cookie ?? null)
          : null
        : hasKey
          ? override[key]
          : undefined
    if (!valuesEqual(currentValues[key], nextVal)) {
      formApi.setValue(key, nextVal)
    }
  }

  const currUser = isPlainRecord(currentValues.user) ? currentValues.user : {}
  const baseUser = isPlainRecord(baseline.user) ? baseline.user : {}
  const nextUser = isPlainRecord(override.user) ? override.user : {}
  const userSubKeys = new Set([
    ...Object.keys(currUser),
    ...Object.keys(baseUser),
    ...Object.keys(nextUser),
  ])
  for (const subKey of userSubKeys) {
    const nextSubVal = Object.prototype.hasOwnProperty.call(nextUser, subKey)
      ? nextUser[subKey]
      : undefined
    if (!valuesEqual(currUser[subKey], nextSubVal)) {
      formApi.setValue(`user.${subKey}`, nextSubVal)
    }
  }

  return cloneFormSnapshot(formApi.getValues() ?? override)
}

export function buildOverrideSavePayload(
  entity: LiveStreamerEntity | undefined,
  overrideConfig: Record<string, any>
): Record<string, any> {
  // PUT /v1/streamers 会按整行覆盖。漏掉 upload_streamers_id 会被写成 NULL，
  // 之后录像走默认 rm 且不再投稿。以当前行打底，只替换 override。
  const payload = {
    ...entity,
    override: overrideConfig,
    upload_streamers_id: entity?.upload_streamers_id ?? null,
  }
  return removeCircularReferences(payload)
}

function OverrideBaseline({
  snapshotRef,
  readyRef,
}: {
  snapshotRef: React.MutableRefObject<Record<string, any>>
  readyRef: React.MutableRefObject<boolean>
}) {
  const formApi = useFormApi()
  useEffect(() => {
    snapshotRef.current = cloneFormSnapshot(formApi.getValues() ?? {})
    readyRef.current = true
    return () => {
      readyRef.current = false
    }
  }, [formApi, snapshotRef, readyRef])
  return null
}

type PlatformPattern = keyof typeof SupportedPlatforms

/** 按直播间地址找到对应平台插件在 SupportedPlatforms 里的键;没匹配到返回 undefined */
export const matchPlatformPattern = (url?: string): PlatformPattern | undefined =>
  (Object.keys(SupportedPlatforms) as PlatformPattern[]).find(pattern => url?.match(new RegExp(pattern)))

const OverrideModal: React.FC<TemplateModalProps> = ({ children, entity, initialPanel = 'plugin', onOk, visible: controlledVisible, onCancel }) => {
  const { tools } = useTools()
  const [activePanels, setActivePanels] = useState<string[]>([initialPanel])

  // 平台插件组件从模块级常量表里按键取出,渲染间始终是同一个引用,不会因为重渲染而重置内部状态
  const platformPattern = matchPlatformPattern(entity?.url)
  const PlatformPlugin = platformPattern
    ? (SupportedPlatforms[platformPattern] as React.ComponentType<PluginProps>)
    : null

  const api = useRef<FormApi>(undefined)
  const snapshotRef = useRef<Record<string, any>>({})
  const readyRef = useRef(false)
  const syncingRef = useRef(false)
  const [internalVisible, setInternalVisible] = useState(false)
  const visible = controlledVisible ?? internalVisible
  const setVisible = (next: boolean) => {
    setInternalVisible(next)
    if (!next) onCancel?.()
  }

  const hasOverride = isPlainRecord(entity?.override)
  const overrideJson = useMemo(
    () => (isPlainRecord(entity?.override) ? JSON.stringify(entity.override, null, 2) : ''),
    [entity]
  )
  const initialOverride = useMemo(
    () => (overrideJson ? parseOverrideText(overrideJson) : undefined),
    [overrideJson]
  )
  const formInitValues = useMemo(() => {
    const init: Record<string, any> = {}
    if (initialOverride) {
      for (const [key, value] of Object.entries(initialOverride)) {
        if (!STREAMER_ENTITY_FIELDS.has(key)) init[key] = value
      }
    }
    init.override_text = hasOverride ? overrideJson : ''
    return init
  }, [initialOverride, hasOverride, overrideJson])

  const { biliUsers } = useBiliUsers(visible)
  const list = biliUsers?.map(item => {
    return {
      value: item.value,
      label: (
        <>
          <Avatar size="extra-small" src={item.face} />
          <span style={{ marginLeft: 8 }}>{item.name}</span>
        </>
      ),
    }
  })

  const showDialog = () => {
    setActivePanels([initialPanel])
    setVisible(true)
  }
  const handleOk = async () => {
    const submitted = await api.current?.validate()
    const values = submitted ? { ...submitted } : undefined

    if (values) {
      let overrideConfig: Record<string, any>
      try {
        overrideConfig = mergeOverrideValues(
          typeof values.override_text === 'string' ? values.override_text : undefined,
          snapshotRef.current,
          values
        )
      } catch {
        Notification.error({
          title: '错误',
          content: '配置格式不正确，请检查 JSON 格式',
        })
        return
      }

      const mosaicError = validateMosaicConfig(overrideConfig.mosaic_config)
      if (mosaicError) {
        Notification.error({ title: '画面遮挡配置错误', content: mosaicError })
        return
      }
      const durationError = validateSegmentTime(overrideConfig.segment_time)
      if (durationError) {
        Notification.error({ title: '分段时长配置错误', content: durationError })
        return
      }

      const cleanValues = buildOverrideSavePayload(entity, overrideConfig)
      await onOk(cleanValues)
      setVisible(false)
      return
    }
    setVisible(false)
  }
  const handleCancel = () => {
    setVisible(false)
  }

  const withSyncing = (fn: () => void) => {
    syncingRef.current = true
    try {
      fn()
    } finally {
      syncingRef.current = false
    }
  }

  const handleOverrideTextChange = (text: string) => {
    if (syncingRef.current) return
    // Keep the visual editor aligned with valid JSON edits, including removing overrides.
    try {
      const override = parseOverrideText(text)
      withSyncing(() => {
        snapshotRef.current = syncFormFieldsFromOverride(api.current, snapshotRef.current, override)
      })
    } catch {
      // While a JSON edit is incomplete, retain the last usable configuration.
    }
  }

  const handleFormValueChange = (values: Record<string, any>, changedValue: Record<string, any>) => {
    if (!readyRef.current || syncingRef.current || 'override_text' in changedValue) return
    const currentText = typeof values.override_text === 'string' ? values.override_text : ''
    try {
      const nextOverride = mergeOverrideValues(currentText, snapshotRef.current, values)
      snapshotRef.current = cloneFormSnapshot(values)
      const nextText =
        Object.keys(nextOverride).length > 0 || currentText.trim() !== ''
          ? JSON.stringify(nextOverride, null, 2)
          : ''
      withSyncing(() => api.current?.setValue('override_text', nextText))
    } catch {
      // Incomplete JSON edits remain intact until validated on save.
    }
  }

  const childrenWithProps = React.Children.map(children, child => {
    if (React.isValidElement<{ onClick?: () => void }>(child)) {
      return React.cloneElement(child, {
        onClick: () => {
          showDialog()
          child.props.onClick?.()
        },
      })
    }
  })

  const downloadSettings = (
    <Collapse.Panel header="下载设置" itemKey="download">
      <div style={{ marginBottom: 12 }}>
        请到
        <a href="/dashboard" style={{ textDecoration: 'none', color: 'var(--semi-color-primary)' }}>
          空间配置
        </a>
        查看选项说明
      </div>
      <Form.Select
        label="下载插件（downloader）"
        field="downloader"
        initValue={initialOverride?.downloader}
        placeholder="mesio（默认）"
        style={{ width: '100%' }}
        fieldStyle={{
          alignSelf: 'stretch',
          padding: 0,
        }}
        showClear={true}
      >
        {[
          { value: 'mesio', base: 'mesio（默认）' },
          { value: 'stream-gears', base: 'stream-gears' },
          { value: 'streamlink', base: 'streamlink（hls多线程下载）' },
          { value: 'ffmpeg', base: 'ffmpeg' },
          { value: 'sync-downloader', base: 'sync-downloader（边录边传）' },
        ].map(({ value, base }) => {
          const avail = downloaderAvailability(value, tools)
          return (
            <Select.Option
              key={value}
              value={value}
              disabled={avail.disabled && initialOverride?.downloader !== value}
            >
              {base}
              {avail.suffix}
            </Select.Option>
          )
        })}
      </Form.Select>

      <MediaProxyField
        field="mesio_media_proxy"
        allowEmptyString
        label="Mesio 媒体代理"
        initValue={initialOverride?.mesio_media_proxy}
        validator={validateMediaProxy}
        extraText="仅用于 Mesio 的 FLV / HLS 媒体请求。平台查询、弹幕和投稿沿用原有网络设置。"
      />

      <FileSizeField
        label="视频分段大小（file_size）"
        field="file_size"
        initValue={initialOverride?.file_size}
        extraText="按 1024 进制：1 GB = 1024 MB。没填过的留空即跟随全局设置；把已有的值清空，则这个主播不按大小分段（边录边传仍约 2 GB 一段）。"
        fieldStyle={{
          alignSelf: 'stretch',
          padding: 0,
        }}
      />

      <SegmentTimeField
        field="segment_time"
        scope="room"
        initValue={initialOverride?.segment_time}
        label="视频分段时长（segment_time）"
        extraText="可选择预设或自定义时长。跟随全局、不按时长分段和独立时长分别保存；分段较短时请同时检查碎片过滤阈值，低于阈值的分段会被过滤。"
        fieldStyle={{ alignSelf: 'stretch', padding: 0 }}
      />

      <Form.InputNumber
        field="filtering_threshold"
        initValue={initialOverride?.filtering_threshold}
        label="碎片过滤（filtering_threshold）"
        suffix={'MB'}
        style={{ width: '100%' }}
        fieldStyle={{
          alignSelf: 'stretch',
          padding: 0,
        }}
        showClear={true}
      />
    </Collapse.Panel>
  )

  return (
    <>
      {childrenWithProps}
      {visible && <FormSheet
        title={`${initialPanel === 'mosaic' ? '画面遮挡' : '配置覆写'}${entity?.remark ? `「${entity.remark}」` : ''}`}
        visible={visible}
        size="md"
        okText="保存"
        onOk={handleOk}
        onCancel={handleCancel}
      >
        <Form
          initValues={formInitValues}
          onValueChange={handleFormValueChange}
          getFormApi={formApi => (api.current = formApi)}
        >
          <Form.TextArea
            field="override_text"
            label="配置覆写"
            placeholder="请输入 JSON 格式的配置"
            style={{ marginBottom: 12 }}
            initValue={hasOverride ? overrideJson : ''}
            onChange={handleOverrideTextChange}
            rules={[
              { required: false },
              {
                validator: (rule, value) => {
                  if (!value) return true
                  try {
                    parseOverrideText(value)
                    return true
                  } catch {
                    return false
                  }
                },
                message: '请输入有效的 JSON 对象',
              },
            ]}
          />
          <Form.Section>
            <Collapse
              activeKey={activePanels}
              onChange={keys => setActivePanels(Array.isArray(keys) ? keys : keys ? [keys] : [])}
              keepDOM
              lazyRender={false}
            >
              {downloadSettings}
              <MosaicPanel entity={entity} active={visible && activePanels.includes('mosaic')} initValues={initialOverride} />
              {PlatformPlugin ? (
                <PlatformPlugin entity={entity} list={list} initValues={initialOverride} />
              ) : null}
            </Collapse>
          </Form.Section>
          <OverrideBaseline snapshotRef={snapshotRef} readyRef={readyRef} />
        </Form>
      </FormSheet>}
    </>
  )
}

export default OverrideModal
